---
description: Searching past Claude Code and Codex sessions from the phone, reading one read-only, and starting it again in a new tab.
sidebar:
  order: 9
sources:
  - crates/web/src/history/mod.rs
  - crates/web/src/history/search.rs
  - crates/web/src/history/view.rs
  - crates/web/src/history/resume.rs
  - crates/web/src/find/mod.rs
  - crates/bridge/src/history/mod.rs
  - crates/bridge/src/spawn/resume.rs
---

# Past sessions

The magnifier on the triage screen searches every past Claude Code and
Codex session on the dev machine, including ones that never ran in herdr.
A hit opens the session read-only, at its latest message, with
[Find](summaries.md#finding-in-a-chat) ready on your words, and **Resume**
starts it again in a new tab.

## Searching

1. Tap the magnifier beside the triage segments.
2. Type a few words. A pause in typing searches; the last word also
   matches as a prefix (`deplo` finds *deploy*).
3. Each hit shows the agent kind, the project (the name of the folder the
   session ran in), how long ago it was written, and the best matching
   line with the words marked. One hit per session: those with your
   words side by side, in order, come first, then those with them
   anywhere in one message; the most recent first within each.

Search covers what you and the agent wrote, not tool output. Words are
matched as words: quotes, `AND`, `*` and the like are just text. Right
after the bridge starts it may still be indexing; the page says so, and
older sessions show up once it is done
([History index](../operations/history.md)).

## Reading a session

A tap on a hit opens the session at its latest message, as an agent's
thread opens. The find bar at the foot of the page already holds the words
you searched for and says how many messages hold them; tap **↑** (or
Enter) to go to the newest match, and again for older ones. The page does
not move until you tap. Scroll up to read further back (**Show earlier**);
**From the start** jumps to the first message. The magnifier in the header
opens and closes the find bar. The view is read-only: no reply bar, no
TL;DR, and it never follows the file live. Like every thread, its text is
shown as text and never runs anything.

## Resuming

**Resume** (on the view, or on a hit) starts the session again: a new tab
in the bridge's spawn workspace, in the folder the session ran in, with the
agent started on that session (`claude --resume <id>`, `codex resume
<id>`). The phone opens the new agent once it is listed.

- It needs `[spawn]` on the bridge, and that kind among its `kinds`.
- The session's folder must be one of the bridge's projects (unless the
  bridge allows otherwise); a session from elsewhere is refused.
- A session an agent in herdr is running already is not started twice:
  the phone says so and links to that agent. The bridge knows an agent's
  session when herdr reports it, when the bridge matched the agent's
  transcript by its folder, or when a resume started it; a `--resume` run
  outside herdr is not seen.
- The phone sends only which session; the bridge decides the folder and
  the command. Resumes count toward the same 6-per-10-minutes limit as new
  agents, and each is in the audit log with its session id.
- A resume that gets no answer can be tapped again: it repeats the same
  request and never starts a second agent.

An agent started by Resume is one the phone started, so it can be ended
from the phone too ([New agents › Ending](new-agents.md#ending-an-agent)).
