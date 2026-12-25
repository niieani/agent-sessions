//! The T3 ordering clock: rows T3 hands from Thread to Thread must not order a
//! Thread's revisions, and Captures ordered by them before must settle once.

use std::io::Read;
use std::path::{Path, PathBuf};

use agent_sessions::adapters::t3::{T3Adapter, extract_projection};
use agent_sessions::adapters::{
    Adapter, Capture, CaptureMeta, CaptureOutcome, EnumerateGate, capture_paths,
};
use agent_sessions::archive::Archive;
use agent_sessions::bundle::{BundleIngestStats, export, ingest_bundle};
use agent_sessions::pull::{PullStats, StoreRoots, pull_localhost};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::common::empty_roots;

const HOST: &str = "host";
const SHARED: &str = "provider-session:provider-instance:codex:shared";
/// The Thread's own latest activity, and when the shared process ran later.
const OWN: &str = "2026-10-05T00:00:00Z";
const PROCESS: &str = "2026-10-05T00:02:00Z";
const LATER: &str = "2026-10-05T01:00:00Z";
const PROCESS_AHEAD_MS: i64 = 120_000;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Connection,
    archive: Archive,
}

/// Thread `t` last used the shared provider process; Thread `u` is unrelated.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("t3");
    std::fs::create_dir_all(root.join("userdata")).unwrap();
    let store = Connection::open(root.join("userdata/statev2.sqlite")).unwrap();
    store
        .execute_batch(include_str!("../fixtures/t3/v2-schema.sql"))
        .unwrap();
    store.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('p','Project','/work','[]',?1,?1)", [OWN]).unwrap();
    for thread in ["t", "u"] {
        store.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json) VALUES (?1,'p','Synthetic','codex','full-access','default',?2,?2,'{}')", [thread, OWN]).unwrap();
    }
    let fixture = Fixture {
        archive: Archive::open(&dir.path().join("archive")).unwrap(),
        _dir: dir,
        root,
        store,
    };
    fixture.add_turn("t", "First prompt", OWN);
    fixture.attach("t", PROCESS);
    fixture
}

impl Fixture {
    fn add_turn(&self, thread: &str, text: &str, at: &str) {
        self.store.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json) VALUES (?1,?2,'user',0,?3,?3,?4)", params![text, thread, at, json!({"text":text,"attachments":[]}).to_string()]).unwrap();
        self.touch(thread, at);
    }

    fn touch(&self, thread: &str, at: &str) {
        self.store
            .execute(
                "UPDATE orchestration_v2_projection_threads SET updated_at=?2 WHERE thread_id=?1",
                [thread, at],
            )
            .unwrap();
    }

    /// `provider-session.attached`: the one shared row now names this Thread.
    fn attach(&self, thread: &str, at: &str) {
        self.store.execute("INSERT INTO orchestration_v2_projection_provider_sessions(provider_session_id,thread_id,provider,status,updated_at,payload_json) VALUES (?1,?2,'codex','ready',?3,'{}') ON CONFLICT(provider_session_id) DO UPDATE SET thread_id=excluded.thread_id,updated_at=excluded.updated_at", [SHARED, thread, at]).unwrap();
        self.store.execute("INSERT OR IGNORE INTO orchestration_v2_projection_provider_session_bindings VALUES (?1,?2)", [SHARED, thread]).unwrap();
    }

    /// Thread `t` is unloaded from the process, which then serves `u`.
    fn move_shared_row(&self) {
        self.store.execute("DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE thread_id='t'", []).unwrap();
        self.attach("u", LATER);
    }

    /// A restored older database: the Thread's own rows go back in time.
    fn roll_back(&self) {
        self.store.execute_batch("UPDATE orchestration_v2_projection_threads SET created_at='2026-10-04T00:00:00Z',updated_at='2026-10-04T00:00:00Z' WHERE thread_id='t'; UPDATE orchestration_v2_projection_messages SET created_at='2026-10-04T00:00:00Z',updated_at='2026-10-04T00:00:00Z' WHERE thread_id='t';").unwrap();
    }

    fn roots(&self) -> StoreRoots {
        let mut roots = empty_roots(&self.root);
        roots.t3 = self.root.clone();
        roots.t3_explicit = true;
        roots
    }

    fn pull(&self) -> PullStats {
        pull_localhost(&self.archive, &self.roots(), HOST).unwrap()
    }

    fn bundle(&self, since: Option<i64>) -> Vec<u8> {
        let mut bytes = Vec::new();
        export(&mut bytes, &self.roots(), HOST, Some("t3"), since).unwrap();
        bytes
    }

    fn ingest(&self, bundle: &[u8]) -> BundleIngestStats {
        ingest_bundle(bundle, &self.archive, &mut self.archive.db().unwrap())
            .unwrap()
            .stats
    }

    fn capture(&self) -> Capture {
        let paths = capture_paths(&self.archive.captures_dir(), HOST, "t3", "t").unwrap();
        Capture {
            meta: serde_json::from_slice(&std::fs::read(&paths.meta).unwrap()).unwrap(),
            body_path: paths.body,
            meta_path: paths.meta,
            written: false,
            outcome: CaptureOutcome::Unchanged,
        }
    }

    fn dialog(&self) -> Vec<String> {
        extract_projection(&self.capture())
            .unwrap()
            .messages
            .into_iter()
            .map(|message| message.text)
            .collect()
    }

    fn prior_revisions(&self) -> usize {
        let meta = self.capture().meta_path;
        let stem = meta.file_name().unwrap().to_str().unwrap();
        let stem = stem.strip_suffix(".meta.json").unwrap();
        std::fs::read_dir(meta.with_file_name(format!("{stem}.revisions")))
            .map_or(0, |entries| entries.count() / 2)
    }

    /// Archive Thread `t` exactly as agent-sessions 0.4.17 would have.
    fn archive_with_mixed_clock(&self) {
        assert_eq!(self.pull().sessions_failed, 0);
        let capture = self.capture();
        let mut sidecar = serde_json::to_value(&capture.meta).unwrap();
        into_adapter_5(&mut sidecar, own_ms(self) + PROCESS_AHEAD_MS);
        std::fs::write(&capture.meta_path, sidecar.to_string()).unwrap();
    }
}

/// Which Capture this is: a rewrite changes at least the capture time.
fn revision(capture: &Capture) -> (i64, u64, i64) {
    let meta = &capture.meta;
    (meta.source_mtime_ms, meta.source_size, meta.captured_at_ms)
}

fn own_ms(fixture: &Fixture) -> i64 {
    let at: String = fixture
        .store
        .query_row(
            "SELECT updated_at FROM orchestration_v2_projection_threads WHERE thread_id='t'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    agent_sessions::timefmt::parse_iso_ms(&at).unwrap()
}

/// Adapter revision 5 wrote the same body, but took revision and digest from
/// every row, and had no clock marker.
fn into_adapter_5(sidecar: &mut Value, mixed_clock: i64) {
    sidecar["adapterVersion"] = 5.into();
    sidecar["sourceMtimeMs"] = mixed_clock.into();
    sidecar["sourceSize"] = (sidecar["sourceSize"].as_u64().unwrap() ^ mixed_clock as u64).into();
    sidecar["nativeMeta"]
        .as_object_mut()
        .unwrap()
        .remove("orderingClock");
}

/// The Bundle an SSH Host still running agent-sessions 0.4.17 would send.
fn from_adapter_5(bundle: &[u8], mixed_clock: i64) -> Vec<u8> {
    let mut out = tar::Builder::new(Vec::new());
    for entry in tar::Archive::new(bundle).entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        if path.to_string_lossy().ends_with(".meta.json") {
            let mut sidecar = serde_json::from_slice(&bytes).unwrap();
            into_adapter_5(&mut sidecar, mixed_clock);
            bytes = sidecar.to_string().into_bytes();
        }
        let mut header = entry.header().clone();
        header.set_size(bytes.len() as u64);
        out.append_data(&mut header, &path, &bytes[..]).unwrap();
    }
    out.into_inner().unwrap()
}

fn assert_no_staged_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(
            name.ends_with(".zst") || name.ends_with(".meta.json") || name.ends_with(".revisions"),
            "left behind: {name}"
        );
    }
}

#[test]
fn shared_provider_row_moving_away_neither_fails_nor_recaptures_the_thread() {
    let fixture = fixture();
    assert_eq!(fixture.pull().sessions_failed, 0);
    let captured = fixture.capture();
    assert_eq!(captured.meta.source_mtime_ms, own_ms(&fixture));
    let body = std::fs::read(&captured.body_path).unwrap();

    // Another Thread uses the process, first while `t` is still bound to it.
    fixture.attach("u", "2026-10-05T00:30:00Z");
    assert_eq!(fixture.pull().sessions_captured, 0);
    fixture.move_shared_row();
    let stats = fixture.pull();
    assert_eq!((stats.sessions_failed, stats.sessions_captured), (0, 0));
    assert_eq!(std::fs::read(&captured.body_path).unwrap(), body);
    assert_eq!(revision(&fixture.capture()), revision(&captured));
}

#[test]
fn thread_gains_turns_after_losing_the_shared_row() {
    let fixture = fixture();
    fixture.archive_with_mixed_clock();
    fixture.move_shared_row();
    // Later than the Thread's last turn, earlier than the old mixed clock.
    fixture.add_turn("t", "Second prompt", "2026-10-05T00:01:00Z");
    let stats = fixture.pull();
    assert_eq!((stats.sessions_failed, stats.sessions_refused), (0, 0));
    assert_eq!(fixture.dialog(), ["First prompt", "Second prompt"]);
    fixture.add_turn("t", "Third prompt", LATER);
    assert_eq!(fixture.pull().sessions_failed, 0);
    assert_eq!(fixture.dialog().len(), 3);
}

#[test]
fn mixed_clock_capture_settles_once_on_local_pull() {
    let fixture = fixture();
    fixture.archive_with_mixed_clock();
    fixture.move_shared_row();
    let stats = fixture.pull();
    assert_eq!((stats.sessions_failed, stats.sessions_revised), (0, 1));
    let settled = fixture.capture();
    assert_eq!(settled.meta.source_mtime_ms, own_ms(&fixture));
    assert_eq!(fixture.dialog(), ["First prompt"]);
    assert_eq!(fixture.prior_revisions(), 1, "the replaced body is kept");

    let again = fixture.pull();
    assert_eq!((again.sessions_failed, again.sessions_captured), (0, 0));
    assert_eq!(revision(&fixture.capture()), revision(&settled));
    assert_eq!(fixture.prior_revisions(), 1);
}

#[test]
fn mixed_clock_capture_settles_once_through_a_bundle() {
    let fixture = fixture();
    fixture.archive_with_mixed_clock();
    // An older central side that refused this Thread merged the newer Adapter
    // version into the sidecar it kept. The version is no proof of the clock.
    let kept = fixture.capture();
    let mut sidecar = serde_json::to_value(&kept.meta).unwrap();
    sidecar["adapterVersion"] = agent_sessions::adapters::t3::ADAPTER_VERSION.into();
    std::fs::write(&kept.meta_path, sidecar.to_string()).unwrap();

    fixture.move_shared_row();
    let bundle = fixture.bundle(None);
    let stats = fixture.ingest(&bundle);
    assert_eq!((stats.sessions_failed, stats.sessions_revised), (0, 1));
    let settled = fixture.capture();
    assert_eq!(settled.meta.source_mtime_ms, own_ms(&fixture));
    let again = fixture.ingest(&bundle);
    assert_eq!((again.sessions_failed, again.sessions_captured), (0, 0));
    assert_eq!(revision(&fixture.capture()), revision(&settled));
    assert_eq!(fixture.dialog(), ["First prompt"]);
    assert_no_staged_files(settled.meta_path.parent().unwrap());
}

#[test]
fn bundles_from_an_older_exporter_settle_by_the_thread_clock() {
    let fixture = fixture();
    let own = own_ms(&fixture);
    let held = from_adapter_5(&fixture.bundle(None), own + PROCESS_AHEAD_MS);
    fixture.ingest(&held);
    // The older Host loses the shared row: its revision really goes down.
    fixture.move_shared_row();
    let moved = from_adapter_5(&fixture.bundle(None), own);
    assert_eq!(fixture.ingest(&moved).sessions_failed, 0);
    let again = fixture.ingest(&moved);
    assert_eq!((again.sessions_failed, again.sessions_captured), (0, 0));

    // Once settled by this version, an old Bundle cannot take it back.
    assert_eq!(fixture.ingest(&fixture.bundle(None)).sessions_failed, 0);
    let settled = fixture.capture();
    let replay = fixture.ingest(&held);
    assert_eq!((replay.sessions_failed, replay.sessions_captured), (0, 0));
    assert_eq!(revision(&fixture.capture()), revision(&settled));

    // New turns from the older Host still arrive.
    fixture.add_turn("t", "Second prompt", LATER);
    let grown = from_adapter_5(&fixture.bundle(None), own_ms(&fixture));
    assert_eq!(fixture.ingest(&grown).sessions_failed, 0);
    assert_eq!(fixture.dialog(), ["First prompt", "Second prompt"]);
    assert_no_staged_files(settled.meta_path.parent().unwrap());
}

#[test]
fn real_rollback_is_refused_whatever_the_shared_row_says() {
    let fixture = fixture();
    fixture.archive_with_mixed_clock();
    let mixed = fixture.capture();
    let body = std::fs::read(&mixed.body_path).unwrap();
    fixture.roll_back();
    // The process ran again for this Thread, so the old clock would advance.
    fixture.attach("t", LATER);

    let stats = fixture.pull();
    assert_eq!(stats.sessions_failed, 1);
    let mut reference = T3Adapter
        .enumerate(&fixture.root, &EnumerateGate::default())
        .unwrap();
    reference.retain(|session| session.native_id == "t");
    let error = T3Adapter
        .capture(&reference[0], &fixture.archive.captures_dir(), HOST)
        .unwrap_err();
    assert!(error.to_string().contains("moved backwards"), "{error:#}");
    let bundle = fixture.bundle(None);
    let older = from_adapter_5(&bundle, own_ms(&fixture) + 10 * 86_400_000);
    for incoming in [&bundle, &older] {
        let stats = fixture.ingest(incoming);
        assert_eq!((stats.sessions_refused, stats.sessions_failed), (1, 1));
    }
    assert_eq!(std::fs::read(&mixed.body_path).unwrap(), body);
    assert_eq!(
        fixture.capture().meta.source_mtime_ms,
        mixed.meta.source_mtime_ms
    );
    assert_no_staged_files(mixed.meta_path.parent().unwrap());
}

#[test]
fn project_edit_recaptures_threads_without_advancing_their_clock() {
    let fixture = fixture();
    assert_eq!(fixture.pull().sessions_failed, 0);
    let before = fixture.capture().meta;
    fixture
        .store
        .execute(
            "UPDATE projection_projects SET title='Renamed',updated_at=?1",
            [LATER],
        )
        .unwrap();
    // A stateless Host sees only the Bookmark, and must still send the edit.
    let stats = fixture.ingest(&fixture.bundle(Some(before.source_mtime_ms)));
    assert_eq!((stats.sessions_failed, stats.sessions_extended), (0, 2));
    let after: CaptureMeta = fixture.capture().meta;
    assert_eq!(after.source_mtime_ms, before.source_mtime_ms);
    let projection = extract_projection(&fixture.capture()).unwrap();
    assert_eq!(projection.project_title.as_deref(), Some("Renamed"));
}

#[test]
fn election_between_hosts_ignores_a_mixed_clock() {
    let fixture = fixture();
    fixture.archive_with_mixed_clock();
    let mut db = fixture.archive.db().unwrap();
    let mut stale = extract_projection(&fixture.capture()).unwrap();
    stale.host = "another-host".into();
    db.upsert_orchestrator_projection(&stale).unwrap();
    fixture.move_shared_row();
    fixture.add_turn("t", "Second prompt", "2026-10-05T00:01:00Z");
    assert_eq!(fixture.pull().sessions_failed, 0);
    let winner = db.orchestrator_thread("t3", "t").unwrap().unwrap();
    assert_eq!(winner.winner_host, HOST);
}
