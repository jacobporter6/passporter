//! One past session, read-only, at `/history/:kind/:id#c:cursor`: a
//! static host around [`ThreadBody`] with a thread model of its own.
//!
//! It never touches the live threads ([`crate::live::Live::threads`]),
//! follows no stream, and has no reply bar and no TL;DR. It opens at the
//! cursor (a search hit; the first item without one) with a page from a
//! little before it ([`first_since`]), then fetches older pages as the
//! user scrolls up ([`older_page`]) and later ones as they scroll down (or
//! at once, while the page is too short to scroll);
//! everything held is shown. "From the start" opens it again at the
//! first item. Resume starts the session again ([`super::resume`]) and
//! opens its agent.

use core::cell::RefCell;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{SessionRef, ThreadCursor, ThreadPage};

use super::resume::{self, Attempt, Next};
use crate::agent::model::ThreadModel;
use crate::agent::thread::{BodyUi, Layout, ThreadBody};
use crate::idgen::random_key;
use crate::live::use_live;
use crate::nav::use_nav;
use crate::routes::AppRoute;
use crate::session;
use crate::spawn;
use crate::ui::format::now;
use crate::ui::{AppState, NotFound, PageHeader, use_app};

/// Items fetched before the cursor a view opens at, for context.
const CONTEXT: u64 = 40;
/// Items per page request.
const PAGE_LIMIT: u32 = 200;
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
        Some(AppRoute::HistorySession(session, cursor)) => {
            view! { <SessionView session=session cursor=cursor /> }.into_any()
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

/// Where the view's fetching is.
#[derive(Debug, Clone, Copy)]
struct Paging {
    /// Where the body opens: the hit, or the first item.
    start: RwSignal<ThreadCursor>,
    /// The lowest `since` fetched from: everything after it is held.
    base: RwSignal<ThreadCursor>,
    /// Where the next later page starts, while the bridge has more.
    next: RwSignal<Option<ThreadCursor>>,
    /// A fetch is out.
    loading: RwSignal<bool>,
    /// Why the last fetch failed.
    error: RwSignal<Option<String>>,
    /// Bumped when the view opens again: an older load's pages are dropped.
    opening: StoredValue<u32>,
}

#[component]
fn SessionView(session: SessionRef, cursor: Option<ThreadCursor>) -> impl IntoView {
    let app = use_app();
    let model = RwSignal::new(ThreadModel::default());
    let cursor = cursor.unwrap_or_default();
    let paging = Paging {
        start: RwSignal::new(cursor),
        base: RwSignal::new(first_since(cursor)),
        next: RwSignal::new(None),
        loading: RwSignal::new(false),
        error: RwSignal::new(None),
        opening: StoredValue::new(0),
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
    let on_scroll = window_event_listener(leptos::ev::scroll, {
        let session = session.clone();
        move |_| page_on(app, &session, model, paging, false)
    });
    on_cleanup(move || on_scroll.remove());
    let from_start = {
        let session = session.clone();
        move |_| {
            start.set(ThreadCursor(0));
            open(app, &session, model, paging);
        }
    };
    let retry = {
        let session = session.clone();
        move |_| open(app, &session, model, paging)
    };
    let ui = BodyUi::new();
    let layout = Signal::stored(Layout {
        busy: false,
        summarising: false,
    });
    let model = Signal::from(model);
    let at_end = Signal::stored(false);
    // Keyed by where it opens: "From the start" draws it afresh.
    let body = move || {
        let at = start.get();
        view! { <ThreadBody model=model layout=layout ui=ui at_end=at_end start_at=at whole=true /> }
    };
    let said = Said {
        text: RwSignal::new(None),
        live: RwSignal::new(false),
    };
    let resumed = session.clone();
    let note = move || {
        if let Some(message) = paging.error.get() {
            return Some(format!("Couldn't load the session: {message}"));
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
                <ResumeButton session=resumed said=said />
                <button
                    type="button"
                    class="button button-secondary button-small"
                    disabled=move || start.get() == ThreadCursor(0)
                    on:click=from_start
                >
                    "From the start"
                </button>
            </PageHeader>
            <div class="thread history-thread" aria-busy=move || paging.loading.get().to_string()>
                {resume_note(session, said)}
                {move || note().map(|text| view! { <p class="thread-note" role="status">{text}</p> })}
                <button
                    type="button"
                    class="button button-secondary button-small show-earlier"
                    hidden=move || paging.error.with(Option::is_none)
                    on:click=retry
                >
                    "Retry"
                </button>
                {body}
            </div>
        </section>
    }
}

thread_local! {
    /// The last Resume's request, repeated by a retry.
    static ATTEMPT: RefCell<Attempt> = RefCell::new(Attempt::default());
}

/// What the last Resume said, when it did not open an agent.
#[derive(Debug, Clone, Copy)]
struct Said {
    /// The message.
    text: RwSignal<Option<String>>,
    /// The session is already open: link to its agent while the live
    /// list has it.
    live: RwSignal<bool>,
}

/// Resume, in the header: starts the session again and opens its agent,
/// or says why not in `said`.
#[component]
fn ResumeButton(session: SessionRef, said: Said) -> impl IntoView {
    let (app, live, nav) = (use_app(), use_live(), use_nav());
    let busy = RwSignal::new(false);
    let on_click = move |_| {
        if busy.get_untracked() {
            return;
        }
        said.live.set(false);
        let Some(request) = ATTEMPT.with_borrow_mut(|a| a.request(&session, random_key, now()))
        else {
            said.text
                .set(Some("This browser can't make a request id.".to_owned()));
            return;
        };
        busy.set(true);
        said.text.set(None);
        spawn_local(async move {
            let next = resume::next(session::api(app).resume(&request).await);
            if next.is_final() {
                ATTEMPT.with_borrow_mut(Attempt::settle);
            }
            let _ = busy.try_set(false);
            match next {
                Next::Open(opened) => spawn::open_agent(app, live, nav, opened).await,
                Next::Live(text) => {
                    let _ = said.live.try_set(true);
                    let _ = said.text.try_set(Some(text));
                }
                Next::Retry(text) | Next::Show(text) => _ = said.text.try_set(Some(text)),
            }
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

/// What the last Resume said, with a link to the agent that has the
/// session when it is already open and the live list has it.
fn resume_note(session: SessionRef, said: Said) -> impl IntoView {
    let live = use_live();
    move || {
        said.text.get().map(|text| {
            let agent = said
                .live
                .get()
                .then(|| {
                    live.agents
                        .with(|all| resume::live_agent(&session, all.iter().map(|a| &a.id)))
                })
                .flatten();
            view! {
                <p class="history-note history-failed" role="alert">
                    {text}
                    {agent.map(|id| view! { " " <a href=AppRoute::Agent(id).href()>"Open it"</a> })}
                </p>
            }
        })
    }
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

/// Opens the view at its start: drops what is held, then fetches the
/// page from just before it.
fn open(app: AppState, session: &SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    paging.opening.update_value(|n| *n = n.wrapping_add(1));
    let base = first_since(paging.start.get_untracked());
    model.set(ThreadModel::default());
    paging.base.set(base);
    paging.next.set(None);
    paging.error.set(None);
    load(app, session.clone(), model, paging, base, Way::Later);
}

/// Whether a fetch may start: none is out and the last did not fail.
fn idle(paging: Paging) -> bool {
    !paging.loading.get_untracked() && paging.error.get_untracked().is_none()
}

/// Fetches the page before what is held, unless the start is held.
fn load_older(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    if let Some((since, limit)) = older_page(paging.base.get_untracked()).filter(|_| idle(paging)) {
        load(app, session, model, paging, since, Way::Older(limit));
    }
}

/// Fetches the page after what is held, unless the end is held.
fn load_later(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    if let Some(since) = paging.next.get_untracked().filter(|_| idle(paging)) {
        load(app, session, model, paging, since, Way::Later);
    }
}

/// Fetches one page from `since`, `way`. It is dropped once the view
/// opens again; a page in a new numbering opens it again.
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
        let _ = paging.loading.try_set(false);
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                let _ = paging.error.try_set(Some(e.to_string()));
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
                // fill the window fires no scroll event, so fetch on here.
                request_animation_frame(move || {
                    if current() {
                        page_on(app, &session, model, paging, true);
                    }
                });
            }
            // The session was read afresh: what was held is gone.
            Some(false) => open(app, &session, model, paging),
            None => {}
        }
    });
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
    fn a_page_in_a_new_numbering_opens_the_view_again() {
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
