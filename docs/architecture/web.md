---
description: The phone app. A Leptos PWA compiled to WASM, with a strict CSP, an offline-first store and outbox, on-demand modules and a size budget.
sidebar:
  order: 3
sources:
  - crates/web/src/lib.rs
  - crates/web/README.md
  - crates/web/Trunk.toml
  - crates/web/public/sw.js
  - crates/web/src/history/mod.rs
  - crates/web/src/agent/end.rs
---

# Web app

`crates/web` is the phone app: a mobile-first PWA in Rust, Leptos 0.8
(client-side rendering) compiled to WASM with trunk. It runs on its own in
Chrome on the phone and is the UI the planned Android app will wrap. The
[web README](../../crates/web/README.md) is the detailed reference: layout,
CSP, service worker and size budget.

```sh
just web-build    # release build into crates/web/dist (the bridge serves it)
just web-size     # build, then fail if over the size budget
just web-serve    # serve on 127.0.0.1:8080 with the production CSP
```

## Shape

```mermaid
flowchart TB
  subgraph page["Page · main WASM"]
    routes["routes · nav<br/>typed route table"]
    screens["triage · agent<br/>history view<br/>settings · pair"]
    live["live<br/>stream · agent list"]
    api["api<br/>typed client"]
    outbox["outbox<br/>state machine"]
    store[("store<br/>IndexedDB")]
  end
  lazy["On-demand WASM modules<br/>voice · pair · extras · terminal"]
  sw["Service worker<br/>app-shell cache · push wake"]
  routes --> screens
  screens --> api
  screens --> lazy
  live --> store
  outbox --> store
  outbox --> api
  api -- "/v1 · relative paths" --> bridge["Bridge"]
  sw -. "signs in, GET /v1/agents" .-> bridge
```

- **Library plus a two-line binary.** Everything except browser glue is
  unit-tested on the host with nextest; `web-sys` compiles everywhere and is
  only *called* in the browser.
- **Typed routes and API.** Every link goes through the route table; every
  request and response is a `crates/protocol` type.
- **Offline-first.** The agent list, the last TL;DR and the outbox live in
  IndexedDB. The service worker caches the app shell, so the app opens with
  no signal. A new version waits until you tap "New version available:
  Reload"; the app also compares its build with the bridge's
  (`GET /v1/version`).
- **On-demand modules.** Code a screen needs rarely (dictation, pairing,
  the sheets and Settings, the terminal-mode confirm, the push wake) is
  split into separate WASM modules loaded on first use, keeping the main
  bundle under its budget: 435 KiB gzipped, enforced by `just gate`.

## Past sessions and End

- **Search** (`/history?q=`) is a page whose search box and hits are drawn
  by the extras module (`Surface::History`), so its code stays out of the
  main bundle. A snippet is split by its marks into plain text spans, never
  read as Markdown or HTML.
- **The read-only view** (`/history/:kind/:id?q=`) is in the main
  app: a static host around `ThreadBody`, the thread renderer the live agent
  screen uses. It opens at the latest message (or, for an old `#c<cursor>`
  link, at that item, `start_at`), has its own thread model, and no stream,
  reply bar or TL;DR. A search hit links to it with the words searched in
  `q`, which open its find bar.
- **Find in a chat** (`crate::find`) is drawn by the extras module
  (`Surface::Find`) above the reply bar or at the foot of a past session.
  The bridge finds (`GET …/thread/find?q=`, `GET
  /v1/history/:kind/:id/find?q=`): it holds the whole thread, the phone may
  not. The bar steps through the cursors it answers, newest first, asking
  the page to reveal each (`Ask::Reveal`): `ThreadBody` widens its window
  to the item, opens its turn and message and scrolls to it, and a past
  session fetches the rest of itself first. The bar then marks the words
  with the CSS Custom Highlight API over the row's text nodes, never by
  changing its HTML.
- **Resume** sends only the session (`SessionRef`) through the extras
  module, retrying with the same idempotency key until the bridge decides,
  then opens the new agent.
- **End** shows in the agent header when the bridge says so
  (`agent.can.end`), asks first for a working or blocked agent, and is sent
  straight to the bridge, never through the outbox.
- **Capabilities, not kinds.** What an agent offers comes from `Agent.can`:
  the status line shows for any working agent with `can.thread`, which is
  how Codex agents got theirs.

## Security in the browser

- **Strict CSP**: `default-src 'self'`, no inline scripts or styles, no
  `data:` images, `connect-src 'self'`, `frame-ancestors 'none'`. The only
  hand-written JavaScript is the boot loader and the service worker.
- **Agent text is untrusted.** It is rendered as text nodes or through a
  safe Markdown renderer that builds elements itself, never as HTML. Links
  show the full URL and ask before opening.
- **API fetches** use relative paths, `redirect: "error"` (a redirect could
  carry the token elsewhere), `cache: "no-store"` and `credentials: "omit"`.
- **Device keys** are non-extractable WebCrypto P-256 keys, which need a
  secure context (HTTPS). Only the insecure MVP mode falls back to a pasted
  static token.

## UI rules in code

- One thumb: a fixed bottom dock holds Agents, the mic and Settings; the
  triage segments sit just above it.
- Every interactive element is at least 48 px.
- Dark by default: greys plus one hue per agent state. Blocked is the only
  loud one.
- No horizontal page scroll at 360 px; diffs scroll inside their block.
- Motion uses only transform and opacity, and stops under
  `prefers-reduced-motion`.
