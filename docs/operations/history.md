---
description: The past-session index behind search and resume, and the idle reaper for agents started from the phone. Settings, what is indexed, and how to delete the index.
sidebar:
  order: 5
sources:
  - crates/bridge/src/config.rs
  - crates/bridge/src/history/mod.rs
  - crates/session_index/src/lib.rs
  - crates/bridge/src/spawn/end/reap.rs
---

# History index and idle agents

The bridge keeps a search index over past Claude Code and Codex sessions,
so the phone can find one, read it and start it again
([Past sessions](../app/history.md)). It can also end agents the phone
started once they have sat idle for a while. Both are set in the bridge's
`config.toml`; restart the bridge after a change
(`systemctl --user restart passporter-bridge`).

## `[history]`

On by default; every key is optional.

```toml
[history]
# enabled = true                    # false: no index, no search, no resume
# index = "/home/you/.local/state/passporter/history.sqlite"  # default: history.sqlite in state_dir
# reindex_secs = 300                # how often transcripts are re-indexed, 30 to 86400
# resume = true                     # the phone may resume a past session (also needs [spawn])
# resume_outside_projects = false   # true also resumes sessions whose folder is not a [spawn] project
```

- **What is indexed.** The user and assistant messages of every main
  session under `claude_projects_dir` (`~/.claude/projects`) and
  `codex_sessions_dir` (`~/.codex/sessions`), however old, up to 8 KiB of
  each message. Tool output,
  Claude's subagent files and files written in the last minute are not
  (the last are picked up by a later sync). Only sessions with a UUID id
  are indexed.
- **What is not.** `~/.codex/archived_sessions` (sessions you archived in
  Codex) is never read, nor anything else under `~/.codex`. To make an
  archived session searchable, move its rollout back under `sessions/`.
- **When.** Shortly after the bridge starts, then every `reindex_secs`, in
  batches so searches never wait long. Only files that changed (by size and
  modification time) are read again, and rows of deleted transcripts are
  dropped. A search never reads the transcripts; until the first sync
  finishes, the phone says it is still indexing.
- **Resume.** `resume = false` keeps search and the read-only view; a
  Resume tap is then refused (the phone says it is turned off). A resumed session starts in the folder it ran in, which must
  be a `[spawn]` project (a configured one, or a repository directly in
  `projects_root`); `resume_outside_projects = true` lifts that, for a
  folder that still exists as a real directory.

`passporter doctor` reports the index: its path, size, when a sync last
wrote it, and whether this build's SQLite has full-text search (FTS5).

## Deleting the index

The index is a cache. It holds a copy of your sessions' message text, in a
`0600` file in the `0700` state directory, and nothing in it is the only
copy of anything. You can delete it at any time:

```sh
systemctl --user stop passporter-bridge
rm -f ~/.local/state/passporter/history.sqlite{,-wal,-shm}
systemctl --user start passporter-bridge
```

The bridge builds it again from the transcripts on start (a large history
takes a few minutes; search says it is indexing meanwhile). It also rebuilds
it by itself when the file is corrupt or was written by another version of
the index or the transcript parser, for instance after an upgrade.

It only ever deletes its own index: a file at the `index` path that is not
one (say, a typo that points it at another file) is left as it is, and
the bridge logs why and runs with history off. The same goes for an index
damaged so badly that its header no longer shows it is one; delete that
file by hand as above.

To keep no index at all, set `enabled = false` under `[history]`, restart,
and delete the file as above. If the bridge cannot open the index (a
read-only or full disk, say), it logs why and runs on with search and
resume off.

## Ending idle agents: `[spawn] reap_after_secs`

```toml
[spawn]
# ...
reap_after_secs = 86400   # end an agent started from the phone after a day idle; 300 to 2592000
```

Off by default. Once a minute the bridge looks at the agents it started
(from the phone's **+**, or a resume) and ends those that have been idle or
done, with nothing pending, for longer than `reap_after_secs`, by closing
their tab. It uses the same checks as the phone's **End**: only an agent
named `pp-…` by the bridge, in the `[spawn]` workspace, alone in its tab;
never an agent that started a turn since it was picked, and never one in a
tab you split. Each end is in the audit log as `"kind": "reap"`. Your own
agents are never touched.
