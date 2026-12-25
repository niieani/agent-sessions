//! Vendor Cuts (ADR 2026-09-28, revised): when a vendor rewrites a session
//! file shorter, the Transcript keeps everything the Archive holds — the
//! retained Prior Revisions' Dialog, then whatever the current file adds —
//! and a History Join marks where a resumed agent continued without it.
//!
//! Synthetic Codex rollouts shaped like Codex's paginated rewrite
//! (`history_mode: paginated`): a legacy subagent cut down to its newest
//! compaction with every record restamped to the Session start, a rollback
//! the rewrite applied, and resumes that append to the cut file.

use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agent_sessions::archive::{Archive, rebuild};
use agent_sessions::model::{Message, Role};
use agent_sessions::render::{parse_dialog, render_transcript};
use serde_json::{Value, json};

use common::{HOST, pull_codex};

const PARENT_ID: &str = "0193aaaa-0000-7000-8000-000000000001";
const CHILD_ID: &str = "0193aaaa-0000-7000-8000-000000000002";
const MAIN_ID: &str = "0193aaaa-0000-7000-8000-000000000003";
const START: &str = "2026-03-01T10:00:00.000Z";

fn ts(minute: u32) -> String {
    format!("2026-03-01T10:{minute:02}:00.000Z")
}

fn line(timestamp: &str, kind: &str, payload: Value) -> String {
    json!({"timestamp": timestamp, "type": kind, "payload": payload}).to_string()
}

fn meta(id: &str, extra: Value) -> String {
    let mut payload = json!({
        "id": id,
        "timestamp": START,
        "cwd": "/workspace/example",
        "originator": "codex_cli_rs",
        "cli_version": "0.0.0-fixture",
        "source": "cli",
    });
    for (key, value) in extra.as_object().unwrap() {
        payload[key] = value.clone();
    }
    line(START, "session_meta", payload)
}

fn subagent_meta(extra: Value) -> String {
    let mut fields = json!({
        "parent_thread_id": PARENT_ID,
        "thread_source": "subagent",
        "source": {"subagent": {"thread_spawn": {
            "parent_thread_id": PARENT_ID, "depth": 1,
            "agent_nickname": "Example Agent", "agent_role": "default"}}},
        "agent_nickname": "Example Agent",
    });
    for (key, value) in extra.as_object().unwrap() {
        fields[key] = value.clone();
    }
    meta(CHILD_ID, fields)
}

fn user(timestamp: &str, text: &str) -> String {
    line(
        timestamp,
        "response_item",
        json!({"type": "message", "role": "user",
               "content": [{"type": "input_text", "text": text}]}),
    )
}

fn assistant(timestamp: &str, id: &str, text: &str) -> String {
    line(
        timestamp,
        "response_item",
        json!({"type": "message", "role": "assistant", "id": id,
               "content": [{"type": "output_text", "text": text}]}),
    )
}

fn tool_call(timestamp: &str, call: &str) -> String {
    line(
        timestamp,
        "response_item",
        json!({"type": "function_call", "name": "shell", "arguments": "{}", "call_id": call}),
    )
}

fn interrupted(timestamp: &str) -> String {
    user(
        timestamp,
        "<turn_aborted>\nThe user interrupted the previous turn.\n</turn_aborted>",
    )
}

fn rolled_back(timestamp: &str, num_turns: u32) -> String {
    line(
        timestamp,
        "event_msg",
        json!({"type": "thread_rolled_back", "num_turns": num_turns}),
    )
}

fn compacted(timestamp: &str) -> String {
    line(
        timestamp,
        "compacted",
        json!({"message": "Synthetic compaction summary."}),
    )
}

/// Codex's paginated rewrite numbers every record with an `ordinal`.
fn paginated(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .enumerate()
        .map(|(ordinal, text)| {
            let mut value: Value = serde_json::from_str(text).unwrap();
            value["ordinal"] = json!(ordinal);
            value.to_string()
        })
        .collect()
}

/// Every record restamped to the Session start, as Codex writes a bounded
/// subagent context.
fn restamped(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|text| {
            let mut value: Value = serde_json::from_str(text).unwrap();
            value["timestamp"] = json!(START);
            value.to_string()
        })
        .collect()
}

struct Store {
    dir: tempfile::TempDir,
    clock: u64,
}

impl Store {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            clock: 1_780_000_000,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn rollout(&self, id: &str) -> PathBuf {
        self.path()
            .join("sessions/2026/03/01")
            .join(format!("rollout-2026-03-01T10-00-00-{id}.jsonl"))
    }

    /// Write `lines` as the rollout of `id`, stamped strictly newer than
    /// every earlier write.
    fn write(&mut self, id: &str, lines: &[String]) {
        let path = self.rollout(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, lines.join("\n") + "\n").unwrap();
        self.clock += 100;
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(self.clock))
            .unwrap();
    }
}

fn session_dialog(archive: &Archive, id: &str) -> (Vec<Message>, Vec<usize>, String) {
    let db = archive.db().unwrap();
    let session = db
        .sessions_with_dialog()
        .unwrap()
        .into_iter()
        .find(|session| session.native_id == id)
        .unwrap_or_else(|| panic!("{id} has Dialog"));
    let messages = db.messages(session.id).unwrap();
    let transcript = render_transcript(&session, &messages);
    (
        messages,
        session.transcript_facts.history_joins.clone(),
        transcript,
    )
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

fn revisions(archive: &Archive, id: &str) -> usize {
    let dir = archive
        .captures_dir()
        .join(HOST)
        .join("codex")
        .join(format!("{id}.revisions"));
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".revision.json")
            })
            .count()
    })
}

const JOIN: &str = "<history-join ";

/// A legacy subagent: its delegated review, then a follow-up turn whose
/// context was compacted before the final answer.
fn subagent_original() -> Vec<String> {
    vec![
        subagent_meta(json!({})),
        user(&ts(1), "Review the change for blocking issues."),
        assistant(&ts(2), "msg_a1", "Reading the diff first."),
        tool_call(&ts(3), "call_1"),
        assistant(&ts(4), "msg_a2", "Blocking: the installer swallows errors."),
        user(&ts(10), "Re-review after the fix."),
        assistant(&ts(11), "msg_a3", "Checking the new commit."),
        compacted(&ts(12)),
        assistant(&ts(13), "msg_a4", "No blocking findings remain."),
    ]
}

/// Codex's paginated rewrite of that subagent: only the bounded context
/// from the newest compaction's turn, restamped to the Session start, with
/// `subagent_history_start_ordinal` at the end of the file.
fn subagent_cut() -> Vec<String> {
    let kept = restamped(&[
        user(&ts(10), "Re-review after the fix."),
        assistant(&ts(11), "msg_a3", "Checking the new commit."),
        compacted(&ts(12)),
        assistant(&ts(13), "msg_a4", "No blocking findings remain."),
    ]);
    let mut lines = vec![subagent_meta(
        json!({"history_mode": "paginated", "subagent_history_start_ordinal": kept.len() + 1}),
    )];
    lines.extend(kept);
    paginated(&lines)
}

const SUBAGENT_DIALOG: [&str; 6] = [
    "Review the change for blocking issues.",
    "Reading the diff first.",
    "Blocking: the installer swallows errors.",
    "Re-review after the fix.",
    "Checking the new commit.",
    "No blocking findings remain.",
];

#[test]
fn a_subagent_cut_to_its_bounded_context_keeps_the_full_transcript() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(CHILD_ID, &subagent_original());
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let (before, _, _) = session_dialog(&archive, CHILD_ID);
    assert_eq!(texts(&before), SUBAGENT_DIALOG);

    store.write(CHILD_ID, &subagent_cut());
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_revised, 1, "restamped Dialog diverges");
    assert_eq!(stats.sessions_failed, 0);
    assert_eq!(revisions(&archive, CHILD_ID), 1);

    let (after, joins, transcript) = session_dialog(&archive, CHILD_ID);
    assert_eq!(
        texts(&after),
        SUBAGENT_DIALOG,
        "nothing the Archive held is lost"
    );
    assert_eq!(
        after
            .iter()
            .map(|message| message.timestamp_ms)
            .collect::<Vec<_>>(),
        before
            .iter()
            .map(|message| message.timestamp_ms)
            .collect::<Vec<_>>(),
        "the original timestamps, not the restamped ones"
    );
    assert!(joins.is_empty(), "nothing continued after the Cut");
    assert!(!transcript.contains(JOIN));
}

/// A main Session whose first try was interrupted and rolled back.
fn rolled_back_original() -> Vec<String> {
    vec![
        meta(MAIN_ID, json!({})),
        user(&ts(1), "Add the linter."),
        tool_call(&ts(2), "call_1"),
        interrupted(&ts(3)),
        rolled_back(&ts(4), 1),
        user(&ts(5), "Add the linter with the default rules."),
        assistant(&ts(6), "msg_b1", "Added the linter."),
        user(&ts(7), "Run it."),
        assistant(&ts(8), "msg_b2", "It passes."),
    ]
}

/// Codex applied the rollback while rewriting: the undone turn and its
/// interruption notice are gone.
fn rolled_back_rewrite() -> Vec<String> {
    let mut lines = vec![meta(MAIN_ID, json!({"history_mode": "paginated"}))];
    lines.extend(rolled_back_original().into_iter().skip(5));
    paginated(&lines)
}

#[test]
fn turns_a_rollback_undid_stay_out_once_codex_drops_them() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(MAIN_ID, &rolled_back_original());
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let (uncut, _, _) = session_dialog(&archive, MAIN_ID);
    assert_eq!(
        texts(&uncut)[..2],
        [
            "Add the linter.",
            "<turn_aborted>\nThe user interrupted the previous turn.\n</turn_aborted>"
        ],
        "an uncut file is extracted linearly, rolled-back turn included"
    );

    store.write(MAIN_ID, &rolled_back_rewrite());
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_revised, 1);
    let (after, joins, _) = session_dialog(&archive, MAIN_ID);
    assert_eq!(
        texts(&after),
        [
            "Add the linter with the default rules.",
            "Added the linter.",
            "Run it.",
            "It passes."
        ],
        "the user's undo is not a Cut"
    );
    assert!(joins.is_empty());
}

#[test]
fn dropped_dialog_no_rollback_explains_is_a_cut() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    // The same rewrite, but the original never rolled anything back.
    let mut original = rolled_back_original();
    original.remove(4);
    store.write(MAIN_ID, &original);
    pull_codex(store.path(), archive_dir.path());
    store.write(MAIN_ID, &rolled_back_rewrite());
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let (after, _, _) = session_dialog(&archive, MAIN_ID);
    assert_eq!(after.len(), 6, "unexplained drops are kept");
    assert_eq!(after[0].text, "Add the linter.");
}

/// Resuming appends new turns (real timestamps) to the cut file.
fn resumed(cut: Vec<String>, turns: &[(u32, &str, &str)]) -> Vec<String> {
    let mut lines = cut;
    for (minute, question, answer) in turns {
        lines.push(user(&ts(*minute), question));
        lines.push(assistant(
            &ts(minute + 1),
            &format!("msg_r{minute}"),
            answer,
        ));
    }
    paginated(&lines)
}

#[test]
fn a_cut_then_resumed_session_shows_the_original_then_the_new_turns() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(CHILD_ID, &subagent_original());
    pull_codex(store.path(), archive_dir.path());
    store.write(CHILD_ID, &subagent_cut());
    pull_codex(store.path(), archive_dir.path());

    // Resuming appends to the cut file: neither a prefix nor a superset of
    // the original, and a plain growth of the current Capture.
    store.write(
        CHILD_ID,
        &resumed(
            subagent_cut(),
            &[(30, "One more check, please.", "Still clean.")],
        ),
    );
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_failed, 0);
    let archive = Archive::open(archive_dir.path()).unwrap();
    let (messages, joins, transcript) = session_dialog(&archive, CHILD_ID);
    let mut expected = SUBAGENT_DIALOG.to_vec();
    expected.extend(["One more check, please.", "Still clean."]);
    assert_eq!(texts(&messages), expected);
    assert_eq!(joins, [6], "the join sits before the first new turn");
    assert_eq!(messages[6].role, Role::User);

    // The note is navigation between the original and the new turn.
    let join = transcript.find(JOIN).expect("History Join rendered");
    assert!(transcript[..join].contains("No blocking findings remain."));
    assert!(transcript[join..].contains("One more check, please."));
    let parsed = parse_dialog(&transcript).unwrap();
    assert_eq!(texts(&parsed.messages), expected, "the note is not Dialog");

    // Later pulls keep it.
    let again = pull_codex(store.path(), archive_dir.path());
    assert_eq!(again.sessions_failed, 0);
    assert_eq!(session_dialog(&archive, CHILD_ID).1, [6]);
}

#[test]
fn a_refused_cut_then_resumed_keeps_the_original() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    let original = rolled_back_original()
        .into_iter()
        .filter(|text| !text.contains("thread_rolled_back"))
        .collect::<Vec<_>>();
    store.write(MAIN_ID, &original);
    pull_codex(store.path(), archive_dir.path());
    // A strict prefix: refused, and recorded.
    let truncated = original[..6].to_vec();
    store.write(MAIN_ID, &truncated);
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!((stats.sessions_refused, stats.sessions_failed), (1, 0));

    let mut continued = truncated.clone();
    continued.push(user(&ts(40), "Now add formatting."));
    continued.push(assistant(&ts(41), "msg_c1", "Formatting added."));
    store.write(MAIN_ID, &continued);
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!((stats.sessions_revised, stats.sessions_failed), (1, 0));
    let archive = Archive::open(archive_dir.path()).unwrap();
    let (messages, joins, _) = session_dialog(&archive, MAIN_ID);
    assert_eq!(
        texts(&messages),
        [
            "Add the linter.",
            "<turn_aborted>\nThe user interrupted the previous turn.\n</turn_aborted>",
            "Add the linter with the default rules.",
            "Added the linter.",
            "Run it.",
            "It passes.",
            "Now add formatting.",
            "Formatting added."
        ]
    );
    assert_eq!(joins, [6]);
}

#[test]
fn a_resumed_session_cut_and_resumed_again_keeps_every_turn() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(CHILD_ID, &subagent_original());
    pull_codex(store.path(), archive_dir.path());
    store.write(CHILD_ID, &subagent_cut());
    pull_codex(store.path(), archive_dir.path());
    let first_resume = resumed(
        subagent_cut(),
        &[(30, "Check the docs too.", "Docs are fine.")],
    );
    store.write(CHILD_ID, &first_resume);
    pull_codex(store.path(), archive_dir.path());

    // Codex cuts the resumed file again, down to its newest turn, restamped.
    let second_cut = {
        let mut lines = vec![subagent_meta(
            json!({"history_mode": "paginated", "subagent_history_start_ordinal": 3}),
        )];
        lines.extend(restamped(&[
            user(&ts(30), "Check the docs too."),
            assistant(&ts(31), "msg_r30", "Docs are fine."),
        ]));
        paginated(&lines)
    };
    store.write(CHILD_ID, &second_cut);
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!((stats.sessions_revised, stats.sessions_failed), (1, 0));
    let archive = Archive::open(archive_dir.path()).unwrap();
    let mut expected = SUBAGENT_DIALOG.to_vec();
    expected.extend(["Check the docs too.", "Docs are fine."]);
    let (messages, joins, _) = session_dialog(&archive, CHILD_ID);
    assert_eq!(texts(&messages), expected);
    assert_eq!(joins, [6]);

    // And resumed again.
    store.write(
        CHILD_ID,
        &resumed(second_cut, &[(50, "Last question.", "Last answer.")]),
    );
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_failed, 0);
    expected.extend(["Last question.", "Last answer."]);
    let (messages, joins, transcript) = session_dialog(&archive, CHILD_ID);
    assert_eq!(texts(&messages), expected);
    assert_eq!(joins, [6, 8]);
    assert_eq!(transcript.matches(JOIN).count(), 2);
}

#[test]
fn rebuild_repairs_an_archive_that_already_holds_a_revised_cut() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(CHILD_ID, &subagent_original());
    pull_codex(store.path(), archive_dir.path());
    store.write(
        CHILD_ID,
        &resumed(
            subagent_cut(),
            &[(30, "One more check, please.", "Still clean.")],
        ),
    );
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let expected = session_dialog(&archive, CHILD_ID);
    let dump = archive.db().unwrap().content_dump().unwrap();

    // What 0.4.17 left behind: the cut Capture, the original as a Prior
    // Revision, and a database that lost the original's Dialog. No native
    // file is needed to repair it.
    drop(store);
    fs::remove_file(archive_dir.path().join("archive.db")).unwrap();
    rebuild(&archive).unwrap();
    let repaired = session_dialog(&archive, CHILD_ID);
    assert_eq!(texts(&repaired.0), texts(&expected.0));
    assert_eq!(repaired.1, [6]);
    assert_eq!(repaired.2, expected.2, "the same Transcript");
    assert_eq!(archive.db().unwrap().content_dump().unwrap(), dump);

    // Deterministic: a second rebuild changes nothing.
    rebuild(&archive).unwrap();
    assert_eq!(archive.db().unwrap().content_dump().unwrap(), dump);
}

#[test]
fn a_session_day_view_shows_the_join_in_the_day_the_session_resumed() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    fs::write(
        archive_dir.path().join("config.toml"),
        "[views]\ntimezone = 'UTC'\nunit = 'session-day'\n",
    )
    .unwrap();
    let original = rolled_back_rewrite();
    store.write(MAIN_ID, &original);
    pull_codex(store.path(), archive_dir.path());
    // Codex keeps only the last turn, restamped; the user resumes a day later.
    let mut continued = vec![meta(MAIN_ID, json!({"history_mode": "paginated"}))];
    continued.extend(restamped(&[
        user(&ts(7), "Run it."),
        assistant(&ts(8), "msg_b2", "It passes."),
    ]));
    continued.push(user("2026-03-02T09:00:00.000Z", "Now add formatting."));
    continued.push(assistant(
        "2026-03-02T09:01:00.000Z",
        "msg_c1",
        "Formatting added.",
    ));
    store.write(MAIN_ID, &paginated(&continued));
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!((stats.sessions_revised, stats.sessions_failed), (1, 0));

    let archive = Archive::open(archive_dir.path()).unwrap();
    agent_sessions::render::render_all(&archive).unwrap();
    let views = common::tree_bytes(&archive.views_dir());
    let day = |text: &str| {
        let (_, bytes) = views
            .iter()
            .find(|(path, bytes)| {
                path.ends_with(".md")
                    && !path.ends_with("INDEX.md")
                    && String::from_utf8_lossy(bytes).contains(text)
            })
            .unwrap_or_else(|| panic!("a Transcript with {text:?}"));
        String::from_utf8(bytes.clone()).unwrap()
    };
    let first = day("It passes.");
    let second = day("Now add formatting.");
    assert_ne!(first, second, "one Transcript per Session Day");
    assert!(!first.contains(JOIN), "{first}");
    let join = second.find(JOIN).expect("join in the resumed day");
    assert!(join < second.find("Now add formatting.").unwrap());
}

// ---------------------------------------------------------------------------
// A cut child must not inherit its parent's Dialog.

fn item(timestamp: &str, role: &str, id: &str, text: &str) -> String {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    line(
        timestamp,
        "response_item",
        json!({"type": "message", "role": role, "id": id,
               "content": [{"type": kind, "text": text}]}),
    )
}

fn forked_parent_original() -> Vec<String> {
    vec![
        meta(PARENT_ID, json!({})),
        item(&ts(1), "user", "p-u1", "Plan the release."),
        item(&ts(2), "assistant", "p-a1", "Spawning a reviewer."),
    ]
}

/// The parent rewritten by Codex: the same Dialog under new response ids.
/// `restamp` makes the rewrite diverge, so the old body becomes a Prior
/// Revision; without it the rewrite covers the old body and replaces it.
fn forked_parent_rewrite(restamp: bool) -> Vec<String> {
    let mut kept = vec![
        item(&ts(1), "user", "p2-u1", "Plan the release."),
        item(&ts(2), "assistant", "p2-a1", "Spawning a reviewer."),
    ];
    if restamp {
        kept = restamped(&kept);
    }
    let mut lines = vec![meta(PARENT_ID, json!({"history_mode": "paginated"}))];
    lines.extend(kept);
    paginated(&lines)
}

/// A legacy forked child: it replays its parent's history (metadata and
/// response items, stamped at the fork) before its own Dialog.
fn forked_child_original() -> Vec<String> {
    vec![
        subagent_meta(json!({"forked_from_id": PARENT_ID})),
        meta(PARENT_ID, json!({})),
        item(START, "user", "p-u1", "Plan the release."),
        item(START, "assistant", "p-a1", "Spawning a reviewer."),
        item(&ts(3), "user", "c-u1", "Review the release notes."),
        item(&ts(4), "assistant", "c-a1", "Notes look right."),
    ]
}

/// The child rewritten to its own bounded context: no replay, restamped.
fn forked_child_rewrite() -> Vec<String> {
    let mut lines = vec![subagent_meta(
        json!({"forked_from_id": PARENT_ID, "history_mode": "paginated"}),
    )];
    lines.extend(restamped(&[
        item(&ts(3), "user", "c-u1", "Review the release notes."),
        item(&ts(4), "assistant", "c-a1", "Notes look right."),
    ]));
    paginated(&lines)
}

fn assert_child_keeps_only_its_own_dialog(restamp_parent: bool) {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(PARENT_ID, &forked_parent_original());
    store.write(CHILD_ID, &forked_child_original());
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    let own = ["Review the release notes.", "Notes look right."];
    assert_eq!(texts(&session_dialog(&archive, CHILD_ID).0), own);

    store.write(PARENT_ID, &forked_parent_rewrite(restamp_parent));
    store.write(CHILD_ID, &forked_child_rewrite());
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_failed, 0);
    assert_eq!(revisions(&archive, CHILD_ID), 1);
    assert_eq!(
        revisions(&archive, PARENT_ID),
        usize::from(restamp_parent),
        "fixture shape"
    );
    let (messages, joins, _) = session_dialog(&archive, CHILD_ID);
    assert_eq!(texts(&messages), own, "no Dialog the parent holds");
    assert!(joins.is_empty());

    fs::remove_file(archive_dir.path().join("archive.db")).unwrap();
    rebuild(&archive).unwrap();
    assert_eq!(texts(&session_dialog(&archive, CHILD_ID).0), own);
}

#[test]
fn a_cut_child_never_regains_dialog_replayed_from_a_rewritten_parent() {
    // The child's old body replays response ids only the parent's Prior
    // Revision still holds.
    assert_child_keeps_only_its_own_dialog(true);
}

#[test]
fn a_cut_child_never_regains_dialog_its_parent_holds_under_new_ids() {
    // The parent's old ids are gone from the Archive altogether.
    assert_child_keeps_only_its_own_dialog(false);
}

// ---------------------------------------------------------------------------
// Only earlier states of the same native file are joined.

#[test]
fn a_cut_file_that_codex_archives_and_compresses_still_joins() {
    let mut store = Store::new();
    let archive_dir = tempfile::tempdir().unwrap();
    store.write(CHILD_ID, &subagent_original());
    pull_codex(store.path(), archive_dir.path());
    store.write(CHILD_ID, &subagent_cut());
    pull_codex(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();
    assert_eq!(revisions(&archive, CHILD_ID), 1);

    // Codex archives the thread and compresses the rollout: same bytes,
    // another place and name.
    let live = store.rollout(CHILD_ID);
    let archived = store.path().join("archived_sessions").join(format!(
        "{}.zst",
        live.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(archived.parent().unwrap()).unwrap();
    let modified = fs::metadata(&live).unwrap().modified().unwrap();
    fs::write(
        &archived,
        zstd::stream::encode_all(fs::File::open(&live).unwrap(), 0).unwrap(),
    )
    .unwrap();
    fs::File::options()
        .append(true)
        .open(&archived)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::remove_file(&live).unwrap();
    let stats = pull_codex(store.path(), archive_dir.path());
    assert_eq!(stats.sessions_failed, 0);
    assert!(
        sidecar_native_path(&archive, CHILD_ID).ends_with(".zst"),
        "the Capture now records the archived file"
    );

    fs::remove_file(archive_dir.path().join("archive.db")).unwrap();
    rebuild(&archive).unwrap();
    assert_eq!(
        texts(&session_dialog(&archive, CHILD_ID).0),
        SUBAGENT_DIALOG,
        "the moved file is still the file that was cut"
    );
}

fn sidecar_native_path(archive: &Archive, id: &str) -> String {
    let path = archive
        .captures_dir()
        .join(HOST)
        .join("codex")
        .join(format!("{id}.meta.json"));
    let meta: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    meta["nativePath"].as_str().unwrap().to_string()
}

const CLAUDE_ID: &str = "0193bbbb-0000-4000-8000-000000000001";

fn claude_line(uuid: &str, parent: Option<&str>, minute: u32, role: &str, text: &str) -> String {
    let message = if role == "user" {
        json!({"role": "user", "content": text})
    } else {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    };
    json!({
        "type": role, "sessionId": CLAUDE_ID, "uuid": uuid, "parentUuid": parent,
        "timestamp": ts(minute), "cwd": "/workspace/example", "message": message,
    })
    .to_string()
}

/// A seeded Session copied into `project` and continued there.
fn write_claude_copy(store: &Path, project: &str, continuation: &str, mtime: u64) {
    let dir = store.join(project);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{CLAUDE_ID}.jsonl"));
    let lines = [
        claude_line("u0", None, 1, "user", "Seed question."),
        claude_line("a0", Some("u0"), 2, "assistant", "Seed answer."),
        claude_line("u1", Some("a0"), 3, "user", continuation),
        claude_line(
            "a1",
            Some("u1"),
            4,
            "assistant",
            &format!("Done: {continuation}"),
        ),
    ];
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    fs::File::options()
        .append(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime))
        .unwrap();
}

fn claude_revisions(archive: &Archive) -> usize {
    let dir = archive
        .captures_dir()
        .join(HOST)
        .join("claude")
        .join(format!("{CLAUDE_ID}.revisions"));
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".revision.json")
            })
            .count()
    })
}

#[test]
fn copies_of_a_session_in_other_project_folders_are_never_joined() {
    let store = tempfile::tempdir().unwrap();
    let archive_dir = tempfile::tempdir().unwrap();
    write_claude_copy(
        store.path(),
        "-workspace-b",
        "Continue in b.",
        1_780_000_100,
    );
    common::pull(store.path(), archive_dir.path());
    let archive = Archive::open(archive_dir.path()).unwrap();

    // Another copy appears that sorts first and wins the Native Copy
    // election, then disappears again, back and forth.
    let only_a = [
        "Seed question.",
        "Seed answer.",
        "Continue in a.",
        "Done: Continue in a.",
    ];
    let only_b = [
        "Seed question.",
        "Seed answer.",
        "Continue in b.",
        "Done: Continue in b.",
    ];
    for round in 0..3u64 {
        write_claude_copy(
            store.path(),
            "-workspace-a",
            "Continue in a.",
            1_780_000_200 + round,
        );
        common::pull(store.path(), archive_dir.path());
        assert_eq!(texts(&session_dialog(&archive, CLAUDE_ID).0), only_a);

        fs::remove_dir_all(store.path().join("-workspace-a")).unwrap();
        write_claude_copy(
            store.path(),
            "-workspace-b",
            "Continue in b.",
            1_780_000_300 + round,
        );
        common::pull(store.path(), archive_dir.path());
        assert_eq!(texts(&session_dialog(&archive, CLAUDE_ID).0), only_b);
    }
    assert_eq!(
        claude_revisions(&archive),
        2,
        "each distinct body is retained once"
    );

    fs::remove_file(archive_dir.path().join("archive.db")).unwrap();
    rebuild(&archive).unwrap();
    assert_eq!(texts(&session_dialog(&archive, CLAUDE_ID).0), only_b);
}
