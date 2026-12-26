# Archive configuration

[Back to README](../README.md)

Configuration lives in `<archive>/config.toml`. A local Pull needs no file: without configured Hosts, the CLI uses the current machine's hostname and default Store locations.

## Local and SSH Hosts

```toml
[[host]]
name = "local"

[[host]]
name = "remote"
ssh = "archive-example"
remote-bin = ".local/bin/agent-sessions"
unreachable-grace = "30d"

[pull]
unreachable-grace = "7d"
```

`archive-example` is a placeholder SSH alias. Configure authentication with your normal SSH setup. Omitting `ssh` means the Host is local. `name` is a durable Provenance and Bookmark key; keep it stable once collection starts.

The collector deploys a binary to compatible same-platform SSH Hosts when needed. Different-platform Hosts require their own matching release; see [installation](installation.md#upgrades-and-ssh-hosts).

An SSH Host that cannot be reached is skipped within its effective grace period; once overdue, it makes the Pull fail. Authentication and host-key errors are failures, not unreachable-host grace cases. Durations accept an integer followed by `ms`, `s`, `m`, `h` or `d`. `host-pulls.json` preserves fleet health history across index rebuilds.

Per-Host Store overrides are `claude-root`, `codex-root`, `pi-root`, `cursor-root`, `agy-root`, `t3-root` and `chatgpt-root`. `agy-root` names the Antigravity CLI base (default `~/.gemini/antigravity-cli`), containing `brain/` and `conversation_summaries.db`. The agy Source also reads every `userdata/providers/antigravity/*/antigravity-acp` root under the Host's T3 base (`t3-root`, default `~/.t3`), where T3 Code keeps the conversations it runs through `agy acp`. With no configuration, a pull therefore collects both `~/.gemini/antigravity-cli` and `~/.t3/userdata/providers/antigravity/*/antigravity-acp`; a remote agy export is passed `t3-root` too when it is set. `cursor-root` names the database file; `t3-root` names the base containing `userdata/statev2.sqlite`. Configured local Hosts use these fields rather than the synthesized-localhost CLI root overrides.

### Keep repository lookups off a volume

Pull starts Git in each Session's recorded working directory to find its repository. On macOS, doing that on an external drive can open a permission prompt, which an unattended run cannot answer and which can hold up other programs using the drive. List the prefixes to leave alone on that Host:

```toml
[[host]]
name = "local"
skip-repository-lookup-under = ["/Volumes"]
```

Entries are absolute paths, matched by whole components; `~` and globs are not supported. Write the real location, not a symlink to it. `/Volumes` covers every mounted drive on macOS. Paths that only lead under a prefix, through a symlink or a worktree of a repository stored there, are skipped too.

Skipped Sessions are still collected. They keep their earlier placement, or use a T3 Link, a Name Table entry or their path. The Pull report counts skipped paths per Host, and a skip does not change the exit code. SSH Hosts take the same setting, with paths as they are on that Host. An older remote binary is upgraded first; if it cannot be, that Host fails with a message naming this setting, and nothing is looked up there.

The setting covers repository lookups only. Store roots, the Archive, `[views] output`, templates, Name Table files and the Digest tokenizer are read wherever you configure them. If Git's own global configuration includes a file on the drive, Git still reads it.

## Workdays and Views

```toml
[views]
timezone = "UTC"
day-start = "04:00"
unit = "session-day"
```

Without overrides, Workdays use the collector's local timezone and begin at midnight; Views use whole Sessions. A user turn owns its Workday, including assistant replies that cross the boundary. `activity --day` uses the same clock.

By default, Markdown is written under the Archive's `views/` directory. Optional `output`, `template`, `index-template` and `layout` settings control presentation. After changing View settings, run `render`; collecting native records again is unnecessary. Keep output directories outside native Store roots and durable Archive input directories.

Kind rules classify Sessions for output, loose placement or omission. An omitted View still has its Capture. Capture exclusions below instead control admission into the index. See the [View Kind contract](../SPEC.md#view-kind-configuration).

## Capture exclusions

For example, exclude recorded working directories inside a disposable sandbox:

```toml
[pull]
exclude-paths = ["**/disposable-sandbox/**"]
```

Merge this into any existing `[pull]` table. Patterns match the Session's recorded working path, or its native project directory when absent, using the same glob rules as Kind paths. The collector forwards exclusions to SSH Hosts. Standalone Export accepts repeated `--exclude-path` arguments.

Excluded copies do not participate in same-Host native-copy election or contribute Bookmarks. Eligible copies sharing a Source/native ID elect the lexicographically first absolute native path before Bookmark filtering. This prevents unchanged copies from alternating; independent conversations need distinct native IDs.

A policy change rebuilds the derived index on the next Pull. Existing Captures, Prior Revisions and Digests stay on disk. Removing the exclusion restores archived evidence; run Render to reconcile View files. A `pull --full-source SOURCE` can recover old-mtime records on stateless SSH Hosts. This policy neither deletes evidence nor regenerates Digests.

## Names, templates and integrations

Name Tables map recorded Projects, Hosts and Sources to display names, and `host-machine-ids` maps a Host name to the Machine id used in `session-t3-thread`; they do not change native identities. Sources already have built-in display names (`agy` is Antigravity, `t3` is T3 Code, `claude` is Claude Code, and so on); `[views.source-names]` only overrides them. `name-tables` can load generated mappings from files alongside inline configuration. See [specification](../SPEC.md) for the full rendering contract.

Optional [Session Lead feeds](session-lead-feed.md) attach agent leadership and requester references without changing Message roles. [ChatGPT imports](chatgpt.md) and [Digests](digests.md) have separate setup requirements.
