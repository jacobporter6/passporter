//! One past session, read-only, at `/history/:kind/:id?q=#c:cursor`: a
//! static host around [`ThreadBody`] with a thread model of its own.
//!
//! It never touches the live threads ([`crate::live::Live::threads`]),
//! follows no stream, and has no reply bar and no TL;DR. Opened at a
//! cursor (a `#c` link), it fetches a page from a little before it
//! ([`first_since`]), then older pages as the user scrolls up
//! ([`older_page`]) and later ones as they scroll down (or at once, while
//! the page is too short to scroll); everything held is shown. Opened
//! without one, it lands at the session's latest message, as the live
//! thread does: it fetches every page from the first and follows the end
//! until the user scrolls, showing the newest items with "Show earlier"
//! for the rest. A page that fails to load says so where it
//! would have gone, with a Retry for just that page. A page in a new
//! numbering (the bridge read the session afresh) has what is held read
//! again in it ([`reload`]), so the user keeps their place. "From the
//! start" opens it again at the first item, paging as the user scrolls.
//! Resume starts the session again ([`super::resume`], through the extras
//! module) and opens its agent.
//!
//! The magnifier opens the find in the session ([`crate::find`]); opened
//! from a search hit (`?q=`) it is open already, holding the hit's words,
//! with the page still at the latest message. Once the find steps, the
//! view fetches the whole session (older pages first, [`load_rest`]), so
//! any match can be revealed ([`find_whole`]).

use js_sys::Array;
use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{SessionRef, ThreadCursor, ThreadPage};

use super::resume::Said;
use super::resume_note;
use crate::agent::model::ThreadModel;
use crate::agent::thread::{BodyUi, Layout, ThreadBody};
use crate::api::ThreadOf;
use crate::extras::page::Exports;
use crate::find::{FindButton, Finder, find_bar};
use crate::nav::use_nav;
use crate::routes::AppRoute;
use crate::session;
use crate::ui::follow::{FollowBottom, scroll_to_bottom};
use crate::ui::{AppState, NotFound, PageHeader, use_app};

/// Items fetched before the cursor a view opens at, for context.
const CONTEXT: u64 = 40;
/// Items per page request.
const PAGE_LIMIT: u32 = 200;
/// Most pages a [`reload`] fetches to read again what was held; past that
/// it opens the view again instead.
const MAX_RELOAD_PAGES: usize = 50;
/// How near either end of the page (in CSS pixels) scrolling fetches the
/// next page that way.
const NEAR_EDGE: f64 = 400.0;

/// The `since` the first fetch of a view opened at `at` asks from: a few
/// items before it, so the match has context (`since` is exclusive).
#[must_use]
pub const fn first_since(at: ThreadCursor) -> ThreadCursor {
    ThreadCursor(at.0.saturating_sub(CONTEXT))
}

/// The fetch for the page just before `base`, the lowest `since` fetched
/// so far: its `since` and `limit`, so it ends where what is held starts.
/// `None` at the start.
#[must_use]
pub fn older_page(base: ThreadCursor) -> Option<(ThreadCursor, u32)> {
    if base.0 == 0 {
        return None;
    }
    let since = base.0.saturating_sub(u64::from(PAGE_LIMIT));
    let limit = u32::try_from(base.0 - since).unwrap_or(PAGE_LIMIT);
    Some((ThreadCursor(since), limit))
}

/// The read-only session screen.
#[component]
pub fn HistorySessionPage() -> impl IntoView {
    let route = use_nav().route();
    move || match route.get() {
        Some(AppRoute::HistorySession { session, at, q }) => {
            view! { <SessionView session=session cursor=at q=q /> }.into_any()
        }
        _ => view! { <NotFound /> }.into_any(),
    }
}

/// Which way a fetch goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// The page before what is held, of this many items.
    Older(u32),
    /// The page after what is held (or the first).
    Later,
}

impl Way {
    /// The end of the page this way's page goes at.
    const fn edge(self) -> Edge {
        match self {
            Self::Older(_) => Edge::Top,
            Self::Later => Edge::Bottom,
        }
    }
}

/// A page fetch that failed: what to fetch again, and why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failed {
    /// Where the page starts.
    since: ThreadCursor,
    /// Which way it goes.
    way: Way,
    /// Why it failed.
    message: String,
}

impl Failed {
    /// What its Retry fetches: the same page, from the same cursor, the
    /// same way, leaving what is held as it is.
    const fn retry(&self) -> (ThreadCursor, Way) {
        (self.since, self.way)
    }
}

/// Where the view's fetching is.
#[derive(Debug, Clone, Copy)]
struct Paging {
    /// Where the body opens: the hit, or the first item ("From the
    /// start"); `None` at the latest message.
    start: RwSignal<Option<ThreadCursor>>,
    /// The lowest `since` fetched from: everything after it is held.
    base: RwSignal<ThreadCursor>,
    /// Where the next later page starts, while the bridge has more.
    next: RwSignal<Option<ThreadCursor>>,
    /// A fetch is out, or its page is still being laid out (and may lead
    /// to the next).
    loading: RwSignal<bool>,
    /// The last fetch, if it failed: no other starts until it is retried.
    failed: RwSignal<Option<Failed>>,
    /// Bumped when the view opens again: an older load's pages are dropped.
    opening: StoredValue<u32>,
    /// Whether the user reads at the end, which a page laid out there
    /// keeps them at.
    follow: FollowBottom,
    /// Every page is fetched, not only those the user scrolls to: opened
    /// at the latest message, or once the find has stepped (since the
    /// view last opened "From the start").
    whole: RwSignal<bool>,
}

#[component]
fn SessionView(session: SessionRef, cursor: Option<ThreadCursor>, q: String) -> impl IntoView {
    let app = use_app();
    let model = RwSignal::new(ThreadModel::default());
    let hit = cursor;
    // Opened at the hit: the body's newest turn moves along only once the
    // user reads at the end, and nothing pulls the page there. Opened
    // without one: at the end, kept there as its pages load.
    let follow = if hit.is_some() {
        FollowBottom::from_above()
    } else {
        FollowBottom::new()
    };
    let paging = Paging {
        follow,
        start: RwSignal::new(cursor),
        base: RwSignal::new(first_since(cursor.unwrap_or_default())),
        next: RwSignal::new(None),
        loading: RwSignal::new(false),
        failed: RwSignal::new(None),
        opening: StoredValue::new(0),
        whole: RwSignal::new(cursor.is_none()),
    };
    // Back to the search it came from, with its words. Tracked: the
    // previous route is set once the navigation has settled.
    let back = Signal::derive(move || match app.previous_route.get() {
        Some(route @ AppRoute::History { .. }) => route,
        _ => AppRoute::History { q: String::new() },
    });
    let subtitle = session.id.to_string();
    let title = format!("{} session", session.kind.label());

    let start = paging.start;
    open(app, &session, model, paging);
    let finder = Finder::new();
    let finding = RwSignal::new(!q.is_empty());
    find_whole(app, &session, model, paging, finder);
    let on_scroll = window_event_listener(leptos::ev::scroll, {
        let session = session.clone();
        move |_| page_on(app, &session, model, paging, false)
    });
    on_cleanup(move || on_scroll.remove());
    let from_start = {
        let session = session.clone();
        move |_| {
            start.set(Some(ThreadCursor(0)));
            // Pages as the user scrolls, until the find steps.
            paging.whole.set(false);
            open(app, &session, model, paging);
        }
    };
    let failed_at = {
        let session = session.clone();
        move |edge| failure(app, &session, model, paging, edge)
    };
    let ui = BodyUi::new();
    let layout = Signal::stored(Layout {
        busy: false,
        summarising: false,
    });
    // A failed fetch is not the loading done: the body waits for its
    // Retry before it settles or stands in the nearest item.
    let loading =
        Signal::derive(move || !done(paging.loading.get(), paging.failed.with(Option::is_some)));
    let model = Signal::from(model);
    let at_end = Signal::derive(move || follow.at_end());
    // Keyed by where it opens: "From the start" draws it afresh.
    let body = move || {
        let at = start.get();
        let hit = hit_at(hit, at);
        view! {
            <ThreadBody model=model layout=layout ui=ui at_end=at_end start_at=at hit=hit loading=loading finder=finder />
        }
    };
    let said = RwSignal::new(None::<Said>);
    let of = ThreadOf::Session(session.clone());
    let note = move || {
        if paging.failed.with(Option::is_some) {
            return None;
        }
        if paging.loading.get() {
            Some("Loading…".to_owned())
        } else {
            model
                .with(ThreadModel::is_empty)
                .then(|| "Nothing to show in this session.".to_owned())
        }
    };
    view! {
        <section class="page page-history-session">
            <PageHeader title=title subtitle=subtitle back=back>
                <FindButton open=finding />
                <ResumeButton session=session said=said />
                <button
                    type="button"
                    class="button button-secondary button-small"
                    disabled=move || start.get() == Some(ThreadCursor(0))
                    on:click=from_start
                >
                    "From the start"
                </button>
            </PageHeader>
            <div class="thread history-thread" aria-busy=move || paging.loading.get().to_string()>
                {move || said.get().map(resume_note)}
                {move || note().map(|text| view! { <p class="thread-note" role="status">{text}</p> })}
                {
                    let failed_at = failed_at.clone();
                    move || failed_at(Edge::Top)
                }
                {body}
                {move || failed_at(Edge::Bottom)}
            </div>
            {move || finding.get().then(|| {
                find_bar(&of, &q, finder, finding)
            })}
        </section>
    }
}

/// Resume, in the header: has the extras module start the session again
/// and open its agent ([`super::resume::run_named`]), or say why not in
/// `said`. Busy until the agent is open.
#[component]
fn ResumeButton(session: SessionRef, said: RwSignal<Option<Said>>) -> impl IntoView {
    let exports = Exports::current();
    let busy = RwSignal::new(false);
    let on_click = move |_| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        said.set(None);
        let args = Array::of2(
            &session.kind.as_str().into(),
            &session.id.to_string().into(),
        );
        spawn_local(async move {
            let shown = match exports.call("extras_resume", &args).await {
                Ok(answer) => Said::from_js(&answer),
                Err(_) => Some(Said::new(
                    "Resume didn't load. Check the connection and try again.".to_owned(),
                )),
            };
            let _ = busy.try_set(false);
            let _ = said.try_set(shown);
        });
    };
    view! {
        <button
            type="button"
            class="button button-small"
            disabled=move || busy.get()
            on:click=on_click
        >
            {move || if busy.get() { "Resuming…" } else { "Resume" }}
        </button>
    }
}

/// Keeps `finder` told whether the view holds all it will (the whole
/// session, or a fetch failed and waits for its Retry), and has the view
/// fetch the whole session once the find steps.
fn find_whole(
    app: AppState,
    session: &SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    finder: Finder,
) {
    let session = session.clone();
    Effect::new(move |_| {
        let held = paging.base.get().0 == 0 && paging.next.with(Option::is_none);
        let complete = paging.failed.with(Option::is_some) || (held && !paging.loading.get());
        if finder.complete.get_untracked() != complete {
            finder.complete.set(complete);
        }
        if finder.at().is_some() && !paging.whole.get_untracked() {
            paging.whole.set(true);
            load_rest(app, session.clone(), model, paging);
        }
    });
}

/// The failed fetch's error at `edge`, if it failed there, with a Retry
/// that fetches just that page again, keeping what is held.
fn failure(
    app: AppState,
    session: &SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    edge: Edge,
) -> Option<impl IntoView + use<>> {
    let failed = paging
        .failed
        .get()
        .filter(|failed| failed.way.edge() == edge)?;
    let session = session.clone();
    let retry = move |_| {
        if let Some((since, way)) = paging
            .failed
            .with_untracked(|f| f.as_ref().map(Failed::retry))
        {
            paging.failed.set(None);
            load(app, session.clone(), model, paging, since, way);
        }
    };
    Some(view! {
        <div class="inline-error" role="alert">
            <span>{format!("Couldn't load the session: {}", failed.message)}</span>
            <button type="button" class="button button-secondary button-small" on:click=retry>"Retry"</button>
        </div>
    })
}

/// An end of the page to fetch the next page at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
}

/// Where the window is scrolled, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Viewport {
    /// How far down the page the window is scrolled.
    y: f64,
    /// The window's height.
    height: f64,
    /// The page's height.
    total: f64,
}

impl Viewport {
    /// The window's, if it can be read.
    fn read() -> Option<Self> {
        let window = web_sys::window()?;
        Some(Self {
            y: window.scroll_y().ok()?,
            height: window.inner_height().ok()?.as_f64()?,
            total: f64::from(window.document()?.document_element()?.scroll_height()),
        })
    }

    /// Whether the page is too short to scroll away from both ends: no
    /// scroll event would fetch more.
    fn short(self) -> bool {
        self.total <= self.height + NEAR_EDGE
    }

    /// Which end to fetch a page at, given whether there is an older page
    /// and a later one: an end the window is near that has one, older
    /// first. A page too short to scroll is near both ends.
    fn fetch_at(self, older: bool, later: bool) -> Option<Edge> {
        if older && self.y < NEAR_EDGE {
            Some(Edge::Top)
        } else if later && self.y + self.height > self.total - NEAR_EDGE {
            Some(Edge::Bottom)
        } else {
            None
        }
    }
}

/// Fetches the page at the end of the page the window is near, if any.
/// With `short_only`, only while the page is too short to scroll, so
/// that a short page keeps fetching until it fills the window or holds
/// the whole session.
fn page_on(
    app: AppState,
    session: &SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    short_only: bool,
) {
    let Some(viewport) = Viewport::read().filter(|v| !short_only || v.short()) else {
        return;
    };
    let older = older_page(paging.base.get_untracked()).is_some();
    let later = paging.next.with_untracked(Option::is_some);
    match viewport.fetch_at(older, later) {
        Some(Edge::Top) => load_older(app, session.clone(), model, paging),
        Some(Edge::Bottom) => load_later(app, session.clone(), model, paging),
        None => {}
    }
}

/// The search hit a view opened at `hit` (the route's cursor) and now at
/// `start` is open at: none once "From the start" has moved it, or when
/// it was opened without one.
fn hit_at(hit: Option<ThreadCursor>, start: Option<ThreadCursor>) -> Option<ThreadCursor> {
    hit.filter(|hit| Some(*hit) == start)
}

/// Opens the view at its start: drops what is held, then fetches the
/// page from just before it.
fn open(app: AppState, session: &SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    paging.opening.update_value(|n| *n = n.wrapping_add(1));
    let base = first_since(paging.start.get_untracked().unwrap_or_default());
    model.set(ThreadModel::default());
    paging.base.set(base);
    paging.next.set(None);
    paging.failed.set(None);
    load(app, session.clone(), model, paging, base, Way::Later);
}

/// Whether a fetch may start: none is out and the last did not fail.
fn idle(paging: Paging) -> bool {
    done(
        paging.loading.get_untracked(),
        paging.failed.with_untracked(Option::is_some),
    )
}

/// Whether the fetching is done, given whether a fetch is `loading` and
/// whether the last `failed`: a failure waits for its Retry, so it is not.
const fn done(loading: bool, failed: bool) -> bool {
    !loading && !failed
}

/// Fetches the page before what is held, unless the start is held.
fn load_older(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    if let Some((since, limit)) = older_page(paging.base.get_untracked()).filter(|_| idle(paging)) {
        load(app, session, model, paging, since, Way::Older(limit));
    }
}

/// Fetches the next page of the whole session: the one before what is
/// held, then (once the start is held) the one after it.
fn load_rest(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    if older_page(paging.base.get_untracked()).is_some() {
        load_older(app, session, model, paging);
    } else {
        load_later(app, session, model, paging);
    }
}

/// Fetches the page after what is held, unless the end is held.
fn load_later(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    if let Some(since) = paging.next.get_untracked().filter(|_| idle(paging)) {
        load(app, session, model, paging, since, Way::Later);
    }
}

/// Fetches one page from `since`, `way`. It is dropped once the view
/// opens again; a page in a new numbering has what is held read again in
/// it ([`reload`]). `loading` holds
/// until its page is laid out and the next fetch, if any, is out; a
/// failure is kept for its Retry.
fn load(
    app: AppState,
    session: SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    since: ThreadCursor,
    way: Way,
) {
    let opening = paging.opening.get_value();
    let current = move || paging.opening.try_get_value() == Some(opening);
    paging.loading.set(true);
    spawn_local(async move {
        let limit = match way {
            Way::Older(limit) => limit,
            Way::Later => PAGE_LIMIT,
        };
        let result = session::api(app)
            .history_thread(session.clone(), Some(since), Some(limit))
            .await;
        if !current() {
            return;
        }
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                let message = e.to_string();
                let _ = paging.failed.try_set(Some(Failed {
                    since,
                    way,
                    message,
                }));
                let _ = paging.loading.try_set(false);
                return;
            }
        };
        let (more, resume) = (page.has_more, page.resume_cursor);
        // An older page joins what is held: merged as one from where that
        // starts, so it does not count as one from the start (which would
        // replace the held headlines).
        let joined = match way {
            Way::Older(_) => paging.base.get_untracked(),
            Way::Later => since,
        };
        match model.try_update(|m| merge(m, page, joined)) {
            Some(true) => {
                match way {
                    Way::Older(_) => _ = paging.base.try_update(|base| *base = (*base).min(since)),
                    Way::Later => _ = paging.next.try_set(more.then_some(resume)),
                }
                // Once the new rows are laid out: a page that does not
                // fill the window fires no scroll event, so fetch on here;
                // a view opened at the end (or finding) fetches on to it.
                request_animation_frame(move || {
                    if current() && paging.loading.try_set(false).is_none() {
                        if paging.start.get_untracked().is_none() && paging.follow.at_end() {
                            scroll_to_bottom();
                        }
                        if paging.whole.get_untracked() {
                            load_rest(app, session, model, paging);
                        } else {
                            page_on(app, &session, model, paging, true);
                        }
                    }
                });
            }
            // The session was read afresh: what is held is read again.
            Some(false) => reload(app, session, model, paging, (since, way)),
            None => _ = paging.loading.try_set(false),
        }
    });
}

/// Reads again what is held, in the bridge's new numbering: the pages from
/// `base` up to where the held items end, into a fresh model that then
/// replaces the held one at once, so the rows the user is reading stay
/// where they are (a session that did not change keeps its cursors). Then
/// fetches on at the end the window is near, as the fetch that met the
/// new numbering (`asked`, kept for its Retry if this fails) meant to. It
/// opens the view again when the numbering changes once more on the way,
/// or there is too much to read.
fn reload(
    app: AppState,
    session: SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    asked: (ThreadCursor, Way),
) {
    paging.opening.update_value(|n| *n = n.wrapping_add(1));
    let opening = paging.opening.get_value();
    let current = move || paging.opening.try_get_value() == Some(opening);
    let base = paging.base.get_untracked();
    let held_end = paging.next.get_untracked();
    paging.loading.set(true);
    spawn_local(async move {
        let mut fresh = ThreadModel::default();
        let mut since = base;
        for _ in 0..MAX_RELOAD_PAGES {
            let result = session::api(app)
                .history_thread(session.clone(), Some(since), Some(PAGE_LIMIT))
                .await;
            if !current() {
                return;
            }
            let page = match result {
                Ok(page) => page,
                Err(e) => {
                    let (since, way) = asked;
                    let message = e.to_string();
                    let _ = paging.failed.try_set(Some(Failed {
                        since,
                        way,
                        message,
                    }));
                    let _ = paging.loading.try_set(false);
                    return;
                }
            };
            let (more, resume) = (page.has_more, page.resume_cursor);
            if !merge(&mut fresh, page, since) {
                break;
            }
            let Some(next) = reload_next(resume, more, held_end) else {
                let _ = paging.next.try_set(more.then_some(resume));
                if model.try_set(fresh).is_some() {
                    return;
                }
                request_animation_frame(move || {
                    if current() && paging.loading.try_set(false).is_none() {
                        if paging.whole.get_untracked() {
                            load_rest(app, session, model, paging);
                        } else {
                            page_on(app, &session, model, paging, false);
                        }
                    }
                });
                return;
            };
            since = next;
        }
        open(app, &session, model, paging);
    });
}

/// Where a [`reload`] goes on after a page that ends at `resume` (`more`
/// while the bridge has more) to read again what was held up to
/// `held_end` (where the next later page would have started; `None`: the
/// end was held): the next page's `since`, or `None` once it is all read.
fn reload_next(
    resume: ThreadCursor,
    more: bool,
    held_end: Option<ThreadCursor>,
) -> Option<ThreadCursor> {
    (more && held_end.is_none_or(|end| resume < end)).then_some(resume)
}

/// Merges `page` into `model` as a page from `since`. False, and nothing
/// merged, when it is in another numbering than what is held.
fn merge(model: &mut ThreadModel, page: ThreadPage, since: ThreadCursor) -> bool {
    if model.epoch().is_some_and(|held| *held != page.epoch) {
        return false;
    }
    model.apply_page(page, Some(since));
    true
}

#[cfg(test)]
mod tests {
    use protocol::{ThreadContent, ThreadEpoch, ThreadItem, TurnHeadline, TurnIndex};

    use super::*;

    #[test]
    fn a_view_fetches_from_a_little_before_its_cursor() {
        assert_eq!(first_since(ThreadCursor(100)), ThreadCursor(60));
        assert_eq!(first_since(ThreadCursor(40)), ThreadCursor(0));
        assert_eq!(first_since(ThreadCursor(3)), ThreadCursor(0));
        assert_eq!(first_since(ThreadCursor(0)), ThreadCursor(0));
        assert_eq!(
            first_since(ThreadCursor(u64::MAX)),
            ThreadCursor(u64::MAX - 40)
        );
    }

    fn viewport(y: f64, total: f64) -> Viewport {
        Viewport {
            y,
            height: 800.0,
            total,
        }
    }

    #[test]
    fn a_short_page_fetches_older_then_later() {
        let short = viewport(0.0, 600.0);
        assert!(short.short());
        assert_eq!(short.fetch_at(true, true), Some(Edge::Top));
        assert_eq!(short.fetch_at(false, true), Some(Edge::Bottom));
        assert_eq!(
            short.fetch_at(false, false),
            None,
            "the whole session is held"
        );
        assert!(!viewport(0.0, 1300.0).short(), "it scrolls");
    }

    #[test]
    fn a_page_scrolling_less_than_the_edge_still_fetches_later() {
        // Scrolled to its foot, which is under NEAR_EDGE down.
        let page = viewport(300.0, 1100.0);
        assert_eq!(page.fetch_at(false, true), Some(Edge::Bottom));
        assert_eq!(page.fetch_at(true, true), Some(Edge::Top));
    }

    #[test]
    fn a_page_fetches_only_near_an_end() {
        let page = viewport(2000.0, 6000.0);
        assert_eq!(page.fetch_at(true, true), None);
        assert_eq!(
            viewport(5000.0, 6000.0).fetch_at(true, true),
            Some(Edge::Bottom)
        );
        assert_eq!(
            viewport(100.0, 6000.0).fetch_at(true, true),
            Some(Edge::Top)
        );
    }

    #[test]
    fn a_failed_page_is_not_the_loading_done() {
        assert!(done(false, false), "loaded");
        assert!(!done(true, false), "a fetch is out");
        assert!(
            !done(false, true),
            "a fetch failed: no other starts, nothing settles"
        );
        assert!(!done(true, true));
    }

    #[test]
    fn a_retry_fetches_the_failed_page_again() {
        let older = Failed {
            since: ThreadCursor(140),
            way: Way::Older(60),
            message: "offline".into(),
        };
        assert_eq!(older.retry(), (ThreadCursor(140), Way::Older(60)));
        let later = Failed {
            since: ThreadCursor(400),
            way: Way::Later,
            message: "offline".into(),
        };
        assert_eq!(later.retry(), (ThreadCursor(400), Way::Later));
    }

    #[test]
    fn a_failed_page_says_so_where_it_would_go() {
        assert_eq!(Way::Older(60).edge(), Edge::Top);
        assert_eq!(Way::Later.edge(), Edge::Bottom);
    }

    #[test]
    fn older_pages_end_where_the_held_items_start() {
        assert_eq!(older_page(ThreadCursor(0)), None, "the start is held");
        assert_eq!(older_page(ThreadCursor(60)), Some((ThreadCursor(0), 60)));
        assert_eq!(
            older_page(ThreadCursor(1000)),
            Some((ThreadCursor(800), PAGE_LIMIT))
        );
        assert_eq!(older_page(ThreadCursor(200)), Some((ThreadCursor(0), 200)));
    }

    fn item(cursor: u64, turn: u32) -> ThreadItem {
        ThreadItem {
            cursor: ThreadCursor(cursor),
            turn: TurnIndex(turn),
            rev: 1,
            at: None,
            content: ThreadContent::Assistant { text: "x".into() },
        }
    }

    fn page(epoch: &str, items: Vec<ThreadItem>, headline: (u32, &str)) -> ThreadPage {
        ThreadPage {
            epoch: ThreadEpoch(epoch.to_owned()),
            resume_cursor: items.last().map_or(ThreadCursor(0), |i| i.cursor),
            items,
            truncated_before: None,
            has_more: false,
            headlines: vec![TurnHeadline {
                turn: TurnIndex(headline.0),
                text: headline.1.to_owned(),
                provisional: false,
            }],
            inferred: false,
        }
    }

    #[test]
    fn an_older_page_from_the_start_keeps_what_is_held() {
        let mut model = ThreadModel::default();
        assert!(merge(
            &mut model,
            page("a", vec![item(201, 3)], (3, "later")),
            ThreadCursor(200)
        ));
        let older = page("a", vec![item(1, 1)], (1, "first"));
        assert!(
            merge(&mut model, older, ThreadCursor(200)),
            "joined at the held base"
        );
        let cursors: Vec<u64> = model.items().map(|i| i.cursor.0).collect();
        assert_eq!(cursors, [1, 201]);
        let turns: Vec<TurnIndex> = model.headlines().keys().copied().collect();
        assert_eq!(turns, [TurnIndex(1), TurnIndex(3)], "both headlines held");
    }

    #[test]
    fn a_hit_is_only_where_the_view_opened_at_one() {
        let at = |n| Some(ThreadCursor(n));
        assert_eq!(hit_at(at(120), at(120)), at(120));
        assert_eq!(hit_at(at(120), at(0)), None, "from the start");
        assert_eq!(hit_at(None, None), None, "opened without one, at the end");
        assert_eq!(hit_at(None, at(0)), None, "and then from the start");
    }

    #[test]
    fn a_reload_reads_again_up_to_where_the_held_items_end() {
        let at = ThreadCursor;
        assert_eq!(reload_next(at(400), true, Some(at(600))), Some(at(400)));
        assert_eq!(reload_next(at(600), true, Some(at(600))), None, "all read");
        assert_eq!(reload_next(at(700), true, Some(at(600))), None);
        assert_eq!(
            reload_next(at(400), true, None),
            Some(at(400)),
            "the end was held: on to it"
        );
        assert_eq!(reload_next(at(400), false, None), None, "the end");
        assert_eq!(
            reload_next(at(400), false, Some(at(600))),
            None,
            "shorter now"
        );
    }

    #[test]
    fn a_reload_keeps_what_is_held_in_the_new_numbering() {
        // Held: an older page joined to a later one, in numbering "a".
        let mut held = ThreadModel::default();
        assert!(merge(
            &mut held,
            page("a", vec![item(201, 3)], (3, "later")),
            ThreadCursor(200)
        ));
        assert!(merge(
            &mut held,
            page("a", vec![item(1, 1)], (1, "first")),
            ThreadCursor(200)
        ));
        // A page in "b" is not merged into what is held...
        assert!(!merge(
            &mut held,
            page("b", vec![item(400, 4)], (4, "next")),
            ThreadCursor(201)
        ));
        // ...so what was held is read again in "b", from the base.
        let mut fresh = ThreadModel::default();
        let mut both = page("b", vec![item(1, 1), item(201, 3)], (1, "first"));
        both.headlines.push(TurnHeadline {
            turn: TurnIndex(3),
            text: "later".to_owned(),
            provisional: false,
        });
        assert!(merge(&mut fresh, both, ThreadCursor(0)));
        let cursors = |m: &ThreadModel| m.items().map(|i| i.cursor.0).collect::<Vec<_>>();
        assert_eq!(cursors(&fresh), cursors(&held), "the same rows");
        assert_eq!(fresh.epoch(), Some(&ThreadEpoch("b".to_owned())));
        assert!(merge(
            &mut fresh,
            page("b", vec![item(400, 4)], (4, "next")),
            ThreadCursor(201)
        ));
    }

    #[test]
    fn a_page_in_a_new_numbering_is_not_merged() {
        let mut model = ThreadModel::default();
        assert!(merge(
            &mut model,
            page("a", vec![item(201, 3)], (3, "later")),
            ThreadCursor(200)
        ));
        let older = page("b", vec![item(1, 1)], (1, "first"));
        assert!(!merge(&mut model, older, ThreadCursor(200)));
        assert_eq!(model.len(), 1, "nothing merged");
        let later = page("b", vec![item(400, 4)], (4, "next"));
        assert!(!merge(&mut model, later, ThreadCursor(201)));
    }
}
