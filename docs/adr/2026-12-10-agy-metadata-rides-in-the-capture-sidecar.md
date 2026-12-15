# Antigravity metadata rides in the Capture sidecar with a per-Session revision

Status: accepted

An Antigravity CLI conversation is spread across its transcript (`brain/<id>/.system_generated/logs/transcript_full.jsonl`), small JSON files beside it (`subagents/*.json`, `messages/*.json`), and one row of the shared `conversation_summaries.db`. Extract needs the row (working directory, parent, subagent type) and the subagent files (parent-side links), and must never read the Store.

The Capture body stays the transcript, verbatim, so supersede, Dialog-coverage settlement and growth work exactly as for other append-oriented file Sources. The rest is preserved as the sidecar's `nativeMeta` projection — the precedent set by Claude subagent `meta.json` and the Codex title catalog — rather than as an aggregate body: mixing JSON documents into the JSONL body would make it no longer the native file, and the metadata is small.

The metadata revision (`nativeMetaMtimeMs`, `nativeMetaSize`) is derived per Session: the newest of the row's own `last_modified_time` and the metadata files' mtimes, and the byte size of the projection. The database file's mtime is not used. agy rewrites that file on every step of any conversation, so a file-level revision would re-enumerate, and on stateless remotes re-export, every Session of a Host whenever one conversation was active. Local Archives also compare the recorded projection itself, so a change that does not move the revision is still seen.

## Consequences

- A conversation whose row changes without new steps (a status flip) refreshes only its sidecar and re-extracts; its body is untouched.
- On a stateless remote, a row change that keeps the same `last_modified_time` is not re-exported until the next transcript change or a `--full-source agy` pull. The fields Extract uses are written when the conversation is created.
- 1.1.x stores often have no rows; Extract then relies on transcript evidence and the parent's `subagents/*.json`, which the sidecar also carries.
