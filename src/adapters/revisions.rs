//! Prior Revisions at Extract time: a vendor Cut must never remove Dialog
//! the Archive already holds ([ADR](../../docs/adr/2026-09-28-supersede-by-dialog-coverage.md)).
//!
//! A Capture that a diverged body replaced keeps the old body as a Prior
//! Revision. Extract joins every retained Prior Revision, oldest first, with
//! the current Capture's Conversation. Bodies are never merged on disk: the
//! join is a pure function of the Capture and its Prior Revisions, so
//! `rebuild` reproduces it exactly.
//!
//! The rule works for any append-oriented Source. Messages line up by role,
//! kind, and text in order — never by timestamp, because a vendor rewrite
//! may restamp what it keeps (Codex stamps every record of a bounded
//! subagent context with the Session start). A Message the newer body no
//! longer holds stays, unless the body that held it withdrew it itself
//! (Codex `thread_rolled_back`): that drop is the user's undo, not a Cut.
//! Messages only the newer body holds follow in order. When the newer body
//! lost Dialog nothing explains and then continued past it, the agent
//! resumed without that Dialog: a History Join marks the place.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use super::{Adapter, Capture, CaptureMeta, CaptureOrdering, CaptureOutcome, capture_ordering};
use crate::model::{Conversation, Message};

/// One body's Dialog plus the Messages that body withdrew itself (a native
/// rollback that undid them). `withdrawn` is parallel to the Messages.
pub struct RevisionDialog {
    pub conversation: Conversation,
    pub withdrawn: Vec<bool>,
}

impl RevisionDialog {
    /// A body that withdraws nothing.
    pub fn plain(conversation: Conversation) -> Self {
        let withdrawn = vec![false; conversation.messages.len()];
        Self {
            conversation,
            withdrawn,
        }
    }
}

/// The Prior Revisions retained beside `capture`, oldest first: bodies at
/// `<stem>.revisions/<captured-at-ms>.<ext>.zst` with their original
/// Provenance in `<captured-at-ms>.revision.json`.
pub fn prior_revisions(capture: &Capture) -> Result<Vec<Capture>> {
    let meta_name = capture
        .meta_path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("unusable sidecar path {}", capture.meta_path.display()))?;
    let stem = meta_name
        .strip_suffix(".meta.json")
        .with_context(|| format!("not a sidecar: {}", capture.meta_path.display()))?;
    let body_name = capture
        .body_path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("unusable Capture path {}", capture.body_path.display()))?;
    let ext = body_name
        .strip_prefix(&format!("{stem}."))
        .with_context(|| format!("body does not match sidecar: {body_name}"))?;
    let dir = capture
        .meta_path
        .with_file_name(format!("{stem}.revisions"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading revisions {}", dir.display()));
        }
    };
    let mut revisions: Vec<(i64, String, Capture)> = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(revision) = name.strip_suffix(".revision.json") else {
            continue;
        };
        let meta: CaptureMeta = serde_json::from_slice(
            &std::fs::read(&path)
                .with_context(|| format!("reading Prior Revision {}", path.display()))?,
        )
        .with_context(|| format!("parsing Prior Revision {}", path.display()))?;
        ensure!(
            meta.source == capture.meta.source
                && meta.host == capture.meta.host
                && meta.native_id == capture.meta.native_id,
            "Prior Revision identity mismatch: {}",
            path.display()
        );
        let body_path: PathBuf = dir.join(format!("{revision}.{ext}"));
        ensure!(
            body_path.is_file(),
            "Prior Revision {} has no body",
            path.display()
        );
        revisions.push((
            revision.parse().unwrap_or(i64::MAX),
            revision.to_string(),
            Capture {
                body_path,
                meta_path: path,
                meta,
                written: false,
                outcome: CaptureOutcome::Unchanged,
            },
        ));
    }
    revisions.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
    Ok(revisions
        .into_iter()
        .map(|(_, _, capture)| capture)
        .collect())
}

/// Join `capture`'s Prior Revisions into `current`, its freshly extracted
/// Conversation. Sources without Prior Revisions, logical SQLite Sources,
/// Hosted Sources, and branched Conversations are left exactly as extracted.
pub fn join_prior_revisions(
    adapter: &dyn Adapter,
    capture: &Capture,
    direct_parent: Option<&Capture>,
    current: &mut Conversation,
) -> Result<()> {
    if capture_ordering(&capture.meta.source) != CaptureOrdering::AppendBodyFirst
        || super::is_hosted_source(&capture.meta.source)
        || !current.branches.is_empty()
    {
        return Ok(());
    }
    let mut revisions = prior_revisions(capture)?;
    // Only earlier states of this Capture's own native file: other files
    // sharing the Session id (copies that continued elsewhere) are separate
    // conversations, kept as evidence but never joined.
    revisions.retain(|revision| same_native_file(adapter, &capture.meta, &revision.meta));
    if revisions.is_empty() {
        return Ok(());
    }
    let mut earlier = Vec::new();
    for revision in &revisions {
        if let Some(dialog) = adapter
            .revision_dialog(revision, direct_parent)
            .with_context(|| {
                format!("extracting Prior Revision {}", revision.body_path.display())
            })?
        {
            earlier.push(dialog);
        }
    }
    if earlier.is_empty() {
        return Ok(());
    }
    if let Some(parent) = direct_parent {
        // A child's old body may replay its parent's Dialog in a shape the
        // Adapter no longer recognises. The join restores only the child's
        // own Dialog: never a Message the parent holds that the current
        // body does not.
        let inherited = parent_dialog(adapter, parent)?;
        let current_keys: HashSet<OwnedKey> = current.messages.iter().map(owned_key).collect();
        for dialog in &mut earlier {
            drop_inherited(dialog, &inherited, &current_keys);
        }
    }
    let mut joined: Option<Joined> = None;
    for dialog in &earlier {
        joined = Some(match joined {
            None => Joined::start(dialog),
            Some(acc) => acc.fold(dialog),
        });
    }
    let current_dialog = RevisionDialog::plain(current.clone());
    let joined = joined
        .expect("at least one Prior Revision")
        .fold(&current_dialog);
    current.trailing_actions = joined.trailing_actions;
    let (messages, history_joins) = joined.finish();
    current.messages = messages;
    current.transcript_facts.history_joins = history_joins;
    merge_conversation_facts(current, earlier.iter().map(|dialog| &dialog.conversation));
    Ok(())
}

/// Whether two Capture bodies are states of one native file: their native
/// paths, or any of their physical segments, share a key.
pub fn same_native_file(adapter: &dyn Adapter, left: &CaptureMeta, right: &CaptureMeta) -> bool {
    let keys = |meta: &CaptureMeta| -> HashSet<String> {
        std::iter::once(meta.native_path.as_str())
            .chain(meta.source_files.iter().map(|file| file.path.as_str()))
            .map(|path| adapter.native_file_key(path))
            .collect()
    };
    !keys(left).is_disjoint(&keys(right))
}

type OwnedKey = (&'static str, &'static str, String);

fn owned_key(message: &Message) -> OwnedKey {
    let (role, kind, text) = key(message);
    (role, kind, text.to_string())
}

/// Every Message the parent's bodies hold: its Capture and its Prior
/// Revisions, each read whole (replayed ancestors included).
fn parent_dialog(adapter: &dyn Adapter, parent: &Capture) -> Result<HashSet<OwnedKey>> {
    let mut keys = HashSet::new();
    for body in std::iter::once(parent.clone()).chain(prior_revisions(parent)?) {
        let dialog = adapter
            .body_dialog(&body)
            .with_context(|| format!("reading parent Dialog {}", body.body_path.display()))?;
        keys.extend(dialog.messages.iter().map(owned_key));
    }
    Ok(keys)
}

/// Remove from an older body the Messages its parent holds and the current
/// body does not; their Actions move to the next Message.
fn drop_inherited(
    dialog: &mut RevisionDialog,
    inherited: &HashSet<OwnedKey>,
    current: &HashSet<OwnedKey>,
) {
    let conversation = &mut dialog.conversation;
    let mut kept = Vec::with_capacity(conversation.messages.len());
    let mut withdrawn = Vec::with_capacity(conversation.messages.len());
    let mut carried = 0u32;
    for (index, mut message) in std::mem::take(&mut conversation.messages)
        .into_iter()
        .enumerate()
    {
        let key = owned_key(&message);
        if inherited.contains(&key) && !current.contains(&key) {
            carried += message.actions_before;
            continue;
        }
        message.actions_before += std::mem::take(&mut carried);
        withdrawn.push(dialog.withdrawn.get(index).copied().unwrap_or(false));
        kept.push(message);
    }
    conversation.trailing_actions += carried;
    conversation.messages = kept;
    dialog.withdrawn = withdrawn;
}

/// Facts the newer body may have lost with its Cut: the earliest start,
/// the latest activity, files touched, and recorded settings when the newer
/// body no longer states them.
fn merge_conversation_facts<'a>(
    current: &mut Conversation,
    earlier: impl Iterator<Item = &'a Conversation>,
) {
    for old in earlier {
        current.created_at_ms = min_option(current.created_at_ms, old.created_at_ms);
        current.updated_at_ms = current.updated_at_ms.max(old.updated_at_ms);
        let facts = &mut current.transcript_facts;
        for file in &old.transcript_facts.patched_files {
            if !facts.patched_files.contains(file) {
                facts.patched_files.push(file.clone());
            }
        }
        for file in &old.transcript_facts.referenced_files {
            if !facts.referenced_files.contains(file) {
                facts.referenced_files.push(file.clone());
            }
        }
        if facts.starting_model.is_none() {
            facts.starting_model = old.transcript_facts.starting_model.clone();
        }
        if facts.starting_reasoning_effort.is_none() {
            facts.starting_reasoning_effort =
                old.transcript_facts.starting_reasoning_effort.clone();
        }
        if facts.git.is_none() {
            facts.git = old.transcript_facts.git.clone();
        }
        if current.title.is_none() {
            current.title = old.title.clone();
        }
        if current.project_path.is_none() {
            current.project_path = old.project_path.clone();
        }
        if current.subagent_parent.is_none() {
            current.subagent_parent = old.subagent_parent.clone();
        }
    }
}

fn min_option(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

#[derive(Debug, Clone)]
enum Entry {
    Message {
        message: Message,
        withdrawn: bool,
    },
    /// The agent resumed here without the Dialog before it.
    Join,
}

/// The Dialog joined so far, in Transcript order.
#[derive(Debug, Clone)]
struct Joined {
    entries: Vec<Entry>,
    trailing_actions: u32,
}

type Key<'a> = (&'static str, &'static str, &'a str);

fn key(message: &Message) -> Key<'_> {
    (
        message.role.as_str(),
        message.kind.as_str(),
        message.text.as_str(),
    )
}

impl Joined {
    fn start(dialog: &RevisionDialog) -> Self {
        Self {
            entries: dialog
                .conversation
                .messages
                .iter()
                .enumerate()
                .map(|(index, message)| Entry::Message {
                    message: message.clone(),
                    withdrawn: withdrawn_at(dialog, index),
                })
                .collect(),
            trailing_actions: dialog.conversation.trailing_actions,
        }
    }

    /// Join the next newer body. Its Messages line up with ours greedily in
    /// order; ours keep their native timestamps and Action counts. Between
    /// two aligned Messages, ours that it lost come first, then its new
    /// ones. After the last aligned Message, ours that it lost come first,
    /// then — behind a History Join when it lost Dialog nothing explains —
    /// everything it continued with.
    fn fold(self, next: &RevisionDialog) -> Self {
        let incoming = &next.conversation.messages;
        let aligned = {
            let mut positions: HashMap<Key<'_>, Vec<usize>> = HashMap::new();
            for (position, entry) in self.entries.iter().enumerate() {
                if let Entry::Message { message, .. } = entry {
                    positions.entry(key(message)).or_default().push(position);
                }
            }
            let mut floor = 0;
            incoming
                .iter()
                .map(|message| {
                    let candidates = positions.get(&key(message))?;
                    let found = *candidates.get(candidates.partition_point(|&p| p < floor))?;
                    floor = found + 1;
                    Some(found)
                })
                .collect::<Vec<_>>()
        };

        let mut fold = Fold {
            out: Vec::with_capacity(self.entries.len() + incoming.len()),
            cut: false,
            last_from_next: false,
        };
        let mut pending: Vec<Entry> = Vec::new();
        let mut ours = self.entries.into_iter().enumerate().peekable();
        for (index, message) in incoming.iter().enumerate() {
            let withdrawn = withdrawn_at(next, index);
            let Some(position) = aligned[index] else {
                pending.push(Entry::Message {
                    message: message.clone(),
                    withdrawn,
                });
                continue;
            };
            while let Some((_, lost)) = ours.next_if(|(at, _)| *at < position) {
                fold.keep_ours(lost);
            }
            for entry in pending.drain(..) {
                fold.push_next(entry);
            }
            if let Some((_, Entry::Message { message, .. })) = ours.next() {
                // Still held: our copy, with the newer body's withdrawal.
                fold.push_next(Entry::Message { message, withdrawn });
            }
        }
        for (_, lost) in ours {
            fold.keep_ours(lost);
        }
        if !pending.is_empty() {
            if fold.cut {
                fold.out.push(Entry::Join);
            }
            for entry in pending {
                fold.push_next(entry);
            }
        }
        Self {
            trailing_actions: if fold.last_from_next {
                next.conversation.trailing_actions
            } else {
                self.trailing_actions
            },
            entries: fold.out,
        }
    }

    /// The joined Messages and, for each History Join, the index of the
    /// Message it precedes.
    fn finish(self) -> (Vec<Message>, Vec<usize>) {
        let mut messages = Vec::new();
        let mut joins = Vec::new();
        for entry in self.entries {
            match entry {
                Entry::Message { message, .. } => messages.push(message),
                Entry::Join => {
                    if !messages.is_empty() && joins.last() != Some(&messages.len()) {
                        joins.push(messages.len());
                    }
                }
            }
        }
        joins.retain(|&index| index < messages.len());
        (messages, joins)
    }
}

struct Fold {
    out: Vec<Entry>,
    /// The newer body lost Dialog that no withdrawal explains.
    cut: bool,
    /// The last Message so far came from the newer body.
    last_from_next: bool,
}

impl Fold {
    /// One of our entries the newer body no longer holds.
    fn keep_ours(&mut self, entry: Entry) {
        match entry {
            Entry::Join => self.out.push(Entry::Join),
            // Its own body withdrew it and the newer body dropped it: the
            // user's undo, not a Cut.
            Entry::Message {
                withdrawn: true, ..
            } => {}
            message @ Entry::Message { .. } => {
                self.cut = true;
                self.last_from_next = false;
                self.out.push(message);
            }
        }
    }

    fn push_next(&mut self, entry: Entry) {
        self.last_from_next = true;
        self.out.push(entry);
    }
}

fn withdrawn_at(dialog: &RevisionDialog, index: usize) -> bool {
    dialog.withdrawn.get(index).copied().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MessageKind, Provenance, Role};

    fn message(role: Role, text: &str, timestamp_ms: i64) -> Message {
        Message {
            role,
            kind: MessageKind::Dialog,
            text: text.to_string(),
            timestamp_ms: Some(timestamp_ms),
            actions_before: 0,
        }
    }

    fn dialog(messages: &[(Role, &str, i64)], withdrawn: &[usize]) -> RevisionDialog {
        let messages: Vec<Message> = messages
            .iter()
            .map(|(role, text, ts)| message(*role, text, *ts))
            .collect();
        let mut marks = vec![false; messages.len()];
        for index in withdrawn {
            marks[*index] = true;
        }
        RevisionDialog {
            conversation: Conversation {
                provenance: Provenance {
                    source: "codex".into(),
                    host: "fixture".into(),
                    native_id: "fixture".into(),
                    native_path: String::new(),
                },
                title: None,
                project_path: None,
                native_project: None,
                created_at_ms: None,
                updated_at_ms: None,
                messages,
                branches: Vec::new(),
                transcript_facts: Default::default(),
                subagent_parent: None,
                inherited_context: None,
                subagent_references: Vec::new(),
                subagent_links: Vec::new(),
                trailing_actions: 0,
            },
            withdrawn: marks,
        }
    }

    fn join(revisions: &[RevisionDialog]) -> (Vec<String>, Vec<usize>) {
        let mut joined = Joined::start(&revisions[0]);
        for revision in &revisions[1..] {
            joined = joined.fold(revision);
        }
        let (messages, joins) = joined.finish();
        (messages.into_iter().map(|m| m.text).collect(), joins)
    }

    use Role::{Assistant as A, User as U};

    #[test]
    fn growth_and_identity_change_nothing() {
        let old = dialog(&[(U, "q", 1), (A, "a", 2)], &[]);
        let same = dialog(&[(U, "q", 1), (A, "a", 2)], &[]);
        let grown = dialog(&[(U, "q", 1), (A, "a", 2), (U, "q2", 3)], &[]);
        assert_eq!(join(&[old, same]), (vec!["q".into(), "a".into()], vec![]));
        let old = dialog(&[(U, "q", 1), (A, "a", 2)], &[]);
        assert_eq!(
            join(&[old, grown]).1,
            Vec::<usize>::new(),
            "no Cut, no join"
        );
    }

    #[test]
    fn restamped_survivors_keep_their_original_timestamps() {
        let old = dialog(&[(U, "q", 1), (A, "a", 2), (U, "q2", 3), (A, "a2", 4)], &[]);
        let cut = dialog(&[(U, "q2", 0), (A, "a2", 0)], &[]);
        let joined = Joined::start(&old).fold(&cut);
        let (messages, joins) = joined.finish();
        assert_eq!(
            messages.iter().map(|m| m.timestamp_ms).collect::<Vec<_>>(),
            [Some(1), Some(2), Some(3), Some(4)]
        );
        assert!(joins.is_empty());
    }

    #[test]
    fn a_continuation_after_an_unexplained_cut_gets_one_join() {
        let old = dialog(&[(U, "q", 1), (A, "a", 2), (U, "q2", 3), (A, "a2", 4)], &[]);
        let resumed = dialog(
            &[(U, "q2", 0), (A, "a2", 0), (U, "new", 9), (A, "ok", 10)],
            &[],
        );
        assert_eq!(
            join(&[old, resumed]),
            (
                ["q", "a", "q2", "a2", "new", "ok"]
                    .map(String::from)
                    .to_vec(),
                vec![4]
            )
        );
    }

    #[test]
    fn a_withdrawn_drop_is_no_cut() {
        let old = dialog(&[(U, "try", 1), (U, "again", 2), (A, "done", 3)], &[0]);
        let rewritten = dialog(&[(U, "again", 2), (A, "done", 3), (U, "more", 4)], &[]);
        assert_eq!(
            join(&[old, rewritten]),
            (["again", "done", "more"].map(String::from).to_vec(), vec![])
        );
    }

    #[test]
    fn repeated_text_aligns_in_order_and_new_repeats_survive() {
        let old = dialog(
            &[(U, "yes", 1), (A, "one", 2), (U, "yes", 3), (A, "two", 4)],
            &[],
        );
        let resumed = dialog(
            &[(U, "yes", 3), (A, "two", 4), (U, "yes", 5), (A, "three", 6)],
            &[],
        );
        assert_eq!(
            join(&[old, resumed]),
            (
                ["yes", "one", "yes", "two", "yes", "three"]
                    .map(String::from)
                    .to_vec(),
                vec![4]
            )
        );
    }

    #[test]
    fn lost_messages_come_before_new_ones_in_a_gap() {
        let old = dialog(&[(U, "q", 1), (A, "old reply", 2), (U, "q2", 3)], &[]);
        let edited = dialog(&[(U, "q", 1), (A, "new reply", 2), (U, "q2", 3)], &[]);
        assert_eq!(
            join(&[old, edited]),
            (
                ["q", "old reply", "new reply", "q2"]
                    .map(String::from)
                    .to_vec(),
                vec![]
            )
        );
    }

    #[test]
    fn trailing_actions_follow_the_body_holding_the_last_message() {
        let mut old = dialog(&[(U, "q", 1), (A, "a", 2)], &[]);
        old.conversation.trailing_actions = 3;
        let mut cut = dialog(&[(U, "q", 0)], &[]);
        cut.conversation.trailing_actions = 9;
        assert_eq!(Joined::start(&old).fold(&cut).trailing_actions, 3);
        let mut resumed = dialog(&[(U, "q", 0), (U, "new", 5)], &[]);
        resumed.conversation.trailing_actions = 7;
        assert_eq!(Joined::start(&old).fold(&resumed).trailing_actions, 7);
    }

    fn meta(native_path: &str, segments: &[&str]) -> CaptureMeta {
        serde_json::from_value(serde_json::json!({
            "schemaVersion": 1, "source": "codex", "nativeId": "id", "host": "h",
            "nativePath": native_path, "kind": "main", "sourceMtimeMs": 1,
            "sourceSize": 1, "capturedAtMs": 1, "adapterVersion": 1,
            "sourceFiles": segments.iter().map(|path| serde_json::json!(
                {"path": path, "mtimeMs": 1, "size": 1})).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    #[test]
    fn a_codex_rollout_keeps_its_identity_when_archived_or_compressed() {
        let codex = crate::adapters::codex::CodexAdapter;
        let live = meta("/home/u/.codex/sessions/2026/03/01/rollout-a.jsonl", &[]);
        for same in [
            "/home/u/.codex/archived_sessions/rollout-a.jsonl",
            "/home/u/.codex/archived_sessions/rollout-a.jsonl.zst",
            "/home/u/.codex/sessions/2026/03/01/rollout-a.jsonl.zst",
        ] {
            assert!(same_native_file(&codex, &live, &meta(same, &[])), "{same}");
        }
        for other in [
            "/home/u/.codex/sessions/2026/03/01/rollout-b.jsonl",
            "/home/v/.codex/archived_sessions/rollout-a.jsonl",
        ] {
            assert!(
                !same_native_file(&codex, &live, &meta(other, &[])),
                "{other}"
            );
        }
    }

    #[test]
    fn a_rollout_group_is_one_file_while_any_segment_is_shared() {
        let codex = crate::adapters::codex::CodexAdapter;
        let root = "/home/u/.codex/sessions/2026/03/01";
        let one = format!("{root}/rollout-a.jsonl");
        let two = format!("{root}/rollout-a_2.jsonl");
        let grown = meta(&one, &[&one, &two]);
        assert!(same_native_file(&codex, &grown, &meta(&one, &[])));
        let archived_two = "/home/u/.codex/archived_sessions/rollout-a_2.jsonl.zst";
        assert!(same_native_file(
            &codex,
            &grown,
            &meta(archived_two, &[archived_two])
        ));
    }

    #[test]
    fn claude_copies_in_other_project_folders_are_other_files() {
        let claude = crate::adapters::claude::ClaudeAdapter;
        let here = meta("/home/u/.claude/projects/-a/s.jsonl", &[]);
        assert!(!same_native_file(
            &claude,
            &here,
            &meta("/home/u/.claude/projects/-b/s.jsonl", &[])
        ));
        assert!(same_native_file(&claude, &here, &here.clone()));
    }

    #[test]
    fn dialog_the_parent_holds_is_never_restored() {
        let mut old = dialog(
            &[
                (U, "parent q", 0),
                (A, "parent a", 0),
                (U, "own", 3),
                (A, "done", 4),
            ],
            &[],
        );
        old.conversation.messages[2].actions_before = 1;
        old.conversation.messages[1].actions_before = 2;
        let parent: HashSet<OwnedKey> = [(U, "parent q"), (A, "parent a")]
            .iter()
            .map(|(role, text)| owned_key(&message(*role, text, 0)))
            .collect();
        drop_inherited(&mut old, &parent, &HashSet::new());
        let texts: Vec<_> = old
            .conversation
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(texts, ["own", "done"]);
        assert_eq!(
            old.conversation.messages[0].actions_before, 3,
            "Actions kept"
        );
        assert_eq!(old.withdrawn, [false, false]);

        // A Message the current body itself holds is the child's own.
        let mut again = dialog(&[(U, "parent q", 0), (U, "own", 3)], &[]);
        let current: HashSet<OwnedKey> = [owned_key(&message(U, "parent q", 0))].into();
        drop_inherited(&mut again, &parent, &current);
        assert_eq!(again.conversation.messages.len(), 2);
    }
}
