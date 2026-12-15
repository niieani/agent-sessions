# Orchestrator user words replace wrapped provider text at read time

Status: accepted

T3 Code hands `agy acp` the user's message inside its own harness text: an instructions block, the message itself, then runtime notes, all inside agy's `<USER_REQUEST>`. The wording and tags are T3's and change with T3 releases. T3 also keeps the user's exact message in its v2 message record, which the T3 Capture already preserves.

We read the user's words from that record instead of parsing the wrapper. For a Session of a wrapped Source (today only agy) whose Orchestrator Link resolved, `Db::messages` replaces the provider's user Dialog with the Thread's user messages. Turns pair by order when both sides hold the same number of user messages; otherwise each Thread message pairs with the next provider user message that contains it verbatim. Unpaired provider messages stay as extracted. A Session without a resolved Link keeps its `<USER_REQUEST>` text whole.

Considered and rejected: stripping T3's tags in the agy Adapter. It would bind Extract to another product's prompt wording, silently keep new harness text as user words when that wording changes, and cannot recover what T3 rewrote (citation and thread links appear differently in the two records).

## Consequences

- The substitution is a read-time Augmentation, derived from the database's resolved Links and Orchestrator projections. Captures, extracted Messages and `orchestrator_fidelity_reports` keep the provider's own text; Render, Digest and activity queries see the user's words.
- A T3-run Session reads differently before and after its Thread is captured. Linking is deterministic from Archive content, so rebuild and Views converge.
- A Thread that switched provider Session links each Session for its recorded runs, and each pairs only with the Thread's user messages from those runs ([T3 ADR, amended 2026-12-12](./2026-10-08-t3-orchestration-v2-authority.md)). A Thread that stays ambiguous (overlapping or unrecorded run ranges) links to nothing, so its agy Sessions keep the wrapper text.
- Claude Code and Codex Sessions are not substituted: T3 does not wrap their user text.
