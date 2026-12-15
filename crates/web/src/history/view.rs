//! One past session, read-only, at `/history/:kind/:id#c:cursor`: a
//! static host around [`ThreadBody`] with a thread model of its own.
//!
//! It never touches the live threads ([`crate::live::Live::threads`]),
//! follows no stream, and has no reply bar and no TL;DR. It opens at the
//! cursor (a search hit; the first item without one), fetching from a little before it
//! ([`first_since`]) to the end, then fetches older pages as the user
//! scrolls up ([`older_page`]); "From the start" opens it again at the
//! first item.

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{SessionRef, ThreadCursor};

use crate::agent::model::{Sync, ThreadModel};
use crate::agent::thread::{BodyUi, Layout, ThreadBody};
use crate::nav::use_nav;
use crate::routes::AppRoute;
use crate::session;
use crate::ui::{AppState, NotFound, PageHeader, use_app};

/// Items fetched before the cursor a view opens at, for context.
const CONTEXT: u64 = 40;
/// Items per page request.
const PAGE_LIMIT: u32 = 200;
/// Safety stop for one load: pages fetched towards the end.
const MAX_PAGES: usize = 50;
/// How near the top of the page (in CSS pixels) scrolling up fetches an
/// older page.
const NEAR_TOP: f64 = 400.0;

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

/// Where the view's fetching is.
#[derive(Debug, Clone, Copy)]
struct Paging {
    /// Where the body opens: the hit, or the first item.
    start: RwSignal<ThreadCursor>,
    /// The lowest `since` fetched from: everything after it is held.
    base: RwSignal<ThreadCursor>,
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
        loading: RwSignal::new(false),
        error: RwSignal::new(None),
        opening: StoredValue::new(0),
    };
    // Back to the search it came from, with its words.
    let back = match app.previous_route.get_untracked() {
        Some(route @ AppRoute::History { .. }) => route,
        _ => AppRoute::History { q: String::new() },
    };
    let subtitle = session.id.to_string();
    let title = format!("{} session", session.kind.label());

    let start = paging.start;
    open(app, &session, model, paging);
    let on_scroll = window_event_listener(leptos::ev::scroll, {
        let session = session.clone();
        move |_| {
            if window().scroll_y().is_ok_and(|y| y < NEAR_TOP) {
                load_older(app, session.clone(), model, paging);
            }
        }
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
        view! { <ThreadBody model=model layout=layout ui=ui at_end=at_end start_at=at /> }
    };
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
                // The session's actions; Resume belongs here too.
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

/// Opens the view at its start: drops what is held, then fetches from
/// just before it to the end.
fn open(app: AppState, session: &SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    paging.opening.update_value(|n| *n = n.wrapping_add(1));
    let base = first_since(paging.start.get_untracked());
    model.set(ThreadModel::default());
    paging.base.set(base);
    paging.error.set(None);
    load(app, session.clone(), model, paging, base, None);
}

/// Fetches the page before what is held, unless a fetch is out, one
/// failed, or the start is held.
fn load_older(app: AppState, session: SessionRef, model: RwSignal<ThreadModel>, paging: Paging) {
    let idle = !paging.loading.get_untracked() && paging.error.get_untracked().is_none();
    if let Some((since, limit)) = older_page(paging.base.get_untracked()).filter(|_| idle) {
        load(app, session, model, paging, since, Some(limit));
    }
}

/// Fetches from `since`: one page of `one` items, or (`None`) pages to
/// the end. Its pages are dropped once the view opens again; a new
/// numbering opens it again.
fn load(
    app: AppState,
    session: SessionRef,
    model: RwSignal<ThreadModel>,
    paging: Paging,
    since: ThreadCursor,
    one: Option<u32>,
) {
    let opening = paging.opening.get_value();
    let current = move || paging.opening.try_get_value() == Some(opening);
    paging.loading.set(true);
    spawn_local(async move {
        let result = fetch(app, &session, model, since, one, current).await;
        if !current() {
            return;
        }
        let _ = paging.loading.try_set(false);
        match result {
            // The session was read afresh: what was held is gone.
            Ok(Sync::Refetch) => open(app, &session, model, paging),
            Ok(_) => {
                let _ = paging.base.try_update(|base| *base = (*base).min(since));
            }
            Err(message) => {
                let _ = paging.error.try_set(Some(message));
            }
        }
    });
}

/// Fetches pages from `since` into `model` while the view is `current`:
/// one page of `one` items, or (`None`) until the bridge has nothing
/// more. What the last page asks of the caller.
async fn fetch(
    app: AppState,
    session: &SessionRef,
    model: RwSignal<ThreadModel>,
    mut since: ThreadCursor,
    one: Option<u32>,
    current: impl Fn() -> bool,
) -> Result<Sync, String> {
    let api = session::api(app);
    for _ in 0..MAX_PAGES {
        let limit = one.unwrap_or(PAGE_LIMIT);
        let page = api
            .history_thread(session.clone(), Some(since), Some(limit))
            .await
            .map_err(|e| e.to_string())?;
        if !current() {
            return Ok(Sync::Ignored);
        }
        let mut outcome = Sync::Ignored;
        model.try_update(|m| outcome = m.apply_page(page, Some(since)));
        match (
            outcome,
            model.try_with_untracked(ThreadModel::resume).flatten(),
        ) {
            (Sync::Merged { more: true }, Some(next)) if one.is_none() => since = next,
            _ => return Ok(outcome),
        }
    }
    Ok(Sync::Ignored)
}

#[cfg(test)]
mod tests {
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
}
