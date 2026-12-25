//! Settle one bundled native archival unit against the Archive: the same
//! supersede rules as local capture ([`crate::adapters::revision_check`],
//! then Dialog coverage for a changed append-oriented body).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::metadata::{merge_capture_metadata, t3_attachment_body_is_richer};
use crate::adapters::revision_check_for_adapter;
use crate::adapters::t3;
use crate::adapters::{
    CaptureMeta, CaptureOutcome, RefusedRevision, RevisionCheck, commit_staged, tmp_sibling,
    write_capture_meta,
};

/// An incoming body streamed next to its Capture, removed again unless
/// [`commit_staged`] renames it into place.
struct StagedBody(PathBuf);

impl StagedBody {
    fn write<R: Read>(body: &mut R, body_path: &Path) -> Result<Self> {
        let staged = Self(tmp_sibling(body_path));
        let mut out = std::io::BufWriter::new(
            std::fs::File::create(&staged.0)
                .with_context(|| format!("creating capture {}", staged.0.display()))?,
        );
        std::io::copy(body, &mut out)?;
        out.flush()?;
        Ok(staged)
    }
}

impl Drop for StagedBody {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Settle `body` (the unit's tar entry, consumed either way) and return what
/// happened to the Capture at `body_path`/`meta_path`. A retained body still
/// adopts newer sidecar metadata when `metadata_update` says so.
pub(super) fn settle_unit<R: Read>(
    body: &mut R,
    existing: Option<&CaptureMeta>,
    incoming: &CaptureMeta,
    body_path: &Path,
    meta_path: &Path,
    metadata_update: bool,
) -> Result<CaptureOutcome> {
    if let Some(adapter) = crate::adapters::adapter_for(&incoming.source)
        && let Some(outcome) = adapter.settle_bundle(
            body,
            incoming,
            body_path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .context("Capture hierarchy missing")?,
        )?
    {
        return Ok(outcome);
    }
    // A T3 sidecar from before the Thread clock is compared by the rows of its
    // body, so that body must be on disk before the check.
    let mut staged = None;
    let mut comparable = None;
    if let Some(existing) = existing
        && t3::needs_thread_clock(existing, incoming)
    {
        let file = StagedBody::write(body, body_path)?;
        comparable = Some(t3::comparable_pair(existing, body_path, incoming, &file.0)?);
        staged = Some(file);
    }
    let ordered = comparable.as_ref().map(|(existing, _)| existing);
    let revision = comparable
        .as_ref()
        .map_or(incoming, |(_, incoming)| incoming);
    let check = existing.map(|existing| {
        // Exactly the revision this Capture already refused (a stateless
        // Host resends what its Bookmark does not cover): unchanged.
        if refused_again(existing, incoming) {
            return RevisionCheck::Unchanged;
        }
        match revision_check_for_adapter(
            ordered.unwrap_or(existing),
            revision.source_mtime_ms,
            revision.source_size,
            incoming.adapter_version,
        ) {
            RevisionCheck::Unchanged
                if existing.source_files != incoming.source_files
                    || t3_attachment_body_is_richer(incoming, existing) =>
            {
                RevisionCheck::Changed
            }
            check => check,
        }
    });
    let retained = |outcome: CaptureOutcome| -> Result<CaptureOutcome> {
        let refused = outcome == CaptureOutcome::Refused;
        if metadata_update || refused {
            let existing = existing.expect("a retained body needs a Capture");
            let mut merged = if metadata_update {
                merge_capture_metadata(existing, incoming)
            } else {
                existing.clone()
            };
            if refused {
                merged.refused_revision = Some(RefusedRevision::of(incoming));
            }
            write_capture_meta(meta_path, &merged)?;
        }
        Ok(match outcome {
            CaptureOutcome::Unchanged if metadata_update => CaptureOutcome::Extended,
            outcome => outcome,
        })
    };
    match check {
        Some(RevisionCheck::Unchanged) => {
            drain(body)?;
            retained(CaptureOutcome::Unchanged)
        }
        Some(RevisionCheck::Stale) => {
            tracing::warn!(
                capture = %body_path.display(),
                incoming_revision = incoming.source_mtime_ms,
                "bundled payload is an older logical revision; keeping the Capture"
            );
            drain(body)?;
            retained(CaptureOutcome::Stale)
        }
        None | Some(RevisionCheck::Changed) => {
            // Same commit order as local capture: body first (temp +
            // rename), sidecar second — a sidecar always describes the body
            // next to it.
            let staged = match staged {
                Some(staged) => staged,
                None => StagedBody::write(body, body_path)?,
            };
            match commit_staged(existing, &staged.0, body_path, meta_path, incoming.clone())? {
                Some(capture) => Ok(capture.outcome),
                None => {
                    tracing::warn!(
                        capture = %body_path.display(),
                        "bundled payload lost Dialog its Capture holds; keeping the Capture"
                    );
                    retained(CaptureOutcome::Refused)
                }
            }
        }
    }
}

/// The incoming sidecar describes exactly the revision `existing` last
/// refused: same revision, discriminator, and physical segments.
fn refused_again(existing: &CaptureMeta, incoming: &CaptureMeta) -> bool {
    existing.refused_revision.as_ref().is_some_and(|refused| {
        refused.matches(incoming.source_mtime_ms, incoming.source_size)
            && refused.source_files.len() == incoming.source_files.len()
            && refused
                .source_files
                .iter()
                .zip(&incoming.source_files)
                .all(|(left, right)| {
                    left.path == right.path
                        && left.mtime_ms == right.mtime_ms
                        && left.size == right.size
                })
    })
}

fn drain<R: Read>(reader: &mut R) -> Result<()> {
    std::io::copy(reader, &mut std::io::sink())?;
    Ok(())
}
