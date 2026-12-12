use crate::common;
use agent_sessions::{archive::Archive, pull::pull_localhost, render};
use rusqlite::Connection;
use std::{fs, path::Path};
#[test]
fn t3_store_to_view_matches_0_2_3_golden_with_wrapper_blank_lines() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("t3");
    fs::create_dir_all(store.join("userdata")).unwrap();
    let db = Connection::open(store.join("userdata/statev2.sqlite")).unwrap();
    db.execute_batch(include_str!("../fixtures/t3/v2-schema.sql"))
        .unwrap();
    db.execute_batch(include_str!("../fixtures/t3/dialog-golden.sql"))
        .unwrap();
    let archive = Archive::open(&temp.path().join("archive")).unwrap();
    let mut roots = common::empty_roots(temp.path());
    roots.t3 = store;
    roots.t3_explicit = true;
    assert_eq!(
        pull_localhost(&archive, &roots, "testhost")
            .unwrap()
            .sessions_failed,
        0
    );
    common::pin_utc_workday(archive.root());
    render::render_all(&archive).unwrap();
    let actual = common::tree_bytes(&archive.views_dir())
        .into_iter()
        .filter(|(path, _)| path.ends_with(".md"))
        .collect::<Vec<_>>();
    let expected = common::tree_bytes(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/t3/expected"),
    );
    assert_eq!(actual, expected);
}

/// Every key of a linked Session's `orchestrators` entry is its own YAML
/// key with its own type, never run together onto one line.
#[test]
fn t3_linked_frontmatter_parses_as_yaml() {
    let views = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/t3/expected");
    let view = fs::read_to_string(views.join("projects/work/2026-10-05T000000Z.d434d650.codex.md"))
        .unwrap();
    assert_orchestrator_frontmatter(&view);
}

fn assert_orchestrator_frontmatter(view: &str) {
    let front = view
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .expect("frontmatter block")
        .0;
    let yaml: serde_yaml_ng::Value = serde_yaml_ng::from_str(front).expect("frontmatter is YAML");
    let entry = &yaml["orchestrators"][0];
    for key in ["archived", "pinned", "settled"] {
        assert!(entry[key].is_bool(), "{key} is a boolean: {:?}", entry[key]);
    }
    for key in ["turnCount", "checkpointCount"] {
        assert!(entry[key].is_u64(), "{key} is a count: {:?}", entry[key]);
    }
}
