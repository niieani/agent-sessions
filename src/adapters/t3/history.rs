//! What a T3 Thread's earlier bodies still hold after T3 removed it.
//!
//! Deleting a Thread keeps its row (`deleted_at`) and purges its content in
//! small batches: messages, runs, turn items and more, with the title replaced
//! last. No timestamp says so. Step retention also deletes old turn items of
//! idle live Threads. Settlement keeps the body such a change replaces as a
//! Prior Revision ([`loses_history`]); Extract reads a deleted Thread through
//! the bodies its purge emptied ([`before_purge`]). A live Thread is only ever
//! read from its current body, so its Dialog follows T3.
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use super::*;

/// The title T3's purge gives a deleted Thread, in case its first message was
/// the title.
pub(super) const PURGED_TITLE: &str = "Deleted thread";

const THREADS: &str = "orchestration_v2_projection_threads";
const MESSAGES: &str = "orchestration_v2_projection_messages";
/// Content rows T3 deletes. Nodes repeat their turn items, and T3 deletes them
/// from running Threads for that reason, so they are no loss.
const CONTENT_TABLES: &[&str] = &[
    MESSAGES,
    "orchestration_v2_projection_turn_items",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_context_handoffs",
    "orchestration_v2_projection_runtime_requests",
    "orchestration_v2_projection_plans",
];

/// One captured row's identity across bodies of the same Thread.
pub(super) fn row_key(row: &Value) -> String {
    format!("{} {}", row["table"], row["primaryKey"])
}

fn column<'a>(row: &'a Value, name: &str) -> &'a Value {
    row["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|column| column["name"] == name)
        .map_or(&Value::Null, |column| &column["value"])
}

/// When this row is the Thread's own: its deletion time, if it has one.
pub(super) fn row_deleted_at(row: &Value) -> Option<Option<String>> {
    (row["record"] == "row" && row["table"] == THREADS)
        .then(|| column(row, "deleted_at").as_str().map(str::to_owned))
}

/// Visit a body's records one at a time until `visit` returns `false`.
pub(super) fn for_each_record(
    body: &Path,
    mut visit: impl FnMut(Value) -> Result<bool>,
) -> Result<()> {
    let mut read = || -> Result<()> {
        let decoder = zstd::stream::read::Decoder::new(std::fs::File::open(body)?)?;
        for line in BufReader::new(decoder).lines() {
            if !visit(serde_json::from_str(&line?)?)? {
                break;
            }
        }
        Ok(())
    };
    read().with_context(|| format!("reading T3 Capture body {}", body.display()))
}

/// The rows of one body that a later body must still hold, without their text.
#[derive(Default)]
struct Held {
    deleted_at: Option<String>,
    /// Content row → fingerprint of a finished message's text.
    rows: HashMap<String, Option<u64>>,
    attachments: HashSet<String>,
}

impl Held {
    fn read(body: &Path) -> Result<Self> {
        let mut held = Self::default();
        for_each_record(body, |row| {
            if let Some(deleted_at) = row_deleted_at(&row) {
                held.deleted_at = deleted_at;
            } else if row["record"] == "attachment" && row["status"] == "captured" {
                held.attachments.insert(row["attachmentId"].to_string());
            } else if row["table"]
                .as_str()
                .is_some_and(|table| CONTENT_TABLES.contains(&table))
            {
                let text = (row["table"] == MESSAGES).then(|| message_text(&row));
                held.rows.insert(row_key(&row), text.transpose()?.flatten());
            }
            Ok(true)
        })?;
        Ok(held)
    }
}

/// `None` while T3 still streams the message: its text may yet grow.
fn message_text(row: &Value) -> Result<Option<u64>> {
    if column(row, "streaming").as_i64() == Some(1) {
        return Ok(None);
    }
    let payload: Value =
        serde_json::from_str(column(row, "payload_json").as_str().unwrap_or("null"))?;
    let mut hasher = DefaultHasher::new();
    payload["text"].as_str().hash(&mut hasher);
    Ok(Some(hasher.finish()))
}

/// Whether replacing `existing` with `incoming` would drop content only
/// `existing` holds. A deletion always counts, so that a purge finds the
/// Thread's last live body right behind it.
pub(crate) fn loses_history(existing: &Path, incoming: &Path) -> Result<bool> {
    let old = Held::read(existing)?;
    let new = Held::read(incoming)?;
    if new.deleted_at.is_some() && new.deleted_at != old.deleted_at {
        return Ok(true);
    }
    Ok(old
        .rows
        .iter()
        .any(|(key, text)| match (text, new.rows.get(key)) {
            (_, None) => true,
            (Some(old), Some(Some(new))) => old != new,
            _ => false,
        })
        || !old.attachments.is_subset(&new.attachments))
}

/// The Prior Revisions retained beside `capture`, oldest first.
pub(super) fn prior_revisions(capture: &Capture) -> Result<Vec<Capture>> {
    let stem = capture
        .meta_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".meta.json"))
        .context("invalid T3 Capture sidecar name")?;
    let dir = capture
        .meta_path
        .with_file_name(format!("{stem}.revisions"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut revisions = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let Some(revision) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".revision.json"))
        else {
            continue;
        };
        let meta: CaptureMeta = serde_json::from_reader(std::fs::File::open(&path)?)?;
        ensure!(
            meta.source == SOURCE
                && meta.host == capture.meta.host
                && meta.native_id == capture.meta.native_id,
            "T3 Prior Revision identity mismatch: {}",
            path.display()
        );
        revisions.push(Capture {
            body_path: dir.join(format!("{revision}.ndjson.zst")),
            meta,
            meta_path: path,
            written: false,
            outcome: CaptureOutcome::Unchanged,
        });
    }
    revisions.sort_by_key(|revision| revision.meta.captured_at_ms);
    Ok(revisions)
}

fn deleted_at(body: &Path) -> Result<Option<String>> {
    let mut found = None;
    for_each_record(body, |row| {
        found = row_deleted_at(&row);
        Ok(found.is_none())
    })?;
    Ok(found.flatten())
}

/// The bodies T3's purge of this Thread emptied, newest first: every Prior
/// Revision back to the Thread's last live one. Empty for a live Thread, whose
/// earlier bodies hold only what T3 or the user replaced.
pub(super) fn before_purge(capture: &Capture) -> Result<Vec<Capture>> {
    if capture.meta.adapter_version < V2_ADAPTER_VERSION {
        return Ok(Vec::new());
    }
    let mut prior = prior_revisions(capture)?;
    prior.retain(|revision| revision.meta.adapter_version >= V2_ADAPTER_VERSION);
    if prior.is_empty() || deleted_at(&capture.body_path)?.is_none() {
        return Ok(Vec::new());
    }
    let mut bodies = Vec::new();
    for revision in prior.into_iter().rev() {
        let live = deleted_at(&revision.body_path)?.is_none();
        bodies.push(revision);
        if live {
            break;
        }
    }
    Ok(bodies)
}
