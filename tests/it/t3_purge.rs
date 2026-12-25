//! T3 deletes a Thread by keeping its row and purging its content. The Archive
//! keeps what it holds, while a live Thread's Dialog still follows T3.

use std::path::PathBuf;

use agent_sessions::adapters::t3::extract_projection;
use agent_sessions::adapters::{Capture, CaptureOutcome, capture_paths};
use agent_sessions::archive::{Archive, rebuild};
use agent_sessions::bundle::{export, ingest_bundle};
use agent_sessions::model::OrchestratorProjection;
use agent_sessions::pull::{StoreRoots, pull_localhost};
use agent_sessions::render::render_all;
use rusqlite::{Connection, params};
use serde_json::json;

use crate::common::{empty_roots, pin_utc_workday, tree_bytes};

const HOST: &str = "host";
const DIALOG: [&str; 4] = ["First prompt", "First reply", "Second prompt", "Done"];

/// How the Thread reaches the Archive.
#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    /// A Bundle, as a stateless SSH Host exports it.
    Bundle,
}
const ROUTES: [Route; 2] = [Route::Local, Route::Bundle];

/// What one pull did to the T3 Thread.
#[derive(Debug, PartialEq)]
enum Outcome {
    New,
    Unchanged,
    Extended,
    Revised,
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Connection,
    archive: Archive,
    route: Route,
}

/// Minute `n` of the synthetic day, as T3 writes timestamps.
fn at(n: u32) -> String {
    format!("2026-10-05T00:{n:02}:00.000Z")
}

/// A Thread of two runs whose provider Session no Host has Captured, so its
/// Transcript is recovered from the Thread alone.
fn fixture(route: Route) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("t3");
    std::fs::create_dir_all(root.join("userdata")).unwrap();
    let store = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    store
        .execute_batch(include_str!("../fixtures/t3/v2-schema.sql"))
        .unwrap();
    store.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Project','/work','[]',?1,?1)", [at(0)]).unwrap();
    store.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,active_provider_thread_id,created_at,updated_at,payload_json) VALUES ('t','p','Synthetic title','codex','full-access','default','pt',?1,?1,'{}')", [at(0)]).unwrap();
    store.execute("INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,provider,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json) VALUES ('pt','t','codex','idle',1,2,?1,?2)", params![at(0), json!({"nativeThreadRef":{"driver":"codex","nativeId":"0199b700-0000-7000-8000-000000000001","strength":"strong"}}).to_string()]).unwrap();
    let archive = Archive::open(&dir.path().join("archive")).unwrap();
    pin_utc_workday(archive.root());
    let fixture = Fixture {
        archive,
        _dir: dir,
        root,
        store,
        route,
    };
    for run in 1..=2 {
        fixture.store.execute("INSERT INTO orchestration_v2_projection_runs(run_id,thread_id,ordinal,provider,status,requested_at,completed_at,payload_json) VALUES (?1,'t',?2,'codex','completed',?3,?4,'{}')", params![format!("run-{run}"), run, at(run * 2 - 1), at(run * 2)]).unwrap();
        fixture.step(run);
    }
    // Ids do not sort in Dialog order.
    fixture.message("m-d", 1, "user", DIALOG[0], 1);
    fixture.message("m-c", 1, "assistant", DIALOG[1], 2);
    fixture.message("m-b", 2, "user", DIALOG[2], 3);
    fixture.message("m-a", 2, "assistant", DIALOG[3], 4);
    fixture
}

impl Fixture {
    fn sql(&self, sql: &str) {
        self.store.execute_batch(sql).unwrap();
    }

    fn message(&self, id: &str, run: u32, role: &str, text: &str, minute: u32) {
        self.store.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json) VALUES (?1,'t',?2,?3,0,?4,?4,?5)", params![id, format!("run-{run}"), role, at(minute), json!({"text":text,"attachments":[]}).to_string()]).unwrap();
        self.touch(minute);
    }

    fn step(&self, run: u32) {
        self.store.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json) VALUES (?1,'t',?2,?3,'command_execution','completed',?4,'{\"type\":\"command_execution\",\"output\":\"synthetic output\"}')", params![format!("item-{run}"), format!("run-{run}"), run, at(run * 2)]).unwrap();
    }

    fn touch(&self, minute: u32) {
        self.store
            .execute(
                "UPDATE orchestration_v2_projection_threads SET updated_at=?1",
                [at(minute)],
            )
            .unwrap();
    }

    /// `thread.deleted`: only the Thread row changes.
    fn delete(&self, minute: u32) {
        self.touch(minute);
        self.sql("UPDATE orchestration_v2_projection_threads SET deleted_at=updated_at");
    }

    /// `thread-content.purge`: no timestamp moves, and the title goes last.
    fn purge(&self) {
        for table in [
            "turn_items",
            "messages",
            "nodes",
            "runs",
            "subagents",
            "context_handoffs",
            "runtime_requests",
            "plans",
        ] {
            self.sql(&format!("DELETE FROM orchestration_v2_projection_{table}"));
        }
        self.sql("UPDATE orchestration_v2_projection_threads SET title='Deleted thread'");
    }

    fn roots(&self) -> StoreRoots {
        let mut roots = empty_roots(&self.root);
        roots.t3 = self.root.clone();
        roots.t3_explicit = true;
        roots
    }

    /// Pull the Thread; no route may report a failure or a refusal.
    fn pull(&self) -> Outcome {
        // Prior Revisions are named by capture time, in milliseconds.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let (new, extended, revised, failed, refused) = match self.route {
            Route::Local => {
                let s = pull_localhost(&self.archive, &self.roots(), HOST).unwrap();
                (
                    s.sessions_new,
                    s.sessions_extended,
                    s.sessions_revised,
                    s.sessions_failed,
                    s.sessions_refused,
                )
            }
            Route::Bundle => {
                let mut bytes = Vec::new();
                export(&mut bytes, &self.roots(), HOST, Some("t3"), None).unwrap();
                let mut db = self.archive.db().unwrap();
                let s = ingest_bundle(&bytes[..], &self.archive, &mut db)
                    .unwrap()
                    .stats;
                (
                    s.sessions_new,
                    s.sessions_extended,
                    s.sessions_revised,
                    s.sessions_failed,
                    s.sessions_refused,
                )
            }
        };
        assert_eq!((failed, refused), (0, 0), "{:?}", self.route);
        match (new, extended, revised) {
            (0, 0, 0) => Outcome::Unchanged,
            (1, 0, 0) => Outcome::New,
            (0, 1, 0) => Outcome::Extended,
            (0, 0, 1) => Outcome::Revised,
            other => panic!("one Thread, one outcome: {other:?}"),
        }
    }

    fn projection(&self) -> OrchestratorProjection {
        let paths = capture_paths(&self.archive.captures_dir(), HOST, "t3", "t").unwrap();
        extract_projection(&Capture {
            meta: serde_json::from_slice(&std::fs::read(&paths.meta).unwrap()).unwrap(),
            body_path: paths.body,
            meta_path: paths.meta,
            written: false,
            outcome: CaptureOutcome::Unchanged,
        })
        .unwrap()
    }

    fn dialog(&self) -> Vec<String> {
        let messages = self.projection().messages;
        messages.into_iter().map(|message| message.text).collect()
    }

    /// Every retained Prior Revision's rows, as text.
    fn prior_revisions(&self) -> Vec<String> {
        let paths = capture_paths(&self.archive.captures_dir(), HOST, "t3", "t").unwrap();
        let stem = paths.meta.file_name().unwrap().to_str().unwrap();
        let stem = stem.strip_suffix(".meta.json").unwrap();
        let Ok(entries) = std::fs::read_dir(paths.meta.with_file_name(format!("{stem}.revisions")))
        else {
            return Vec::new();
        };
        entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "zst"))
            .map(|path| {
                let bytes = zstd::stream::decode_all(&std::fs::read(path).unwrap()[..]).unwrap();
                String::from_utf8(bytes).unwrap()
            })
            .collect()
    }

    /// The one Transcript, without its frontmatter.
    fn transcript(&self) -> String {
        render_all(&self.archive).unwrap();
        let views: Vec<String> = tree_bytes(&self.archive.views_dir())
            .into_iter()
            .filter(|(path, _)| path.ends_with(".codex.md"))
            .map(|(_, bytes)| String::from_utf8(bytes).unwrap())
            .collect();
        assert_eq!(views.len(), 1, "one recovered Session");
        assert!(views[0].contains("Synthetic title"), "{}", views[0]);
        views[0].splitn(3, "---\n").nth(2).unwrap().to_string()
    }
}

#[test]
fn a_purged_thread_keeps_its_full_transcript() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);
        let before = fixture.projection();
        let transcript = fixture.transcript();
        for text in DIALOG {
            assert!(transcript.contains(text));
        }

        fixture.delete(10);
        fixture.purge();
        let outcome = fixture.pull();
        assert_eq!(fixture.dialog(), DIALOG, "{route:?}");
        assert_eq!(outcome, Outcome::Revised);
        assert_eq!(fixture.transcript(), transcript);
        let after = fixture.projection();
        assert_eq!(after.title, before.title);
        assert_eq!(after.link_facts, before.link_facts);
        assert_eq!(after.messages, before.messages);
        assert_eq!(after.turns.len(), 2);
        assert_eq!(after.activities.len(), 2);

        // Expected behaviour of T3, so it settles for good.
        assert_eq!(fixture.pull(), Outcome::Unchanged);
        assert_eq!(rebuild(&fixture.archive).unwrap().captures_failed, 0);
        assert_eq!(fixture.transcript(), transcript);
        assert_eq!(fixture.pull(), Outcome::Unchanged);
        assert_eq!(fixture.prior_revisions().len(), 1);
    }
}

#[test]
fn a_purge_seen_step_by_step_keeps_everything_seen() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);
        fixture.message("m-0", 2, "user", "Last words", 5);
        fixture.delete(6);
        // A purge commits in small batches: this pull lands inside one.
        fixture.sql("DELETE FROM orchestration_v2_projection_turn_items; DELETE FROM orchestration_v2_projection_messages WHERE message_id IN ('m-d','m-a')");
        assert_eq!(fixture.pull(), Outcome::Revised);
        let all: Vec<&str> = DIALOG.into_iter().chain(["Last words"]).collect();
        assert_eq!(fixture.dialog(), all);
        fixture.purge();
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), all);
        assert_eq!(
            fixture.projection().title.as_deref(),
            Some("Synthetic title")
        );
        assert_eq!(fixture.pull(), Outcome::Unchanged);
    }
}

#[test]
fn a_purge_that_lowers_the_thread_clock_is_no_rollback() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);
        fixture.delete(10);
        // The cancelled run ends after the deletion and carries the latest time.
        fixture.sql(&format!(
            "UPDATE orchestration_v2_projection_runs SET completed_at='{}' WHERE run_id='run-2'",
            at(11)
        ));
        assert_eq!(fixture.pull(), Outcome::Revised);
        fixture.purge();
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), DIALOG);
        assert_eq!(fixture.pull(), Outcome::Unchanged);
    }
}

#[test]
fn a_live_threads_dialog_follows_t3_and_keeps_the_earlier_body() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);

        // A rewind only marks its runs: nothing leaves the Thread.
        fixture.touch(5);
        fixture.sql(
            "UPDATE orchestration_v2_projection_runs SET status='rolled_back' WHERE run_id='run-2'",
        );
        assert_eq!(fixture.pull(), Outcome::Extended);
        assert_eq!(fixture.prior_revisions().len(), 0);

        // An edit in place and a removed Message do lose Dialog.
        fixture.touch(6);
        fixture.sql("UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.text','Edited prompt') WHERE message_id='m-b'; DELETE FROM orchestration_v2_projection_messages WHERE message_id='m-a'");
        assert_eq!(fixture.pull(), Outcome::Revised);
        let current = ["First prompt", "First reply", "Edited prompt"];
        assert_eq!(fixture.dialog(), current);
        let prior = fixture.prior_revisions();
        assert_eq!(prior.len(), 1);
        assert!(prior[0].contains("Second prompt") && prior[0].contains("Done"));
        assert_eq!(fixture.pull(), Outcome::Unchanged);

        // Deletion brings back the Thread as it last was, not older edits.
        fixture.delete(10);
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), current);
        fixture.purge();
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), current);
    }
}

#[test]
fn growing_and_streaming_messages_keep_no_prior_revision() {
    for route in ROUTES {
        let fixture = fixture(route);
        fixture.sql("UPDATE orchestration_v2_projection_messages SET streaming=1, payload_json=json_set(payload_json,'$.text','Do') WHERE message_id='m-a'");
        assert_eq!(fixture.pull(), Outcome::New);
        fixture.sql("UPDATE orchestration_v2_projection_messages SET streaming=0, payload_json=json_set(payload_json,'$.text','Done') WHERE message_id='m-a'");
        fixture.message("m-0", 2, "user", "More", 5);
        assert_eq!(fixture.pull(), Outcome::Extended);
        assert_eq!(fixture.dialog().len(), 5);
        assert_eq!(fixture.prior_revisions().len(), 0);
    }
}

#[test]
fn steps_t3_ages_out_of_an_idle_thread_stay_in_a_prior_revision() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);
        // Step retention deletes finished tool calls and moves no timestamp.
        fixture.sql("DELETE FROM orchestration_v2_projection_turn_items");
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), DIALOG);
        assert!(fixture.prior_revisions()[0].contains("synthetic output"));
        assert_eq!(fixture.pull(), Outcome::Unchanged);
    }
}

#[test]
fn a_deleted_thread_imported_again_follows_t3() {
    for route in ROUTES {
        let fixture = fixture(route);
        assert_eq!(fixture.pull(), Outcome::New);
        fixture.delete(10);
        fixture.purge();
        assert_eq!(fixture.pull(), Outcome::Revised);
        // T3 restores the row and writes the provider's transcript anew.
        fixture.sql("UPDATE orchestration_v2_projection_threads SET deleted_at=NULL, title='Synthetic title'");
        fixture.message("imported-1", 1, "user", "Imported prompt", 12);
        assert_eq!(fixture.pull(), Outcome::Extended);
        assert_eq!(fixture.dialog(), ["Imported prompt"]);
        assert!(fixture.prior_revisions()[0].contains("Second prompt"));
        fixture.delete(14);
        fixture.purge();
        assert_eq!(fixture.pull(), Outcome::Revised);
        assert_eq!(fixture.dialog(), ["Imported prompt"]);
    }
}
