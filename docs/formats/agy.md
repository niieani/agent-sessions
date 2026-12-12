# Antigravity CLI (`agy`) — native format reference

Reference for the Antigravity CLI Adapter (`src/adapters/agy.rs`). Terms per [CONTEXT.md](../../CONTEXT.md).

**Knowledge provenance**: assembled 2026-12-10 from stores written by agy 1.5.x and 1.1.x, plus short smoke sessions run to cover a resumed conversation, shell commands, a file edit and a subagent. The format is undocumented upstream; everything here is observed. Examples are synthetic.

## 1. Store layout

```
~/.gemini/antigravity-cli/                 # the Store root (`agy-root`)
  brain/<conversation-id>/
    .system_generated/
      logs/transcript_full.jsonl           # the readable step stream — the Capture body
      logs/transcript.jsonl                # same stream, long contents cut to "<truncated N bytes>"
      logs/chunks/transcript{,_full}/NNNNNNNN.jsonl   # the same lines, chunked
      steps/<step index>/output.txt        # full output of one tool step
      messages/<message id>.json           # inter-agent and system message queue
      messages/read.json                   # { "<message id>": true, … }
      subagents/<child id>.json            # one per subagent this conversation spawned
    task.md, implementation_plan.md, …     # files the agent writes (not captured, §6)
    scratch/, .user_uploaded/              # agent scratch space, user attachments (not captured)
  conversation_summaries.db                # SQLite: one row per conversation
  conversations/<id>.db                    # SQLite + protobuf working state (not captured)
  implicit/, cache/, log/, …               # not session content
```

§6 lists everything the Capture leaves out.

The Antigravity IDE and desktop app keep their data in `~/.gemini/antigravity/`; those conversations are encrypted and out of scope.

T3 Code runs agy itself (`agy acp`) with its own data root per provider instance. Each has the same layout as the CLI root:

```
~/.t3/userdata/providers/antigravity/<instance hash>/
  antigravity-acp/                         # an agy Store root: brain/, conversation_summaries.db, conversations/, …
  config/, usage-home/, GEMINI.md, …       # T3's provider settings — not session content
```

The agy Source enumerates the CLI root and every `<t3-root>/userdata/providers/antigravity/*/antigravity-acp` as one Source (§7). Conversation ids are UUIDs, so the roots never share an identity; a Capture's `nativePath` shows which root it came from.

A few brain folders have no `logs/` at all (artifact-only folders, or a conversation whose state lives only in `conversations/<id>.db`). They are not Sessions.

### `conversation_summaries.db`

Table `conversation_summaries`, keyed by `conversation_id`. Columns used: `workspace_uris` (JSON array of `file://` URIs — the working directory), `parent_conversation_id` (empty unless a subagent), `nesting_depth`, `agent_name` (subagent type), `title` (empty for CLI sessions), `last_modified_time` (`YYYY-MM-DD HH:MM:SS.ffffff+00:00`). Others: `preview`, `step_count`, `status`, `project_id` (`default-cli-project` unless `--project`), `last_user_input_time`, `app_data_dir`, and on 1.5.x `raw_summary` (protobuf blob) and `group_id`. The table also holds rows for IDE conversations whose transcripts are elsewhere, and an FTS index. On 1.1.x the table exists but is often empty.

The database runs in WAL mode while agy is active; the Adapter opens it read-only (`mode=ro`, falling back to `immutable=1` only while the WAL is idle).

## 2. Identity and growth

- **Native id**: the conversation id (a UUID), the brain folder name.
- **Resume**: `agy -r <id>` / `--continue` appends steps to the same `transcript_full.jsonl`. A resumed Session is one growing file; its Capture is superseded by Dialog coverage like other append-oriented Sources.
- **Removal**: `agy conversations compact` (idle ≥ 10 minutes, keeps backups) and `agy conversations clean` can remove sessions from the Store.
- **Subagents** are conversations of their own with their own brain folder (§5).

## 3. Step records

One JSON object per line. Common keys: `step_index`, `source` (`USER_EXPLICIT`, `MODEL`, `SYSTEM`), `type`, `status` (`DONE`, `ERROR`, `RUNNING`), `created_at` (UTC, RFC 3339). Model steps add `model`, token counts and optional `thinking`; errors carry `error`. File order is write order: `step_index` can be out of order or skip values, so the Adapter never sorts by it.

```json
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-07-01T17:00:00Z","content":"<USER_REQUEST>\nList the files.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-07-01T10:00:00-07:00.\n</ADDITIONAL_METADATA>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-07-01T17:00:01Z","model":"gemini-example","tool_calls":[{"name":"list_dir","args":{"DirectoryPath":"/workspace/example-app"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-07-01T17:00:02Z","content":"Created At: …\n{\"name\":\"package.json\", \"sizeBytes\":\"312\"}"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-07-01T17:00:03Z","model":"gemini-example","content":"The root holds `package.json`."}
```

Two generations of `type`:

| Generation | Types |
| --- | --- |
| 1.5.x | `USER_INPUT`, `PLANNER_RESPONSE`, `SYSTEM_MESSAGE`, `GENERIC` (every tool result) |
| 1.1.x, and older sessions on 1.5.x machines | typed results `VIEW_FILE`, `RUN_COMMAND`, `LIST_DIRECTORY`, `GREP_SEARCH`, `CODE_ACTION`, plus `CONVERSATION_HISTORY`, `CHECKPOINT`, `ERROR_MESSAGE`, `EPHEMERAL_MESSAGE` |

1.1.x `PLANNER_RESPONSE` steps carry no `model`. Tool names differ between generations (`view_file`, `write_to_file`, `list_dir` vs. `read_file`, `write_file`, `edit_file`).

## 4. Extraction

| Step | Projection |
| --- | --- |
| `USER_INPUT` | user Message: the text inside `<USER_REQUEST>` only. `<ADDITIONAL_METADATA>` (local time) and `<USER_SETTINGS_CHANGE>` (model switches) are harness text. Content without the envelope is kept whole, with a warning. |
| `PLANNER_RESPONSE` | assistant Message from `content` when non-empty; each `tool_calls` entry is one omitted Action; `thinking` is dropped. |
| model steps after a `PLANNER_RESPONSE` | the calls' results, paired in order; never Dialog. An `invoke_subagent` result names the child (§5). |
| `SYSTEM_MESSAGE` | harness event, except one sent by the Session's own parent: that is the parent's instruction, a user Message rendered `<parent>`. |
| `CHECKPOINT`, `CONVERSATION_HISTORY`, `EPHEMERAL_MESSAGE`, `ERROR_MESSAGE` | harness events, omitted. A `CHECKPOINT` is a context-compaction summary ("The earlier parts of this conversation have been truncated…"). |

`SYSTEM_MESSAGE` content wraps one queued message:

```
The following is a <SYSTEM_MESSAGE> not actually sent by the user. …

<SYSTEM_MESSAGE>
[Message] timestamp=2026-07-01T17:00:09Z sender=<conversation id | system | <id>/task-N> priority=MESSAGE_PRIORITY_HIGH content=<text>
</SYSTEM_MESSAGE>
```

- **Starting model**: the first `PLANNER_RESPONSE` `model`, else the model name a `<USER_SETTINGS_CHANGE>` block switched to (``The user changed setting `Model Selection` from None to Gemini Example Pro (High). …``).
- **Working directory**: the summaries row's first `file://` `workspace_uris` entry (percent-decoded), else the parent's `subagents/<id>.json` `workspaceUris`, else the first `run_command` `Cwd`, else the first `list_dir` `DirectoryPath` / `grep_search` `SearchPath`. Capture admission uses the same order.
- **File facts**: `edit_file`/`write_file`/`write_to_file` paths are `patchedFiles`; `read_file`/`view_file` paths are `referencedFiles`.
- **Title**: the row's `title` when non-empty (never on CLI rows so far).

## 5. Subagents

The parent's `invoke_subagent` call (`Prompt`, `Role`, `TypeName`) is answered by a result step naming the child:

```
Created the following subagent:
{
  "conversationId":  "<child id>",
  "logAbsoluteUri":  "file:///home/example/.gemini/antigravity-cli/brain/<child id>/.system_generated/logs/transcript.jsonl",
  "workspaceUris":  ["file:///tmp/agy-smoke"]
}
```

The parent's `subagents/<child id>.json` records the same link:

```json
{"conversationId":"<child id>","subagentDescriptor":{"typeName":"research","role":"Line Counter"},"state":"SUBAGENT_STATE_ALIVE","spawnStepIndex":10,"workspaceUris":["file:///tmp/agy-smoke"]}
```

`spawnStepIndex` is the result step's index. The child's summaries row carries `parent_conversation_id`, `nesting_depth` and `agent_name`. The child's first step is a `SYSTEM_MESSAGE` from the parent carrying the prompt; it reports back with a `send_message` tool call that reaches the parent as a later `SYSTEM_MESSAGE` (and as `messages/<id>.json` on both sides).

- **Parent References**: each `subagents/*.json`, with instructions from the `invoke_subagent` call answered at `spawnStepIndex` and the spawn time of that result step; plus any `invoke_subagent` result naming a child no file records.
- **Report**: the child's `send_message` call (`{"Recipient": "<parent id>", "Message": "notes.txt has 3 lines."}`) is its reply. Its `Message` becomes an assistant Message in the child at that point, as a Claude subagent's result appears, and is not counted as an omitted Action. The parent sees it only as a harness `SYSTEM_MESSAGE`, which stays omitted, so the report is not duplicated.
- **Child Parent fact**: the row's `parent_conversation_id`, else the parent's `subagents/<id>.json` (`spawnedBy` in the Capture), else an opening `SYSTEM_MESSAGE` sent by another conversation id (1.1.x stores without rows). Description is the descriptor `role`, type its `typeName` (else the row's `agent_name`), depth the row's `nesting_depth` (else 1).

## 6. Capture

The body is `transcript_full.jsonl`, verbatim. The sidecar's `nativeMeta` holds what Extract needs:

```json
{
  "summary": { "conversation_id": "…", "workspace_uris": "[\"file:///tmp/agy-smoke\"]", "raw_summary": { "base64": "…" }, … },
  "subagents": { "<child id>.json": { … } },
  "messages": { "<message id>.json": { … }, "read.json": { … } },
  "spawnedBy": { "conversationId": "<parent id>", "subagent": { … } }
}
```

`summary` is `null` without a row; `spawnedBy` is present only for a child. A metadata file that does not parse is kept as its text. The metadata revision (`nativeMetaMtimeMs`/`nativeMetaSize`) is per Session — the newest of the row's `last_modified_time` and the files' mtimes, and the projection's JSON size — so activity in one conversation never re-enumerates the others.

### Not captured

The Capture holds `transcript_full.jsonl`, the summaries row and the `subagents/` and `messages/` JSON, and nothing else. Everything below can exist in a Store and is not preserved. When agy removes a conversation (§2), it is gone from the Archive too.

In `brain/<id>/`:

| Path | What it holds | Why it is left out |
| --- | --- | --- |
| top-level files (`task.md`, `implementation_plan.md`, `walkthrough.md`, other `*.md`, and their `*.metadata.json` / `*.resolved*` versions) | the agent's own working files: plans, task lists, walkthroughs | agent-written files stay out of the Capture for now; the transcript records the tool calls that wrote them. None of the fixtures studied had any. |
| `scratch/` | a scratch directory the agent may write to | as above. Present in 1.5.28 brain folders, CLI and T3-run alike; empty in every fixture. |
| `.user_uploaded/` | files the user attached to a prompt | as above. Same placement as `scratch/`; empty in every fixture. |
| `.git/`, `.gitignore` | on some 1.1.x folders, a small repository versioning the folder itself; its commits hold `.system_generated/logs/` and `messages/`, and its `.gitignore` excludes `*.db`, `.system_generated/tasks/`, `.system_generated/terminals/`, `.tempmediaStorage/`, `browser/` | agy's own history of the files above, not a project repository |
| `.system_generated/steps/<n>/output.txt` | the full output of tool step `n` | `transcript_full.jsonl` has the same output as that step's `content`. One exception: an output over about 10 KB appears there only as its first part plus a note (`The tool's output was truncated due to being too long. You can find the full output in a file at file://…/steps/<n>/output.txt`). The rest of such outputs is lost. Tool output is never Dialog, so no Message changes. |
| `.system_generated/logs/transcript.jsonl` | the same steps with long contents replaced by `<truncated N bytes>` | a shorter copy of the Capture body |
| `.system_generated/logs/chunks/transcript{,_full}/` | the same lines as the two transcripts, split into chunks | duplicates |
| `.system_generated/messages/undelivered/` | queued messages not yet delivered | only `messages/*.json` files are captured; every fixture copy was empty |
| `.system_generated/tasks/task-<n>.log` | output of a background command (1.1.x) | the transcript records the command and the results it read |

In the Store root:

| Path | What it holds | Why it is left out |
| --- | --- | --- |
| `conversations/<id>.db` (`-wal`, `-shm`) | SQLite + protobuf working state for one conversation | binary agent state; the transcript is the readable record |
| `conversation_summaries.db` `raw_summary` and 1.1.x `trajectory_metadata_blob` | protobuf summaries | `raw_summary` is kept as base64 inside the row. The 1.1.x blob's workspace is deliberately not decoded, so a 1.1.x Session with no summaries row and no tool call naming a directory has no working directory. |
| `conversation_summaries.db` rows of other conversations, its FTS index, `-wal` / `-shm` | the shared index | only the Session's own row is captured |
| `implicit/*.pb`, `annotations/<id>.pbtxt`, `jetbox_summaries_proto.pb`, `jetski_state.pbtxt` | protobuf state and caches | not session content |
| `knowledge/`, `history.jsonl`, `scratch/` | CLI-wide state outside any conversation (seen in some root listings; contents not studied) | not tied to a Session |
| `settings.json`, `mcp/`, `installation_id`, `antigravity-oauth-token`, `presence`, `persistent_terminals`, `daemon`, `bin/`, `builtin/`, `updater/`, `last_check.timestamp` | settings, credentials, runtime and install state | not session content; the token is a credential and is never read |
| `cache/`, `log/`, `cli.log`, `crashes/` | caches and logs | not session content |

In a T3 provider instance, everything outside `antigravity-acp/` (§1) is T3's provider configuration and is not read.

## 7. Conversations run by T3 Code

A T3-run conversation is an ordinary agy Session in a T3 provider root (§1). Two things differ.

**The T3 link.** T3 records no `provider_session_runtime` row for antigravity. The T3 Thread's root provider thread (`orchestration_v2_projection_provider_threads`, no `owner_node_id`) carries the agy conversation id in its payload:

```json
{"driver": "antigravity", "nativeThreadRef": {"driver": "antigravity", "nativeId": "00000000-0000-4000-8000-000000000001", "strength": "strong"}}
```

A strong UUID `nativeId` with `driver: "antigravity"` links the Thread to agy Session `00000000-…-000000000001`, as `claudeAgent` and `codex` refs link Claude and Codex Sessions. A Thread that switched providers has one root provider thread per provider; its identities are ambiguous and it links to none of them.

**Injected text.** T3 sends agy the user's message wrapped in its own harness text, so the `<USER_REQUEST>` of a T3-run `USER_INPUT` holds more than the user typed. Today it looks like this, and the wording changes with T3 releases:

```
<USER_REQUEST>
<t3_code_instructions>
…T3's harness instructions…
</t3_code_instructions>

<user_request>
Which test covers [quote-1]?

<assistant_citations>…quoted earlier replies, as JSON…</assistant_citations>
</user_request><runtime_info>…T3's runtime notes…</runtime_info>
</USER_REQUEST>
```

T3 keeps the exact message in its own record (`orchestration_v2_projection_messages.payload_json` → `text`, e.g. `Which test covers [the parser](t3-citation://…)?`). Extract does not parse the wrapper: the agy Session keeps the `<USER_REQUEST>` text whole. When the T3 link resolves, readers of the Session's Dialog get the T3 Thread's user messages in place of the agy ones, paired by order when both sides hold the same number of user messages, else by exact text (a T3 message pairs with the next agy user message containing it). A T3-run Session without a resolved link — its Thread not captured yet, or ambiguous — shows the `<USER_REQUEST>` text unchanged. Notices T3 itself sends as user turns (for example a finished delegated task) appear on both sides and stay user Messages.
