# Passporter — design

> Work from anywhere. A mobile-first, voice-first control surface for the coding
> agents running in herdr on your dev machine.

Status: **v0.1**. This document mixes what is built (the bridge, the PWA and
the Android app) with what is planned (WebAuthn step-up, several herdr
sessions); each section says which.

---

## 1. Problem

Without Passporter, steering agents from a phone means an SSH client →
a VPN or tunnel → the herdr TUI. It works, but:

- A full terminal UI on a 6" screen is slow to navigate; finding *which* agent
  needs me is the bulk of the effort.
- Answering "plan ready — proceed?" takes a dozen taps.
- Long agent turns (big diffs, long explanations) are unreadable on a phone.
- Typing is the worst input method on a phone; voice is the best one, and
  there is no voice path at all.
- Signal drops (trains, tunnels) kill the SSH session and anything half-typed.
- None of it works in the car.

## 2. Goals

1. **Triage in one glance**: blocked / working / done agents, blocked first.
2. **Quick reply**: approve, deny, or answer an agent in one tap, including from
   the notification shade and from Android Auto.
3. **Voice first**: dictation is a primary input, not an add-on.
4. **TL;DR**: a short, structured summary of any long agent turn.
5. **Offline tolerant**: nothing I record or type is ever lost to a dead zone;
   it sends when signal returns, and never sends something stale silently.
6. **Android Auto**: hear what an agent needs, and reply by voice.
7. **Secure by construction**: this thing can type into shells on your dev
   machine, so treat it as remote code execution with a nice UI.

### Non-goals

- Replacing herdr or running agents somewhere else. herdr stays the source of
  truth; Passporter is a client.
- Multi-user / team features. One user, a few devices.
- A general SSH/terminal client. There is a raw-keys fallback (§6.3) for when
  parsing fails, not a terminal.
- A native iOS app (the PWA works in mobile Safari as far as the browser
  allows; it is not a tested target).

## 3. System overview

```
 Phone                              HTTPS reverse proxy                 Dev machine (runs herdr)
┌──────────────────────────────┐    ┌────────────────────────────┐    ┌──────────────────────────────────────────┐
│ Passporter PWA (Leptos/WASM) │HTTPS│ one of:                    │HTTP │ passporter-bridge 127.0.0.1:8443          │
│  • outbox (IndexedDB)        │+WSS │  • tailscale serve         │(loop│  ├─ herdr adapter ──► herdr socket API     │
│  • recorder                  │════►│  • Caddy + public domain   │back)│  ├─ transcripts ──► ~/.claude, ~/.codex    │
│  • Web Push (wake pings) ◄───┼──┐  │  • your own edge (§3, ex.) │════►│  ├─ hook receiver ◄── Claude Code hooks    │
└──────────────────────────────┘  │  └────────────────────────────┘    │  ├─ tl;dr + suggestions (claude -p)        │
                                  │                                    │  ├─ transcription ──► whisper.cpp (local)  │
                                  └── browser push service ◄───────────┤  ├─ Web Push sender (content-free pings)   │
                                                                       │  └─ devices, audit log, state              │
                                                                       └──────────────────────────────────────────┘
```

### Network path

The bridge listens on loopback by default and never needs to be exposed to
the internet directly. Phones reach it through an HTTPS reverse proxy that
you choose (docs/deploy.md has recipes):

- **Tailscale Serve** (the quick start): `tailscale serve` terminates HTTPS
  with a `*.ts.net` certificate on the same machine and proxies to
  `127.0.0.1:8443`. Only devices on your tailnet can connect. No domain, no
  CA, no open ports.
- **Caddy with a public domain**: Caddy gets a Let's Encrypt certificate and
  proxies to the bridge on loopback. Pairing and device keys are then the
  only thing between the internet and your shells, so prefer a VPN-only
  name or an allowlist where you can.
- **Your own edge** (advanced example): a reverse proxy on another host
  (say, a small VM or container on your LAN) serves a split-horizon name
  with a public wildcard certificate and proxies over HTTPS to the bridge,
  which then serves its own leaf from a private CA (`[tls]`). The phone
  reaches the edge over a VPN such as WireGuard.

In every case:

- the bridge believes `X-Forwarded-For` only from `trusted_proxy`;
- device authentication (§8) runs end to end at the application layer, so
  a compromised proxy can relay traffic but cannot mint sessions;
- plain HTTP off loopback is refused unless you opt into the insecure MVP
  mode (docs/deploy.md), which exists for a phone that can only reach the
  machine over a WireGuard tunnel.

Three deliverables:

| Component | What | Where |
|---|---|---|
| `crates/bridge` | Rust service (axum) on the dev machine. Wraps herdr + agent transcripts (Claude Code, Codex) into a small, typed, authenticated API. | systemd user unit (or any supervisor); reachable only through your HTTPS proxy |
| `crates/web` | Mobile-first PWA, Rust compiled to WASM (Leptos). Works on its own in Chrome; also the UI inside the Android app. | served by the bridge |
| `apps/android` (built; device and car checks by a human pending) | Tauri 2 mobile shell around `crates/web` plus Kotlin plugins: notifications with inline reply, Android Auto messaging, the bridge's built-in notification transport or UnifiedPush, recording that survives app kills. | sideloaded APK |

Shared crates: `crates/protocol` (serde types compiled into both the bridge and
the WASM frontend, so an API mismatch is a build error), `crates/herdr`
(typed herdr client), `crates/transcripts` (agent transcript
readers, one module per agent kind), `crates/session_index` (the SQLite
full-text index of past sessions, a deletable cache) and `crates/summarize` (the TL;DR and suggestion model calls).

## 4. Data sources on the dev machine

Passporter reads structured data wherever it exists and falls back to the
screen only as a last resort.

| Need | Primary source | Fallback |
|---|---|---|
| List of agents and their state | herdr socket API: `agent list` + event subscription. Gives `agent_status` ∈ {idle, working, blocked, done, unknown}, `state_change_seq`, `revision`, title, cwd, pane id, `agent_session` | none needed |
| What the agent said and did | Claude session transcript `~/.claude/projects/<cwd-slug>/<agent_session.value>.jsonl` (when herdr reports no session, e.g. hooks off: matched by folder, the session in `<cwd-slug>/` most recently written, within a day and since the agent appeared, kept until it goes quiet and a newer session replaces it; the thread page says `inferred`, the agent id stays the pane alone and summaries key on the matched session): messages, tool calls, edits. Codex: rollout `~/.codex/sessions/YYYY/MM/DD/rollout-<start>-<session>.jsonl` (by `agent_session` when herdr reports one, else by cwd: the earliest session started there since herdr detected the agent, or the latest when the agent predates the bridge; `codex_sessions_dir` in the config overrides the directory): `response_item` messages, function/custom tool calls and outputs, `apply_patch` diffs | `herdr agent read --source recent-unwrapped` |
| What a blocked agent is asking | Claude Code hook events (Notification / PermissionRequest), delivered to the bridge by our own hook script over a local unix socket. Gives tool name, input and message | parse `herdr agent read --source detection` (Claude and Codex approval dialogs) |
| Sending a prompt | `herdr agent prompt <target> <text>` (rejects agents that are blocked) | — |
| Answering a dialog | `herdr agent send-keys` (digits, arrows, enter, esc) | raw-keys pad in the UI |
| Code changes in a turn | transcript edit/write tool calls + `git diff --stat` in the agent's cwd | — |

Every agent herdr knows (claude, codex, opencode, pi and others) gets list,
state, prompt, keys and screen-read support through herdr. Transcripts are
read per agent kind through **adapters**: `crates/transcripts` has one module
per kind that writes transcripts (`claude`, `codex`), each implementing
`AgentAdapter` (where its files live, how a live agent's file is found, how
its lines parse), and `transcripts::Adapters` is the single list of the kinds
that have them. The bridge builds it once from the config
(`claude_projects_dir`, `codex_sessions_dir`) and never matches on the kind
itself: an agent has a thread exactly when its kind has an adapter. History
search, the read-only view and resume name a session's kind as a
`SpawnKind`, so a kind with an adapter needs one too. Today that is Claude and Codex (codex-cli 0.166); both get
TL;DRs, headlines, status lines and reply suggestions only when herdr
reports their session id (never from a file guessed by folder). The adapter
boundary is a trait object, because the bridge holds one stateful lookup per
live agent and tests register adapters over temporary directories; parsing,
on the per-line hot path, is a crate-internal enum instead. To locate a
transcript the bridge uses the agent's own cwd before the pane's foreground
cwd, deliberately: the agent's cwd names the folder its transcript is filed
under, while a subshell or tool the agent runs can move the foreground one.

What the bridge knows about a kind's TUI rather than its files lives in
`bridge/src/agents/`: one `Profile` per kind (the screen dialect its dialogs
are parsed with, and whether a prompt names an attachment with an `@`
mention), with kinds that have none falling back to Claude's dialect and
plain paths. Codex approval dialogs are screen-parsed into chips with the
same risk rules as Claude's (approve once is low; *don't ask again* / *for
this session* is elevated). Hooks exist only for Claude Code. Under
`~/.codex` the bridge reads `sessions/` and nothing else (it holds
credentials; `archived_sessions/` is not read either). Adding a kind is a short checklist, on `AgentAdapter` in
`crates/transcripts/src/adapter.rs`.

Past sessions come from the same adapters: each lists its kind's main
session files however old (`session_files`), says which session a file
holds, where it ran and when (`describe`), and how to start it again
(`resume_args`). `crates/session_index` indexes their user and assistant
messages in one SQLite FTS5 file in the state directory; it is a cache,
rebuilt whenever it is missing, corrupt or of another version, and it is
the only map from a session id to its file. Whatever path it returns is
opened only if the adapter `owns` it (a regular file under its root, not a
symlink). See §6.7.

Hook event names and payloads were checked against Claude Code 2.1.x
(docs/hooks.md); a newer Claude Code may change them.

## 5. Bridge API (sketch)

All endpoints are authenticated (§8), except pairing and `GET /v1/version`
(the bridge's build, so a stale app can tell). The authoritative types live
in `crates/protocol`.

```
GET  /v1/agents                       → Agent[]            (state, title, repo, worktree, ages, unread)
GET  /v1/agents/:id/thread?since=     → ThreadPage         ({ epoch, items: ThreadItem[], resumeCursor }: user/assistant/tool/diff, upsert by cursor)
GET  /v1/agents/:id/pending           → PendingInput|null  (structured question/permission + options + suggestions)
GET  /v1/agents/:id/tldr?turn=        → Tldr               (cached per turn)
POST /v1/actions                      → ActionResult       (the only mutating endpoint for the app)
POST /v1/agents/:id/car-reply         → CarReply           (Android Auto's utterance, mapped to an action by the bridge; §6.6)
POST /v1/audio                        → { audioId }        (chunked/resumable upload)
GET  /v1/audio/:id/transcript         → Transcript
POST /v1/attachments                  → AttachmentReceipt  (one photo, re-encoded and metadata stripped; or one named file, stored as sent)
POST /v1/videos                       → VideoStatus        (declare a video; PATCH /v1/videos/:id sends it in chunks, GET says how far it is, DELETE drops an unsent one; it becomes stills and a transcript)
GET  /v1/projects                     → SpawnOptions       (project names an agent may start in: [spawn] projects, plus the git repos under projects_root, most recent first; which are worktrees of which)
POST /v1/agents                       → SpawnResult        (start an agent in a project, by name only; an optional session name labels its tab; an optional first prompt may carry attachments)
POST /v1/projects                     → CreateProjectResult (opt-in: a new git repo in projects_root, by name, empty or from a Rust/Python template)
POST /v1/agents/:id/end               → EndResult          (close the tab of an agent the bridge started; §6.7)
POST /v1/agents/:id/rename            → RenameResult       (relabel the tab of an agent the bridge started, which is its title; §6.7)
GET  /v1/history?q=&kind=&limit=      → HistoryHits        (search past sessions: one hit per session, a marked snippet, never a path)
GET  /v1/history/:kind/:id/thread     → ThreadPage         (a past session, read-only, paged like a live thread)
POST /v1/history/resume               → SpawnResult        (start an indexed past session again in a new spawn tab, by kind and id only)
WS   /v1/stream                       → AgentEvent stream (state changes, new thread items, pending inputs)
```

`POST /v1/actions` body:

```ts
{
  idempotencyKey: string,        // UUID generated on device when the action is created (offline too)
  agentId: string,               // pane id + agent_session id; both must still match
  expectedSeq: number,           // agent's state_change_seq when the user made the decision
  createdAt: string,
  kind: "prompt" | "choose" | "keys" | "interrupt",
  payload: { text, attachments? } | { optionId, feedbackText? } | { keys: AllowedKey[] } | {}
  origin: "app" | "notification" | "car", // a car-scoped session is always "car" (§8)
}
```

Rules:

- **Idempotent**: replaying the same `idempotencyKey` returns the original
  result and never sends twice. This matters because herdr says a timeout does
  not prove non-delivery, and the phone *will* retry after tunnels.
- **Stale guard**: if `expectedSeq` ≠ current `state_change_seq`, or the agent
  session changed, return `409 stale` with the current state. The UI then asks
  "this agent moved on since you recorded this: send anyway / edit / discard".
  The bridge never auto-sends a stale action.
- **Fixed verbs only**: no arbitrary shell, no arbitrary pane. `keys` accepts
  an allowlist (digits, arrows, enter, esc, tab, ctrl+c).
- Every action is written to the audit log *before* it executes.

## 6. Features

### 6.1 Triage

- Three segments, **Blocked · Working · Done** (herdr `idle` and `done` both
  count as Done/ready, with an unread dot for completions not yet seen). The
  Blocked badge count also shows on the app icon.
- Each card shows the agent name or terminal title (for an agent the phone
  started, its herdr tab's label: the session name, else the project), repo
  and worktree, time in state, and one line of the latest question or result.
- Swipe left/right in the detail view to move to the next agent *in the same
  segment*. A "Next blocked" button gives an inbox-zero loop.
- Live updates over the WebSocket. A cached snapshot shows instantly when
  offline, marked as stale with "as of 14:02".

### 6.2 Quick reply

The pending-input model normalizes everything a blocked agent can ask:

```ts
PendingInput = {
  kind: "permission" | "question" | "plan_approval" | "free_text",
  prompt: string,            // e.g. "Run `pnpm test`?"  (short; used for notifications and the car)
  detail?: string,           // command / file / plan body
  options: { id, label, keys: AllowedKey[], risk: "low"|"elevated" }[],
  suggestions: string[],     // 2–3 model-generated short replies for free_text/question
  source: "hook" | "screen",
}
```

- **Permission prompts** become chips: *Allow once*, *Always allow* (marked
  elevated), *Deny…*. Deny opens dictation so the reason goes back to Claude
  through its "No, and tell Claude what to do differently" path.
- **Questions / "shall I proceed?"** at the end of a turn (agent is
  idle/done, last assistant message ends in a question) get suggestion chips
  plus the mic. A tap on a chip sends it as the reply at once, like
  dictation (a draft in the composer stays; at a dialog it goes into the
  composer instead). Suggestions are computed on the bridge **when the event
  arrives, before the push goes out**, so they are ready when the notification
  is opened.
- **Natural-language → option mapping** (used for car replies; the
  native notification asks with explicit *Allow once* / *Deny* / *Deny with
  note* actions instead, §6.6): a strict, conservative classifier. Clear affirmatives ("yes",
  "go ahead", "do it") map to *Allow once* / proceed. Anything else maps to
  *Deny + feedback text*, or is sent as a prompt. "Always allow" is never chosen
  from free text.
- **Fallback**: if the parser can't produce options (`source: "screen"` with
  low confidence), show the last ~30 screen lines plus a key pad
  (1–9, ↑, ↓, ⏎, Esc). You are never stuck.

### 6.3 Dictation (first class)

- A big mic button on every agent screen. Tap to toggle or hold to talk; the
  mode is configurable. Waveform, haptic start/stop, auto-stop on silence
  (configurable).
- **Record first, transcribe later**: audio goes straight into durable local
  storage (IndexedDB in the PWA; app-private files via a native plugin in the
  APK) *before* anything touches the network.
- Transcription runs on the dev machine with whisper.cpp
  (`whisper-server` on 127.0.0.1; `deploy/whisper/build.sh` builds it for
  CUDA, or for the CPU). On a mid-range NVIDIA GPU, `large-v3-turbo` handles
  a 30 s clip in about a second; on a CPU, use a smaller model such as
  `base.en` or `small.en`. Audio never leaves your machine.
- In the native app (planned), Android's on-device `SpeechRecognizer` (where the phone
  supports offline recognition) gives a live preview transcript, even offline.
  The server transcript is used for anything that gets sent.
- **Send on stop**: tap the mic, speak, tap again (or let go of a hold) and
  the transcript is sent to the agent as a prompt through the outbox (§6.5),
  after anything typed in the composer. A take that sends never stops on
  silence (a pause mid-thought would send half a sentence); only the length
  cap ends it early, and then it sends with a note. Cancel while recording
  keeps nothing; Cancel while it
  transcribes discards the clip; nothing heard sends nothing; while the
  agent waits at a dialog the words go into the composer instead of a
  prompt the bridge would refuse.
  "Review dictation before sending" (Settings, per device, off by default)
  brings back the editable card with Use / Re-record / Discard.
- **Start includes it**: Start on the new-agent sheet stops a take still
  recording and waits for the words said on this visit to join the first
  prompt, without review; if any don't, no agent is started.
- **Notes queue**: the mic is free again as soon as a take is saved, so a
  slow link or a dead zone never stops the next take. Each note waiting to
  go gets a row on the strip, labelled with its length, and stays there
  until it is sent or used, or the user discards it. Notes go one at a
  time, oldest first, so prompts reach the agent in the order they were
  said: a note that failed holds back the ones behind it until it is
  retried or discarded, and a note whose turn comes while an older one
  waits for review becomes a card too. Optional
  auto-answer for transcripts that map with high confidence to a low-risk
  option ("yes"). The car path is special (§6.6).
- **The screen stays on for a take**: from the tap until the transcript is
  sent (or the take is cancelled, fails or waits on a card) the PWA holds a
  Screen Wake Lock, and asks again when the page comes back into view
  while the take is still on its way. If the page is hidden anyway (the
  power button, another app, a denied lock), the take stops there: what was
  said is saved, uploaded and transcribed, and waits on its card (never sent
  unseen) with "Recording stopped when the screen turned off or you switched
  apps." The PWA does not try to record on in the background: Chrome on
  Android keeps a page's microphone running while it is hidden (with its
  "using your microphone" notification), but throttles its timers (the
  length cap would slip) and may freeze or discard the tab, and a
  `MediaRecorder` holds the take in memory until it stops. iOS Safari stops
  the capture outright. Recording in the background belongs to the native
  app, with a foreground service.
- **In the Android app the take is native** (the `recorder` plugin): a
  foreground service (type `microphone`, with an ongoing notification and
  its Stop) records AAC in ADTS frames to app-private storage
  (`noBackupFilesDir`), each frame written as it is encoded, so the take
  goes on with the screen off and survives the webview reloading or the
  app being swiped away; if the process is killed, the frames on disk are
  kept (at most the encoder's last fraction of a second is lost) and
  recovered at the next start. A call or another app taking the audio
  focus ends the take, keeping what was said. The PWA only starts and
  stops it, then reads the audio over IPC into the same clip a browser
  take makes (stored in `IndexedDB` under the take's id, released natively
  only after that), so upload, transcription and the card are unchanged.
  A take no page was waiting for (it ended while the app was closed, or
  was recovered) waits on its agent's card, never sent unseen. Without the
  plugin (Chrome, an old `WebView`) the PWA records as above.
- whisper.cpp's server ends every segment with a newline, and a segment can
  end mid-word or before punctuation (`" dict"`, `"ation,"`): segments join
  as they are, each one's leading space deciding where a word starts.
- Voice commands inside a dictation: "next agent", "read me the summary",
  "cancel". Parsed only when they are the whole utterance.
- Audio is deleted from the bridge after transcription, with 7-day retention
  for debugging (configurable). Transcripts are kept in the audit log.

### 6.4 TL;DR

For any turn above a size threshold (say >1500 words of output or >5 files
changed), the bridge produces:

```
Outcome:   one sentence — did it work?
Changed:   3–6 bullets (files/areas, +/- lines)
Decide:    what it needs from you, if anything
Risks:     anything it flagged or skipped (failing tests, TODOs, assumptions)
```

- Input: the transcript slice for the turn plus `git diff --stat`. Never the
  whole repo.
- Model: Claude Haiku (`claude-haiku-5-5`), called through headless
  `claude -p` on the dev machine so it uses your existing Claude Code login
  and **no new API key needs to be stored**. This sends the transcript slice
  to Anthropic under your own account, exactly as Claude Code itself does.
  Turn it off with `[tldr] enabled = false`; without a `claude` executable,
  there are no TL;DRs or suggestions. The summarizer sits behind an interface so it can
  switch to the API later.
- The summarizer has no tools. Agent output is untrusted input and is treated
  as data. Headless `claude -p` is a full agent by default (shell, file edits,
  and it loads `CLAUDE.md`, hooks and settings from its cwd), so the bridge
  starts it with every tool disabled, no setting sources, no MCP servers, and
  cwd set to a fresh empty temp dir. Transcript text goes in on stdin as data.
  A malicious transcript can at worst produce a bad summary.
- Cached per (agent session, turn). Generated eagerly when a long turn
  finishes, so it's there by the time you look.
- Rendered at the top of the agent view. The full thread sits below, with
  tool calls and diffs collapsed.

### 6.5 Offline and sync

- **App shell** is cached by a service worker, so the app opens instantly with
  no signal.
- **Read cache**: the last snapshot of agents, threads, pending inputs and
  TL;DRs is stored in IndexedDB.
- **Outbox**: every action (text, choice, audio-plus-intent) is a durable
  record with `idempotencyKey` and `expectedSeq` (§5). It flushes on
  reconnect, through Background Sync in the PWA and WorkManager in the APK, and
  retries with backoff.
- Outbox UI: pending items show a clock icon. Sent items show a tick. Stale
  items (409) become a decision card.
- Audio uploads are chunked and resumable, so a tunnel mid-upload resumes
  instead of restarting.

### 6.6 Notifications and Android Auto

- **Push transport**: the bridge sends a **content-free wake ping** with
  Web Push (VAPID), through the browser vendor's push service. The PWA wakes
  on it and fetches the actual content over the authenticated API. The
  Android app instead collects its messages from the bridge itself when the
  bridge runs the **built-in transport**: a private ntfy companion on
  loopback (`[push] native_ntfy`) holds them, and the app reads its own
  topic through an app-scope stream on the bridge's origin, signed by the
  bridge so the companion cannot forge one. Without a companion, or by
  choice, it uses a UnifiedPush distributor on the phone (for example a
  self-hosted ntfy, allowed with `[push] ntfy_host`), as before; one
  transport at a time. Doze often blocks that
  fetch for a native app, so its subscription opts into **encrypted
  notices** (`"payload": "notice"`): the same message also carries, per
  agent with news, its name, state, one line (what it asks, or the turn's
  headline), the TL;DR *Decide* line once there is one, and the pending id
  to answer with. Every message is end-to-end encrypted to the phone (RFC
  8291), so the push service (or the companion) only sees ciphertext. The
  app registers while paired and shows a notice as a notification with no
  network call, also with its process cold (T31a, T32a; the built-in
  receiver keeps its stream open in a foreground service); a tap opens
  that agent (T30c), and it can be answered from the
  shade (T31b); Android Auto reads announced notices aloud and takes
  spoken replies (T33). Web Push (PWA) subscriptions keep the
  content-free ping, and the PWA inside the app makes none.
- **Only news disrupts.** A message is sent only if its reason still holds
  when its debounce ends (the agent still blocked, or its finished turn
  still unread), and only for a change since the last one; it carries
  notices only for the reasons that still hold. A *Decide* notice also needs
  its finished turn still unread. If a push still finds nothing to report (a
  late race), the PWA never alerts: a showing notification is re-shown
  silently in place, else a silent one is shown and closes itself.
- **Notifications** (native) use `MessagingStyle`, one conversation per agent.
  A dialog gets *Allow once*, *Deny* and *Deny with note* (`RemoteInput`,
  the note as feedback, like the PWA's "Deny opens dictation"); a finished
  turn gets a `RemoteInput` reply (inline text/voice) sent as a prompt.
  Each answer is a durable WorkManager job with its idempotency key and
  `origin: "notification"` (§6.5), and the notification shows how it went
  (sent, already answered, the agent moved on). The app clears
  notifications whose news is old when it comes to the foreground. The
  shade offers no mark-as-read: that waits for a bridge API (a turn is
  unread until herdr sees the pane); Android Auto's does nothing (below). See docs/development/android.md.
- **Android Auto** (T33) uses the messaging category: no custom car UI, just
  correctly built notifications plus the `automotive_app_desc` declaration
  (`<uses name="notification"/>`). Android Auto reads "widget: run
  pnpm test?" aloud and takes a spoken reply. An announced notice carries
  two invisible actions, reply and mark-as-read, the notification's only
  semantic actions (the shade's carry none, so the car never reaches
  them); they act only while Android Auto projects, then also with the
  phone locked. The bridge's answer sentence is added to the conversation
  for the car to read back. Mark-as-read does nothing (no bridge API; the
  notification stays for the car). See docs/development/android.md. Notes:
  - Sideloaded app, so you must enable Android Auto developer settings →
    "Unknown sources". This is accepted (decision D3).
  - Car text is the notice's one line (what a blocked agent asks), or a
    finished turn's headline and *Decide* line. Never code beyond the
    one-line command a permission asks about.
  - **Announcements**: blocked agents always; a finished agent only once
    its TL;DR has a *Decide* line (`[push] car_announce_done`, default
    `"decide"`; `"always"` or `"never"`). A notice not announced gets no
    car actions; Google requires both for Android Auto, so it is expected
    to stay silent in the car (Android Auto's behaviour: a DHU check).
  - **Car replies** go to `POST /v1/agents/:id/car-reply` with the
    transcribed utterance as heard, the pending id from the notice, and an
    idempotency key; the app adds nothing. The bridge maps it with a tiny
    exact vocabulary (normalised like runbook phrases: case, punctuation,
    filler words): `allow` / `yes` / `approve` alone chooses the low-risk
    *Allow once* of the current dialog, re-read and pending-id checked;
    `deny` / `no` first chooses *Deny*, the rest of the utterance as
    feedback; "yes, but…" and "no problem, go ahead" are refused as
    ambiguous; a yes or no while nothing is open (after a *Decide* line) is
    sent to the agent as said; anything else is a plain
    prompt, only while no dialog is open. It answers with one sentence to
    read aloud ("Allowed: cargo test", "Sent.", "That needs the phone.").
  - **Car policy** (safe defaults; a setting may only tighten them):
    *Allow once* and *Deny + feedback* only on a dialog a Claude Code hook
    matched exactly (the screen parse alone, or a hook matching only the
    start of a cut command, is too unreliable to answer unseen),
    and plain prompts. *Always allow* and other elevated options, keys,
    interrupts, runbooks, terminal commands (`!`, `/`, `#`) and attachments
    are unreachable from the car.
  - **Origin from the token**: the car signs in with a session of scope
    `car`. The bridge derives every action's origin from the session's
    scope, never the body, and a car session reaches only the car-safe
    endpoints (agent list, pending, TL;DR, car reply, car-origin actions).
  - Tested with the Android Auto Desktop Head Unit (DHU), then in the car
    (docs/development/android.md has the DHU guide). These need a human
    to verify them.

### 6.7 Past sessions and ending agents

- **Search.** The triage screen's magnifier searches every past Claude Code
  and Codex session (user and assistant text, not tool output), one hit per
  session. Sessions with the words side by side, in order, come first,
  then those with them anywhere in one message; the most recent first
  within each (so one word is newest first). Words are matched literally,
  the last as a prefix. A hit names the project by its folder's name only.
- **Read-only view.** `/history/:kind/:id?q=` opens a past session at its
  latest message, in a static host around the same thread body the live
  agent screen uses: no stream, no reply bar, no TL;DR. On the bridge its
  readers are kept apart from the live threads and never published. A hit
  carries its words in `q`, which open the view's find bar on them.
- **Find in a chat.** A live agent's thread and a past session's have a
  find bar: the bridge lists the messages of the whole thread holding the
  words (user and assistant text, as the search), and each step reveals
  one, newest first, however far above what the phone has loaded. The
  words are marked over the text as shown (CSS highlights over ranges),
  never by rewriting it (§8).
- **Resume.** From the view or a hit: the phone names the session (kind and
  id) and nothing else; the bridge opens a spawn tab in the session's own
  folder and starts the agent with the arguments the kind's adapter builds
  (`--resume <id>`, `resume <id>`). Refused when an agent in herdr already runs the
  session (as the bridge knows: herdr reports it, a folder match, or a
  resume it started), when the folder is not a `[spawn]` project (unless the operator
  opts in), or when `[spawn]` or `[history] resume` is off. It shares the
  spawn rate limit, idempotency and audit.
- **End.** An agent the bridge started (`pp-…` in the spawn workspace,
  alone in its tab) shows End in its header (`Agent.can.end`); a working or
  blocked one asks first. The bridge re-checks everything against herdr
  under the agent's current `seq`, audits, then closes the tab. An optional
  reaper (`[spawn] reap_after_secs`) ends idle ones through the same guard.
- **Rename.** An agent the bridge started (`pp-…` in the spawn workspace)
  is titled by its herdr tab's label, and shows a pencil in its header
  (`Agent.can.rename`). The phone sends a session name; the bridge re-checks
  that it started the agent, audits, relabels the tab (`tab.rename`) and
  has the registry re-read the agent at once, so the list follows without
  waiting for a status change. A rename on the phone and one in herdr are
  the same thing. Other agents are not offered it: their titles come from
  their herdr name or terminal title, and their tabs are the user's.
- **Naming.** Past agent sessions are called *history* in the protocol, the
  bridge and the web app, because `web/src/session.rs` is already the
  phone's sign-in session.

## 7. UI design principles

- One thumb: primary actions in the bottom third, the mic as a bottom-center FAB.
- Dark by default, high contrast, large tap targets (≥48dp).
- Each agent state has its own hue, so a glance says where everything is:
  blocked (warm orange), working (blue), done (green). Blocked is the only
  loud one, the only state ever shown as a filled surface; working and done
  stay quiet (dots, rails, tinted text and soft washes). Nothing else uses
  these hues at full strength (diff marks use desaturated relatives).
- Monospace only inside code and diff blocks. Diffs are collapsed and
  horizontally scrollable *inside* the block; the page never scrolls sideways.
- Haptics on send, on record start/stop and on stale warnings.
- Everything works in the browser at phone width. The APK only adds native
  powers.

## 8. Security

Threat model: the bridge is a remote-control channel into shells on the dev
machine, running as the user who runs herdr. It is single-user. The attacker classes considered are: someone on the same network as
the phone; someone who has stolen or found the phone; a compromised
third-party push or CDN service; and **malicious content in agent output**
(prompt injection via repo content or web pages the agent read).

| Control | Detail |
|---|---|
| Network | The bridge listens on loopback by default; the only way in is your HTTPS proxy (§3). Keep it reachable only over a VPN (Tailscale, WireGuard) where you can. Plain HTTP off loopback is refused unless explicitly opted into (insecure MVP mode). |
| TLS | Required: pairing (WebCrypto), service workers, push and the mic need a secure context. Use a publicly trusted certificate (Tailscale's `*.ts.net`, Let's Encrypt) so nothing needs installing on the phone. A proxy on another host connects to the bridge over HTTPS with the bridge's own leaf (`[tls]`). |
| Device pairing | `passporter pair` on the dev machine shows a one-time QR (5 min, single use). The phone generates a **non-extractable** P-256 keypair and registers the public key. In a browser it is a WebCrypto key in the PWA's IndexedDB. In the APK it is an Android Keystore key (StrongBox when the phone has one) owned by native code, which also pairs, signs in and caches tokens, so native features (notification replies, push registration and Android Auto) can authenticate with the app closed; the PWA in the APK asks the native layer for app-scope tokens over IPC and never gets a car token. Native IPC is granted only on a WebView that labels each frame's origin (`WEB_MESSAGE_LISTENER`); on an older one the app grants nothing and the PWA keeps a WebCrypto key, as in Chrome. The Keystore key needs no user authentication, so background replies work; biometric step-up is the planned Step-up below. Every session token comes from signing a server challenge. Tokens are short-lived (15 min) and refresh by signature. |
| Revocation | `passporter devices list / revoke <id>`. Revocation takes effect immediately and kills open WebSockets. |
| Step-up (planned) | Elevated actions (*Always allow*, interrupt, any option tagged elevated) are to require device biometric unlock (WebAuthn user verification / BiometricPrompt). Not built yet: today they are refused, except raw keys and interrupt from the app, which go through without step-up (the keypad is the only way to answer a dialog, and an interrupt is one of its keys; see docs/security.md, known gaps). Never available from the car. |
| Session scope | Every session has a scope chosen when it is made: `app` or `car`. The action origin is derived from it (a car session is always `car`; an app session's claim can only narrow), and car sessions reach only the car-safe endpoints (§6.6). |
| App lock (planned) | Optional biometric lock on app open, with a configurable timeout. Not built: rely on the phone's own lock. |
| Least privilege | Fixed verbs only (§5). No arbitrary command endpoint. Input size limits. Per-device rate limits. New agents and new projects are named, never located: the phone sends a project name and the bridge maps it to a folder it allows (a configured one, or a real directory directly under `projects_root`). A new agent gets no native arguments; a resumed one only those its adapter builds from a session id the bridge's index knows, in that session's folder, which must be a project unless the operator opts in. Only agents the bridge started can be ended, and only alone in their tab. |
| Audit | Append-only log of every action: device, origin (app/notification/car, as derived from the session's scope), agent, payload, result (`audit.jsonl` in the state dir; an in-app viewer is planned). Spawns, resumes (with the session id), ends and the reaper's ends are audited the same way, before herdr is asked. |
| Stored history | The past-session index holds a copy of session text at rest: `0600` in the `0700` state dir, never sent whole (search answers snippets), deletable at any time and rebuilt from the transcripts; `[history] enabled = false` keeps none. |
| Untrusted rendering | Agent output is rendered as sanitized Markdown with **no raw HTML**. Strict CSP (`default-src 'self'`, no inline scripts). Links show the full URL and need confirmation. |
| Untrusted summarizing | TL;DR and suggestion models get no tools and a fixed output schema. Their output is shown, never executed. Suggestions are only ever *offered* (a tap sends one), never auto-sent (except the explicit high-confidence "yes" auto-send setting, which only maps to low-risk options). |
| Secrets | No secrets in the repo. The bridge reads config from `~/.config/passporter/` (mode 600). Local storage on the phone is app-private. |
| Supply chain | `Cargo.lock` committed, `cargo deny` (advisories, licenses, sources) in CI, minimal dependencies, no runtime CDN loads. |

## 9. Stack

| Concern | Choice | Why |
|---|---|---|
| Language | **Rust** everywhere it can run: bridge, herdr client, protocol, web UI (WASM). Kotlin only for Android-only APIs (notifications, Android Auto, recorder); a thin JS service-worker shim because browsers require one | One type system end to end; fast, small, smooth |
| Workspace | Cargo workspace (`crates/*`); toolchain pinned in `rust-toolchain.toml`, tools (just, nextest, cargo-deny, trunk) in `mise.toml` | Reproducible for every contributor |
| Bridge | axum + tokio + tower-http, rusqlite, rustls | Small, typed, one static binary |
| Validation | serde types in `crates/protocol`, strict deserialization (`deny_unknown_fields` on inbound) | Shared types on both ends; the compiler checks the contract |
| Web | Leptos (CSR) → WASM, built with trunk; `web-sys`/`gloo` for browser APIs (IndexedDB, MediaRecorder, WebAuthn, Push) | Fine-grained reactivity without a virtual DOM; small bundle. Browser APIs are clunkier from Rust, which costs effort, not quality |
| Android (built) | Tauri 2 mobile + Kotlin plugins | Rust-native shell around the same Leptos UI; proper Kotlin plugin system |
| Speech-to-text | whisper.cpp server (CUDA or CPU), local | Private. A GPU makes large models fast |
| Push | Web Push (VAPID) in the PWA; in the APK the bridge's built-in transport (a private ntfy companion) or UnifiedPush (e.g. ntfy), with notices end-to-end encrypted | No content through third parties |
| Summaries | `claude -p --model haiku` | Uses the existing login, no stored key |
| Tests | cargo-nextest; a fake herdr (`FakeHerdr`) for integration tests; headless Chromium over CDP for E2E smoke tests (`just e2e`) | Everything but device and car behavior is verifiable in CI |
| CI | `just gate` (fmt, clippy pedantic `-D warnings` on host + wasm, nextest, release build, PWA size budget, cargo deny, and the Android checks where the Android toolchain is installed) in GitHub Actions | One gate, locally and in CI |

## 10. Status and roadmap

| Phase | Outcome | Status |
|---|---|---|
| **0. Foundations** | Cargo workspace, gate, `crates/herdr` | done |
| **1. Bridge** | Agents, threads, pending inputs, actions, pairing, TL;DR, transcription, Web Push, spawn, runbooks | done |
| **2. PWA** | Triage, detail, quick reply, dictation, outbox, TL;DR | done; usable in Chrome on Android |
| **3. Android** | APK with native notifications + inline reply, UnifiedPush, native recorder, Android Auto | built (shell, device identity, UnifiedPush notices, the built-in transport, answers from the shade, native recorder, Android Auto); device and car checks by a human pending |
| **4. Hardening** | WebAuthn step-up, app lock, SQLite ledger, audit viewer | planned (see docs/security.md, known gaps) |
| **5. Sessions** | One app over several herdr sessions (below) | planned |

### Planned: several herdr sessions

Today the bridge watches exactly one herdr session: the socket in
`herdr_socket`, else herdr's default (`~/.config/herdr/herdr.sock`). Each
named session (`herdr --session <name>`) has its own socket, so agents in
any other session are invisible to the phone.

The plan is sessions as the app's top level, kept apart rather than merged:

- **One session at a time.** The triage page shows a single session, say
  `prod` or `dev`. A switcher in the header's top corner cycles through them
  and can add one. Blocked, working and done never mix across sessions, so
  each list keeps meaning one place.
- **Still loud across sessions.** A session that is not on screen but has a
  blocked agent shows it on the switcher (a count), and pushes still fire, so
  switching to `dev` never hides that `prod` is waiting on you.
- **Bridge.** One herdr connection per session, found from herdr's session
  list (new sessions show up without a restart) or listed in config.
  Actions (reply, approve, spawn) go to the socket of the agent's session.
- **Protocol.** Agent ids gain the session name, because pane ids are only
  unique within a session. This changes ids, so existing deep links and
  outbox entries need a migration or a clean break on upgrade.

An alternative is proposed in [native notifications](architecture/native-notifications.md#product-boundary):
one bridge (with its own companion) per session, and one phone paired with
several bridges, its pairing, notification and action identities qualified
by bridge rather than agent ids changed. Not decided.


## 11. Decisions

| # | Decision | Status |
|---|---|---|
| D1 | Bring your own HTTPS: the bridge stays on loopback (or serves a private-CA leaf to a proxy), and a reverse proxy you run terminates public TLS | **accepted** |
| D2 | Summaries via `claude -p` (subscription) rather than an API key | proposed |
| D3 | Sideloaded APK; Android Auto developer "Unknown sources" accepted | **accepted** |
| D4 | No third-party relays for content (no Telegram/Matrix bots). Push carries no plaintext content: the PWA gets a content-free ping; the native app's opt-in notices (name, state, one line) are end-to-end encrypted to the phone (RFC 8291), so a push service only relays ciphertext | **accepted** (amended by T33A) |
| D5 | Tauri 2 mobile (Rust) rather than Capacitor or a fully native Compose app | **accepted** |
| D7 | Rust everywhere it can run, including a Leptos/WASM frontend | **accepted** |
| D6 | Built largely by coding agents under human review; every change passes the same gate | **accepted** |
| D9 | Ending an agent is its own endpoint (`POST /v1/agents/:id/end`) rather than a fifth `ActionKind`. Actions are what the outbox queues and replays and what the car policy classifies; an end must never be queued (a late one could close a tab the user went back to), never reaches the car, needs the spawned-agent and single-pane checks that no action has, and closes a tab rather than typing into a pane. It keeps the action rules that apply: strict body, its own idempotency ledger, `expectedSeq` stale guard, audit first | **accepted** |
| D10 | The past-session index is its own crate, `crates/session_index`, rather than a bridge module. It owns the schema and every query (rusqlite with bundled FTS5; the bridge links rusqlite only for `passporter doctor`'s FTS5 probe), it is tested on its own over temporary transcript trees, and `just gate` checks that SQLite never enters the web app's dependency tree. It depends on `transcripts` (to read) and `protocol` (for kinds and timestamps), and nothing depends on it but the bridge | **accepted** |
| D11 | A resumed session starts in the folder it ran in, as indexed, but only when that folder (canonical, a real directory) lies in a `[spawn]` project: the same reach a spawn has. `[history] resume_outside_projects = true` lifts the project check for an operator who wants every past session resumable; the folder must still exist and be a real directory | **accepted** |
| D12 | Past agent sessions are *history* (`protocol::history`, `bridge::history`, `web::history`, `/v1/history`), not *sessions*: in the web app `session` already means the device's sign-in session, and herdr's sessions are a third meaning (§10) | **accepted** |
| D13 | What an agent can do on the phone is said by the bridge on the wire (`Agent.can`: `thread`, `end`, `rename`), not inferred from its kind. `can.thread` comes from the configured transcript adapters, so the app no longer hard-codes Claude: this fixed Codex status lines, which the bridge served but the web app hid | **accepted** |
| D8 | The Android app loads the PWA from the paired bridge's HTTPS origin rather than bundling it. The shell bundles only a Connect page that asks for that origin once; Tauri IPC is granted at runtime to exactly that origin (a remote capability), and the webview refuses to navigate anywhere else, so no other page reaches native plugins. Bundling the PWA was rejected: it would need a configurable API base, CORS and a widened CSP on the bridge, in-app pairing, and service workers and WebCrypto storage on Tauri's local scheme, and every UI change would need a new APK. The cost: the first launch needs the bridge reachable, and Web Push is unavailable in the webview (the app's own transport, built-in or UnifiedPush, replaces it, §6.6). Since T32c the device key in the APK is native (Android Keystore, §8), so native plugins authenticate on their own | **accepted** (T30b) |
