---
status: accepted
---
# Supersede by Dialog coverage, not byte size

Append-oriented file Sources (Claude, Codex, Pi) used a one-way byte rule: a native payload smaller than its Capture never replaced it, because vendors prune and rewind session files and Captures are the only source of truth ([ADR-0001](0001-capture-files-are-the-only-source-of-truth.md)). In September 2026 Codex rewrote existing rollout files into a leaner format — per-event records such as `user_message`, `agent_message`, and `exec_command_end` became `item_completed`, `session_meta` and `turn_context` slimmed down — while keeping the same `response_item` Messages and the same first and last timestamps. Every rewritten file was smaller, so every one was refused. On the Bundle path a refusal counts as a failed Session so a stateless remote resends it, which held the laptop's Codex Bookmark in place: roughly a hundred failures a night and exports that grew from seven Sessions to more than seven hundred. Byte size had stopped saying which body holds more of the conversation.

We therefore settle a changed append-oriented body by the Dialog its Adapter parses out of both bodies, and never by bytes:

- **Covers** — the existing Capture's Messages form an ordered prefix of the incoming body's, and the incoming span ends at the same moment or later: supersede, whatever the size.
- **Truncated** — the incoming Messages are a strict prefix of the Capture's, or the Messages match but the incoming span ends earlier: refuse and keep the Capture. The sidecar durably records the refused native revision (`refusedRevision`: path, mtime, size and, for multi-file units, the segment list). A later pull that meets the same revision treats it as unchanged, so the Bookmark advances and the run succeeds; the refusal is reported, never counted as a failure. A native file that changes again is settled afresh.
- **Diverged** — anything else: the Messages no longer line up. The old body is kept as a **Prior Revision** and the incoming body becomes the Capture. The run reports it without failing.

A **Cut** is a change that removes Dialog the Archive already holds. Truncated is the cut at the end. A Diverged revision is often a cut too: in late 2026 Codex rewrote legacy subagent rollouts to a bounded context — the suffix after the newest compaction, every record restamped to the Session's start — and dropped rolled-back turns from rewritten files. Retaining the old body is not enough if the Transcript only shows the current Capture. Extract therefore joins the retained Prior Revisions of a Session with its Capture, earliest first, so nothing the Archive held disappears from the Transcript:

- Only earlier states of the Capture's own native file are joined. A Prior Revision from another native file that shares the Session id — a copy of a seeded Session that continued in another project folder — is a separate conversation: it stays on disk as evidence but is never joined. A file keeps its identity when it gains `.zst`, and a Codex rollout keeps it when it moves between `sessions/` and `archived_sessions/`; a rollout group is the same file while any segment is shared.
- A subagent's older body is gated against its parent like the current body. Codex recognises replayed parent Dialog by response ids, and a rewritten parent may hold those ids only in its own Prior Revisions, so the gate uses the parent's every retained body. As a backstop, the join never restores a Message the parent's bodies hold unless the child's current body holds it too.

- Messages are aligned in order by role, kind and text, never by timestamp, because a rewrite may restamp them. An aligned Message keeps the older copy, with its original timestamp and actions.
- Older Messages the newer body lacks stay in place: before the newer body's next aligned Message, or before its new tail.
- An older Message the Adapter marks as withdrawn is dropped instead. Codex marks the turns a recorded `thread_rolled_back` undid, so turns a rollback removed stay out once Codex drops them. Uncut files still show rolled-back turns as today.
- When the newer body adds Messages after older ones it lacked without a rollback explaining the loss — a cut Session that was resumed — a **History Join** marks the first new Message. Views render it as a harness navigation line, `<history-join note="…" />`, never as a user or assistant Message, and Digests do not see it.

The join is computed during Extract from durable Archive inputs only. No merged body is ever written; Captures and Prior Revisions stay verbatim, and `rebuild` repairs Sessions that already hold Prior Revisions without their native files. Adapters that do not compare Dialog (logical SQLite Sources), hosted Sessions and Sessions with Branches keep the current Capture alone.

A Message's identity for the coverage check is its role, timestamp, and text. Text is included so that a rewrite which keeps the timestamps but removes or redacts content is treated as Diverged, which preserves the old body, rather than as Covers, which would replace it. The span end is the later of the last Message timestamp and the Conversation's last recorded activity, so trailing tool activity that was cut away also counts as truncation.

The Dialog view is an Adapter method (`body_dialog`) that reads one body without Archive context: no parent resolution and no child gating. Codex's view therefore includes guardian Sessions and Messages replayed from a parent, so both bodies of one Session are compared on the same terms. A body that fails to decompress or yields no Dialog view is an error for that Session: the staged payload is discarded, the Capture stays, and the Session counts as failed. There is no fallback to size.

A Prior Revision lives next to its Capture, at `<native-id>.revisions/<captured-at-ms>.<ext>.zst`, with its original Provenance sidecar stored verbatim as `<captured-at-ms>.revision.json`. The body is hard-linked before the new body is renamed over the Capture, so the current Capture is never missing during the commit. The `.revision.json` suffix keeps revisions out of every sidecar walk: Enumerate, rebuild, and Capture lookup see only current Captures.

Logical SQLite Sources (Cursor and T3) keep their revision-first order: a lower logical revision is refused and a newer one supersedes even when it is smaller. Their Capture is a projection of database rows at a logical revision the Store itself orders, and a newer revision may legitimately hold less after a native revert or deletion. Dialog comparison would refuse those legitimate states. For T3 it would also be the wrong unit, because an Orchestrator Thread extracts to Orchestrator facts rather than a Conversation. T3 instead compares rows, and keeps a body whose content would be lost ([ADR](2026-10-08-t3-orchestration-v2-authority.md)).

## Considered Options

- **Keep the byte rule and allowlist the Codex migration** — rejected: it would fix this migration only, and the next format change by any vendor would fail the same way.
- **Compare role and timestamp only** — rejected: a rewrite that redacts text while keeping timestamps would be treated as Covers and replace the richer body.
- **Refuse on divergence** — rejected: a real divergence, such as Codex dropping Messages from the middle of a compacted thread, would fail every run forever with no way to accept the vendor's current state.
- **Accept divergence without keeping the old body** — rejected: it loses exactly the evidence ADR-0001 exists to protect.
- **Keep refusals as failures** — rejected: a vendor cut is permanent, so the Bookmark never advanced and stateless Hosts resent the same files forever.
- **Write a merged body as the Capture** — rejected: Captures must stay verbatim native evidence, and a merged body could not be rebuilt deterministically from durable inputs.
- **Join by timestamp** — rejected: Codex restamps the surviving records of a bounded subagent rewrite.
- **Store revisions in a separate top-level tree** — rejected: a revision belongs with its Capture, and the `.revision.json` suffix already keeps it out of every Capture walk.

## Consequences

- A changed append-oriented Session costs two streamed Extract passes during Capture settlement: one of the Capture and one of the staged body.
- A refused revision is recorded rather than failed. Counting refusals as failures held Bookmarks forever on files the vendor had already shortened for good and made stateless Hosts resend them on every run; the record breaks that loop on local pulls and Bundle ingest alike. A Bundle Session refused because of a lower logical revision (Cursor, T3) still fails, so a stateless Host resends it.
- Pull output reports `revised` and `refused` counts for each Source. `revised` is included in `changed`; `refused` is reported separately and is not a failure.
- Retained Prior Revisions are durable preserved evidence and Extract inputs: every Extract of a Session — pull, Bundle ingest and `rebuild` — reads them. T3 is the exception: its extraction reads them only for purged and imported Threads. A Session with Prior Revisions costs one extra Extract per revision.
- Greedy in-order alignment cannot tell a reworded Message from a removed one; both versions stay in the Transcript.
- A body already retained byte for byte (decoded) is never retained again, so copies that alternate as the elected Native Copy add at most one Prior Revision per distinct body. Existing duplicates stay on disk.
- Cross-Host Projection election still prefers the larger body for append-oriented Sources. It chooses between Hosts and not between revisions of one Capture, so it is unchanged.

Contract: [SPEC](../../SPEC.md) (Ingest, Bundle, Resilience).
