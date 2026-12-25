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

/// What a captured body says about its Thread's place in time.
#[derive(Default)]
struct BodyClock {
    clock: i64,
    deleted_at: Option<String>,
}

/// Streams: one row in memory at a time.
fn body_clock(body: &Path) -> Result<BodyClock> {
    let mut found = BodyClock::default();
    history::for_each_record(body, |row| {
        found.clock = found.clock.max(captured_row_clock(&row));
        if let Some(deleted_at) = history::row_deleted_at(&row) {
            found.deleted_at = deleted_at;
        }
        Ok(true)
    })?;
    Ok(found)
}

/// `existing` with a revision comparable to `incoming_clock`, a Thread clock.
/// The body is read only when the recorded revision alone would refuse the
/// incoming one: the Thread clock is never later than the mixed one.
///
/// After a deletion the clock may fall without a rollback: T3 purges the rows
/// that carried the latest time. Two bodies of one deletion are therefore
/// never ordered by it; settlement keeps whichever body is replaced.
pub(super) fn comparable_existing(
    existing: &CaptureMeta,
    body: &Path,
    incoming_clock: i64,
    incoming_deleted_at: Option<&str>,
) -> Result<CaptureMeta> {
    let mut comparable = existing.clone();
    if existing.adapter_version < V2_ADAPTER_VERSION || incoming_clock >= existing.source_mtime_ms {
        return Ok(comparable);
    }
    let same_deletion_possible = incoming_deleted_at.is_some();
    if has_mixed_clock(existing) || same_deletion_possible {
        let held = body_clock(body)?;
        if has_mixed_clock(existing) {
            comparable.source_mtime_ms = held.clock;
        }
        if same_deletion_possible && held.deleted_at.as_deref() == incoming_deleted_at {
            comparable.source_mtime_ms = comparable.source_mtime_ms.min(incoming_clock);
        }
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
        && (has_mixed_clock(existing)
            || has_mixed_clock(incoming)
            // A real rollback, or a purge: only the bodies can tell.
            || incoming.source_mtime_ms < existing.source_mtime_ms)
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
    let mut deleted_at = None;
    if has_mixed_clock(incoming) || incoming.source_mtime_ms < existing.source_mtime_ms {
        let found = body_clock(incoming_body)?;
        deleted_at = found.deleted_at;
        if has_mixed_clock(incoming) {
            incoming_comparable.source_mtime_ms = found.clock;
        }
    }
    let existing_comparable = comparable_existing(
        existing,
        existing_body,
        incoming_comparable.source_mtime_ms,
        deleted_at.as_deref(),
    )?;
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
