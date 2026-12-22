//! The "New agent" sheet's projects ([`World::worktrees`]): main projects
//! only, the most recently worked on first, with their worktrees behind a
//! hold. Driven with real touches, so the browser decides what is a tap, a
//! scroll or a long press.

use std::time::Duration;

use serde_json::{Value, json};

use e2e::app::{Rig, RigSpec, click, connect, expect, fits_narrow, js, middle_of, until};
use e2e::cdp::{Page, Touch};
use e2e::{KILN, KILN_TREE, ORCHARD, ORCHARD_LATEST, ORCHARD_TREES, World};

const NONE: [&str; 0] = [];

const RADIO: &str = ".new-agent-sheet [role=radio]";

/// Longer than any long press, the app's or the browser's: only for
/// checking that nothing happens.
const LONG_AFTER: Duration = Duration::from_millis(900);

/// The projects at the top level, in order.
const TOP: &str = "[...document.querySelectorAll('.new-agent-sheet [aria-label=Project] [role=radio]')] \
     .filter(c => !c.closest('.worktree-chips')).map(c => c.textContent)";

/// The project or worktree picked, `null` when none is.
const PICKED: &str = "document.querySelector('.new-agent-sheet [aria-label=Project] [aria-checked=true]')?.textContent ?? null";

/// The sheet has stopped scrolling (a tap while it coasts only stops it).
const SHEET_STILL: &str = "new Promise((ok) => {
    const sheet = document.querySelector('.new-agent-sheet');
    const from = sheet.scrollTop;
    setTimeout(() => ok(sheet.scrollTop === from), 100);
})";

/// The worktrees on show under `project`, in order.
fn nested(project: &str) -> String {
    format!(
        "[...document.querySelectorAll('#worktrees-{project} [role=radio]')] \
           .filter(c => c.checkVisibility()).map(c => c.textContent)"
    )
}

/// `project`'s count says whether its worktrees are all on show.
fn is_open(project: &str, open: bool) -> String {
    format!(
        "document.querySelector('[aria-controls=worktrees-{project}]')?.getAttribute('aria-expanded') === '{open}'"
    )
}

async fn strings(page: &Page<'_>, expression: &str) -> Vec<String> {
    let value = page.eval(expression).await.expect("evaluates");
    serde_json::from_value(value).expect("strings")
}

async fn touch(page: &Page<'_>, phase: Touch, at: (f64, f64)) {
    page.touch(phase, at).await.expect("touches");
}

async fn tap(page: &Page<'_>, name: &str) {
    let at = middle_of(page, RADIO, name).await;
    touch(page, Touch::Down, at).await;
    touch(page, Touch::Up, at).await;
}

/// Slides a finger up by `by` pixels from `from`, as a scroll, and lifts it.
async fn swipe_up(page: &Page<'_>, from: (f64, f64), by: u32) {
    touch(page, Touch::Down, from).await;
    for moved in (0..=by).step_by(20) {
        touch(page, Touch::Move, (from.0, from.1 - f64::from(moved))).await;
    }
    touch(page, Touch::Up, from).await;
}

async fn mouse(page: &Page<'_>, kind: &str, at: (f64, f64)) {
    page.call(
        "Input.dispatchMouseEvent",
        json!({"type": kind, "x": at.0, "y": at.1, "button": "left", "clickCount": 1}),
    )
    .await
    .expect("moves the mouse");
}

/// No click reached the page, nothing is picked and `project` is still
/// open.
async fn untouched(page: &Page<'_>, project: &str, what: &str) {
    let seen = page
        .eval(&format!(
            "({{ clicks: window.clicks, picked: {PICKED}, open: {}, sheet: !!document.querySelector('.new-agent-sheet') }})",
            is_open(project, true)
        ))
        .await
        .expect("evaluates");
    assert_eq!(
        seen,
        json!({"clicks": 0, "picked": null, "open": true, "sheet": true}),
        "{what}"
    );
}

/// Opens the sheet and waits for its projects.
async fn open_sheet(page: &Page<'_>, rig: &Rig) {
    connect(page, &rig.bridge).await;
    click(page, ".new-agent-button").await;
    // Listed, and the sheet has finished sliding in.
    expect(
        page,
        &rig.bridge,
        &format!("{TOP}.length > 0 && document.querySelector('.new-agent-sheet').getAnimations().every(a => a.playState === 'finished')"),
        "the sheet lists the projects",
    )
    .await;
    page.eval(
        "window.clicks = 0; document.addEventListener('click', () => { window.clicks += 1; }, true)",
    )
    .await
    .expect("counts clicks");
}

/// Hold, let go, scroll, pick a worktree, close, start: the whole way
/// through with a finger.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn a_hold_opens_a_projects_worktrees_to_scroll_and_pick() {
    let Some(rig) = Rig::start_with(RigSpec::default(), World::worktrees).await else {
        return;
    };
    let (page, bridge) = (rig.page().await, &rig.bridge);
    open_sheet(&page, &rig).await;

    // Main projects only; the commit in a worktree put orchard first.
    let top = strings(&page, TOP).await;
    assert_eq!(top[0], ORCHARD);
    assert_eq!(top.len(), 5, "the short list: {top:?}");
    assert!(top.iter().all(|name| !name.contains('-')), "{top:?}");
    assert_eq!(strings(&page, &nested(ORCHARD)).await, NONE);

    // Held: they open under the finger, the latest first.
    let at = middle_of(&page, RADIO, ORCHARD).await;
    touch(&page, Touch::Down, at).await;
    expect(&page, bridge, &is_open(ORCHARD, true), "a hold opens it").await;
    let trees = strings(&page, &nested(ORCHARD)).await;
    assert_eq!(trees.len(), ORCHARD_TREES);
    assert_eq!(trees[0], ORCHARD_LATEST);
    tokio::time::sleep(LONG_AFTER).await;
    touch(&page, Touch::Up, at).await;
    tokio::time::sleep(LONG_AFTER).await;
    untouched(&page, ORCHARD, "letting go does nothing").await;

    // Scrolled, from a finger put down on a worktree.
    page.eval("document.querySelector('.new-agent-sheet').scrollTop = 0")
        .await
        .expect("scrolls");
    let from = middle_of(&page, RADIO, &trees[8]).await;
    swipe_up(&page, from, 240).await;
    expect(
        &page,
        bridge,
        "document.querySelector('.new-agent-sheet').scrollTop > 100",
        "the sheet scrolls",
    )
    .await;
    expect(&page, bridge, SHEET_STILL, "the sheet coasts to a stop").await;
    untouched(&page, ORCHARD, "scrolling does nothing else").await;

    // Picked, then closed: still picked, and still in sight.
    let pick = &trees[ORCHARD_TREES - 1];
    let picked = format!("{PICKED} === {}", js(pick));
    page.eval(&format!(
        "[...document.querySelectorAll({})].find(c => c.textContent === {}).scrollIntoView({{ block: 'center' }})",
        js(RADIO),
        js(pick)
    ))
    .await
    .expect("scrolls");
    tap(&page, pick).await;
    expect(&page, bridge, &picked, "a tap picks a worktree").await;
    page.eval("document.querySelector('.new-agent-sheet').scrollTop = 0")
        .await
        .expect("scrolls");
    tap(&page, ORCHARD).await;
    expect(
        &page,
        bridge,
        &is_open(ORCHARD, false),
        "a tap on the project closes it",
    )
    .await;
    expect(&page, bridge, &picked, "closing picks nothing").await;
    assert_eq!(
        strings(&page, &nested(ORCHARD)).await,
        std::slice::from_ref(pick),
        "what Start sends stays in sight"
    );
    fits_narrow(&page, bridge, "a picked worktree").await;

    click(&page, ".new-agent-start").await;
    until(bridge, "the agent starts", || {
        !rig.herdr.started().is_empty()
    })
    .await;
    let root = rig.world.spawn_root.as_ref().expect("a projects root");
    assert_eq!(rig.herdr.started()[0].cwd, root.join(pick));
    let sent = bridge.audit().lines().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|entry| entry["project"] == pick.as_str())
    });
    assert!(sent, "the request names {pick}\n{}", bridge.audit());
    rig.assert_no_problems();
}

/// What is not a hold: a tap, a scroll that starts on a project. What
/// opens it without one: the count, by keyboard. And a mouse's hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Chromium and a web build: run `just e2e`"]
async fn taps_scrolls_keys_and_a_mouse_on_a_project_with_worktrees() {
    let Some(rig) = Rig::start_with(RigSpec::default(), World::worktrees).await else {
        return;
    };
    let (page, bridge) = (rig.page().await, &rig.bridge);
    open_sheet(&page, &rig).await;

    // A finger that moves is scrolling, however long it stays down.
    let at = middle_of(&page, RADIO, KILN).await;
    touch(&page, Touch::Down, at).await;
    touch(&page, Touch::Move, (at.0, at.1 - 30.0)).await;
    tokio::time::sleep(LONG_AFTER).await;
    touch(&page, Touch::Up, at).await;
    assert_eq!(
        page.eval(&format!("[{}, {PICKED}]", is_open(KILN, false)))
            .await
            .expect("evaluates"),
        json!([true, null]),
        "a scroll opens and picks nothing"
    );

    // A mouse clicks on release, hold or not: that click does nothing.
    mouse(&page, "mousePressed", at).await;
    expect(&page, bridge, &is_open(KILN, true), "a mouse's hold").await;
    // The sheet grew upwards, so follow the chip: released elsewhere, the
    // mouse would click nothing anyway.
    let moved = middle_of(&page, RADIO, KILN).await;
    mouse(&page, "mouseMoved", moved).await;
    mouse(&page, "mouseReleased", moved).await;
    tokio::time::sleep(LONG_AFTER).await;
    assert_eq!(strings(&page, &nested(KILN)).await, [KILN_TREE]);
    assert_eq!(page.eval(PICKED).await.expect("evaluates"), Value::Null);
    tap(&page, KILN).await;
    expect(&page, bridge, &is_open(KILN, false), "a tap closes it").await;
    assert_eq!(page.eval(PICKED).await.expect("evaluates"), Value::Null);

    // Closed, a tap picks the main project.
    tap(&page, KILN).await;
    expect(
        &page,
        bridge,
        &format!("{PICKED} === {}", js(KILN)),
        "a tap picks the project",
    )
    .await;
    assert_eq!(strings(&page, &nested(KILN)).await, NONE);

    // The count is a button of its own, for the keyboard and screen readers.
    page.eval(&format!(
        "document.querySelector('[aria-controls=worktrees-{KILN}]').focus()"
    ))
    .await
    .expect("focuses");
    for kind in ["keyDown", "keyUp"] {
        page.call(
            "Input.dispatchKeyEvent",
            json!({"type": kind, "key": "Enter", "code": "Enter", "text": "\r", "windowsVirtualKeyCode": 13}),
        )
        .await
        .expect("presses Enter");
    }
    expect(&page, bridge, &is_open(KILN, true), "Enter on the count").await;
    assert_eq!(
        page.eval("document.activeElement.getAttribute('aria-label')")
            .await
            .expect("evaluates"),
        json!(format!("1 worktree of {KILN}")),
        "focus stays on it"
    );

    // More lists the rest, still without worktrees, and leaves it open.
    click(&page, ".more-projects").await;
    expect(
        &page,
        bridge,
        &format!("{TOP}.length === 8"),
        "More lists every main project",
    )
    .await;
    assert!(strings(&page, TOP).await.iter().all(|n| !n.contains('-')));
    expect(&page, bridge, &is_open(KILN, true), "still open").await;
    rig.assert_no_problems();
}
