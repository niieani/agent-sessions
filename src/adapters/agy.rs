//! Adapter for the Antigravity CLI Source (`agy`, `~/.gemini/antigravity-cli`).
//!
//! Format reference: `docs/formats/agy.md`. One Session is one conversation
//! id: `brain/<id>/.system_generated/logs/transcript_full.jsonl` is the
//! Capture body, verbatim. Everything else Extract needs — the
//! conversation's `conversation_summaries.db` row, its `subagents/*.json` and
//! `messages/*.json`, and the spawning parent's `subagents/<id>.json` — is
//! preserved in the sidecar's `nativeMeta`, so Extract never reads the Store.
//!
//! Extraction policy (SPEC "Source-specific extraction policy"): the typed
//! text of `<USER_REQUEST>` in a `USER_INPUT` step is user Dialog; the
//! `content` of a `PLANNER_RESPONSE` is assistant Dialog; tool calls riding on
//! a `PLANNER_RESPONSE` are Actions whose result steps follow in order and
//! are never Dialog. `SYSTEM_MESSAGE`, `CHECKPOINT`, `CONVERSATION_HISTORY`,
//! `EPHEMERAL_MESSAGE` and `ERROR_MESSAGE` are harness events, except that a
//! `SYSTEM_MESSAGE` sent by a subagent's own parent is that parent's
//! instruction (rendered as `<parent>`), and a subagent's `send_message` to
//! its parent is its reply. Wrappers an Orchestrator puts inside
//! `<USER_REQUEST>` are kept: a linked T3 Thread supplies the user's words at
//! read time (`archive::db::user_words`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine as _;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value, json};

use super::jsonl::{JsonlReader, open_capture};
use super::sqlite::{open_read_only, quote_identifier, table_columns};
use super::{
    Adapter, Capture, EnumerateGate, SessionKind, SessionRef, mtime_ms, write_file_capture,
};
use crate::model::{
    Conversation, Message, MessageKind, Role, SubagentParent, SubagentReference, TranscriptFacts,
};
use crate::timefmt::parse_iso_ms;

pub const SOURCE: &str = "agy";
const ADAPTER_VERSION: u32 = 1;

/// The readable step stream, relative to a conversation's brain folder.
const TRANSCRIPT: &str = ".system_generated/logs/transcript_full.jsonl";
const SUMMARIES_DB: &str = "conversation_summaries.db";
const SUMMARIES_TABLE: &str = "conversation_summaries";
/// T3 Code runs `agy acp` with one data root per provider instance:
/// `<t3-root>/userdata/providers/antigravity/<instance>/antigravity-acp`.
const T3_PROVIDERS_DIR: &str = "userdata/providers/antigravity";
const T3_ACP_DIR: &str = "antigravity-acp";

/// Default Store root on a Host.
pub fn default_store_root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".gemini").join("antigravity-cli")
}

/// Every agy Store root on a Host: the CLI root, then each T3 provider
/// instance's `antigravity-acp` root found under the T3 root, in path order.
/// Conversation ids are UUIDs, so Sessions from different roots never share
/// an identity; each Capture's native path records the root it came from.
pub fn store_roots(agy_root: &Path, t3_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![agy_root.to_path_buf()];
    let providers = t3_root.join(T3_PROVIDERS_DIR);
    let Ok(entries) = std::fs::read_dir(&providers) else {
        return roots;
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(T3_ACP_DIR))
        .filter(|root| root.is_dir())
        .collect();
    found.sort();
    roots.extend(found);
    roots
}

pub struct AgyAdapter;

impl Adapter for AgyAdapter {
    fn display_name(&self) -> &'static str {
        "Antigravity"
    }

    fn source(&self) -> &'static str {
        SOURCE
    }

    /// Walk `<root>/brain/*/` for conversations with a full transcript and
    /// attach their recorded metadata. Brain folders without logs (artifacts
    /// only, or a conversation whose state lives solely in
    /// `conversations/<id>.db`) are not Sessions yet.
    fn enumerate(&self, store_root: &Path, gate: &EnumerateGate) -> Result<Vec<SessionRef>> {
        let store_root = &std::fs::canonicalize(store_root).unwrap_or_else(|_| store_root.into());
        let brain = store_root.join("brain");
        let entries = match std::fs::read_dir(&brain) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", brain.display())),
        };
        let mut conversations = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_conversation_id(&id) {
                continue;
            }
            let transcript = entry.path().join(TRANSCRIPT);
            if !transcript.is_file() {
                continue;
            }
            let generated = entry.path().join(".system_generated");
            let subagents = read_json_dir(&generated.join("subagents"))?;
            let messages = read_json_dir(&generated.join("messages"))?;
            conversations.push(Native {
                id,
                transcript,
                subagents,
                messages,
            });
        }
        if conversations.is_empty() {
            return Ok(Vec::new());
        }

        let summaries = read_summaries(&store_root.join(SUMMARIES_DB))?;
        // Child id → (parent id, the parent's `subagents/<child>.json`).
        let mut spawned_by: HashMap<String, (String, &JsonFile)> = HashMap::new();
        for conversation in &conversations {
            for file in conversation.subagents.values() {
                if let Some(child) = file.value["conversationId"].as_str() {
                    spawned_by.insert(child.to_owned(), (conversation.id.clone(), file));
                }
            }
        }

        let mut refs = Vec::new();
        for conversation in &conversations {
            let summary = summaries.get(&conversation.id);
            let spawn = spawned_by.get(&conversation.id);
            let mut meta = Map::new();
            meta.insert("summary".into(), summary.cloned().unwrap_or(Value::Null));
            meta.insert("subagents".into(), json_files(&conversation.subagents));
            meta.insert("messages".into(), json_files(&conversation.messages));
            if let Some((parent, file)) = spawn {
                meta.insert(
                    "spawnedBy".into(),
                    json!({ "conversationId": parent, "subagent": file.value }),
                );
            }
            let native_meta = Value::Object(meta);
            // A per-Session revision: the newest of the summaries row's own
            // modification time and every metadata file's mtime, sized by
            // the projection itself. The database file's mtime would move
            // every Session whenever any conversation changes.
            let meta_mtime = conversation
                .subagents
                .values()
                .chain(conversation.messages.values())
                .chain(spawn.map(|(_, file)| *file))
                .map(|file| file.mtime_ms)
                .chain(summary.and_then(summary_modified_ms))
                .max()
                .unwrap_or(0);
            let meta_size = serde_json::to_vec(&native_meta)?.len() as u64;

            let stat = std::fs::metadata(&conversation.transcript)?;
            let mtime = mtime_ms(&stat);
            if gate.skips(
                &conversation.id,
                mtime,
                stat.len(),
                Some(meta_mtime),
                Some(meta_size),
            ) && (gate.trusts_bookmark()
                || gate
                    .captured_file(&conversation.id)
                    .is_some_and(|captured| captured.native_meta.as_ref() == Some(&native_meta)))
                && gate.birth_time_matches(&conversation.id, &conversation.transcript, &stat)?
                && !gate.requires_adapter_refresh(&conversation.id, ADAPTER_VERSION)
            {
                continue;
            }
            let kind = if parent_id(&native_meta).is_some() {
                SessionKind::Subagent
            } else {
                SessionKind::Main
            };
            refs.push(SessionRef {
                native_id: conversation.id.clone(),
                path: conversation.transcript.clone(),
                additional_files: Vec::new(),
                project_dir: None,
                kind,
                mtime_ms: mtime,
                size: stat.len(),
                native_meta_path: None,
                native_meta_mtime_ms: Some(meta_mtime),
                native_meta_size: Some(meta_size),
                native_meta: Some(native_meta),
            });
        }
        refs.sort_by(|a, b| a.native_id.cmp(&b.native_id));
        Ok(refs)
    }

    fn session_working_path(&self, session: &SessionRef) -> Result<Option<String>> {
        if let Some(path) = session.native_meta.as_ref().and_then(recorded_workspace) {
            return Ok(Some(path));
        }
        let file = std::fs::File::open(&session.path)?;
        first_command_cwd(JsonlReader::new(
            std::io::BufReader::new(file),
            session.path.display().to_string(),
        ))
    }

    fn capture_working_path(&self, capture: &Capture) -> Result<Option<String>> {
        if let Some(path) = capture
            .meta
            .native_meta
            .as_ref()
            .and_then(recorded_workspace)
        {
            return Ok(Some(path));
        }
        first_command_cwd(open_capture(capture)?)
    }

    fn capture(&self, session: &SessionRef, captures_dir: &Path, host: &str) -> Result<Capture> {
        write_file_capture(
            SOURCE,
            session,
            captures_dir,
            host,
            "jsonl",
            ADAPTER_VERSION,
        )
    }

    fn extract(&self, capture: &Capture) -> Result<Option<Conversation>> {
        let reader = open_capture(capture)?;
        Ok(Some(extract_conversation(reader, capture)?))
    }
}

/// One brain folder with a full transcript, as found by Enumerate.
struct Native {
    id: String,
    transcript: PathBuf,
    subagents: BTreeMap<String, JsonFile>,
    messages: BTreeMap<String, JsonFile>,
}

struct JsonFile {
    value: Value,
    mtime_ms: i64,
}

/// Conversation ids are UUIDs; anything else in `brain/` is not a Session
/// and must never become a Capture path component.
fn is_conversation_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Every `*.json` file directly inside `dir`, parsed, keyed by file name.
/// A file that does not parse is kept as its raw text so the Capture still
/// holds the evidence.
fn read_json_dir(dir: &Path) -> Result<BTreeMap<String, JsonFile>> {
    let mut files = BTreeMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let stat = entry.metadata()?;
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let value = serde_json::from_str(&raw).unwrap_or_else(|_| {
            tracing::warn!(file = %path.display(), "unparsable agy metadata file kept as text");
            Value::String(raw)
        });
        files.insert(
            name,
            JsonFile {
                value,
                mtime_ms: mtime_ms(&stat),
            },
        );
    }
    Ok(files)
}

fn json_files(files: &BTreeMap<String, JsonFile>) -> Value {
    Value::Object(
        files
            .iter()
            .map(|(name, file)| (name.clone(), file.value.clone()))
            .collect(),
    )
}

/// Every `conversation_summaries` row keyed by conversation id, each column
/// kept by name. Blob columns become `{ "base64": … }`. A missing database
/// or table (fresh installs; the 1.1.x table is often empty) is no rows.
fn read_summaries(path: &Path) -> Result<HashMap<String, Value>> {
    let mut rows = HashMap::new();
    if !path.is_file() {
        return Ok(rows);
    }
    let conn = open_read_only(path, "Antigravity")?;
    let columns = table_columns(&conn, SUMMARIES_TABLE)?;
    if columns.is_empty() {
        return Ok(rows);
    }
    anyhow::ensure!(
        columns.iter().any(|column| column == "conversation_id"),
        "Antigravity Store {} has no {SUMMARIES_TABLE}.conversation_id",
        path.display()
    );
    let sql = format!(
        "SELECT {} FROM {}",
        columns
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", "),
        quote_identifier(SUMMARIES_TABLE)
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut query = stmt.query([])?;
    while let Some(row) = query.next()? {
        let mut object = Map::new();
        for (index, column) in columns.iter().enumerate() {
            object.insert(column.clone(), column_value(row.get_ref(index)?));
        }
        if let Some(id) = object.get("conversation_id").and_then(Value::as_str) {
            rows.insert(id.to_owned(), Value::Object(object));
        }
    }
    Ok(rows)
}

fn column_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::from(value),
        ValueRef::Real(value) => Value::from(value),
        ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(bytes) => {
            json!({ "base64": base64::engine::general_purpose::STANDARD.encode(bytes) })
        }
    }
}

/// `last_modified_time` is stored as `YYYY-MM-DD HH:MM:SS.ffffff+00:00`.
fn summary_modified_ms(summary: &Value) -> Option<i64> {
    summary_time_ms(summary["last_modified_time"].as_str()?)
}

fn summary_time_ms(value: &str) -> Option<i64> {
    let normalized = value.replacen(' ', "T", 1);
    parse_iso_ms(&normalized).ok().filter(|ms| *ms > 0)
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

/// The direct parent this conversation's metadata records.
fn parent_id(native_meta: &Value) -> Option<&str> {
    nonempty(&native_meta["summary"]["parent_conversation_id"])
        .or_else(|| nonempty(&native_meta["spawnedBy"]["conversationId"]))
}

/// The working directory the conversation's metadata records: the summaries
/// row's `workspace_uris`, else the spawning parent's record of the child.
fn recorded_workspace(native_meta: &Value) -> Option<String> {
    let from_row = native_meta["summary"]["workspace_uris"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .and_then(|uris| uris.iter().find_map(|uri| file_uri_path(uri)));
    from_row.or_else(|| {
        native_meta["spawnedBy"]["subagent"]["workspaceUris"]
            .as_array()
            .and_then(|uris| {
                uris.iter()
                    .filter_map(Value::as_str)
                    .find_map(file_uri_path)
            })
    })
}

/// `file:///a/b%20c` → `/a/b c`. Other schemes are not working directories.
fn file_uri_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(path);
    let trimmed = decoded.trim_end_matches('/');
    Some(if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(high << 4 | low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// Transcript evidence for the working directory when no summaries row
/// records it (1.1.x): the `Cwd` of the first `run_command` call, else the
/// first directory a `list_dir` or `grep_search` call worked in.
fn first_command_cwd<R: std::io::BufRead>(mut reader: JsonlReader<R>) -> Result<Option<String>> {
    let mut evidence = WorkspaceEvidence::default();
    while let Some(record) = reader.next_record()? {
        evidence.observe(&record);
        if evidence.cwd.is_some() {
            break;
        }
    }
    Ok(evidence.best())
}

#[derive(Default)]
struct WorkspaceEvidence {
    cwd: Option<String>,
    directory: Option<String>,
}

impl WorkspaceEvidence {
    fn observe(&mut self, record: &Value) {
        for call in record["tool_calls"].as_array().into_iter().flatten() {
            let args = &call["args"];
            let (slot, path) = match call["name"].as_str() {
                Some("run_command") => (&mut self.cwd, nonempty(&args["Cwd"])),
                Some("list_dir") => (&mut self.directory, nonempty(&args["DirectoryPath"])),
                Some("grep_search") => (&mut self.directory, nonempty(&args["SearchPath"])),
                _ => continue,
            };
            if slot.is_none()
                && let Some(path) = path.map(strip_file_uri).filter(|p| p.starts_with('/'))
            {
                let trimmed = path.trim_end_matches('/');
                *slot = Some(if trimmed.is_empty() {
                    "/".into()
                } else {
                    trimmed.into()
                });
            }
        }
    }

    fn best(self) -> Option<String> {
        self.cwd.or(self.directory)
    }
}

/// Step types that are harness events, never Dialog nor tool results.
fn is_harness_step(step_type: &str) -> bool {
    matches!(
        step_type,
        "SYSTEM_MESSAGE"
            | "CHECKPOINT"
            | "CONVERSATION_HISTORY"
            | "EPHEMERAL_MESSAGE"
            | "ERROR_MESSAGE"
    )
}

struct PendingCall {
    name: String,
    args: Value,
}

struct SpawnResult {
    call: PendingCall,
    timestamp_ms: Option<i64>,
    child_id: Option<String>,
}

fn extract_conversation<R: std::io::BufRead>(
    mut reader: JsonlReader<R>,
    capture: &Capture,
) -> Result<Conversation> {
    let native_meta = capture.meta.native_meta.clone().unwrap_or(Value::Null);
    let own_id = capture.meta.native_id.as_str();
    let mut parent = parent_id(&native_meta).map(str::to_owned);

    let mut messages: Vec<Message> = Vec::new();
    let mut pending_actions: u32 = 0;
    let mut pending_calls: VecDeque<PendingCall> = VecDeque::new();
    // Result step index → the invoke_subagent call it answered.
    let mut spawns: BTreeMap<i64, SpawnResult> = BTreeMap::new();
    let mut created_at_ms: Option<i64> = None;
    let mut updated_at_ms: Option<i64> = None;
    let mut planner_model: Option<String> = None;
    let mut settings_model: Option<String> = None;
    let mut workspace_evidence = WorkspaceEvidence::default();
    let mut facts = TranscriptFacts::default();
    let mut first_step = true;

    while let Some(record) = reader.next_record()? {
        let ts = record["created_at"]
            .as_str()
            .and_then(|s| parse_iso_ms(s).ok());
        if let Some(ts) = ts {
            created_at_ms = Some(created_at_ms.map_or(ts, |c: i64| c.min(ts)));
            updated_at_ms = Some(updated_at_ms.map_or(ts, |u: i64| u.max(ts)));
        }
        let step_type = record["type"].as_str().unwrap_or_default();
        let is_first = std::mem::replace(&mut first_step, false);
        match step_type {
            "USER_INPUT" => {
                let content = record["content"].as_str().unwrap_or_default();
                if settings_model.is_none() {
                    settings_model = settings_model_change(content);
                }
                let text = user_request_text(content);
                if !text.trim().is_empty() {
                    messages.push(Message {
                        role: Role::User,
                        kind: MessageKind::Dialog,
                        text,
                        timestamp_ms: ts,
                        actions_before: std::mem::take(&mut pending_actions),
                    });
                }
            }
            "PLANNER_RESPONSE" => {
                if planner_model.is_none() {
                    planner_model = nonempty(&record["model"]).map(str::to_owned);
                }
                if let Some(text) = nonempty(&record["content"]) {
                    messages.push(Message {
                        role: Role::Assistant,
                        kind: MessageKind::Dialog,
                        text: text.to_owned(),
                        timestamp_ms: ts,
                        actions_before: std::mem::take(&mut pending_actions),
                    });
                }
                workspace_evidence.observe(&record);
                // Results of an earlier response that never arrived stay
                // unpaired; each response starts its own result sequence.
                pending_calls.clear();
                for call in record["tool_calls"].as_array().into_iter().flatten() {
                    let name = call["name"].as_str().unwrap_or_default().to_owned();
                    collect_file_facts(&name, &call["args"], &mut facts);
                    // A subagent's report to its parent is its reply, as a
                    // Claude subagent's result is; the parent only receives
                    // it as a harness SYSTEM_MESSAGE, which stays omitted.
                    let report = (name == "send_message"
                        && parent.is_some()
                        && call["args"]["Recipient"].as_str() == parent.as_deref())
                    .then(|| nonempty(&call["args"]["Message"]))
                    .flatten();
                    if let Some(report) = report {
                        messages.push(Message {
                            role: Role::Assistant,
                            kind: MessageKind::Dialog,
                            text: report.to_owned(),
                            timestamp_ms: ts,
                            actions_before: std::mem::take(&mut pending_actions),
                        });
                    } else {
                        pending_actions += 1;
                    }
                    pending_calls.push_back(PendingCall {
                        name,
                        args: call["args"].clone(),
                    });
                }
            }
            "SYSTEM_MESSAGE" => {
                let Some((sender, text)) = record["content"].as_str().and_then(system_message)
                else {
                    continue;
                };
                // 1.1.x subagents have no summaries row: a conversation that
                // opens with another conversation's message was spawned by it.
                if parent.is_none() && is_first && sender != own_id && is_conversation_id(sender) {
                    parent = Some(sender.to_owned());
                }
                if parent.as_deref() == Some(sender) && !text.trim().is_empty() {
                    messages.push(Message {
                        role: Role::User,
                        kind: MessageKind::Dialog,
                        text: text.to_owned(),
                        timestamp_ms: ts,
                        actions_before: std::mem::take(&mut pending_actions),
                    });
                }
            }
            step_type if is_harness_step(step_type) => {}
            _ => {
                // Any other model step is the next pending call's result.
                if record["source"].as_str() != Some("MODEL") {
                    continue;
                }
                let Some(call) = pending_calls.pop_front() else {
                    continue;
                };
                if call.name == "invoke_subagent"
                    && let Some(index) = record["step_index"].as_i64()
                {
                    spawns.insert(
                        index,
                        SpawnResult {
                            child_id: record["content"]
                                .as_str()
                                .and_then(created_subagent_id)
                                .map(str::to_owned),
                            call,
                            timestamp_ms: ts,
                        },
                    );
                }
            }
        }
    }

    let project_path = recorded_workspace(&native_meta).or_else(|| workspace_evidence.best());
    facts.starting_model = planner_model.or(settings_model);
    facts.normalize_file_paths(project_path.as_deref());

    let subagent_parent = parent.map(|parent_native_id| {
        let descriptor = &native_meta["spawnedBy"]["subagent"]["subagentDescriptor"];
        SubagentParent {
            parent_native_id,
            description: nonempty(&descriptor["role"]).map(str::to_owned),
            agent_type: nonempty(&descriptor["typeName"])
                .or_else(|| nonempty(&native_meta["summary"]["agent_name"]))
                .map(str::to_owned),
            instructions: messages
                .iter()
                .find(|m| m.role == Role::User && !m.text.trim().is_empty())
                .map(|m| m.text.clone()),
            depth: native_meta["summary"]["nesting_depth"]
                .as_u64()
                .filter(|depth| *depth > 0)
                .map(|depth| depth as u32)
                .or(Some(1)),
            native_key: Some(own_id.to_owned()),
            link_key: None,
        }
    });

    let subagent_references = subagent_references(&native_meta, spawns);

    Ok(Conversation {
        provenance: capture.provenance(),
        title: nonempty(&native_meta["summary"]["title"]).map(str::to_owned),
        project_path,
        native_project: None,
        created_at_ms,
        updated_at_ms,
        messages,
        transcript_facts: facts,
        subagent_parent,
        inherited_context: None,
        subagent_references,
        branches: Vec::new(),
        subagent_links: Vec::new(),
        trailing_actions: pending_actions,
    })
}

/// Parent-side References: every recorded `subagents/*.json`, joined to the
/// `invoke_subagent` call answered at its `spawnStepIndex`, plus any spawn
/// the transcript proves that no metadata file records.
fn subagent_references(
    native_meta: &Value,
    mut spawns: BTreeMap<i64, SpawnResult>,
) -> Vec<SubagentReference> {
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    let mut recorded: Vec<&Value> = native_meta["subagents"]
        .as_object()
        .into_iter()
        .flat_map(|files| files.values())
        .filter(|file| nonempty(&file["conversationId"]).is_some())
        .collect();
    recorded.sort_by_key(|file| file["spawnStepIndex"].as_i64().unwrap_or(i64::MAX));
    for file in recorded {
        let child = file["conversationId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let spawn = file["spawnStepIndex"]
            .as_i64()
            .and_then(|index| spawns.remove(&index));
        let descriptor = &file["subagentDescriptor"];
        let args = spawn.as_ref().map(|spawn| &spawn.call.args);
        seen.insert(child.clone());
        references.push(SubagentReference {
            child_native_id: Some(child.clone()),
            child_native_key: Some(child),
            link_key: None,
            description: nonempty(&descriptor["role"])
                .or_else(|| args.and_then(|args| nonempty(&args["Role"])))
                .map(str::to_owned),
            agent_type: nonempty(&descriptor["typeName"])
                .or_else(|| args.and_then(|args| nonempty(&args["TypeName"])))
                .map(str::to_owned),
            instructions: args
                .and_then(|args| nonempty(&args["Prompt"]))
                .map(str::to_owned),
            spawned_at_ms: spawn.and_then(|spawn| spawn.timestamp_ms),
        });
    }
    for spawn in spawns.into_values() {
        let Some(child) = spawn.child_id else {
            continue;
        };
        if !seen.insert(child.clone()) {
            continue;
        }
        let args = &spawn.call.args;
        references.push(SubagentReference {
            child_native_id: Some(child.clone()),
            child_native_key: Some(child),
            link_key: None,
            description: nonempty(&args["Role"]).map(str::to_owned),
            agent_type: nonempty(&args["TypeName"]).map(str::to_owned),
            instructions: nonempty(&args["Prompt"]).map(str::to_owned),
            spawned_at_ms: spawn.timestamp_ms,
        });
    }
    references
}

/// The typed request inside `<USER_REQUEST>`; harness blocks around it
/// (`<ADDITIONAL_METADATA>`, `<USER_SETTINGS_CHANGE>`) are dropped. Content
/// without the envelope is kept whole, so an unknown layout never erases
/// what the user typed.
fn user_request_text(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let Some(start) = content.find(OPEN).map(|i| i + OPEN.len()) else {
        if !content.trim().is_empty() {
            tracing::warn!("agy USER_INPUT without <USER_REQUEST>; keeping its content");
        }
        return content.to_owned();
    };
    let end = content[start..]
        .rfind(CLOSE)
        .map_or(content.len(), |i| start + i);
    let inner = &content[start..end];
    let inner = inner.strip_prefix('\n').unwrap_or(inner);
    inner.strip_suffix('\n').unwrap_or(inner).to_owned()
}

/// The model a `<USER_SETTINGS_CHANGE>` block switched to — the only model
/// evidence 1.1.x transcripts carry.
fn settings_model_change(content: &str) -> Option<String> {
    let block = content.split("<USER_SETTINGS_CHANGE>").nth(1)?;
    let after = block.split("`Model Selection` from ").nth(1)?;
    let (_, to) = after.split_once(" to ")?;
    let model = to.split(". ").next()?.trim().trim_end_matches('.');
    (!model.is_empty()).then(|| model.to_owned())
}

/// `[Message] timestamp=… sender=<id> priority=… content=<text>` inside a
/// `<SYSTEM_MESSAGE>` envelope → `(sender, text)`.
fn system_message(content: &str) -> Option<(&str, &str)> {
    let message = &content[content.find("[Message] ")?..];
    let sender_start = message.find(" sender=")? + " sender=".len();
    let sender = message[sender_start..].split_whitespace().next()?;
    let text_start = message.find(" content=")? + " content=".len();
    let text = &message[text_start..];
    let text = text
        .rfind("</SYSTEM_MESSAGE>")
        .map_or(text, |end| &text[..end]);
    Some((sender, text.strip_suffix('\n').unwrap_or(text)))
}

/// The child id in an `invoke_subagent` result: `Created the following
/// subagent: { "conversationId": "<id>", … }`.
fn created_subagent_id(content: &str) -> Option<&str> {
    let rest = &content[content.find("\"conversationId\"")? + "\"conversationId\"".len()..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let id = &rest[..rest.find('"')?];
    is_conversation_id(id).then_some(id)
}

fn collect_file_facts(name: &str, args: &Value, facts: &mut TranscriptFacts) {
    let path = |keys: &[&str]| keys.iter().find_map(|key| nonempty(&args[*key]));
    match name {
        "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => {
            if let Some(path) = path(&["Path", "TargetFile", "AbsolutePath"]) {
                facts.patched_files.push(strip_file_uri(path));
            }
        }
        "read_file" | "view_file" => {
            if let Some(path) = path(&["Path", "AbsolutePath"]) {
                facts.referenced_files.push(strip_file_uri(path));
            }
        }
        _ => {}
    }
}

fn strip_file_uri(path: &str) -> String {
    file_uri_path(path).unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_request_keeps_only_typed_text() {
        let content = "<USER_REQUEST>\nFix the build\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-01-01T00:00:00Z.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Gemini Example (High). No need to comment on this change.\n</USER_SETTINGS_CHANGE>";
        assert_eq!(user_request_text(content), "Fix the build");
        assert_eq!(
            settings_model_change(content).as_deref(),
            Some("Gemini Example (High)")
        );
        assert_eq!(user_request_text("plain text"), "plain text");
    }

    #[test]
    fn every_source_ships_a_display_name() {
        assert_eq!(super::super::display_name(SOURCE), Some("Antigravity"));
        assert_eq!(super::super::display_name("t3"), Some("T3 Code"));
        for source in super::super::AVAILABLE_SOURCES {
            assert!(super::super::display_name(source).is_some_and(|name| !name.is_empty()));
        }
        assert_eq!(super::super::display_name("unknown"), None);
    }

    #[test]
    fn system_messages_parse_sender_and_text() {
        let content = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-01-01T00:00:00Z sender=aaaaaaaa-1111 priority=MESSAGE_PRIORITY_HIGH content=Count the lines.\nThen report.\n</SYSTEM_MESSAGE>";
        assert_eq!(
            system_message(content),
            Some(("aaaaaaaa-1111", "Count the lines.\nThen report."))
        );
    }

    #[test]
    fn subagent_result_and_uris_parse() {
        let content = "Created the following subagent:\n{\n  \"conversationId\":  \"bbbbbbbb-2222\",\n  \"workspaceUris\": []\n}";
        assert_eq!(created_subagent_id(content), Some("bbbbbbbb-2222"));
        assert_eq!(
            file_uri_path("file:///work/my%20app/").as_deref(),
            Some("/work/my app")
        );
        assert_eq!(file_uri_path("https://example.com"), None);
        assert_eq!(
            summary_time_ms("2026-12-10 09:03:43.234713+00:00"),
            Some(1_796_893_423_234)
        );
        assert_eq!(summary_time_ms("0001-01-01 00:00:00+00:00"), None);
    }
}
