//! Long threads ([`World::long_threads`]) open where the user wants to
//! read: at the latest message, whether a live agent's thread opened from
//! the list, a past session resumed from the search, a past session
//! opened read-only, or one opened from a search hit (with the find in it
//! holding the hit's words). The find in a chat steps to matches far
//! above the window the thread shows at first, in a past session and in
//! a live agent's thread.

use e2e::app::{
    Rig, RigSpec, click, click_text, comes_true, connect, expect, fits_narrow, js, open_card,
    segment_lists,
};
use e2e::cdp::Page;
use e2e::{
    HEADLINE, LONG, LONG_LAST, LONG_WORD, LONG_WORD_TURNS, PAST_LAST, PAST_SESSION, PAST_WORD,
    World,
};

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

/// The find bar says `count` ("1 of 2", "3 matches").
async fn find_says(page: &Page<'_>, rig: &Rig, count: &str) {
    expect(
        page,
        &rig.bridge,
        &format!(
            "document.querySelector('.find-count')?.textContent === {}",
            js(count)
        ),
        &format!("the find bar says {count:?}"),
    )
    .await;
}

/// Types `words` into the open find bar, as the user does.
async fn find_words(page: &Page<'_>, rig: &Rig, words: &str) {
    expect(
        page,
        &rig.bridge,
        "!!document.querySelector('.find-input')",
        "the find bar",
    )
    .await;
    page.eval(&format!(
        "{{
            const box = document.querySelector('.find-input');
            box.value = {};
            box.dispatchEvent(new Event('input', {{ bubbles: true }}));
        }}",
        js(words)
    ))
    .await
    .expect("types the words");
}

/// The row the find stepped to is on screen and holds `text`.
fn found_row(text: &str) -> String {
    format!(
        "(() => {{
            const row = document.querySelector('[data-target]');
            const at = row?.getBoundingClientRect();
            return !!at && at.bottom > 0 && at.top < innerHeight && row.textContent.includes({});
        }})()",
        js(text)
    )
}

/// The find stepped to the prompt of turn `turn`, which says `word`: its
/// row on screen, the word marked in it.
async fn expect_found(page: &Page<'_>, word: &str, turn: u32, what: &str) {
    let found = format!(
        "{} && {} && [...(CSS.highlights.get('find-match') ?? [])].some(r => r.toString().toLowerCase() === {})",
        found_row(&format!("Step {turn}:")),
        found_row(word),
        js(word)
    );
    if !comes_true(page, &found).await {
        let seen = page
            .eval(&format!(
                "JSON.stringify({{ scroll: {SCROLL}, row: document.querySelector('[data-target]')?.outerHTML.slice(0, 300), \
                 top: document.querySelector('[data-target]')?.getBoundingClientRect().top, \
                 marks: [...(CSS.highlights.get('find-match') ?? [])].map(r => r.toString()) }})"
            ))
            .await
            .expect("evaluates");
        panic!("{what}: the match is not shown: {seen}");
    }
}

/// A tap on a search hit opens the past session at its latest message,
/// with the find in it open and holding the hit's words, not stepped: one
/// tap on "older" shows the match, far above the window the session shows
/// at first, with the word marked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_search_hit_opens_at_the_latest_message_ready_to_find() {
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
        &format!(
            "location.pathname === {} && location.search === {}",
            js(&format!("/history/claude/{PAST_SESSION}")),
            js(&format!("?q={PAST_WORD}"))
        ),
        "the hit opens its session, carrying the words",
    )
    .await;
    expect_at_end(
        &page,
        &rig,
        &history_settled(PAST_LAST),
        "the hit's session",
    )
    .await;
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('.find-input')?.value === {}",
            js(PAST_WORD)
        ),
        "the find holds the hit's words",
    )
    .await;
    find_says(&page, &rig, "1 match").await;
    assert!(
        comes_true(
            &page,
            &format!("{AT_END} && !document.querySelector('[data-target]')")
        )
        .await,
        "the find waits for a tap: still at the latest message"
    );
    click(&page, ".find-bar [aria-label='Older match']").await;
    find_says(&page, &rig, "1 of 1").await;
    expect_found(&page, PAST_WORD, 3, "the hit's match").await;
    fits_narrow(&page, bridge, "a past session with its find bar").await;
    rig.assert_no_problems();
}

/// A past session opened at its first item ("From the start") holds only
/// its first page; the find (closed and opened again) still steps to a
/// match beyond it, by loading the rest of the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn find_reveals_a_match_the_view_has_not_loaded() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    let bridge = &rig.bridge;
    connect(&page, bridge).await;
    search(&page, &rig, PAST_WORD).await;
    click(&page, ".history-hit").await;
    expect_at_end(
        &page,
        &rig,
        &history_settled(PAST_LAST),
        "the hit's session",
    )
    .await;
    click(&page, ".find-bar [aria-label='Close find']").await;
    expect(
        &page,
        bridge,
        "!document.querySelector('.find-bar')",
        "the find closes",
    )
    .await;
    click_text(&page, ".page-header button", "From the start").await;
    expect(
        &page,
        bridge,
        &format!(
            "document.querySelector('.history-thread')?.getAttribute('aria-busy') === 'false' \
             && document.querySelector('.thread').textContent.includes('Step 1:') \
             && !document.querySelector('.thread').textContent.includes({})",
            js(PAST_LAST)
        ),
        "the first page only",
    )
    .await;
    click(&page, ".find-button").await;
    // Turn 59's prompt, remark and reply, and the reply before it.
    find_words(&page, &rig, "module 59").await;
    find_says(&page, &rig, "4 matches").await;
    click(&page, ".find-bar [aria-label='Older match']").await;
    find_says(&page, &rig, "1 of 4").await;
    let newest = "Module 59 now returns";
    assert!(
        comes_true(&page, &found_row(newest)).await,
        "the newest match, beyond the first page, is shown"
    );
    rig.assert_no_problems();
}

/// The find in a live agent's thread steps newest first: to the newest
/// match, then to one far above the window the thread shows at first,
/// and back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn find_steps_through_a_live_thread_newest_first() {
    let Some(rig) = rig().await else {
        return;
    };
    let page = rig.page().await;
    connect(&page, &rig.bridge).await;
    segment_lists(&page, &rig.bridge, "done", LONG).await;
    open_card(&page, &rig.bridge, LONG).await;
    expect_at_end(&page, &rig, &live_settled(LONG_LAST), "the long thread").await;
    let [oldest, newest] = LONG_WORD_TURNS;
    assert!(
        comes_true(
            &page,
            &format!(
                "!document.querySelector('.thread').textContent.includes({})",
                js(&format!("Step {oldest}:"))
            )
        )
        .await,
        "the oldest match is outside the window shown at first"
    );
    click(&page, ".panel-row .find-button").await;
    find_words(&page, &rig, LONG_WORD).await;
    find_says(&page, &rig, "2 matches").await;
    click(&page, ".find-bar [aria-label='Older match']").await;
    find_says(&page, &rig, "1 of 2").await;
    expect_found(&page, LONG_WORD, newest, "the newest match").await;
    click(&page, ".find-bar [aria-label='Older match']").await;
    find_says(&page, &rig, "2 of 2").await;
    expect_found(&page, LONG_WORD, oldest, "the oldest match").await;
    click(&page, ".find-bar [aria-label='Newer match']").await;
    find_says(&page, &rig, "1 of 2").await;
    expect_found(&page, LONG_WORD, newest, "back to the newest").await;
    fits_narrow(&page, &rig.bridge, "an agent with its find bar").await;
    rig.assert_no_problems();
}
