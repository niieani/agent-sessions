//! The single integration-test binary. Every former `tests/<name>.rs` file is
//! a module here, so `cargo test --test it <name>::` runs one of them.
//!
//! One binary instead of one per file: each test executable links the whole
//! crate, so ~100 of them filled tens of gigabytes per checkout. Add new test
//! files under `tests/it/` and list them below, never at the top of `tests/`.

mod common;
mod support;

mod agy_integration;
mod archival_core;
mod bundle_roundtrip;
mod capture_collisions;
mod capture_coverage;
mod case_variant_view_paths;
mod chatgpt;
mod chatgpt_cross_hosts;
mod chatgpt_entities;
mod chatgpt_export_media;
mod chatgpt_footnotes;
mod chatgpt_hidden_content;
mod chatgpt_illustrations;
mod chatgpt_markers;
mod chatgpt_presentation;
mod chatgpt_project_grouping;
mod chatgpt_projects;
mod chatgpt_revisions;
mod chatgpt_shared_render;
mod chatgpt_snapshot_precedence;
mod chatgpt_status_contract;
mod chatgpt_store;
mod chatgpt_strict_evidence;
mod chatgpt_templates;
mod chatgpt_version_coverage;
mod chatgpt_visualization;
mod chatgpt_widget_fidelity;
mod citation_variants;
mod cli_version;
mod codex_integration;
mod codex_relocation;
mod cursor_integration;
mod delegation_links;
mod dialog_golden;
mod dialog_roundtrip;
mod dialog_statistics;
mod digest;
mod digest_budget;
mod digest_capacity;
mod digest_completion_retry;
mod digest_fixes;
mod digest_force;
mod digest_infra;
mod digest_intent;
mod digest_preflight;
mod digest_progress;
mod digest_recovery;
mod digest_repair;
mod digest_title_facet;
mod digest_upgrade;
mod fleet;
mod fleet_deploy;
mod fleet_reachability;
mod fork_views;
mod host_attribution;
mod hosted_sources;
mod json_views;
mod layout_components;
mod media_identity;
mod metadata_admission;
mod name_table_files;
mod native_birth_time;
mod pi_integration;
mod portable_view_names;
mod project_assignment_cli;
mod project_assignments;
mod project_context;
mod promotion_golden_differences;
mod pull_integration;
mod push_titles;
mod push_titles_overwrite;
mod push_titles_t3;
mod push_titles_t3_live;
mod rebuild_no_render;
mod render_changes;
mod render_store_boundary;
mod repository_deadlines;
mod repository_projects;
mod repository_resolution;
mod retitle;
mod session_day;
mod session_day_hierarchy;
mod session_day_render;
mod session_day_render_safety;
mod session_info;
mod session_lead_recovery;
mod session_leads;
mod session_media;
mod source_isolation;
mod store_retention;
mod t3_capture;
mod t3_dialog_golden;
mod t3_ordering;
mod t3_purge;
mod t3_thread_link;
mod t3_v2;
mod unicode_view_paths;
mod vendor_cuts;
mod view_grouping;
mod workday;
mod writer_lock_inheritance;

/// A new `tests/<name>.rs` (or `tests/<dir>/main.rs`) would quietly become
/// another full-size test executable; keep every integration test in `it`.
#[test]
fn integration_tests_share_one_binary() {
    let tests = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut stray: Vec<String> = std::fs::read_dir(&tests)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "rs")
                || (path.file_name().is_some_and(|name| name != "it")
                    && path.join("main.rs").is_file())
        })
        .map(|path| path.display().to_string())
        .collect();
    stray.sort();
    assert!(
        stray.is_empty(),
        "move these into tests/it/ as modules of main.rs: {stray:?}"
    );
}
