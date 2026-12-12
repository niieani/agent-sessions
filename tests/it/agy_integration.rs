//! Antigravity CLI (`agy`) adapter end to end: enumerate, verbatim capture
//! with recorded metadata, extraction of both step generations, subagent
//! linking, resume growth, and a rebuild round-trip. All against TEMP
//! directories built from synthetic fixtures.

use crate::common;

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
    // Its `send_message` report to the parent is its reply, and is not
    // repeated in the parent (asserted above: five parent Messages).
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1].role, agent_sessions::model::Role::Assistant);
    assert_eq!(
        messages[1].text,
        "/tmp/agy-smoke/notes.txt has exactly 3 lines."
    );
    assert_eq!(messages[1].actions_before, 1, "read_file");
    assert_eq!(messages[2].actions_before, 0);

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

const T3_RUN: &str = "c3d4e5f6-0a1b-4c2d-8e3f-4a5b6c7d8e9f";
const T3_THREAD: &str = "a1b2c3d4-0000-4000-8000-00000000a6e1";

/// A T3 root whose antigravity provider instance ran [`T3_RUN`]: the agy
/// data root under `userdata/providers/antigravity/<instance>/`.
fn t3_root_with_agy_run(root: &Path) -> PathBuf {
    let acp = root.join("userdata/providers/antigravity/0123abcd/antigravity-acp");
    copy_tree(&source_fixtures_dir("agy").join("t3-acp"), &acp);
    acp
}

/// The T3 v2 Store for [`t3_root_with_agy_run`]: one Thread whose provider
/// thread names the agy conversation, holding the user's exact words.
fn add_t3_store(root: &Path) {
    let t3 = rusqlite::Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    t3.execute_batch(&fs::read_to_string(source_fixtures_dir("t3").join("v2-schema.sql")).unwrap())
        .unwrap();
    t3.execute_batch("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Example Service','/work/example-service','[]','2026-12-09T10:00:00Z','2026-12-09T10:00:00Z');").unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,active_provider_thread_id,created_at,updated_at,payload_json) VALUES (?1,'p','Parser Coverage','antigravity','full-access','default','pt','2026-12-09T10:00:00Z','2026-12-09T10:01:02Z',?2)",
        [T3_THREAD, &serde_json::json!({"id": T3_THREAD}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,provider,status,updated_at,payload_json) VALUES ('pt',?1,'antigravity','idle','2026-12-09T10:01:02Z',?2)",
        [
            T3_THREAD,
            &serde_json::json!({"driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":T3_RUN,"strength":"strong"}}).to_string(),
        ],
    )
    .unwrap();
    for (id, at, text) in [
        (
            "m1",
            "2026-12-09T10:00:00Z",
            "Which test covers [the parser](t3-context://v1/file/parser)?",
        ),
        ("m2", "2026-12-09T10:01:00Z", "Thanks, that's all."),
    ] {
        t3.execute(
            "INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json) VALUES (?1,?2,'user',0,?3,?3,?4)",
            [id, T3_THREAD, at, &serde_json::json!({"text": text, "attachments": []}).to_string()],
        )
        .unwrap();
    }
}

#[test]
fn t3_run_sessions_are_collected_linked_and_rendered_as_the_t3_thread() {
    let stores = tempfile::tempdir().unwrap();
    let t3_root = stores.path().join("t3");
    let acp = t3_root_with_agy_run(&t3_root);
    let archive_dir = tempfile::tempdir().unwrap();
    pin_utc_workday(archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let mut roots = empty_roots(stores.path());
    // The CLI root also holds Sessions; both roots feed one Source.
    let cli = temp_agy_store();
    roots.agy = cli.path().to_path_buf();
    roots.t3 = t3_root.clone();

    // No T3 Store yet: the T3-run Session is collected but unlinked, and its
    // USER_REQUEST text is kept whole rather than guessed at.
    let stats = pull_localhost(&archive, &roots, HOST).unwrap();
    assert_eq!(stats.sessions_failed, 0);
    assert_eq!(
        stats.conversations_extracted, 4,
        "three CLI Sessions and the T3 run"
    );
    let sidecar: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            archive_dir
                .path()
                .join(format!("captures/{HOST}/agy/{T3_RUN}.meta.json")),
        )
        .unwrap(),
    )
    .unwrap();
    // Provenance keeps the root the Session came from.
    let native_path = sidecar["nativePath"].as_str().unwrap();
    assert!(
        native_path.starts_with(fs::canonicalize(&acp).unwrap().to_str().unwrap()),
        "{native_path}"
    );
    let user_texts = |archive: &Archive| -> Vec<String> {
        let db = archive.db().unwrap();
        let session = db
            .sessions_with_dialog()
            .unwrap()
            .into_iter()
            .find(|s| s.native_id == T3_RUN)
            .unwrap();
        assert_eq!(
            session.project_path.as_deref(),
            Some("/work/example-service")
        );
        db.messages(session.id)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == agent_sessions::model::Role::User)
            .map(|m| m.text)
            .collect()
    };
    let unlinked = user_texts(&archive);
    assert_eq!(unlinked.len(), 2);
    assert!(unlinked[0].starts_with("<t3_code_instructions>"));
    assert!(unlinked[0].contains("<user_request>\nWhich test covers the parser?\n</user_request>"));

    // With the T3 Thread captured, its own record supplies the user's words.
    add_t3_store(&t3_root);
    roots.t3_explicit = true;
    let stats = pull_localhost(&archive, &roots, HOST).unwrap();
    assert_eq!(stats.sessions_failed, 0);
    let lookup = archive
        .db()
        .unwrap()
        .lookup_session_by_orchestrator_id("t3", T3_THREAD)
        .unwrap()
        .unwrap();
    assert_eq!(lookup.session_native_id, T3_RUN);
    assert_eq!(
        user_texts(&archive),
        [
            "Which test covers [the parser](t3-context://v1/file/parser)?",
            "Thanks, that's all."
        ]
    );

    render_all(&archive).unwrap();
    let views = tree_bytes(&archive.views_dir());
    let linked = views
        .iter()
        .filter(|(path, _)| path.ends_with(".agy.md"))
        .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap())
        .find(|view| view.contains(&format!("threadId: \"{T3_THREAD}\"")))
        .expect("the T3-run agy Session renders with its T3 Thread");
    assert!(linked.contains("orchestrators:"));
    assert!(!linked.contains("t3_code_instructions"));
    assert!(!linked.contains("runtime_info"));
    assert!(linked.contains("`tests/parser.rs` covers it."));
    assert!(!views.iter().any(|(path, _)| path.ends_with(".t3.md")));

    // A second pull is a no-op; rebuild restores the same content and Views.
    let again = pull_localhost(&archive, &roots, HOST).unwrap();
    assert_eq!(again.sessions_captured, 0);
    let dump = archive.db().unwrap().content_dump().unwrap();
    rebuild(&archive).unwrap();
    assert_eq!(archive.db().unwrap().content_dump().unwrap(), dump);
    render_all(&archive).unwrap();
    assert_eq!(tree_bytes(&archive.views_dir()), views);
}

/// With no config at all, a Host's pull collects the default CLI root and
/// every T3 provider instance's `antigravity-acp` root under the default T3
/// root (`~/.t3`), even when T3 itself has no Store there.
#[test]
fn default_pull_collects_cli_and_t3_run_sessions() {
    let home = tempfile::tempdir().unwrap();
    let cli = home.path().join(".gemini/antigravity-cli");
    copy_tree(temp_agy_store().path(), &cli);
    t3_root_with_agy_run(&home.path().join(".t3"));
    let archive_dir = home.path().join("archive");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sessions"))
        .args(["pull", "--archive"])
        .arg(&archive_dir)
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!archive_dir.join("config.toml").exists());
    let mut captured: Vec<String> = Vec::new();
    for host in fs::read_dir(archive_dir.join("captures")).unwrap() {
        let agy = host.unwrap().path().join("agy");
        for entry in fs::read_dir(agy).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if let Some(id) = name.strip_suffix(".meta.json") {
                captured.push(id.to_owned());
            }
        }
    }
    captured.sort();
    assert_eq!(captured, [CHILD, LEGACY, T3_RUN, PARENT]);
}

const SWITCHED_THREAD: &str = "a1b2c3d4-0000-4000-8000-0000000051d7";
const CODEX_RUN: &str = "01234567-89ab-7cde-8f01-23456789abcd";
const HANDOFF_TEXT: &str = "Synthetic handoff: a summary of the earlier runs.";
const RUN_3_WORDS: &str = "Now add a test for the parser.";

/// A Codex Store holding the Session a T3 Thread switched to: T3 opened it
/// with a context handoff (two injected user items) before the user's words.
fn codex_store_after_handoff(root: &Path) {
    let dir = root.join("sessions/2026/12/09");
    fs::create_dir_all(&dir).unwrap();
    let line = |at: &str, value: serde_json::Value| {
        let mut value = value;
        value["timestamp"] = at.into();
        value.to_string()
    };
    let user = |text: &str| serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
    let lines = [
        line(
            "2026-12-09T10:02:00.000Z",
            serde_json::json!({"type":"session_meta","payload":{"id":CODEX_RUN,"timestamp":"2026-12-09T10:02:00.000Z","cwd":"/work/example-service","originator":"t3","cli_version":"0.90.0","source":"exec","model_provider":"openai","instructions":null}}),
        ),
        line("2026-12-09T10:02:01.000Z", user(HANDOFF_TEXT)),
        line(
            "2026-12-09T10:02:01.100Z",
            user("[Earlier turn] Which test covers the parser?"),
        ),
        line("2026-12-09T10:02:01.200Z", user(RUN_3_WORDS)),
        line(
            "2026-12-09T10:02:05.000Z",
            serde_json::json!({"type":"event_msg","payload":{"type":"agent_message","message":"Added `parser_handles_empty_input`."}}),
        ),
    ];
    fs::write(
        dir.join(format!("rollout-2026-12-09T10-02-00-{CODEX_RUN}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

/// A T3 Thread that ran runs 1–2 on antigravity ([`T3_RUN`]) and then
/// switched to Codex ([`CODEX_RUN`]) for run 3 through a context handoff.
fn add_switched_t3_store(root: &Path) {
    let t3 = rusqlite::Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    t3.execute_batch(&fs::read_to_string(source_fixtures_dir("t3").join("v2-schema.sql")).unwrap())
        .unwrap();
    t3.execute_batch("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Example Service','/work/example-service','[]','2026-12-09T10:00:00Z','2026-12-09T10:00:00Z');").unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,active_provider_thread_id,created_at,updated_at,payload_json) VALUES (?1,'p','Parser Coverage','codex','full-access','default','pt-codex','2026-12-09T10:00:00Z','2026-12-09T10:02:05Z',?2)",
        [SWITCHED_THREAD, &serde_json::json!({"id": SWITCHED_THREAD}).to_string()],
    )
    .unwrap();
    for (id, driver, native, first, last) in [
        ("pt-agy", "antigravity", T3_RUN, 1, 2),
        ("pt-codex", "codex", CODEX_RUN, 3, 3),
    ] {
        t3.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,provider,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json) VALUES (?1,?2,?3,'idle',?4,?5,'2026-12-09T10:02:05Z',?6)",
            rusqlite::params![
                id,
                SWITCHED_THREAD,
                driver,
                first,
                last,
                serde_json::json!({"driver":driver,"nativeThreadRef":{"driver":driver,"nativeId":native,"strength":"strong"}}).to_string()
            ],
        )
        .unwrap();
    }
    for (ordinal, provider, thread) in [
        (1, "antigravity", "pt-agy"),
        (2, "antigravity", "pt-agy"),
        (3, "codex", "pt-codex"),
    ] {
        t3.execute(
            "INSERT INTO orchestration_v2_projection_runs(run_id,thread_id,ordinal,provider,provider_thread_id,status,requested_at,payload_json) VALUES (?1,?2,?3,?4,?5,'completed','2026-12-09T10:00:00Z','{}')",
            rusqlite::params![format!("run-{ordinal}"), SWITCHED_THREAD, ordinal, provider, thread],
        )
        .unwrap();
    }
    t3.execute(
        "INSERT INTO orchestration_v2_projection_context_handoffs(context_handoff_id,thread_id,target_run_id,to_provider_thread_id,strategy,status,updated_at,payload_json) VALUES ('handoff-1',?1,'run-3','pt-codex','full_thread_summary','ready','2026-12-09T10:02:00Z',?2)",
        [
            SWITCHED_THREAD,
            &serde_json::json!({"summaryText": HANDOFF_TEXT, "coveredRunOrdinals": {"from": 1, "to": 2}}).to_string(),
        ],
    )
    .unwrap();
    for (id, run, at, text) in [
        (
            "m1",
            "run-1",
            "2026-12-09T10:00:00Z",
            "Which test covers [the parser](t3-context://v1/file/parser)?",
        ),
        ("m2", "run-2", "2026-12-09T10:01:00Z", "Thanks, that's all."),
        ("m3", "run-3", "2026-12-09T10:02:00Z", RUN_3_WORDS),
    ] {
        t3.execute(
            "INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json) VALUES (?1,?2,?3,'user',0,?4,?4,?5)",
            [id, SWITCHED_THREAD, run, at, &serde_json::json!({"text": text, "attachments": []}).to_string()],
        )
        .unwrap();
    }
}

fn frontmatter(view: &str) -> serde_yaml_ng::Value {
    let front = view
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .expect("frontmatter block")
        .0;
    serde_yaml_ng::from_str(front).expect("frontmatter is YAML")
}

#[test]
fn a_thread_that_switched_provider_links_each_session_for_its_own_runs() {
    let stores = tempfile::tempdir().unwrap();
    let t3_root = stores.path().join("t3");
    t3_root_with_agy_run(&t3_root);
    add_switched_t3_store(&t3_root);
    let codex = stores.path().join("codex");
    codex_store_after_handoff(&codex);
    let archive_dir = tempfile::tempdir().unwrap();
    pin_utc_workday(archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let mut roots = empty_roots(stores.path());
    roots.t3 = t3_root;
    roots.t3_explicit = true;
    roots.codex = codex;
    assert_eq!(
        pull_localhost(&archive, &roots, HOST)
            .unwrap()
            .sessions_failed,
        0
    );

    let db = archive.db().unwrap();
    let session = |native_id: &str| {
        db.sessions_with_dialog()
            .unwrap()
            .into_iter()
            .find(|s| s.native_id == native_id)
            .unwrap()
    };
    let user_texts = |native_id: &str| -> Vec<String> {
        db.messages(session(native_id).id)
            .unwrap()
            .into_iter()
            .filter(|m| m.role == agent_sessions::model::Role::User)
            .map(|m| m.text)
            .collect()
    };
    // Each Session is linked, and pairs only with the user words of its runs.
    assert_eq!(
        user_texts(T3_RUN),
        [
            "Which test covers [the parser](t3-context://v1/file/parser)?",
            "Thanks, that's all."
        ]
    );
    // The handoff T3 injected before run 3's words is harness text.
    assert_eq!(user_texts(CODEX_RUN), [RUN_3_WORDS]);
    for native_id in [T3_RUN, CODEX_RUN] {
        let augmentations = db.augmentations_for_session(session(native_id).id).unwrap();
        assert_eq!(augmentations.len(), 1, "{native_id} is linked");
        assert_eq!(augmentations[0].thread_id, SWITCHED_THREAD);
    }
    drop(db);

    render_all(&archive).unwrap();
    let views = tree_bytes(&archive.views_dir());
    let view = |suffix: &str| {
        let (path, bytes) = views
            .iter()
            .find(|(path, _)| path.ends_with(suffix))
            .unwrap_or_else(|| panic!("a {suffix} view"));
        (path.clone(), String::from_utf8(bytes.clone()).unwrap())
    };
    let (agy_path, agy_view) = view(".agy.md");
    let (codex_path, codex_view) = view(".codex.md");
    assert!(!codex_view.contains(HANDOFF_TEXT), "{codex_view}");
    let agy = frontmatter(&agy_view);
    let codex = frontmatter(&codex_view);
    let agy_thread = &agy["orchestrators"][0];
    let codex_thread = &codex["orchestrators"][0];
    assert!(agy_thread["continuesFrom"].is_null());
    assert_eq!(agy_thread["continuedIn"]["source"], "codex");
    assert_eq!(agy_thread["continuedIn"]["id"], CODEX_RUN);
    assert_eq!(codex_thread["continuesFrom"]["source"], "agy");
    assert_eq!(codex_thread["continuesFrom"]["id"], T3_RUN);
    assert!(codex_thread["continuedIn"].is_null());
    // Each pointer resolves to the other View.
    let resolve = |from: &str, href: &serde_yaml_ng::Value| {
        let base = Path::new(from).parent().unwrap();
        let joined = base.join(href.as_str().unwrap());
        let mut parts = Vec::new();
        for part in joined.components() {
            match part {
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                other => parts.push(other.as_os_str().to_owned()),
            }
        }
        parts.iter().collect::<PathBuf>()
    };
    assert_eq!(
        resolve(&agy_path, &agy_thread["continuedIn"]["path"]),
        PathBuf::from(&codex_path)
    );
    assert_eq!(
        resolve(&codex_path, &codex_thread["continuesFrom"]["path"]),
        PathBuf::from(&agy_path)
    );

    // A rebuild from Captures alone converges on the same links and Views.
    let dump = archive.db().unwrap().content_dump().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(PathBuf::from(format!(
            "{}{suffix}",
            archive.db_path().display()
        )));
    }
    rebuild(&archive).unwrap();
    render_all(&archive).unwrap();
    assert_eq!(archive.db().unwrap().content_dump().unwrap(), dump);
    assert_eq!(tree_bytes(&archive.views_dir()), views);
}
