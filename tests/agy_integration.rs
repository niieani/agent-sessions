//! Antigravity CLI (`agy`) adapter end to end: enumerate, verbatim capture
//! with recorded metadata, extraction of both step generations, subagent
//! linking, resume growth, and a rebuild round-trip. All against TEMP
//! directories built from synthetic fixtures.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use agent_sessions::archive::{Archive, rebuild};
use agent_sessions::pull::{PullStats, pull_localhost};
use agent_sessions::render::render_all;

use common::{HOST, copy_tree, empty_roots, pin_utc_workday, source_fixtures_dir, tree_bytes};

const PARENT: &str = "f34eee34-3d0d-4c5f-8e39-cd4bf7170e55";
const CHILD: &str = "0549afbe-b609-4d5d-b482-8070647c09cb";
const LEGACY: &str = "7d1e0c4a-3b2f-4e8d-9a61-0c5b2f9e4a11";

/// A 1.1.x Store: same table, no `raw_summary`/`group_id`, and no rows.
const LEGACY_SCHEMA: &str = "CREATE TABLE `conversation_summaries` (`conversation_id` text,`title` text NOT NULL DEFAULT \"\",`preview` text NOT NULL DEFAULT \"\",`step_count` integer NOT NULL DEFAULT 0,`last_modified_time` datetime NOT NULL,`workspace_uris` text NOT NULL,`status` text NOT NULL DEFAULT \"\",`source` text NOT NULL DEFAULT \"\",`project_id` text NOT NULL DEFAULT \"\",`agent_name` text NOT NULL DEFAULT \"\",`parent_conversation_id` text NOT NULL DEFAULT \"\",`nesting_depth` integer NOT NULL DEFAULT 0,`battle_id` text NOT NULL DEFAULT \"\",`winning_conversation_id` text NOT NULL DEFAULT \"\",`not_fully_idle` numeric NOT NULL DEFAULT false,`killed` numeric NOT NULL DEFAULT false,`last_user_input_time` datetime NOT NULL,`last_user_input_step_index` integer NOT NULL DEFAULT -1,`app_data_dir` text NOT NULL DEFAULT \"\",PRIMARY KEY (`conversation_id`));";

fn temp_agy_store() -> tempfile::TempDir {
    let store = tempfile::tempdir().unwrap();
    copy_tree(&source_fixtures_dir("agy").join("store"), store.path());
    rusqlite::Connection::open(store.path().join("conversation_summaries.db"))
        .unwrap()
        .execute_batch(
            &fs::read_to_string(source_fixtures_dir("agy").join("conversation_summaries.sql"))
                .unwrap(),
        )
        .unwrap();
    store
}

fn transcript(store: &Path, id: &str) -> PathBuf {
    store
        .join("brain")
        .join(id)
        .join(".system_generated/logs/transcript_full.jsonl")
}

fn pull_agy(store: &Path, archive_dir: &Path) -> PullStats {
    let archive = Archive::open(archive_dir).unwrap();
    let mut roots = empty_roots(store);
    roots.agy = store.to_path_buf();
    pull_localhost(&archive, &roots, HOST).unwrap()
}

fn pulled_archive() -> (tempfile::TempDir, tempfile::TempDir) {
    let store = temp_agy_store();
    let archive_dir = tempfile::tempdir().unwrap();
    pin_utc_workday(archive_dir.path());
    let stats = pull_agy(store.path(), archive_dir.path());
    // The artifact-only brain folder and the IDE-only summaries row are not
    // Sessions.
    assert_eq!(stats.sessions_found, 3);
    assert_eq!(stats.sessions_captured, 3);
    assert_eq!(stats.conversations_extracted, 3);
    (store, archive_dir)
}

#[test]
fn captures_keep_the_transcript_verbatim_and_metadata_in_the_sidecar() {
    let (store, archive_dir) = pulled_archive();
    let captures = archive_dir.path().join("captures").join(HOST).join("agy");
    for id in [PARENT, CHILD, LEGACY] {
        let body = fs::File::open(captures.join(format!("{id}.jsonl.zst"))).unwrap();
        assert_eq!(
            zstd::stream::decode_all(body).unwrap(),
            fs::read(transcript(store.path(), id)).unwrap()
        );
    }
    let sidecar = |id: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(captures.join(format!("{id}.meta.json"))).unwrap())
            .unwrap()
    };
    let parent = sidecar(PARENT);
    assert_eq!(parent["source"], "agy");
    assert_eq!(parent["kind"], "main");
    let meta = &parent["nativeMeta"];
    assert_eq!(
        meta["summary"]["workspace_uris"],
        "[\"file:///tmp/agy-smoke\"]"
    );
    assert_eq!(meta["summary"]["raw_summary"]["base64"], "CglzeW50aGV0aWM=");
    assert_eq!(
        meta["subagents"][format!("{CHILD}.json")]["subagentDescriptor"]["role"],
        "Line Counter"
    );
    assert_eq!(meta["messages"].as_object().unwrap().len(), 3);

    let child = sidecar(CHILD);
    assert_eq!(child["kind"], "subagent");
    assert_eq!(child["nativeMeta"]["spawnedBy"]["conversationId"], PARENT);
    assert_eq!(
        child["nativeMeta"]["summary"]["parent_conversation_id"],
        PARENT
    );

    let legacy = sidecar(LEGACY);
    assert_eq!(legacy["nativeMeta"]["summary"], serde_json::Value::Null);
}

#[test]
fn both_step_generations_extract_dialog_only() {
    let (_store, archive_dir) = pulled_archive();
    let archive = Archive::open(archive_dir.path()).unwrap();
    let db = archive.db().unwrap();
    let sessions = db.sessions_with_dialog().unwrap();
    assert_eq!(sessions.len(), 3);

    // 1.5.x: GENERIC results, a resumed second turn, a subagent.
    let parent = sessions.iter().find(|s| s.native_id == PARENT).unwrap();
    assert_eq!(parent.project_path.as_deref(), Some("/tmp/agy-smoke"));
    assert_eq!(
        parent.transcript_facts.starting_model.as_deref(),
        Some("gemini-4-neon-low")
    );
    assert_eq!(parent.transcript_facts.patched_files, ["notes.txt"]);
    let messages = db.messages(parent.id).unwrap();
    let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts.len(), 5);
    assert!(texts[0].starts_with("Turn 1. Run the shell command 'seq 1 400'"));
    assert!(texts[0].ends_with("append a line 'gamma' to it."));
    assert!(texts[1].starts_with("The last number printed by `seq 1 400` was `400`."));
    assert!(texts[2].starts_with("Turn 2. Delegate to a subagent"));
    assert!(texts[3].starts_with("I've delegated counting the lines"));
    assert!(texts[4].starts_with("The subagent reported that"));
    // run_command + read_file, then edit_file: three omitted Actions.
    assert_eq!(messages[1].actions_before, 3);
    assert_eq!(messages[3].actions_before, 1, "invoke_subagent");
    assert!(
        texts
            .iter()
            .all(|t| !t.contains("<ADDITIONAL_METADATA>") && !t.contains("SYSTEM_MESSAGE"))
    );

    // The subagent: its parent's instruction is the opening `<parent>` turn.
    let child = sessions.iter().find(|s| s.native_id == CHILD).unwrap();
    let fact = child.subagent_parent.as_ref().unwrap();
    assert_eq!(fact.parent_native_id, PARENT);
    assert_eq!(fact.description.as_deref(), Some("Line Counter"));
    assert_eq!(fact.agent_type.as_deref(), Some("research"));
    assert_eq!(fact.depth, Some(1));
    let messages = db.messages(child.id).unwrap();
    assert_eq!(
        messages[0].text,
        "Count the lines in /tmp/agy-smoke/notes.txt and report back the exact line count."
    );
    assert_eq!(messages.len(), 2);

    let links = db.subagent_links("agy", PARENT).unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].link.child_native_id, CHILD);
    assert_eq!(links[0].link.agent_type.as_deref(), Some("research"));
    assert_eq!(links[0].link.spawned_at_ms, Some(1_796_893_411_000));

    // 1.1.x: typed results, harness steps, no summaries row.
    let legacy = sessions.iter().find(|s| s.native_id == LEGACY).unwrap();
    assert_eq!(
        legacy.project_path.as_deref(),
        Some("/workspace/example-app")
    );
    assert_eq!(
        legacy.transcript_facts.starting_model.as_deref(),
        Some("Gemini Example Pro (High)")
    );
    assert_eq!(legacy.transcript_facts.referenced_files, ["package.json"]);
    let messages = db.messages(legacy.id).unwrap();
    let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "List the files in the example project and tell me which test runner it uses.",
            "The project root holds `package.json` and `src/`. It uses **Vitest**: the `test` script runs `vitest`, and `src/app.test.ts` is its only test file.",
            "Thanks, that's all.",
            "You're welcome.",
        ]
    );
    assert_eq!(messages[1].actions_before, 3);
}

#[test]
fn rendered_views_match_goldens() {
    let (_store, archive_dir) = pulled_archive();
    let archive = Archive::open(archive_dir.path()).unwrap();
    let stats = render_all(&archive).unwrap();
    assert_eq!(stats.transcripts, 3);

    let views = archive_dir.path().join("views").join("projects");
    let expected = source_fixtures_dir("agy").join("expected");
    let rendered = tree_bytes(&views);
    let golden = tree_bytes(&expected);
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        let _ = fs::remove_dir_all(&expected);
        copy_tree(&views, &expected);
        return;
    }
    let names =
        |tree: &[(String, Vec<u8>)]| tree.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    assert_eq!(names(&rendered), names(&golden));
    for ((name, got), (_, want)) in rendered.iter().zip(&golden) {
        assert_eq!(
            String::from_utf8_lossy(got),
            String::from_utf8_lossy(want),
            "view mismatch for {name}"
        );
    }
}

#[test]
fn second_pull_is_a_noop_and_a_resumed_conversation_extends() {
    // Before the resume: only the first turn exists, no subagent yet.
    let store = temp_agy_store();
    let full = fs::read_to_string(transcript(store.path(), PARENT)).unwrap();
    let first_turn: String = full
        .lines()
        .take(7)
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(transcript(store.path(), PARENT), &first_turn).unwrap();
    let generated = store
        .path()
        .join("brain")
        .join(PARENT)
        .join(".system_generated");
    let held = tempfile::tempdir().unwrap();
    for dir in ["subagents", "messages"] {
        fs::rename(generated.join(dir), held.path().join(dir)).unwrap();
    }
    let child_dir = store.path().join("brain").join(CHILD);
    fs::rename(&child_dir, held.path().join(CHILD)).unwrap();

    let archive_dir = tempfile::tempdir().unwrap();
    pin_utc_workday(archive_dir.path());
    let stats = pull_agy(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_new, 2);
    let archive = Archive::open(archive_dir.path()).unwrap();
    let captures = tree_bytes(&archive.captures_dir());
    let again = pull_agy(store.path(), archive_dir.path());
    assert_eq!(again.sessions_found, 0, "unchanged Store is skipped");
    assert_eq!(tree_bytes(&archive.captures_dir()), captures);

    // `agy -r <id>`: the same transcript grows in place, metadata appears.
    std::thread::sleep(std::time::Duration::from_millis(25));
    fs::write(transcript(store.path(), PARENT), &full).unwrap();
    for dir in ["subagents", "messages"] {
        fs::rename(held.path().join(dir), generated.join(dir)).unwrap();
    }
    fs::rename(held.path().join(CHILD), &child_dir).unwrap();
    let stats = pull_agy(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_extended, 1, "resumed parent supersedes");
    assert_eq!(stats.sessions_new, 1, "subagent");
    assert_eq!(stats.sessions_revised, 0);

    let db = archive.db().unwrap();
    let parent = db
        .sessions_with_dialog()
        .unwrap()
        .into_iter()
        .find(|s| s.native_id == PARENT)
        .unwrap();
    assert_eq!(db.messages(parent.id).unwrap().len(), 5);
    assert_eq!(db.subagent_links("agy", PARENT).unwrap().len(), 1);
}

#[test]
fn legacy_store_without_summaries_rows() {
    let store = tempfile::tempdir().unwrap();
    copy_tree(
        &source_fixtures_dir("agy").join("store/brain").join(LEGACY),
        &store.path().join("brain").join(LEGACY),
    );
    rusqlite::Connection::open(store.path().join("conversation_summaries.db"))
        .unwrap()
        .execute_batch(LEGACY_SCHEMA)
        .unwrap();
    let archive_dir = tempfile::tempdir().unwrap();
    let stats = pull_agy(store.path(), archive_dir.path());
    assert_eq!(stats.conversations_extracted, 1);
    assert_eq!(stats.sessions_failed, 0);
}

#[test]
fn delete_db_then_rebuild_restores_everything() {
    let (_store, archive_dir) = pulled_archive();
    let archive = Archive::open(archive_dir.path()).unwrap();
    render_all(&archive).unwrap();
    let dump_before = archive.db().unwrap().content_dump().unwrap();
    let views_before = tree_bytes(&archive.views_dir());

    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(PathBuf::from(format!(
            "{}{suffix}",
            archive.db_path().display()
        )));
    }
    let stats = rebuild(&archive).unwrap();
    assert_eq!(stats.captures_found, 3);
    assert_eq!(stats.conversations_extracted, 3);
    render_all(&archive).unwrap();
    assert_eq!(archive.db().unwrap().content_dump().unwrap(), dump_before);
    assert_eq!(tree_bytes(&archive.views_dir()), views_before);
}
