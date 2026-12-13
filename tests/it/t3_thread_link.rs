//! `session-t3-thread` names the T3 Thread that ran a Session, whoever
//! created that Thread. Synthetic T3 and Claude Stores only.
use crate::common;

use agent_sessions::{
    archive::Archive,
    leads::{self, SessionLead},
    pull::pull_localhost,
    render::render_all,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, path::Path};

const CLAUDE_ID: &str = "22222222-2222-4222-8222-222222222222";
// A Thread created from the T3 web UI: no `mcp:` prefix and no Session Lead.
const WEB_THREAD: &str = "33333333-3333-4333-8333-333333333333";

fn t3_store(root: &Path, threads: &[&str]) {
    fs::create_dir_all(root.join("userdata")).unwrap();
    let c = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    c.execute_batch(include_str!("../fixtures/t3/v2-schema.sql"))
        .unwrap();
    c.execute_batch("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Project','/work','[]','2026-11-05T00:00:00Z','2026-11-05T00:00:00Z');").unwrap();
    for (index, thread) in threads.iter().enumerate() {
        let provider_thread = format!("pt-{index}");
        c.execute(
            "INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,active_provider_thread_id,created_at,updated_at,payload_json) VALUES (?1,'p','Web thread','claudeAgent','full-access','default',?2,'2026-11-06T00:00:00Z','2026-11-22T00:00:00Z',?3)",
            rusqlite::params![thread, provider_thread, json!({"id":thread,"creationSource":"web","createdBy":"user"}).to_string()],
        ).unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,provider,status,updated_at,payload_json) VALUES (?1,?2,'claudeAgent','idle','2026-11-22T00:00:00Z',?3)",
            rusqlite::params![provider_thread, thread, json!({"nativeThreadRef":{"driver":"claudeAgent","nativeId":CLAUDE_ID,"strength":"strong"}}).to_string()],
        ).unwrap();
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    archive: Archive,
}

impl Fixture {
    fn new(threads: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        t3_store(&base.join("t3"), threads);
        let store = base.join("claude/project");
        fs::create_dir_all(&store).unwrap();
        let lines = [
            json!({"type":"user","sessionId":CLAUDE_ID,"cwd":"/work","timestamp":"2026-11-06T12:00:00Z","message":{"role":"user","content":"Centralize the tokens"}}),
            json!({"type":"user","sessionId":CLAUDE_ID,"cwd":"/work","timestamp":"2026-11-21T12:00:00Z","message":{"role":"user","content":"Resume the work"}}),
        ];
        fs::write(
            store.join(format!("{CLAUDE_ID}.jsonl")),
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let root = base.join("archive");
        let archive = Archive::open(&root).unwrap();
        let mut roots = common::empty_roots(base);
        roots.claude = base.join("claude");
        roots.t3 = base.join("t3");
        pull_localhost(&archive, &roots, "workstation").unwrap();
        let template = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/templates/vault-agent-session.md.j2");
        fs::write(
            root.join("config.toml"),
            format!(
                "[views]\ntimezone = \"UTC\"\nunit = \"session-day\"\ntemplate = {template:?}\n[views.layout]\nsession = \"notes/{{{{ workday }}}}.md\"\nloose = \"notes/{{{{ workday }}}}.md\"\njson = \"json/{{{{ workday }}}}.json\"\n",
                template = template.display().to_string()
            ),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            root,
            archive,
        }
    }

    fn notes(&self) -> Vec<String> {
        ["2026-11-06", "2026-11-21"]
            .iter()
            .map(|day| {
                fs::read_to_string(self.archive.views_dir().join(format!("notes/{day}.md")))
                    .unwrap()
            })
            .collect()
    }

    fn context(&self) -> Value {
        serde_json::from_str(
            &fs::read_to_string(self.archive.views_dir().join("json/2026-11-06.json")).unwrap(),
        )
        .unwrap()
    }
}

#[test]
fn web_created_thread_links_every_session_day_without_a_session_lead() {
    let fixture = Fixture::new(&[WEB_THREAD]);
    render_all(&fixture.archive).unwrap();
    let expected = format!("session-t3-thread: \"workstation:{WEB_THREAD}\"");
    for note in fixture.notes() {
        assert!(note.contains(&expected), "{note}");
    }
    assert!(fixture.context()["session"]["led_by"].is_null());
    assert_eq!(
        fixture.context()["session"]["t3_thread"],
        format!("workstation:{WEB_THREAD}")
    );
    assert_eq!(render_all(&fixture.archive).unwrap().changed, 0);
}

#[test]
fn orchestrator_link_names_its_host_by_machine_id_from_the_name_table() {
    let fixture = Fixture::new(&[WEB_THREAD]);
    fs::write(
        fixture.root.join("names.toml"),
        "[host-machine-ids]\nworkstation = \"example-machine\"\n",
    )
    .unwrap();
    let config = fs::read_to_string(fixture.root.join("config.toml")).unwrap();
    fs::write(
        fixture.root.join("config.toml"),
        config.replacen("[views]\n", "[views]\nname-tables = [\"names.toml\"]\n", 1),
    )
    .unwrap();
    render_all(&fixture.archive).unwrap();
    let expected = format!("session-t3-thread: \"example-machine:{WEB_THREAD}\"");
    for note in fixture.notes() {
        assert!(note.contains(&expected), "{note}");
    }
}

#[test]
fn lead_t3_origin_keeps_precedence_over_the_orchestrator_link() {
    let fixture = Fixture::new(&[WEB_THREAD]);
    let lead: SessionLead = serde_json::from_value(json!({
        "cursor":"lead-1", "source":"claude", "sessionId":CLAUDE_ID,
        "ledBy":{"kind":"agent","name":"Example Assistant"},
        "origin":{"kind":"t3","machine":"producer-machine","t3ThreadId":"mcp:thread-1"},
        "recordedAt":"2026-11-06T00:00:00Z"
    }))
    .unwrap();
    leads::store(&fixture.root, &lead).unwrap();
    fixture
        .archive
        .db()
        .unwrap()
        .upsert_session_leads(&[lead])
        .unwrap();
    render_all(&fixture.archive).unwrap();
    for note in fixture.notes() {
        assert!(
            note.contains("session-t3-thread: \"producer-machine:mcp:thread-1\""),
            "{note}"
        );
    }
}

#[test]
fn session_linked_from_several_t3_threads_stays_unlinked() {
    let fixture = Fixture::new(&[WEB_THREAD, "44444444-4444-4444-8444-444444444444"]);
    render_all(&fixture.archive).unwrap();
    for note in fixture.notes() {
        assert!(!note.contains("session-t3-thread:"), "{note}");
    }
    assert!(fixture.context()["session"]["t3_thread"].is_null());
}
