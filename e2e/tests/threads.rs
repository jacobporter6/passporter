//! Long threads ([`World::long_threads`]) open where the user wants to
//! read: at the latest message, whether a live agent's thread opened from
//! the list, a past session resumed from the search, or a past session
//! opened read-only; and a search hit opens at the match.

use e2e::app::{Rig, RigSpec, click, comes_true, connect, expect, js, open_card, segment_lists};
use e2e::cdp::Page;
use e2e::{HEADLINE, LONG, LONG_LAST, PAST_LAST, PAST_SESSION, PAST_WORD, World};

/// Where the page is scrolled, for a failure to say.
const SCROLL: &str = "JSON.stringify({ scrollY, innerHeight, \
     scrollHeight: document.documentElement.scrollHeight, \
     lastRowTop: [...document.querySelectorAll('.thread .thread-items > li')].filter(e => e.checkVisibility()).at(-1)?.getBoundingClientRect().top })";

/// The live thread has loaded to `last` (shown or folded) and stopped
/// growing: the latest turn has its headline, the last to load. (Its
/// turns are short, so it has no TL;DR card.)
fn live_settled(last: &str) -> String {
    format!(
        "document.querySelector('.thread')?.getAttribute('aria-busy') === 'false' \
         && document.querySelector('.thread').textContent.includes({}) \
         && [...document.querySelectorAll('.thread .turn-headline h3')].at(-1)?.textContent === {}",
        js(last),
        js(HEADLINE)
    )
}

/// The read-only view has loaded the session to `last`.
fn history_settled(last: &str) -> String {
    format!(
        "document.querySelector('.history-thread')?.getAttribute('aria-busy') === 'false' \
         && document.querySelector('.thread').textContent.includes({})",
        js(last)
    )
}

/// The page is many screens long and scrolled to its end, with the
/// thread's last shown row in view.
const AT_END: &str = "(() => {
    const page = document.documentElement;
    const row = [...document.querySelectorAll('.thread .thread-items > li')].filter(e => e.checkVisibility()).at(-1)?.getBoundingClientRect();
    return !!row
        && page.scrollHeight > 3 * innerHeight
        && scrollY + innerHeight >= page.scrollHeight - 120
        && row.top < innerHeight && row.bottom > 0;
})()";

/// Waits for the thread to settle (`settled`), then for it to be at its
/// end, failing with where it is scrolled.
async fn expect_at_end(page: &Page<'_>, rig: &Rig, settled: &str, what: &str) {
    expect(page, &rig.bridge, settled, &format!("{what}: loads")).await;
    if !comes_true(page, AT_END).await {
        let scroll = page.eval(SCROLL).await.expect("evaluates");
        panic!("{what}: not at the latest message; scrolled {scroll}");
    }
}

/// Starts a rig around [`World::long_threads`]; `None` (skipped) without
/// Chromium.
async fn rig() -> Option<Rig> {
    Rig::start_with(RigSpec::default(), World::long_threads).await
}

/// Searches past sessions for `words` from triage, as the user types them.
async fn search(page: &Page<'_>, rig: &Rig, words: &str) {
    let bridge = &rig.bridge;
    click(page, ".history-button").await;
    expect(
        page,
        bridge,
        "!!document.querySelector('.history-input')",
        "the search",
    )
    .await;
    page.eval(&format!(
        "{{
            const box = document.querySelector('.history-input');
            box.value = {};
            box.dispatchEvent(new Event('input', {{ bubbles: true }}));
        }}",
        js(words)
    ))
    .await
    .expect("types the words");
    expect(
        page,
        bridge,
        &format!(
            "[...document.querySelectorAll('.history-hit')].some(e => e.textContent.includes({}))",
            js(words)
        ),
        "the past session is found",
    )
    .await;
}

/// A finished agent's long thread, opened from the list, shows its latest
/// message once its pages and headlines have loaded; and again when it
/// is opened a second time, already held, after the user read it from
/// the top.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_live_thread_opens_at_its_latest_message() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    connect(&page, &rig.bridge).await;
    segment_lists(&page, &rig.bridge, "done", LONG).await;
    open_card(&page, &rig.bridge, LONG).await;
    expect_at_end(&page, &rig, &live_settled(LONG_LAST), "the long thread").await;
    // The user scrolls up to read, then goes back to the list.
    page.eval(
        "window.dispatchEvent(new WheelEvent('wheel', { deltaY: -5000 })); window.scrollTo(0, 0)",
    )
    .await
    .expect("scrolls up");
    expect(&page, &rig.bridge, "scrollY === 0", "read from the top").await;
    click(&page, ".agent-header .back-link").await;
    expect(
        &page,
        &rig.bridge,
        "location.pathname === '/'",
        "back to the list",
    )
    .await;
    segment_lists(&page, &rig.bridge, "done", LONG).await;
    open_card(&page, &rig.bridge, LONG).await;
    expect_at_end(
        &page,
        &rig,
        &live_settled(LONG_LAST),
        "the long thread, opened again",
    )
    .await;
    rig.assert_no_problems();
}

/// Resume on a search hit opens the new agent at the session's latest
/// message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_resumed_session_opens_at_its_latest_message() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    search(&page, &rig, PAST_WORD).await;
    page.eval(
        "[...document.querySelectorAll('.history-hits li button')].find(b => b.textContent.trim() === 'Resume').click()",
    )
    .await
    .expect("taps Resume");
    expect(
        &page,
        bridge,
        "location.pathname.startsWith('/agent/')",
        "Resume opens the agent",
    )
    .await;
    let started = rig.herdr.started();
    assert!(
        started
            .iter()
            .any(|s| s.args.iter().any(|a| a == PAST_SESSION)),
        "the session was resumed: {started:?}"
    );
    expect_at_end(&page, &rig, &live_settled(PAST_LAST), "the resumed session").await;
    rig.assert_no_problems();
}

/// A past session opened read-only without a search hit (a link to the
/// session, tapped in the app) opens at its latest message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_past_session_opens_at_its_latest_message() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    // Once the bridge has indexed it.
    search(&page, &rig, PAST_WORD).await;
    page.eval(&format!(
        "{{
            const link = document.createElement('a');
            link.href = {};
            link.textContent = 'past session';
            document.body.append(link);
            link.click();
        }}",
        js(&format!("/history/claude/{PAST_SESSION}"))
    ))
    .await
    .expect("taps a link to the session");
    expect(
        &page,
        bridge,
        &format!(
            "location.pathname === {}",
            js(&format!("/history/claude/{PAST_SESSION}"))
        ),
        "the link opens in the app",
    )
    .await;
    expect_at_end(&page, &rig, &history_settled(PAST_LAST), "the past session").await;
    rig.assert_no_problems();
}

/// A tap on a search hit opens the past session at the match, far above
/// its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_search_hit_opens_at_the_match() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    search(&page, &rig, PAST_WORD).await;
    click(&page, ".history-hit").await;
    expect(
        &page,
        bridge,
        "document.querySelector('.history-thread')?.getAttribute('aria-busy') === 'false' \
         && !!document.querySelector('[data-target]')",
        "the hit's session loads",
    )
    .await;
    let at_hit = format!(
        "(() => {{
            const hit = document.querySelector('[data-target]');
            const at = hit?.getBoundingClientRect();
            return !!at && hit.textContent.includes({})
                && at.top > -8 && at.top < innerHeight / 3
                && scrollY + innerHeight < document.documentElement.scrollHeight - innerHeight;
        }})()",
        js(PAST_WORD)
    );
    if !comes_true(&page, &at_hit).await {
        let seen = page
            .eval(&format!(
                "JSON.stringify({{ scroll: {SCROLL}, hit: document.querySelector('[data-target]')?.outerHTML.slice(0, 300), \
                 top: document.querySelector('[data-target]')?.getBoundingClientRect().top }})"
            ))
            .await
            .expect("evaluates");
        panic!("the hit does not open at the match: {seen}");
    }
    rig.assert_no_problems();
}
