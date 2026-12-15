//! The search of past sessions, drawn by the extras module
//! ([`crate::extras::mount`]) below the page's header: a search box, then
//! the hits. A pause in typing searches ([`DEBOUNCE_MS`]); a tap on a hit
//! is a plain link to the session, opened at the matching item. Each hit
//! has a Resume button ([`super::resume`]): the page opens the agent it
//! starts.

use core::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{HistoryHit, HistoryHits, HistoryQuery, SearchText, SessionRef, Timestamp};
use wasm_bindgen::JsValue;
use web_sys::HtmlElement;

use super::resume::{self, Attempt, Next};
use super::{Span, ago, spans};
use crate::extras::Ask;
use crate::extras::mount::{self, Mounted};
use crate::idgen::random_key;
use crate::routes::AppRoute;
use crate::ui::format::now;

/// How long typing must pause before it searches.
const DEBOUNCE_MS: u64 = 300;
/// Hits asked for.
const LIMIT: u16 = 30;

/// Draws the search in `root`, starting from `feed` (the page's query).
/// Later feeds are not used: from then on the box is the user's.
pub fn mount(root: HtmlElement, feed: &str) -> Mounted {
    let q = feed.to_owned();
    Mounted::new(
        root,
        move || view! { <Search initial=q /> }.into_any(),
        |_| false,
    )
}

/// Where the search is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Results {
    /// Nothing to search for yet.
    Idle,
    /// The request is out.
    Searching,
    /// The bridge answered.
    Found(HistoryHits),
    /// The words can't be searched for (say, too long), or the request failed.
    Failed(String),
}

#[component]
fn Search(initial: String) -> impl IntoView {
    let text = RwSignal::new(initial.clone());
    let results = RwSignal::new(Results::Idle);
    let resuming = RwSignal::new(false);
    // The newest search: an older answer arriving late is dropped.
    let latest = Rc::new(Cell::new(0_u32));

    let run = {
        let latest = latest.clone();
        move |typed: String| {
            let id = latest.get().wrapping_add(1);
            latest.set(id);
            let latest = latest.clone();
            search(typed, results, move || latest.get() == id);
        }
    };
    if !initial.trim().is_empty() {
        run(initial);
    }
    let on_input = move |ev| {
        let typed = event_target_value(&ev);
        text.set(typed.clone());
        let id = latest.get().wrapping_add(1);
        latest.set(id);
        let latest = latest.clone();
        let run = run.clone();
        set_timeout(
            move || {
                if latest.get() == id {
                    mount::ask(Ask::Searched, &typed.as_str().into(), &JsValue::UNDEFINED);
                    run(typed);
                }
            },
            core::time::Duration::from_millis(DEBOUNCE_MS),
        );
    };

    view! {
        <form class="history-search" role="search" on:submit=|ev| ev.prevent_default()>
            <input
                type="search"
                class="field history-input"
                placeholder="Search past sessions"
                aria-label="Search past sessions"
                autocomplete="off"
                enterkeyhint="search"
                autofocus=true
                prop:value=move || text.get()
                on:input=on_input
            />
        </form>
        <div class="history-results" aria-live="polite">
            {move || results.with(note).map(|Note { text, busy, failed }| view! {
                <p class="history-note" class:history-failed=failed>
                    {busy.then(|| view! { <span class="spinner" aria-hidden="true"></span> })}
                    {text}
                </p>
            })}
            <ul class="history-hits" role="list">
                {move || results.with(|r| {
                    let at = now();
                    match r {
                        Results::Found(found) => found.hits.iter().map(|hit| hit_row(hit, at, resuming)).collect_view(),
                        _ => Vec::new(),
                    }
                })}
            </ul>
        </div>
    }
}

/// The line above the hits.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Note {
    text: String,
    /// Something is under way: a spinner leads.
    busy: bool,
    failed: bool,
}

/// What to say about `results`, if anything.
fn note(results: &Results) -> Option<Note> {
    let (text, busy, failed) = match results {
        Results::Idle => (
            "Find a past session by what was said in it.".to_owned(),
            false,
            false,
        ),
        Results::Searching => ("Searching…".to_owned(), true, false),
        Results::Failed(why) => (why.clone(), false, true),
        Results::Found(found) if found.indexing => (
            "Indexing… older sessions may be missing.".to_owned(),
            true,
            false,
        ),
        Results::Found(found) if found.hits.is_empty() => {
            ("No past session matches.".to_owned(), false, false)
        }
        Results::Found(_) => return None,
    };
    Some(Note { text, busy, failed })
}

/// Searches for `typed`, unless it is blank, into `results` while
/// `current` says this search is still the newest.
fn search(typed: String, results: RwSignal<Results>, current: impl Fn() -> bool + 'static) {
    if typed.trim().is_empty() {
        results.set(Results::Idle);
        return;
    }
    let q = match SearchText::new(typed) {
        Ok(q) => q,
        Err(why) => {
            results.set(Results::Failed(format!("Can't search for that: {why}")));
            return;
        }
    };
    results.set(Results::Searching);
    spawn_local(async move {
        let query = HistoryQuery {
            q,
            kind: None,
            limit: Some(LIMIT),
        };
        let answer = mount::api().history(query).await;
        if current() {
            let _ = results.try_set(match answer {
                Ok(hits) => Results::Found(hits),
                Err(error) => Results::Failed(format!("Couldn't search: {error}")),
            });
        }
    });
}

thread_local! {
    /// The last Resume's request, repeated by a retry.
    static ATTEMPT: RefCell<Attempt> = RefCell::new(Attempt::default());
}

/// Resumes `session`, unless a resume is out (`busy`, the search's;
/// `mine` while it is this one), saying why it did not open an agent in
/// `said`; the page opens the agent it starts.
fn resume(
    session: &SessionRef,
    busy: RwSignal<bool>,
    mine: RwSignal<bool>,
    said: RwSignal<Option<String>>,
) {
    if busy.get_untracked() {
        return;
    }
    let Some(request) = ATTEMPT.with_borrow_mut(|a| a.request(session, random_key, now())) else {
        said.set(Some("This browser can't make a request id.".to_owned()));
        return;
    };
    busy.set(true);
    mine.set(true);
    said.set(None);
    spawn_local(async move {
        let next = resume::next(mount::api().resume(&request).await);
        if next.is_final() {
            ATTEMPT.with_borrow_mut(Attempt::settle);
        }
        let _ = busy.try_set(false);
        let _ = mine.try_set(false);
        let shown = match next {
            Next::Open(opened) => {
                if let Ok(json) = serde_json::to_string(&opened) {
                    let _ =
                        mount::ask_later(Ask::OpenAgent, &json.into(), &JsValue::UNDEFINED).await;
                }
                return;
            }
            // The search has no live list to link from.
            Next::Live(text) => text + " Find it in the agent list.",
            Next::Retry(text) | Next::Show(text) => text,
        };
        let _ = said.try_set(Some(shown));
    });
}

/// One hit: a link to its session at the matching item, and Resume.
fn hit_row(hit: &HistoryHit, at: Timestamp, resuming: RwSignal<bool>) -> impl IntoView + use<> {
    let href = AppRoute::HistorySession(hit.session.clone(), Some(hit.cursor)).href();
    let more = (hit.more > 0).then(|| {
        let n = hit.more;
        view! {
            <span class="history-more">
                {if n == 1 { "1 more match".to_owned() } else { format!("{n} more matches") }}
            </span>
        }
    });
    let snippet = spans(&hit.snippet, &hit.marks)
        .into_iter()
        .map(|Span { text, marked }| view! { <span class:history-mark=marked>{text}</span> })
        .collect_view();
    view! {
        <li>
            <a class="history-hit" href=href>
                <span class="history-hit-top">
                    <span class="history-project">{hit.project.clone()}</span>
                    <span class="history-kind">{hit.session.kind.label()}</span>
                    <span class="history-time mono">{ago(hit.updated, at)}</span>
                </span>
                <span class="history-snippet">{snippet}</span>
                {more}
            </a>
            {resume_button(hit.session.clone(), resuming)}
        </li>
    }
}

/// A hit's Resume, and what its last resume said. One resume at a time:
/// `busy` is the search's.
fn resume_button(session: SessionRef, busy: RwSignal<bool>) -> impl IntoView + use<> {
    let mine = RwSignal::new(false);
    let said = RwSignal::new(None::<String>);
    let on_click = move |_| resume(&session, busy, mine, said);
    view! {
        <button
            type="button"
            class="button button-secondary button-small"
            disabled=move || busy.get()
            on:click=on_click
        >
            {move || if mine.get() { "Resuming…" } else { "Resume" }}
        </button>
        {move || said.get().map(|text| view! { <p class="history-note history-failed" role="alert">{text}</p> })}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(hits: usize, indexing: bool) -> Results {
        let hit: HistoryHit = serde_json::from_str(
            r#"{"session":{"kind":"claude","id":"s1"},"project":"p","updated":1,
                "snippet":"x","cursor":3,"turn":1}"#,
        )
        .unwrap();
        Results::Found(HistoryHits {
            hits: vec![hit; hits],
            indexing,
        })
    }

    #[test]
    fn indexing_and_no_match_are_said() {
        let said = |r: &Results| note(r).map(|n| (n.text, n.busy));
        assert_eq!(said(&found(2, false)), None, "hits speak for themselves");
        assert_eq!(
            said(&found(0, false)),
            Some(("No past session matches.".to_owned(), false))
        );
        for hits in [0, 2] {
            assert_eq!(
                said(&found(hits, true)),
                Some(("Indexing… older sessions may be missing.".to_owned(), true))
            );
        }
        assert!(note(&Results::Failed("no".to_owned())).is_some_and(|n| n.failed));
        assert!(note(&Results::Searching).is_some_and(|n| n.busy));
    }
}
