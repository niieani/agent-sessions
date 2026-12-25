//! Imported v2 shells retain identity/recovery evidence from durable v1 Captures.
use super::*;

pub(super) fn latest_legacy(capture: &Capture) -> Result<Option<OrchestratorProjection>> {
    history::prior_revisions(capture)?
        .iter()
        .rfind(|revision| revision.meta.adapter_version < V2_ADAPTER_VERSION)
        .map(extract_projection)
        .transpose()
}
