//! The T3 ordering clock: which captured rows may order two revisions of one
//! Thread, and how a Capture written before that rule existed is compared.
//!
//! T3 keeps one provider-session row per shared provider process and rewrites
//! its `thread_id`, timestamp and payload for whichever Thread used it last.
//! Captures up to Adapter revision 5 took their revision from that row too, so
//! a Thread that lost it seemed to move backwards. Their bodies still hold
//! every row, so their clock is recomputed from the body, never guessed.
use super::schema::{RowRole, row_role};
use super::*;

/// `nativeMeta` marker of a Capture whose `sourceMtimeMs` is the Thread clock.
/// The Adapter version cannot say this: a central side that refuses a body
/// still merges the incoming Adapter version into the sidecar it keeps.
const CLOCK_FIELD: &str = "orderingClock";
const THREAD_ROWS: &str = "thread-rows";

pub(super) fn mark_thread_clock(native_meta: &mut Value) {
    native_meta[CLOCK_FIELD] = THREAD_ROWS.into();
}

pub(super) fn is_revision_column(column: &str) -> bool {
    column.ends_with("_at")
}

/// Whether this sidecar's revision may come from rows of other Threads.
/// Legacy-generation Captures are ordered by generation, not by this clock.
pub(super) fn has_mixed_clock(meta: &CaptureMeta) -> bool {
    meta.source == SOURCE
        && meta.adapter_version >= V2_ADAPTER_VERSION
        && meta
            .native_meta
            .as_ref()
            .is_none_or(|native| native[CLOCK_FIELD] != THREAD_ROWS)
}

/// The Thread clock contribution of one captured row (0 for shared rows).
pub(super) fn captured_row_clock(row: &Value) -> i64 {
    if row["record"] != "row"
        || row["table"].as_str().and_then(row_role) != Some(RowRole::ThreadOwned)
    {
        return 0;
    }
    row["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|column| column["name"].as_str().is_some_and(is_revision_column))
        .map(|column| {
            let value = &column["value"];
            match column["valueType"].as_str() {
                Some("integer") => value.as_i64().unwrap_or(0),
                Some("real") => value.as_f64().map_or(0, |value| value as i64),
                Some("text") => value.as_str().map_or(0, text_revision_ms),
                _ => 0,
            }
        })
        .max()
        .unwrap_or(0)
}

/// The Thread clock of a captured body. Streams: one row in memory at a time.
fn body_clock(body: &Path) -> Result<i64> {
    let read = || -> Result<i64> {
        let decoder = zstd::stream::read::Decoder::new(std::fs::File::open(body)?)?;
        let mut clock = 0;
        for line in BufReader::new(decoder).lines() {
            clock = clock.max(captured_row_clock(&serde_json::from_str(&line?)?));
        }
        Ok(clock)
    };
    read().with_context(|| format!("reading the T3 Thread clock of {}", body.display()))
}

/// `existing` with a revision comparable to `incoming_clock`, a Thread clock.
/// The body is read only when the recorded revision alone would refuse the
/// incoming one: the Thread clock is never later than the mixed one.
pub(super) fn comparable_existing(
    existing: &CaptureMeta,
    body: &Path,
    incoming_clock: i64,
) -> Result<CaptureMeta> {
    let mut comparable = existing.clone();
    if has_mixed_clock(existing) && incoming_clock < existing.source_mtime_ms {
        comparable.source_mtime_ms = body_clock(body)?;
    }
    Ok(comparable)
}

/// Whether settling these two sidecars needs [`comparable_pair`].
pub(crate) fn needs_thread_clock(existing: &CaptureMeta, incoming: &CaptureMeta) -> bool {
    let same_payload = existing.source_mtime_ms == incoming.source_mtime_ms
        && existing.source_size == incoming.source_size;
    !same_payload
        && existing.source == SOURCE
        && existing.adapter_version >= V2_ADAPTER_VERSION
        && incoming.adapter_version >= V2_ADAPTER_VERSION
        && (has_mixed_clock(existing) || has_mixed_clock(incoming))
}

/// Both sidecars of a Bundle settlement with comparable revisions, whichever
/// agent-sessions version wrote each. For comparison only: a committed Capture
/// keeps its sidecar as written.
pub(crate) fn comparable_pair(
    existing: &CaptureMeta,
    existing_body: &Path,
    incoming: &CaptureMeta,
    incoming_body: &Path,
) -> Result<(CaptureMeta, CaptureMeta)> {
    let mut incoming_comparable = incoming.clone();
    if has_mixed_clock(incoming) {
        incoming_comparable.source_mtime_ms = body_clock(incoming_body)?;
    }
    let existing_comparable =
        comparable_existing(existing, existing_body, incoming_comparable.source_mtime_ms)?;
    // At the same Thread clock an older exporter's discriminator differs only
    // because it also covers process rows. That is no reason to replace a
    // Capture that is already on the Thread clock.
    if has_mixed_clock(incoming)
        && !has_mixed_clock(existing)
        && incoming_comparable.source_mtime_ms == existing_comparable.source_mtime_ms
    {
        incoming_comparable.source_size = existing_comparable.source_size;
    }
    Ok((existing_comparable, incoming_comparable))
}
