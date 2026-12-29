---
description: Starting a Claude Code or Codex agent from the phone, in a project folder the bridge allowlists, with an optional first prompt, and ending it again.
sidebar:
  order: 7
sources:
  - crates/web/src/spawn/mod.rs
  - crates/web/src/agent/end.rs
  - crates/bridge/src/spawn/end/mod.rs
  - crates/bridge/src/spawn/mod.rs
  - crates/bridge/src/spawn/projects.rs
  - crates/bridge/src/attachments/mod.rs
  - crates/bridge/src/config.rs
---

# New agents

The `+` beside the triage segments starts a new agent, but only in project
folders the bridge lists: ones named in its config, and the git
repositories in its projects folder (say, `~/git`). It is off until the
bridge config has a `[spawn]` table.

## Using it

1. Tap `+`. A sheet lists the projects the bridge offers, by name, the
   most recently worked on first ([worktrees](#worktrees) are under their
   project).
2. Pick a project and the agent kind (Claude or Codex). If the bridge
   allows it, **New project…** takes a name (lowercase letters, digits and
   `-`) and makes an empty git repository by that name in the projects
   folder, then picks it.
3. Optionally give the session a **Name** (up to 40 characters, one line,
   say "fix login bug") and type or dictate a first prompt. The paperclip
   attaches photos, videos or files to it, as in an agent's composer; Start waits
   for the upload. With an attachment and no words, the prompt asks the
   agent to look at it.
4. **Start agent.** If you are still dictating, the recording stops, and the
   agent starts once its words are in the first prompt (without review, even
   with **Review dictation before sending** on). If they can't be
   transcribed, nothing was heard, or you cancel the note, nothing starts and
   the sheet says why. Once the agent appears in the live list, the app opens it.

The name labels the agent's tab in herdr, and the phone lists the agent
under its tab's label. Without a name the tab is labelled with the project.
Renaming the tab in herdr renames the agent on the phone too, at its next
status change or within half a minute; renaming it on the phone
([below](#renaming-an-agent)) relabels the same tab.

If the agent asks something before it is ready (Claude's folder-trust
dialog, say), the first prompt is not sent and the phone says so. Trust the
project folders in Claude once, on the dev machine, to skip that dialog. The
first prompt, with its attachment, is kept in the new agent's composer: answer the dialog, then send
it. A prompt whose delivery was uncertain is kept too; check the agent before
sending it again.

A start that takes longer than about two minutes answers "still starting".
The phone keeps the request, even if you close the sheet, and tapping Start
again repeats it with the same request id: it never starts a second agent.

## Ending an agent

An agent the phone started (here, or by [resuming a past
session](history.md)) has **End** in its header. It closes the agent's tab
in herdr. While the agent is working or waiting on a dialog, the phone asks
first; if it changed since you looked, the phone asks again on what it is
now. End is sent at once, never queued: an end that arrived late could
close a tab you had gone back to.

Only the bridge's own agents can be ended: named `pp-…` by the bridge, in
its spawn workspace, and alone in their tab. If you split that tab in herdr,
the phone leaves it to you. Agents you started yourself never show End.
Every end is in the audit log before the tab closes.

With `reap_after_secs` set, the bridge also ends its own agents once they
have sat idle or done for that long
([History index and idle agents](../operations/history.md#ending-idle-agents-spawn-reap_after_secs)).

## Renaming an agent

An agent the phone started (here, or by resuming a past session) has a
pencil in its header. Tap it: a field opens with the agent's name, selected
so you can type over it. **Save** (or Enter) renames it; **Cancel** (or
Escape) leaves it. The rule for names is the one above: one line of up to
40 characters.

A rename relabels the agent's tab in herdr, so it is the same as renaming
the tab there: the new name shows on the agent's screen and in the list at
once, in herdr's tab bar, and after a bridge restart. It is sent straight
to the bridge, never queued, and is safe to retry when the bridge does not
answer. Every rename is in the audit log before the tab is relabelled.

Agents you started yourself show no pencil: their title is their herdr
name or terminal title, not their tab, and their tabs are yours. Rename
those in herdr.

## Worktrees

A linked git worktree in the projects folder is not listed as a project of
its own: it belongs to its repository, whose chip says how many it has.

- **Tap** the project: picks the main repository.
- **Hold** it: its worktrees open under it, most recently worked on first.
  Letting go does nothing more, so you can scroll through them; tap one to
  pick it. The count beside the name opens and closes them too, with a
  single tap (or by keyboard or screen reader).
- **Tap the project again** while they show: hides them. It picks nothing: a
  worktree you had picked stays picked, and stays in sight.

Work in a worktree counts as work on its project, so it moves the project up
the list. A worktree whose repository the bridge does not offer (it is
elsewhere, or bare) is listed as a project. Only worktrees directly in the
projects folder, or named in the config, are offered: not those inside a
repository, such as `.claude/worktrees/`.

## What happens on the dev machine

```mermaid
sequenceDiagram
  autonumber
  participant P as Phone
  participant B as Bridge
  participant H as herdr
  P->>B: POST /v1/agents {project name, kind, name?, prompt?, attachments?, request id}
  Note over B: project allowlisted?<br/>kind allowed? rate limit
  Note over B: audit log: spawn
  B->>H: new unfocused tab in the spawn workspace,<br/>labelled with the name (else the project),<br/>shell in the project folder
  B->>H: agent start pp-ID --kind KIND --pane PANE
  H-->>B: agent ready
  B->>H: first prompt (if any, and nothing is asked first)
  B-->>P: the new agent
```

- The phone sends only a project **name** and a kind the bridge offered;
  never a path or a flag. Nothing it sends reaches a command line; the
  session name only ever becomes a tab label, and has no control or hidden
  characters. A new
  project, likewise, is only a name: the bridge picks the folder.
- An attachment is uploaded first (`POST /v1/attachments`) and named by its
  id. The bridge takes only the same device's own, still stored, and points
  the agent at the file in the first prompt, as for any message.
- Claude starts in its normal permission mode, never with permission
  checks bypassed.
- Each device may start 6 agents per 10 minutes. Every spawn is in the audit
  log before herdr is asked for anything.
- Agents you start ping when they finish, like your own sessions.

## Turning it on

```toml
[spawn]
projects_root = "/home/you/git"      # every git repo directly in here
# projects = [                       # and folders elsewhere, by name
#   { name = "web", path = "/srv/web" },
# ]
# create_projects = true             # offer "New project…" (empty, Rust or Python, in projects_root)
# workspace = "passporter"           # default; the herdr workspace (by label)
# kinds = ["claude", "codex"]        # default
# reap_after_secs = 86400           # end its idle agents after a day (default never)
```

Then `systemctl --user restart passporter-bridge`. Names are short lowercase
slugs, unique; paths must be absolute. A repository whose folder name is not
such a slug is not offered. Full rules:
[Deploy › New agents from the phone](../deploy.md#new-agents-from-the-phone-spawn).
