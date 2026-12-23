//! Phone-size journeys through the PWA against the real bridge.
//!
//! Run with `just e2e`, which builds the web app and the bridge first.
//! Without Chromium each test skips with a message. Each test is one
//! browser on its own bridge; within a test the scenarios run in order on
//! the same page, as a person would use the app.
//!
//! - [`phone_smoke`]: the MVP phone over plain HTTP (the token form):
//!   triage, the summary-first thread, Summarise, option chips through
//!   leaving and returning, versions, a new agent and a runbook.
//! - [`phone_secure`]: the same app on a secure origin, where the mic
//!   exists: a suggested reply, dictation through the dock mic, a photo, a
//!   file and terminal mode.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use e2e::app::{
    RECORDING, RUNBOOK, RUNBOOK_ARGV, Rig, RigSpec, card_titles, click, click_last, connect,
    connect_secure, expect, fits_narrow, js, open_card, prompt_reaches_bridge, prompts_executed,
    segment_lists, segment_shows, set_visible, tap_mic, type_draft, until, visible,
};
use e2e::bridge::Bridge;
use e2e::cdp::Page;
use e2e::herdr::{FakeHerdr, Started, Status};
use e2e::{
    BLOCKED, DICTATED, DONE, DONE_COMMAND, DONE_DECOY, DONE_PANE, DONE_PROMPT, DONE_QUEUED,
    DONE_REPLY, DONE_REPORT, DONE_REPORT_LABEL, DONE_SHELL_LABEL, DONE_TASK_LABEL, HEADLINE,
    INJECTED, SPAWN_PROJECT, SUGGESTED, TLDR_OUTCOME, WORKING, World,
};

/// Triage shows each agent in its segment; blocked is selected first.
async fn triage(page: &Page<'_>, bridge: &Bridge) {
    expect(
        page,
        bridge,
        &format!(
            "location.pathname === '/' && document.querySelector('#tab-blocked')?.getAttribute('aria-selected') === 'true' \
             && [...document.querySelectorAll('.agent-card .agent-title')].some(e => e.textContent === {})",
            js(BLOCKED)
        ),
        "connected triage on the blocked segment",
    )
    .await;
    assert_eq!(card_titles(page).await, [BLOCKED], "blocked segment");
    // Its card says what it asks: the command, parsed off the screen.
    expect(
        page,
        bridge,
        &format!(
            "document.querySelector('.agent-card-blocked .agent-ask')?.textContent === {} \
             && document.querySelector('.agent-card-blocked').getAttribute('aria-label').includes({0})",
            js("Run `cargo nextest run -p bridge`?")
        ),
        "the blocked card shows its ask",
    )
    .await;
    fits_narrow(page, bridge, "triage").await;
    segment_shows(page, bridge, "working", WORKING).await;
    segment_shows(page, bridge, "done", DONE).await;
}

/// Opens the working agent, which herdr names no session for (hooks off):
/// its thread is the transcript matched by its folder, and says so. Back
/// on triage's done segment after.
async fn folder_matched_thread(page: &Page<'_>, bridge: &Bridge) {
    segment_shows(page, bridge, "working", WORKING).await;
    open_card(page, bridge, WORKING).await;
    expect(
        page,
        bridge,
        "[...document.querySelectorAll('.thread .msg-user')].some(e => e.textContent.includes('Carry on.')) \
         && !!document.querySelector('.thread.thread-inferred') \
         && getComputedStyle(document.querySelector('.thread.thread-inferred'), '::before').content.includes('matched by folder')",
        "the working agent's thread, matched by folder",
    )
    .await;
    page.eval("history.back()").await.expect("back");
    segment_shows(page, bridge, "done", DONE).await;
}

/// Opens the finished agent: its thread renders from the realistic
/// transcript, summary-first: the last prompt and the bridge's headline
/// (from the fake summarizer), and the reply folded behind "Show full
/// turn" with everything Claude Code recorded as user input that the user
/// did not type: a subagent's report, task notifications and the `!`
/// command, each an aside, never the user's message. The prompt the user
/// queued is theirs. Injected context (the compact summary, caveats,
/// reminders) never shows. Over plain HTTP the browser can't record, so
/// there is no mic to tap.
async fn thread(page: &Page<'_>, bridge: &Bridge) {
    open_card(page, bridge, DONE).await;
    expect(
        page,
        bridge,
        &format!(
            "!document.querySelector('.mic-fab, .mic-button') \
             && [...document.querySelectorAll('.thread .turn-start .msg-user')].some(e => e.textContent.includes({})) \
             && [...document.querySelectorAll('.thread .turn-headline h3')].at(-1)?.textContent === {} \
             && {} && {}",
            js(DONE_PROMPT),
            js(HEADLINE),
            visible(".thread .msg-assistant", DONE_REPLY, false),
            visible(".thread .aside", DONE_REPORT_LABEL, false),
        ),
        "detail shows the turn's headline, its reply collapsed",
    )
    .await;
    fits_narrow(page, bridge, "thread").await;
    click_last(page, ".thread .turn-toggle").await;
    expect(
        page,
        bridge,
        &format!(
            "[...document.querySelectorAll('.thread .turn-toggle')].at(-1)?.getAttribute('aria-expanded') === 'true' \
             && {} && {} && {} && {} && {}",
            visible(".thread .msg-assistant", DONE_REPLY, true),
            visible(".thread .aside", DONE_REPORT_LABEL, true),
            visible(".thread .aside", DONE_TASK_LABEL, true),
            visible(".thread .aside", DONE_SHELL_LABEL, true),
            visible(".thread .msg-user", DONE_QUEUED, true),
        ),
        "show full turn reveals the reply, the asides and the queued prompt",
    )
    .await;
    let users = page
        .eval("[...document.querySelectorAll('.thread .msg-user')].map(e => e.textContent)")
        .await
        .expect("evaluates");
    let users: Vec<String> = serde_json::from_value(users).expect("strings");
    for text in &users {
        for not_theirs in [DONE_REPORT, DONE_TASK_LABEL, "git status --short"] {
            assert!(
                !text.contains(not_theirs),
                "shown as the user's: {text:?} (contains {not_theirs:?})"
            );
        }
    }
    let body = page
        .eval("document.querySelector('.thread').textContent")
        .await
        .expect("evaluates");
    for injected in INJECTED {
        assert!(
            !body.as_str().unwrap_or_default().contains(injected),
            "injected text shown in the thread: {injected:?}"
        );
    }
}

/// Whether the latest turn's head is followed by a TL;DR card.
const LAST_TURN_HAS_TLDR: &str = "!![...document.querySelectorAll('.thread .turn-headline')].at(-1)\
     ?.nextElementSibling?.querySelector('.tldr')";

/// "Summarise" on the finished agent's last turn: a short turn, so it has
/// no TL;DR card of its own; asking makes one (from the fake summarizer)
/// inline under the turn's head, and asking again hides it.
async fn summarise(page: &Page<'_>, bridge: &Bridge) {
    assert_eq!(
        page.eval(LAST_TURN_HAS_TLDR).await.expect("evaluates"),
        serde_json::json!(false),
        "a short turn has no TL;DR card until asked"
    );
    click_last(page, ".thread .turn-summarise").await;
    expect(
        page,
        bridge,
        &format!(
            "[...document.querySelectorAll('.thread .turn-summarise')].at(-1)?.getAttribute('aria-expanded') === 'true' \
             && {LAST_TURN_HAS_TLDR} \
             && [...document.querySelectorAll('.thread .turn-headline')].at(-1).nextElementSibling\
                  .querySelector('.tldr-lede')?.textContent === {}",
            js(TLDR_OUTCOME)
        ),
        "summarise shows the turn's TL;DR under its head",
    )
    .await;
    fits_narrow(page, bridge, "summarised thread").await;
    click_last(page, ".thread .turn-summarise").await;
    expect(
        page,
        bridge,
        &format!(
            "!({LAST_TURN_HAS_TLDR}) \
             && [...document.querySelectorAll('.thread .turn-summarise')].at(-1)?.getAttribute('aria-expanded') === 'false'"
        ),
        "summarise again hides the card",
    )
    .await;
}

/// Opens the blocked agent: its dialog's options show as chips.
async fn blocked_chips(page: &Page<'_>, bridge: &Bridge) {
    page.eval("history.back()").await.expect("back");
    expect(
        page,
        bridge,
        "location.pathname === '/' && !!document.querySelector('#tab-blocked')",
        "back on triage",
    )
    .await;
    segment_shows(page, bridge, "blocked", BLOCKED).await;
    click(page, ".agent-card").await;
    expect(
        page,
        bridge,
        "location.pathname.startsWith('/agent/') && document.querySelectorAll('.chips .chip').length >= 2",
        "blocked agent shows option chips",
    )
    .await;
    let chips = page
        .eval("[...document.querySelectorAll('.chips .chip')].map(e => e.textContent)")
        .await
        .expect("evaluates");
    assert!(
        chips.to_string().contains("Yes"),
        "the permission prompt's options: {chips}"
    );
    fits_narrow(page, bridge, "blocked detail").await;
}

/// The blocked agent's "Yes" chip is shown and may be tapped.
const YES_READY: &str = "[...document.querySelectorAll('.chips .chip')].some(c => c.textContent.trim() === 'Yes' && !c.disabled)";

/// Watches the chips from now on: `window.chipsLost` turns true if the
/// dialog's chips ever disappear, even for a moment.
const WATCH_CHIPS: &str = "
    window.chipsLost = false;
    window.chipsWatch?.disconnect();
    window.chipsWatch = new MutationObserver(() => {
        if (document.querySelectorAll('.chips .chip').length < 2) chipsLost = true;
    });
    chipsWatch.observe(document.body, { childList: true, subtree: true });
";

/// The phone puts the tab away with `pending` reads going as `net`
/// (see `PAGE_HOOKS` in `e2e::app`): hidden, the stream killed, frozen,
/// then resumed and shown. Returns once the app has re-read the dialog at
/// least twice since (the first read on return, and the one after it
/// failed or was given up on). The blocked agent's screen ticks, so every
/// read differs from the last.
async fn background_and_return(page: &Page<'_>, bridge: &Bridge, net: &str) {
    let before = page.eval("pendingReads").await.expect("evaluates");
    set_visible(page, false).await;
    page.eval(&format!(
        "pendingNet = {}; sockets.forEach(s => s.close())",
        js(net)
    ))
    .await
    .expect("kills the stream");
    page.call(
        "Page.setWebLifecycleState",
        serde_json::json!({"state": "frozen"}),
    )
    .await
    .expect("freezes");
    page.call(
        "Page.setWebLifecycleState",
        serde_json::json!({"state": "active"}),
    )
    .await
    .expect("resumes");
    set_visible(page, true).await;
    expect(
        page,
        bridge,
        &format!("pendingReads >= {} + 2", before.as_u64().unwrap_or(0)),
        &format!("the dialog is re-read after returning ({net})"),
    )
    .await;
}

/// Leaving the app with a dialog unanswered and coming back keeps its
/// chips: a re-read that fails on the way keeps the dialog shown (waiting
/// for a good read before the chips may be tapped again), and one that
/// never answers is given up on and retried rather than holding the chips
/// forever. The chips never vanish, not even for a moment.
async fn chips_survive_background(page: &Page<'_>, bridge: &Bridge) {
    expect(page, bridge, YES_READY, "chips ready before leaving").await;
    page.eval(WATCH_CHIPS).await.expect("watches the chips");

    background_and_return(page, bridge, "fail").await;
    page.eval("pendingNet = 'pass'")
        .await
        .expect("network back");
    expect(
        page,
        bridge,
        YES_READY,
        "chips ready again after a failed re-read",
    )
    .await;

    background_and_return(page, bridge, "hang").await;
    page.eval("pendingNet = 'pass'")
        .await
        .expect("network back");
    expect(
        page,
        bridge,
        YES_READY,
        "chips ready again after a hung re-read",
    )
    .await;
    assert_eq!(
        page.eval("chipsLost").await.expect("evaluates"),
        serde_json::Value::Bool(false),
        "the chips disappeared while the app came back"
    );
    page.eval("chipsWatch.disconnect()")
        .await
        .expect("stops watching");
}

/// Settings (drawn by the extras WASM, loaded on demand through
/// module-boot.js) shows the app's and the bridge's builds, the same
/// commit here (both built from this tree), so no update banner.
async fn versions(page: &Page<'_>, bridge: &Bridge) {
    click(page, ".dock a[href='/settings']").await;
    expect(
        page,
        bridge,
        "location.pathname === '/settings' \
         && !!globalThis.passporterModules?.extras \
         && /^[0-9a-f]{7,}(-dirty)?$/.test(document.querySelector('.version-app .mono')?.textContent) \
         && /^[0-9a-f]{7,}(-dirty)?$/.test(document.querySelector('.version-bridge')?.textContent)",
        "settings shows both builds",
    )
    .await;
    let shown = page
        .eval(
            "[document.querySelector('.version-app').textContent, \
              document.querySelector('.version-bridge').textContent, \
              !!document.querySelector('.update-prompt')]",
        )
        .await
        .expect("evaluates");
    let (app, bridge_sha, banner): (String, String, bool) =
        serde_json::from_value(shown).expect("reads the builds");
    let commit = |sha: &str| sha.trim_end_matches("-dirty").to_owned();
    assert!(app.contains(" · built "), "the build time is shown: {app}");
    assert!(
        app.starts_with(&commit(&bridge_sha)),
        "app {app} and bridge {bridge_sha} are built from one commit"
    );
    assert!(!banner, "no update banner when the builds match");
}

/// What the new agent is asked first.
const NEW_AGENT_PROMPT: &str = "Add a changelog entry for the gizmo fix.";

/// Simulate an OS keyboard that shrinks the visual viewport while leaving
/// the layout viewport alone, then check typing and submitting.
async fn keyboard_layout(page: &Page<'_>, bridge: &Bridge, field: &str, button: &str) {
    page.eval(&format!(
        r"document.querySelector({}).focus();
          Object.defineProperty(visualViewport, 'height', {{configurable: true, value: 300}});
          visualViewport.dispatchEvent(new Event('resize'));",
        js(field)
    ))
    .await
    .expect("opens simulated keyboard");
    let above_keyboard = |selector| {
        format!(
            r"(() => {{
                const box = document.querySelector({}).getBoundingClientRect();
                return box.top >= visualViewport.offsetTop && box.bottom <=
                    visualViewport.offsetTop + visualViewport.height;
            }})()",
            js(selector)
        )
    };
    expect(
        page,
        bridge,
        &above_keyboard(field),
        "the focused field is above the keyboard",
    )
    .await;
    // In a short viewport the sheet can scroll to Start.
    page.eval(&format!(
        "document.querySelector({}).closest('.sheet')?.scrollBy(0, 300);",
        js(button)
    ))
    .await
    .expect("scrolls the sheet, if present");
    expect(
        page,
        bridge,
        &above_keyboard(button),
        "submit is reachable above the keyboard",
    )
    .await;
    page.eval(
        "document.activeElement.blur();
         delete visualViewport.height;
         visualViewport.dispatchEvent(new Event('resize'));",
    )
    .await
    .expect("closes simulated keyboard");
    expect(
        page,
        bridge,
        "getComputedStyle(document.documentElement).getPropertyValue('--viewport-bottom-inset') === '0px'",
        "the viewport inset clears when the keyboard closes",
    )
    .await;
}

/// [`phone_resume_a_running_session`]'s steps, from triage.
async fn resume_a_live_session(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr) {
    expect(
        page,
        bridge,
        "location.pathname === '/' && !!document.querySelector('.history-button:not([hidden])')",
        "triage offers the search",
    )
    .await;
    click(page, ".history-button").await;
    expect(
        page,
        bridge,
        "location.pathname === '/history' && !!document.querySelector('.history-input')",
        "the search opens",
    )
    .await;
    page.eval("document.querySelector('.history-input').focus()")
        .await
        .expect("focus");
    page.insert_text("release notes").await.expect("types");
    let hit = "[...document.querySelectorAll('.history-results li')] \
                 .find(li => li.querySelector('.history-snippet')?.textContent.toLowerCase().includes('release notes'))";
    expect(
        page,
        bridge,
        &format!("!!{hit}?.querySelector('button:not([disabled])')"),
        "the finished agent's session is found",
    )
    .await;
    page.eval(&format!("{hit}.querySelector('button').click()"))
        .await
        .expect("taps Resume");
    expect(
        page,
        bridge,
        &format!(
            "location.pathname.startsWith({}) && !document.querySelector('.history-failed')",
            js(&format!("/agent/{DONE_PANE}"))
        ),
        "Resume opens the agent that has the session",
    )
    .await;
    assert!(herdr.started().is_empty(), "nothing was started");
}

/// Starts a new agent from triage: the `+` beside the segments opens the
/// sheet with the bridge's lone project picked, a typed first prompt goes
/// with it, and the app opens the new agent. The fake herdr saw one start
/// in the project folder, with no native arguments, and the prompt.
async fn new_agent(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr, world: &World) {
    click(page, ".dock-link[href='/']").await;
    expect(
        page,
        bridge,
        "location.pathname === '/' && !!document.querySelector('.triage-dock .new-agent-button')",
        "triage offers a new agent",
    )
    .await;
    click(page, ".new-agent-button").await;
    expect(
        page,
        bridge,
        &format!(
            "[...document.querySelectorAll('.new-agent-sheet .option-chip')] \
               .some(c => c.textContent === {} && c.getAttribute('aria-checked') === 'true') \
             && !document.querySelector('.new-agent-start').disabled",
            js(SPAWN_PROJECT)
        ),
        "the sheet with the lone project picked",
    )
    .await;
    fits_narrow(page, bridge, "new agent sheet").await;
    keyboard_layout(page, bridge, "#new-agent-prompt", ".new-agent-start").await;
    page.eval("document.querySelector('#new-agent-prompt').focus()")
        .await
        .expect("focus");
    page.insert_text(NEW_AGENT_PROMPT).await.expect("types");
    click(page, ".new-agent-start").await;
    expect(
        page,
        bridge,
        "location.pathname.startsWith('/agent/w') && !document.querySelector('.new-agent-sheet')",
        "the new agent opens",
    )
    .await;
    let started = herdr.started();
    let [
        Started {
            pane,
            kind,
            args,
            cwd,
        },
    ] = started.as_slice()
    else {
        panic!("one agent started: {started:?}");
    };
    assert_eq!(kind, "claude");
    assert!(args.is_empty(), "no native arguments: {args:?}");
    assert_eq!(cwd, &world.spawn_projects[0].1);
    let path = page.eval("location.pathname").await.expect("evaluates");
    assert!(
        path.as_str()
            .is_some_and(|p| p.starts_with(&format!("/agent/{pane}"))),
        "opened {path}, started in {pane}"
    );
    until(bridge, "the first prompt reaches the new agent", || {
        herdr
            .prompted()
            .iter()
            .any(|p| &p.pane == pane && p.text == NEW_AGENT_PROMPT)
    })
    .await;
}

/// Runs a runbook from triage: the terminal button in the triage header
/// opens the Runbooks sheet, a tap on the runbook asks first, showing its
/// exact argv, and Run starts it in its own herdr tab. The fake herdr's
/// shell runs the one line the bridge typed (the bridge's runner on a
/// spec file), and the sheet follows the run to exit 0 with its output.
async fn runbook(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr) {
    click(page, ".dock-link[href='/']").await;
    expect(
        page,
        bridge,
        "location.pathname === '/' && !!document.querySelector('.page-header .runbooks-button')",
        "triage offers runbooks",
    )
    .await;
    click(page, ".runbooks-button").await;
    expect(
        page,
        bridge,
        &format!(
            "[...document.querySelectorAll('.runbooks-sheet .runbook-name')].some(n => n.textContent === {})",
            js(RUNBOOK)
        ),
        "the sheet lists the runbook",
    )
    .await;
    fits_narrow(page, bridge, "runbooks sheet").await;
    click(page, ".runbook-row").await;
    let argv = RUNBOOK_ARGV.join(" ");
    expect(
        page,
        bridge,
        &format!(
            "document.querySelector('.runbook-argv')?.textContent === {}",
            js(&argv)
        ),
        "the confirm shows the exact argv",
    )
    .await;
    assert!(herdr.typed().is_empty(), "nothing runs before the confirm");
    click(page, ".runbook-run").await;
    expect(
        page,
        bridge,
        "(document.querySelector('.runbook-run-status')?.textContent ?? '').includes('Done · exit 0') \
         && (document.querySelector('.runbook-lines')?.textContent ?? '').includes('hello-from-a-runbook')",
        "the run ends with exit 0 and its output",
    )
    .await;
    let typed = herdr.typed();
    let [(_, line)] = typed.as_slice() else {
        panic!("one line typed: {typed:?}");
    };
    assert!(line.contains(" runbook "), "the runner on a spec: {line}");
    assert!(
        !line.contains("echo"),
        "argv never reaches the shell: {line}"
    );
    page.eval("document.querySelector('.runbooks-sheet .sheet-header .icon-button').click()")
        .await
        .expect("closes the sheet");
}

/// The finished agent ended on a question, so its composer offers the
/// fake summarizer's reply: a double tap on it sends it once, at once, as a
/// prompt (the bridge's audit log), and leaves a typed draft alone.
async fn suggested_reply(page: &Page<'_>, bridge: &Bridge) {
    expect(
        page,
        bridge,
        &visible(".suggestions .chip-suggestion", SUGGESTED, true),
        "the suggested reply",
    )
    .await;
    type_draft(page, "A draft").await;
    page.eval(
        "{
            const chip = document.querySelector('.chip-suggestion');
            chip.click();
            chip.click();
        }",
    )
    .await
    .expect("double-taps the suggestion");
    prompt_reaches_bridge(bridge, SUGGESTED, "the suggested reply").await;
    // Settled: nothing left to send (a second send would still be queued
    // or on its way).
    expect(
        page,
        bridge,
        "document.querySelector('#reply-text')?.value === 'A draft' \
         && !document.querySelector('.outbox-queued, .outbox-sending')",
        "the draft is left as typed and the outbox is settled",
    )
    .await;
    assert_eq!(
        prompts_executed(bridge, SUGGESTED),
        1,
        "a double tap sends once\n--- audit ---\n{}",
        bridge.audit()
    );
    type_draft(page, "").await;
}

/// Dictation as the app does it, on a secure origin: the agent's screen
/// loads the dictation WASM through the app's own loader, and a tap on the
/// dock's mic reaches `getUserMedia` (counted by a wrapper) and shows it;
/// a second tap sends what was heard to the agent: the prompt reaches the
/// bridge's actions endpoint (its audit log). The dock's is the only mic:
/// the composer has none, and the dock has none on triage, where there is
/// no one to dictate to. Before dictating, a suggested reply
/// ([`suggested_reply`]).
async fn app_dictation(page: &Page<'_>, bridge: &Bridge) {
    segment_shows(page, bridge, "done", DONE).await;
    expect(
        page,
        bridge,
        "!document.querySelector('.mic-fab')",
        "no dock mic on triage",
    )
    .await;
    open_card(page, bridge, DONE).await;
    expect(
        page,
        bridge,
        "document.querySelector('.mic-fab:not([disabled])')?.getAttribute('aria-pressed') === 'false' \
         && !!document.querySelector('.composer') \
         && !document.querySelector('.composer [class*=\"mic\"]') \
         && document.querySelectorAll('.mic-fab, .mic-button').length === 1",
        "the agent's screen shows the dock mic and no composer mic",
    )
    .await;
    suggested_reply(page, bridge).await;
    page.eval(
        "window.gum = 0;
        const media = navigator.mediaDevices;
        const open = media.getUserMedia.bind(media);
        media.getUserMedia = (constraints) => { gum += 1; return open(constraints); };",
    )
    .await
    .expect("counts microphone opens");
    tap_mic(page).await;
    expect(
        page,
        bridge,
        &format!("gum === 1 && {RECORDING}"),
        "the dock mic opens the microphone and records",
    )
    .await;
    tap_mic(page).await;
    prompt_reaches_bridge(bridge, DICTATED, "the dictated prompt").await;
    expect(
        page,
        bridge,
        "document.querySelector('.mic-fab')?.getAttribute('aria-pressed') === 'false' \
         && document.querySelector('#reply-text')?.value === ''",
        "the mic is free and the composer empty after sending",
    )
    .await;
}

/// What the photo scenario types with its picture.
const PHOTO_PROMPT: &str = "What is on this board?";

/// Hands the attach button in `composer` a picture drawn in the page, as
/// the phone's picker would.
async fn pick_photo(page: &Page<'_>, composer: &str) {
    page.eval(
        &"new Promise((ok) => {
            const canvas = document.createElement('canvas');
            canvas.width = 3000;
            canvas.height = 2000;
            const g = canvas.getContext('2d');
            g.fillStyle = '#1b5e20';
            g.fillRect(0, 0, 3000, 2000);
            g.fillStyle = '#ffd54f';
            g.fillRect(400, 300, 900, 600);
            canvas.toBlob((blob) => {
                const input = document.querySelector('COMPOSER .attach-button input[type=file]');
                const files = new DataTransfer();
                files.items.add(new File([blob], 'board.png', { type: 'image/png' }));
                input.files = files.files;
                input.dispatchEvent(new Event('change', { bubbles: true }));
                ok(true);
            }, 'image/png');
        })"
        .replace("COMPOSER", composer),
    )
    .await
    .expect("picks a photo");
}

/// A photo from the composer: a picture drawn in the page is handed to
/// the attach button's file input (as the phone's picker would), its
/// preview shows it uploading and then attached while Send waits, and
/// Send delivers a line naming the stored file, a JPEG in the bridge's
/// private attachments dir, then the typed words.
async fn photo(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr, state_dir: &Path) {
    type_draft(page, PHOTO_PROMPT).await;
    pick_photo(page, ".composer").await;
    expect(
        page,
        bridge,
        "!!document.querySelector('.attach-slot .attach-preview canvas')",
        "the photo's preview",
    )
    .await;
    expect(
        page,
        bridge,
        &visible(".attach-status", "Photo attached", true),
        "the photo uploads",
    )
    .await;
    expect(
        page,
        bridge,
        "!document.querySelector('.send-button').disabled",
        "Send is ready once the photo is on the bridge",
    )
    .await;
    click(page, ".send-button").await;
    let sent = sent_with(bridge, herdr, PHOTO_PROMPT).await;
    let dir = std::fs::canonicalize(state_dir.join("attachments")).expect("attachments dir");
    let path = attached_path(&sent, "Attached image: ", PHOTO_PROMPT);
    assert!(
        path.starts_with(&dir) && path.extension().is_some_and(|e| e == "jpg"),
        "names a stored JPEG: {sent}"
    );
    let stored = std::fs::read(&path).expect("the file the agent is pointed at");
    assert!(stored.starts_with(&[0xFF, 0xD8, 0xFF]), "a JPEG");
    assert!(
        bridge.audit().contains("\"attachments\":[{\"id\""),
        "the audit lists the attachment\n{}",
        bridge.audit()
    );
    expect(
        page,
        bridge,
        "!document.querySelector('.attach-preview') \
         && document.querySelector('#reply-text')?.value === ''",
        "the composer is empty again",
    )
    .await;
}

/// The prompt ending in `words` once it reaches the agent.
async fn sent_with(bridge: &Bridge, herdr: &FakeHerdr, words: &str) -> String {
    until(
        bridge,
        "the prompt with the attachment reaches the agent",
        || herdr.prompted().iter().any(|p| p.text.ends_with(words)),
    )
    .await;
    herdr
        .prompted()
        .into_iter()
        .find(|p| p.text.ends_with(words))
        .map(|p| p.text)
        .unwrap_or_default()
}

/// The path `sent` names after `label`, checking the typed `words` come
/// after it (last, so Claude Code's `@` completion never takes the Enter).
fn attached_path(sent: &str, label: &str, words: &str) -> PathBuf {
    let (line, typed) = sent.split_once("\n\n").expect("a line, then the words");
    assert_eq!(typed, words, "{sent}");
    let path = line.strip_prefix(label).expect("an attachment line");
    PathBuf::from(path.trim_start_matches('@'))
}

/// What the file scenario types with its file.
const FILE_PROMPT: &str = "Summarise these notes";

/// A file from the composer: a text file handed to the same input shows
/// its icon and name (no thumbnail), uploads as it is, and Send names the
/// stored copy, its bytes untouched and its name kept, then the words.
async fn file(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr, state_dir: &Path) {
    type_draft(page, FILE_PROMPT).await;
    page.eval(
        "(() => {
            const input = document.querySelector('.attach-button input[type=file]');
            const files = new DataTransfer();
            files.items.add(new File(['line one\\nline two\\n'], 'meeting notes.txt', { type: 'text/plain' }));
            input.files = files.files;
            input.dispatchEvent(new Event('change', { bubbles: true }));
            return true;
        })()",
    )
    .await
    .expect("picks a file");
    expect(
        page,
        bridge,
        &visible(".attach-status", "meeting notes.txt attached", true),
        "the file uploads",
    )
    .await;
    expect(
        page,
        bridge,
        "!document.querySelector('.attach-preview canvas') \
         && !!document.querySelector('.attach-thumb svg')",
        "a file shows an icon, not a thumbnail",
    )
    .await;
    click(page, ".send-button").await;
    let sent = sent_with(bridge, herdr, FILE_PROMPT).await;
    let path = attached_path(&sent, "Attached file: ", FILE_PROMPT);
    let dir = std::fs::canonicalize(state_dir.join("attachments")).expect("attachments dir");
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    assert!(
        path.starts_with(&dir) && name.ends_with("--meeting_notes.txt"),
        "names the stored file under its safe name: {sent}"
    );
    assert_eq!(
        std::fs::read(&path).expect("the file the agent is pointed at"),
        b"line one\nline two\n"
    );
    expect(
        page,
        bridge,
        "!document.querySelector('.attach-preview') \
         && document.querySelector('#reply-text')?.value === ''",
        "the composer is empty again",
    )
    .await;
}

/// What the video scenario types before the video's own words arrive.
const VIDEO_PROMPT: &str = "In the kitchen:";

/// Hands the composer's attach button a video of just over two chunks: a
/// real clip, padded with an (ignored) `free` box. The same file each time.
async fn pick_video(page: &Page<'_>, clip: &str) {
    page.eval(&format!(
        "(() => {{
            const clip = Uint8Array.from(atob('{clip}'), (c) => c.charCodeAt(0));
            const free = new Uint8Array(9 * 1024 * 1024);
            new DataView(free.buffer).setUint32(0, free.length);
            free.set([0x66, 0x72, 0x65, 0x65], 4);
            const file = new File([clip, free], 'my kitchen.mp4', {{ type: 'video/mp4', lastModified: 1762500000000 }});
            const picked = new DataTransfer();
            picked.items.add(file);
            const input = document.querySelector('.composer .attach-button input[type=file]');
            input.files = picked.files;
            input.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return true;
        }})()"
    ))
    .await
    .expect("picks a video");
}

/// Has every chunk's offset noted in `sessionStorage`, and those `fails`
/// (script, of `offset` and `tries`, the chunks before) is true for dropped
/// like a lost connection.
async fn watch_chunks(page: &Page<'_>, fails: &str) {
    page.eval(&format!(
        "(() => {{
            const real = window.fetch;
            sessionStorage.chunks = '';
            let tries = 0;
            window.fetch = (request, ...rest) => {{
                if (request.method === 'PATCH') {{
                    const offset = Number(request.headers.get('Upload-Offset'));
                    sessionStorage.chunks += offset + ' ';
                    if (((offset, tries) => {fails})(offset, tries++))
                        return Promise.reject(new TypeError('dropped'));
                }}
                return real.call(window, request, ...rest);
            }};
            return true;
        }})()"
    ))
    .await
    .expect("watches the chunks");
}

/// A video from the composer. It uploads in chunks, over a dropped
/// connection and while the user looks at another screen; what is said in
/// it joins the typed words, once, for the user to send; and the agent is
/// pointed at its page. One cut short by the app going away carries on
/// where it was when it is picked again.
async fn video(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr, state_dir: &Path) {
    let made = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=5:d=3"])
        .args(["-f", "lavfi", "-i", "sine=f=300:d=3"])
        .args(["-movflags", "frag_keyframe+empty_moov", "-f", "mp4", "-"])
        .output()
        .expect("ffmpeg runs");
    assert!(made.status.success(), "{made:?}");
    let clip = base64(&made.stdout);
    let attached = visible(".attach-status", "my kitchen.mp4 attached", true);

    type_draft(page, VIDEO_PROMPT).await;
    watch_chunks(page, "tries === 1").await;
    pick_video(page, &clip).await;
    expect(
        page,
        bridge,
        "!!document.querySelector('.attach-uploading') \
         && document.querySelector('.send-button').disabled",
        "Send waits for the video",
    )
    .await;
    fits_narrow(page, bridge, "a video uploading").await;
    // The prompts before left the agent working.
    herdr.set_status(DONE_PANE, Status::Done);
    leave_and_reopen(page, bridge, DONE_PANE).await;
    expect(page, bridge, &attached, "it uploaded meanwhile").await;
    let words = format!("{VIDEO_PROMPT} {DICTATED}");
    let shows_words = format!(
        "document.querySelector('#reply-text')?.value === {}",
        js(&words)
    );
    expect(page, bridge, &shows_words, "its words join the draft").await;
    expect(
        page,
        bridge,
        "sessionStorage.chunks === '0 4194304 4194304 8388608 '",
        "the dropped chunk alone was sent again",
    )
    .await;
    click(page, ".send-button").await;
    let sent = sent_with(bridge, herdr, &words).await;
    let notes = attached_path(&sent, "Attached video: ", &words);
    let dir = std::fs::canonicalize(state_dir.join("videos")).expect("videos dir");
    assert!(
        notes.starts_with(&dir) && notes.ends_with("my_kitchen/index.md"),
        "{sent}"
    );
    let page_text = std::fs::read_to_string(&notes).expect("the page");
    assert!(page_text.contains(DICTATED), "{page_text}");

    // The app goes away while the second chunk can't get through.
    watch_chunks(page, "offset > 0").await;
    pick_video(page, &clip).await;
    expect(
        page,
        bridge,
        &visible(".attach-status", "44%", true),
        "one chunk is through",
    )
    .await;
    herdr.set_status(DONE_PANE, Status::Done);
    page.eval("location.href = '/'").await.expect("restarts");
    expect(
        page,
        bridge,
        "!!document.querySelector('.agent-card') && !document.querySelector('#reply-text')",
        "the app is back, without the file",
    )
    .await;
    open_done(page, bridge, DONE_PANE).await;
    expect(
        page,
        bridge,
        "!!document.querySelector('#reply-text') && !document.querySelector('.attach-preview')",
        "the agent again",
    )
    .await;
    watch_chunks(page, "false").await;
    pick_video(page, &clip).await;
    expect(page, bridge, &attached, "the rest uploads").await;
    expect(
        page,
        bridge,
        "sessionStorage.chunks === '4194304 8388608 '",
        "only the rest",
    )
    .await;
    // Removed, the bridge deletes it: only the one that was sent is left.
    click(page, ".attach-preview button").await;
    until(bridge, "the bridge deletes the removed video", || {
        std::fs::read_dir(&dir).is_ok_and(|all| all.count() == 1)
    })
    .await;
}

/// `bytes` in base64, for a script.
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for group in bytes.chunks(3) {
        let at = |i: usize| u32::from(group.get(i).copied().unwrap_or(0));
        let bits = at(0) << 16 | at(1) << 8 | at(2);
        for i in 0..4 {
            let digit = DIGITS[(bits >> (18 - 6 * i) & 63) as usize];
            text.push(if i > group.len() {
                '='
            } else {
                char::from(digit)
            });
        }
    }
    text
}

/// What the scenario with several attachments types with them.
const SEVERAL_PROMPT: &str = "Compare all of these";

/// Hands the composer's attach button `files` (script making an array of
/// `File`s) in one go, as the phone's picker does when several are chosen.
async fn pick_several(page: &Page<'_>, files: &str) {
    page.eval(&format!(
        "(async () => {{
            const board = (colour, name) => new Promise((ok) => {{
                const canvas = document.createElement('canvas');
                canvas.width = 3000;
                canvas.height = 2000;
                const g = canvas.getContext('2d');
                g.fillStyle = colour;
                g.fillRect(0, 0, 3000, 2000);
                canvas.toBlob((blob) => ok(new File([blob], name, {{ type: 'image/png' }})), 'image/png');
            }});
            const note = (name) => new File([name], name, {{ type: 'text/plain' }});
            const input = document.querySelector('.composer .attach-button input[type=file]');
            const picked = new DataTransfer();
            for (const file of {files}) picked.items.add(file);
            input.files = picked.files;
            input.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return input.multiple;
        }})()"
    ))
    .await
    .map(|multiple| assert_eq!(multiple, serde_json::Value::Bool(true), "the picker offers several"))
    .expect("picks several");
}

/// Several attachments on one message: two photos and two files picked
/// together, then another picked after, each get their own preview; one
/// can be removed alone; and Send names the rest in the order they were
/// picked. More than a message takes is refused, keeping the first ten.
async fn several(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr) {
    let previews = |n: usize| {
        format!(
            "document.querySelectorAll('.attach-preview').length === {n} \
             && document.querySelectorAll('.attach-uploading, .attach-failed').length === 0"
        )
    };
    type_draft(page, SEVERAL_PROMPT).await;
    pick_several(
        page,
        "[await board('#1b5e20', 'a.png'), note('one.txt'), await board('#b71c1c', 'b.png'), note('two.txt')]",
    )
    .await;
    pick_several(page, "[note('three.txt')]").await;
    expect(page, bridge, &previews(5), "all five upload").await;
    expect(
        page,
        bridge,
        "(() => {
            const pixel = (at) => {
                const canvas = document.querySelectorAll('.attach-preview')[at].querySelector('canvas');
                return [...canvas.getContext('2d').getImageData(5, 5, 1, 1).data.slice(0, 3)].join();
            };
            return pixel(0) === '27,94,32' && pixel(2) === '183,28,28';
        })()",
        "each photo has its own thumbnail",
    )
    .await;
    fits_narrow(page, bridge, "several attachments").await;
    page.eval("document.querySelectorAll('.attach-preview')[1].querySelector('button').click()")
        .await
        .expect("removes one.txt");
    expect(page, bridge, &previews(4), "only that one goes").await;
    click(page, ".send-button").await;
    let sent = sent_with(bridge, herdr, SEVERAL_PROMPT).await;
    let (lines, _) = sent.split_once("\n\n").expect("lines, then the words");
    let kinds: Vec<_> = lines
        .lines()
        .map(|line| {
            let (what, path) = line.split_once(": ").expect("an attachment line");
            let path = path.trim_start_matches('@');
            assert!(Path::new(path).is_file(), "a stored file: {sent}");
            (what, path.rsplit("--").next().unwrap_or_default())
        })
        .collect();
    assert!(
        matches!(
            kinds.as_slice(),
            [
                ("Attached image", _),
                ("Attached image", _),
                ("Attached file", "two.txt"),
                ("Attached file", "three.txt"),
            ]
        ),
        "in the order picked: {sent}"
    );
    expect(
        page,
        bridge,
        "!document.querySelector('.attach-preview')",
        "all leave the composer",
    )
    .await;
    pick_several(
        page,
        "Array.from({ length: 12 }, (_, i) => note(`n${i}.txt`))",
    )
    .await;
    expect(page, bridge, &previews(10), "the first ten are taken").await;
    expect(
        page,
        bridge,
        "document.body.textContent.includes('A message takes at most 10 attachments.')",
        "and the user is told why",
    )
    .await;
    page.eval(
        "document.querySelectorAll('.attach-preview button').forEach((remove) => remove.click())",
    )
    .await
    .expect("removes them all");
    expect(page, bridge, &previews(0), "the composer is empty again").await;
}

/// Terminal mode on the finished agent, whose reply asks for a `!`
/// command in its session and offers a decoy for another terminal: both
/// show as chips, in order; tapping the `!` one and confirming "Run here
/// (!)" types exactly `!<command>` into the agent (the fake herdr's
/// `agent.prompt`), and nothing of the decoy.
async fn command_from_message(page: &Page<'_>, bridge: &Bridge, herdr: &FakeHerdr) {
    // The prompts before left the agent working; back at its prompt.
    herdr.set_status(DONE_PANE, Status::Done);
    expect(
        page,
        bridge,
        &format!(
            "(() => {{ const chips = [...document.querySelectorAll('.command-strip .command-chip')]; \
               return chips.length === 2 \
                 && chips[0].querySelector('.command-chip-text')?.textContent === {} \
                 && chips[0].querySelector('.command-badge')?.textContent === '!' \
                 && chips[1].querySelector('.command-chip-text')?.textContent === {}; }})()",
            js(DONE_COMMAND),
            js(DONE_DECOY)
        ),
        "the message's command and its decoy as chips",
    )
    .await;
    fits_narrow(page, bridge, "agent with commands").await;
    page.eval(&format!(
        "[...document.querySelectorAll('.command-chip')] \
           .find(c => c.querySelector('.command-chip-text').textContent === {}).click()",
        js(DONE_COMMAND)
    ))
    .await
    .expect("taps the command's chip");
    expect(
        page,
        bridge,
        &format!(
            "document.querySelector('.command-confirm .command-text')?.textContent === {} \
             && [...document.querySelectorAll('.command-confirm button')] \
                  .some(b => b.textContent === 'Run here (!)' && !b.disabled)",
            js(DONE_COMMAND)
        ),
        "the confirm shows the exact command",
    )
    .await;
    assert!(
        herdr.prompted().iter().all(|p| !p.text.starts_with('!')),
        "nothing runs before the confirm"
    );
    page.eval(
        "[...document.querySelectorAll('.command-confirm button')] \
           .find(b => b.textContent === 'Run here (!)').click()",
    )
    .await
    .expect("confirms");
    let want = format!("!{DONE_COMMAND}");
    until(bridge, "the command reaches herdr", || {
        herdr
            .prompted()
            .iter()
            .any(|p| p.pane == DONE_PANE && p.text == want)
    })
    .await;
    expect(
        page,
        bridge,
        "!document.querySelector('.command-confirm')",
        "the confirm closes once sent",
    )
    .await;
    let bangs: Vec<_> = herdr
        .prompted()
        .into_iter()
        .filter(|p| p.text.starts_with('!'))
        .collect();
    assert_eq!(bangs.len(), 1, "exactly one command: {bangs:?}");
    assert!(
        herdr
            .typed()
            .iter()
            .all(|(_, line)| !line.contains(DONE_DECOY)),
        "the decoy never ran"
    );
}

/// The MVP phone over plain HTTP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_smoke() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    triage(&page, bridge).await;
    folder_matched_thread(&page, bridge).await;
    thread(&page, bridge).await;
    keyboard_layout(&page, bridge, "#reply-text", ".composer .send-button").await;
    summarise(&page, bridge).await;
    blocked_chips(&page, bridge).await;
    chips_survive_background(&page, bridge).await;
    versions(&page, bridge).await;
    new_agent(&page, bridge, &rig.herdr, &rig.world).await;
    runbook(&page, bridge, &rig.herdr).await;
    rig.assert_no_problems();
}

/// The app on a secure origin, where the mic exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_secure() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect_secure(&page, &rig).await;
    app_dictation(&page, bridge).await;
    photo(&page, bridge, &rig.herdr, &rig.state_dir).await;
    file(&page, bridge, &rig.herdr, &rig.state_dir).await;
    several(&page, bridge, &rig.herdr).await;
    command_from_message(&page, bridge, &rig.herdr).await;
    assert_eq!(rig.whisper.served(), 1, "the take was transcribed once");
    video(&page, bridge, &rig.herdr, &rig.state_dir).await;
    rig.assert_no_problems();
}

/// Attaches a photo in the "New agent" sheet: its thumbnail shows, and
/// Start waits for the upload.
async fn photo_on_sheet(page: &Page<'_>, bridge: &Bridge) {
    pick_photo(page, ".new-agent-sheet").await;
    expect(
        page,
        bridge,
        &format!(
            "{} && !!document.querySelector('.new-agent-sheet .attach-preview canvas') \
             && !document.querySelector('.new-agent-start').disabled",
            visible(".new-agent-sheet .attach-status", "Photo attached", true)
        ),
        "the photo is on the sheet",
    )
    .await;
    fits_narrow(page, bridge, "new agent sheet with a photo").await;
}

/// Goes back to the agent list and opens the agent in `pane` again, from
/// the Done tab.
async fn leave_and_reopen(page: &Page<'_>, bridge: &Bridge, agent_pane: &str) {
    click(page, ".agent-header .back-link").await;
    expect(page, bridge, "location.pathname === '/'", "back to agents").await;
    open_done(page, bridge, agent_pane).await;
}

/// Opens the agent in `pane` from the agent list's Done tab.
async fn open_done(page: &Page<'_>, bridge: &Bridge, agent_pane: &str) {
    click(page, "#tab-done").await;
    expect(
        page,
        bridge,
        &format!("!!document.querySelector('a[href^=\"/agent/{agent_pane}\"]')"),
        "ready agent is on the Done tab",
    )
    .await;
    page.eval(&format!(
        "document.querySelector('a[href^=\"/agent/{agent_pane}\"]').click()"
    ))
    .await
    .expect("reopen agent");
}

/// A startup dialog must keep the first prompt and its photo through the extras module,
/// opening the agent, and leaving and returning before explicitly sending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_startup_trust_keeps_the_prompt() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    rig.herdr.block_new_agents();
    connect(&page, bridge).await;
    click(&page, ".new-agent-button").await;
    expect(&page, bridge, "!!document.querySelector('#new-agent-prompt') && !document.querySelector('.new-agent-start').disabled", "new agent form loaded").await;
    page.eval("document.querySelector('#new-agent-prompt').focus()")
        .await
        .expect("focus");
    page.insert_text(NEW_AGENT_PROMPT)
        .await
        .expect("types first prompt");
    photo_on_sheet(&page, bridge).await;
    click(&page, ".new-agent-start").await;
    expect(
        &page,
        bridge,
        "location.pathname.startsWith('/agent/') && !document.querySelector('.new-agent-sheet')",
        "opens the agent at its startup dialog",
    )
    .await;
    let started = rig.herdr.started();
    let [agent] = started.as_slice() else {
        panic!("one agent: {started:?}");
    };
    assert!(
        rig.herdr.prompted().is_empty(),
        "no prompt typed into a trust dialog"
    );
    let kept_photo = visible(".reply .attach-status", "Photo attached", true);
    // Answering the trust dialog makes the agent ready for its prompt.
    rig.herdr.set_status(&agent.pane, Status::Idle);
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('#reply-text')?.value === {}",
            js(NEW_AGENT_PROMPT)
        ),
        "the original prompt is in the composer after trust",
    )
    .await;
    expect(
        &page,
        bridge,
        &kept_photo,
        "the photo is in the composer too",
    )
    .await;
    leave_and_reopen(&page, bridge, &agent.pane).await;
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('#reply-text')?.value === {}",
            js(NEW_AGENT_PROMPT)
        ),
        "the prompt survives leaving the agent",
    )
    .await;
    expect(
        &page,
        bridge,
        &kept_photo,
        "the photo survives leaving the agent",
    )
    .await;
    assert!(
        rig.herdr.prompted().is_empty(),
        "preserving a prompt never sends it"
    );
    click(&page, ".send-button").await;
    until(bridge, "the restored prompt is sent exactly once", || {
        rig.herdr.prompted().len() == 1
    })
    .await;
    let sent = rig.herdr.prompted()[0].text.clone();
    let path = attached_path(&sent, "Attached image: ", NEW_AGENT_PROMPT);
    assert!(path.is_file(), "names the stored photo: {sent}");
    expect(
        &page,
        bridge,
        "!document.querySelector('.attach-preview')",
        "the sent photo leaves the composer",
    )
    .await;
    rig.assert_no_problems();
}

/// A nonzero safe area still protects the sticky Back control after scrolling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_scrolled_header_respects_the_safe_area() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    segment_shows(&page, bridge, "done", DONE).await;
    open_card(&page, bridge, DONE).await;
    page.eval("document.documentElement.style.setProperty('--safe-t', '32px'); document.querySelector('.page-agent').style.minHeight = '3000px'; window.scrollTo(0, 600)").await.expect("scrolls below the safe area");
    expect(&page, bridge, "window.scrollY >= 500 && (() => { const back = document.querySelector('.agent-header .back-link'); const r = back.getBoundingClientRect(); const hit = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2); return r.top >= 32 && back.contains(hit); })()", "Back stays below the status bar and receives taps after scrolling").await;
    click(&page, ".agent-header .back-link").await;
    expect(
        &page,
        bridge,
        "location.pathname === '/'",
        "Back returns to triage after scrolling",
    )
    .await;
    rig.assert_no_problems();
}

/// The finished agent's thread shows when opened, and every prompt and
/// reply the agent writes while it stays open shows in it, turn after
/// turn: all in the thread first mounted, never switched to Screen and
/// back to make them appear (which a stale thread once needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_thread_shows_messages_as_they_come() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    let done = rig
        .world
        .agents
        .iter()
        .find(|a| a.pane == DONE_PANE)
        .expect("the finished agent");
    connect(&page, bridge).await;
    segment_shows(&page, bridge, "done", DONE).await;
    open_card(&page, bridge, DONE).await;
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('.thread')?.textContent.includes({})",
            js(DONE_REPLY)
        ),
        "the thread shows on opening",
    )
    .await;
    page.eval("window.openedThread = document.querySelector('.thread'); true")
        .await
        .expect("notes the thread");
    // The prompt shown (summary-first keeps it); the reply held (later
    // folded under its turn's headline).
    let shows = |prompt: &str, reply: &str| {
        format!(
            "(() => {{
                const thread = document.querySelector('.thread');
                const prompt = [...document.querySelectorAll('.thread .thread-items > li')]
                    .find(e => e.textContent.includes({}));
                return thread === window.openedThread
                    && !!prompt?.checkVisibility()
                    && thread.textContent.includes({});
            }})()",
            js(prompt),
            js(reply)
        )
    };
    for turn in 1..=3 {
        let prompt = format!("Follow-up number {turn}: tidy the changelog.");
        let reply = format!("Tidied the changelog, pass {turn}.");
        rig.herdr.set_status(DONE_PANE, Status::Working);
        rig.world
            .append_message(done, true, &prompt)
            .expect("writes the prompt");
        expect(
            &page,
            bridge,
            &shows(&prompt, ""),
            &format!("turn {turn}: the prompt shows while the agent works"),
        )
        .await;
        rig.world
            .append_message(done, false, &reply)
            .expect("writes the reply");
        rig.herdr.set_status(DONE_PANE, Status::Done);
        expect(
            &page,
            bridge,
            &shows(&prompt, &reply),
            &format!("turn {turn}: the reply shows once the agent is done"),
        )
        .await;
    }
    rig.assert_no_problems();
}

/// Back tapped while the thread is still laying out (a long message
/// measures itself on the next animation frame) leaves cleanly: work the
/// screen scheduled finds it gone and does nothing.
///
/// The card is opened, and Back tapped, in one script: as soon as a long
/// message is on the page, a few microtasks later (its measuring is
/// queued by then) and before the next frame. Then two frames pass, so
/// anything queued has run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_back_before_the_thread_settles() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    segment_shows(&page, bridge, "done", DONE).await;
    let left = page
        .eval(&format!(
            "new Promise((resolve, reject) => {{ \
               const frame = () => new Promise(r => requestAnimationFrame(r)); \
               const leave = async () => {{ \
                 for (let i = 0; i < 20; i++) await Promise.resolve(); \
                 const back = document.querySelector('.agent-header .back-link'); \
                 if (!back) return reject(new Error('no Back on the agent screen')); \
                 back.click(); \
                 await frame(); await frame(); \
                 resolve(location.pathname); \
               }}; \
               const seen = () => document.querySelector('.msg-assistant .msg-more') !== null; \
               const watch = new MutationObserver(() => {{ if (seen()) {{ watch.disconnect(); leave(); }} }}); \
               watch.observe(document.body, {{ childList: true, subtree: true }}); \
               const title = [...document.querySelectorAll('.agent-card .agent-title')].find(e => e.textContent === {}); \
               const card = title?.closest('.agent-card'); \
               if (!card) {{ watch.disconnect(); return reject(new Error('no card')); }} \
               card.click(); \
               setTimeout(() => {{ watch.disconnect(); reject(new Error('no long message within 10 s')); }}, 10000); \
             }})",
            js(DONE)
        ))
        .await
        .expect("opens the agent and leaves as its thread lays out");
    assert_eq!(left, serde_json::json!("/"), "Back returns to triage");
    rig.assert_no_problems();
}

/// Resume on a past session that a running agent has open (the finished
/// agent's) opens that agent, as a resume that started one would: no
/// error, and nothing started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_resume_a_running_session() {
    let Some(rig) = Rig::start_with(RigSpec::default(), |root| {
        let world = World::create(root)?;
        // An idle agent last wrote its transcript a while ago; the index
        // leaves a file written in the last minute for later.
        if let Some(done) = world.agents.iter().find(|a| a.pane == DONE_PANE) {
            std::fs::File::options()
                .write(true)
                .open(world.transcript_file(done))?
                .set_modified(SystemTime::now() - Duration::from_secs(3_600))?;
        }
        Ok(world)
    })
    .await
    else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    resume_a_live_session(&page, bridge, &rig.herdr).await;
    // The bridge's refusal, which Chromium logs as a failed load.
    rig.assert_no_problems_but(&["409 (Conflict)"]);
}

/// What the user renames the new agent to.
const RENAMED: &str = "Greenhouse lights";

/// A new agent is titled by its tab (the project, without a name), and
/// renamed from its screen: the pencil opens a small field with the
/// current name, Save relabels its herdr tab, and the new title shows on
/// the screen and in the agent list at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_renames_an_agent() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    click(&page, ".new-agent-button").await;
    expect(
        &page,
        bridge,
        "!!document.querySelector('#new-agent-prompt') && !document.querySelector('.new-agent-start').disabled",
        "new agent form loaded",
    )
    .await;
    page.eval("document.querySelector('#new-agent-prompt').focus()")
        .await
        .expect("focus");
    page.insert_text(NEW_AGENT_PROMPT).await.expect("types");
    click(&page, ".new-agent-start").await;
    let title_is = |title: &str| {
        format!(
            "document.querySelector('.agent-header-title')?.textContent === {}",
            js(title)
        )
    };
    expect(
        &page,
        bridge,
        &format!(
            "location.pathname.startsWith('/agent/') && {}",
            title_is(SPAWN_PROJECT)
        ),
        "the new agent opens, titled by its tab",
    )
    .await;
    let started = rig.herdr.started();
    let [agent] = started.as_slice() else {
        panic!("one agent: {started:?}");
    };

    click(&page, ".agent-header .rename-button").await;
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('#rename-agent-name')?.value === {}",
            js(SPAWN_PROJECT)
        ),
        "the rename field holds the current name",
    )
    .await;
    fits_narrow(&page, bridge, "rename").await;
    page.eval("document.querySelector('#rename-agent-name').select()")
        .await
        .expect("selects the name");
    page.insert_text(RENAMED).await.expect("types");
    click(&page, ".rename-save").await;
    expect(
        &page,
        bridge,
        &format!(
            "{} && !document.querySelector('#rename-agent-name')",
            title_is(RENAMED)
        ),
        "the screen shows the new name, the field closed",
    )
    .await;
    until(bridge, "the herdr tab carries the new name", || {
        rig.herdr.tab_label(&agent.pane).as_deref() == Some(RENAMED)
    })
    .await;

    click(&page, ".agent-header .back-link").await;
    expect(&page, bridge, "location.pathname === '/'", "back to agents").await;
    segment_lists(&page, bridge, "working", RENAMED).await;
    rig.assert_no_problems();
}

/// The file the new agent is started with.
const NEW_AGENT_FILE: &str = "sketch.txt";

/// A new agent takes an attachment as a message in a thread does: a file
/// picked in the sheet shows its name, can be removed and picked again, and
/// is named in the first prompt, which says to look at it when nothing is
/// typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn phone_starts_an_agent_with_a_file() {
    let Some(rig) = Rig::start(RigSpec::default()).await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    click(&page, ".new-agent-button").await;
    expect(
        &page,
        bridge,
        "!!document.querySelector('#new-agent-prompt') && !document.querySelector('.new-agent-start').disabled",
        "new agent form loaded",
    )
    .await;
    let attached = visible(
        ".new-agent-sheet .attach-status",
        &format!("{NEW_AGENT_FILE} attached"),
        true,
    );
    let pick = format!(
        "(() => {{
            const input = document.querySelector('.new-agent-sheet .attach-button input[type=file]');
            const files = new DataTransfer();
            files.items.add(new File(['a box'], {}, {{ type: 'text/plain' }}));
            input.files = files.files;
            input.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return true;
        }})()",
        js(NEW_AGENT_FILE)
    );
    page.eval(&pick).await.expect("picks a file");
    expect(&page, bridge, &attached, "the file uploads").await;
    page.eval("document.querySelector('.new-agent-sheet .attach-preview button').click()")
        .await
        .expect("removes it");
    expect(
        &page,
        bridge,
        "!document.querySelector('.attach-preview') && !document.querySelector('.new-agent-start').disabled",
        "the file is off the sheet",
    )
    .await;
    page.eval(&pick).await.expect("picks it again");
    expect(&page, bridge, &attached, "the file uploads again").await;
    click(&page, ".new-agent-start").await;
    expect(
        &page,
        bridge,
        "location.pathname.startsWith('/agent/') && !document.querySelector('.new-agent-sheet')",
        "the new agent opens",
    )
    .await;
    until(bridge, "the first prompt reaches the new agent", || {
        rig.herdr.prompted().len() == 1
    })
    .await;
    let sent = rig.herdr.prompted()[0].text.clone();
    let path = attached_path(
        &sent,
        "Attached file: ",
        "Please look at the attached file.",
    );
    assert!(path.to_string_lossy().ends_with(NEW_AGENT_FILE), "{sent}");
    assert_eq!(std::fs::read(&path).expect("the stored file"), b"a box");
    expect(
        &page,
        bridge,
        "!document.querySelector('.attach-preview')",
        "nothing is left in the composer",
    )
    .await;
    rig.assert_no_problems();
}
