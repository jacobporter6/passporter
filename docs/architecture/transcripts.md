---
description: How an agent's thread is built from its Claude Code or Codex session file. Finding the file, following it as it grows, normalizing records into thread items, and treating every byte as untrusted.
sidebar:
  order: 5
sources:
  - crates/transcripts/src/lib.rs
  - crates/transcripts/src/adapter.rs
  - crates/transcripts/src/items.rs
  - crates/transcripts/src/claude/mod.rs
  - crates/transcripts/src/claude/folder.rs
  - crates/transcripts/src/codex/mod.rs
  - crates/transcripts/src/codex/locate.rs
  - crates/transcripts/src/thread/mod.rs
  - crates/transcripts/src/tail.rs
  - crates/bridge/src/threads.rs
---

# Transcripts

What an agent said and did comes from its session transcript, not its
screen. `crates/transcripts` turns those files into the thread the phone
shows ([design §4](../design.md#4-data-sources-on-the-dev-machine)).

## One module per agent kind

Each agent kind that writes transcripts has one module: `claude/` and
`codex/`. Each holds a type implementing `AgentAdapter`, which says where
the kind's files live (`root`), how to find a live agent's file (`live`,
a throttled `LiveLookup`) and how to parse its lines (`thread`).
`Adapters` is the single list of the kinds that have transcripts. The
bridge builds it once from its config, with `Adapters::builtin`, and
dispatches through it; it never matches on the kind. An agent whose kind has
no adapter (opencode, pi, …) simply has no thread.

Two kinds of dispatch, on purpose:

- **A trait object at the boundary.** The bridge keeps one adapter and one
  stateful lookup per live agent, and its tests register adapters over
  temporary directories.
- **A crate-internal enum for parsing.** Each kind's parser runs per line
  and builds items through the neutral thread core; a `Parser` enum matched
  once per line keeps per-kind state (Claude's scope, Codex's cwd and turn
  ids) out of the shared `Thread`.

Everything else (the tailer, the thread store, turns, running tool calls,
cursors, rendering and diffs) is kind-neutral.

Adding a kind is a short checklist, on `AgentAdapter` in
`crates/transcripts/src/adapter.rs`: a `protocol::AgentKind` variant and a
`SpawnKind` (history search, the read-only view and resume cover spawnable
kinds only: the bridge does not index transcripts of any other kind), a `transcripts/src/<kind>/` module with its `Parser` arm and its
`Adapters::builtin` line, a `bridge/src/agents/<kind>.rs` profile, and a
config root key if the kind needs one (a `Config` field plus its line in
the overrides of `Settings::from_config`).

```mermaid
flowchart TB
  agent["herdr agent<br/>kind · cwd · session id?"] --> locate{"Locate"}
  locate -- "Claude, session id" --> cl["~/.claude/projects/<br/>CWD-SLUG/SESSION.jsonl"]
  locate -- "Claude, no session id" --> folder["Folder match<br/>newest session in that cwd<br/>(marked inferred)"]
  locate -- "Codex" --> cx["~/.codex/sessions/YYYY/MM/DD/<br/>rollout-START-SESSION.jsonl"]
  cl --> tail["Tailer<br/>complete lines only<br/>survives truncation"]
  folder --> tail
  cx --> tail
  tail --> norm["Normalize<br/>messages · tool calls<br/>results · diffs · turns"]
  norm --> page["ThreadPage by cursor<br/>GET /v1/agents/:id/thread"]
```

## Finding the file

The bridge locates by the agent's own cwd (from its hooks or herdr's
detection), falling back to the pane's foreground cwd only when there is
none. That order is deliberate: the agent's cwd names the folder its
transcript is filed under, while a subshell or tool the agent runs can move
the foreground cwd elsewhere.

- **Claude Code** appends each session to
  `~/.claude/projects/<cwd-slug>/<session>.jsonl`. herdr reports the session
  id when Claude's hooks are on.
- **Without a session id** (hooks off, as in the swarm), the bridge matches
  by folder: the most recently written session in that cwd's project
  directory, recent and started since the agent appeared. The match is kept
  while it lives, so it never flips between two agents in the same folder,
  and is replaced only when a newer file appears and the old one goes quiet
  (`/clear`, a restart in the pane). The thread says *inferred*.
- **Codex** writes `~/.codex/sessions/YYYY/MM/DD/rollout-<start>-<session>.jsonl`,
  found by session id, else by cwd. Nothing else under `~/.codex` is read: it
  holds credentials.
- **An agent a resume started** (`POST /v1/history/resume`) that herdr
  reports without a session id is looked up by the session it resumed
  where the adapter can (`LiveWant::resumed`): `codex resume` goes on in
  the original rollout, started long before the agent, so a folder match
  would never take it; that rollout is searched for at any age. Claude is
  still matched by folder, which finds a resumed transcript too since it is
  written after the agent starts. The bridge knows the session by the
  agent's herdr name, only while the process that started it runs.

TL;DRs, headlines, status lines and suggestions are made only when herdr
reports the session id, never from a transcript guessed by folder.

## Following and normalizing

- A **tailer** follows the file as it grows, one complete line at a time,
  and survives truncation and replacement with bounded memory.
- Records become protocol `ThreadItem`s: user and assistant messages, tool
  calls with their results, and diffs from file edits (Codex: `apply_patch`),
  segmented into turns.
- The phone pages through them by cursor; when a transcript is replaced the
  **epoch** changes and the phone refetches from the start.
- On the bridge, one reader per open agent (at most 16) is polled every
  second, and changes are pushed to the phone as `thread_items`. A reader
  not requested for 15 minutes (`protocol::THREAD_READER_IDLE`) is
  dropped and its changes no longer pushed, so the open thread fetches
  itself again every 5 minutes (`THREAD_FOLLOW_EVERY`), an empty page
  when it is up to date.

## Past sessions

The same adapters list and describe sessions that are over, for the
history index (`crates/session_index`) and for resume:

- `session_files` lists every main session file under the adapter's root,
  however old, by `lstat` only: Claude's subagent files are left out, and
  for Codex only `~/.codex/sessions` is listed (never `archived_sessions`).
- `describe` reads the start of one file for its session id, the folder it
  ran in and when it started. A file whose id is not a UUID is no session.
- `each_item` streams one file's user and assistant messages, with the
  cursor each has in a fresh reader, so a search hit opens at its message.
- `resume_args` is the command line that starts a session again
  (`--resume <id>`, `resume <id>`), built only from a `ResumableId`, a
  lowercase hyphenated UUID that cannot read as a flag.
- `owns` says whether a path is a regular file (not a symlink) whose
  canonical path lies under the adapter's root. The bridge opens a path the
  index returns only if its adapter owns it.

## Untrusted and undocumented

Transcripts are agent output and may carry prompt injection; their format is
undocumented and changes between releases. So reading never fails on
content: unknown record types and fields, odd shapes and invalid JSON are
skipped and counted, never fatal. Only I/O and caller mistakes are errors.
Rendered strings are size-capped and stay untrusted text for the phone to
render as text.

The parsing is tested against fixtures drawn from real sessions and, opt-in,
against a scrubbed corpus of real transcripts ([Transcript corpus](../corpus.md)).
