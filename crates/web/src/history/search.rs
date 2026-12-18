//! The search of past sessions, drawn by the extras module
//! ([`crate::extras::mount`]) below the page's header: a search box, then
//! the hits. A pause in typing searches ([`DEBOUNCE_MS`]); a tap on a hit
//! is a plain link to the session, opened at its latest message with the
//! find in it ready to step to the match (the words carried in `?q=`). While the
//! bridge says it is still indexing, the same words are searched again
//! every [`RECHECK_MS`], the hits staying in place. Each hit has a Resume
//! button ([`super::resume`]): the page opens the agent it starts (or the
//! running one that has the session already), or the note under the hit
//! says why not.

use core::cell::Cell;
use std::rc::Rc;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{HistoryHit, HistoryHits, HistoryQuery, SearchText, SessionRef, Timestamp};
use wasm_bindgen::JsValue;
use web_sys::HtmlElement;

use super::resume::{self, Said};
use super::{Span, ago, resume_note, spans};
use crate::api::ApiError;
use crate::extras::Ask;
use crate::extras::mount::{self, Mounted};
use crate::routes::AppRoute;
use crate::ui::format::now;

/// How long typing must pause before it searches.
const DEBOUNCE_MS: u64 = 300;
/// Hits asked for.
const LIMIT: u16 = 30;
/// How long after an answer given while the bridge is still indexing the
/// same words are searched again.
const RECHECK_MS: u64 = 3_000;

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
    // Kept here, not in the rows, which are drawn again with each answer:
    // the session whose resume is out (one at a time), and what the last
    // resume that opened no agent said, for which session.
    let resuming = RwSignal::new(None::<SessionRef>);
    let said = RwSignal::new(None::<(SessionRef, Said)>);
    // The newest search: an older answer arriving late is dropped.
    let latest = Rc::new(Cell::new(0_u32));

    let run = {
        let latest = latest.clone();
        move |typed: String| {
            let id = latest.get().wrapping_add(1);
            latest.set(id);
            let latest = latest.clone();
            search(typed, results, Rc::new(move || latest.get() == id));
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
            {move || said.with(|said| results.with(|r| unplaced(said.as_ref(), r))).map(resume_note)}
            <ul class="history-hits" role="list">
                {move || results.with(|r| {
                    let at = now();
                    // The words searched: a later search draws the rows again.
                    let q = text.get_untracked();
                    match r {
                        Results::Found(found) => found.hits.iter().map(|hit| hit_row(hit, &q, at, resuming, said)).collect_view(),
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
    /// Something is under way (a search, or one to come while the bridge
    /// indexes): a spinner leads.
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
        Results::Found(found) if found.indexing && found.hits.is_empty() => {
            ("Indexing… nothing matches yet.".to_owned(), true, false)
        }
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
fn search(typed: String, results: RwSignal<Results>, current: Rc<dyn Fn() -> bool>) {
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
    ask(q, results, current);
}

/// Asks the bridge for `q` into `results` while `current` says this search
/// is still the newest. While the answer says the bridge is indexing, asks
/// again after [`RECHECK_MS`], leaving the hits shown in the meantime; it
/// stops once the search is not the newest or the view is gone.
fn ask(q: SearchText, results: RwSignal<Results>, current: Rc<dyn Fn() -> bool>) {
    spawn_local(async move {
        let query = HistoryQuery {
            q: q.clone(),
            kind: None,
            limit: Some(LIMIT),
        };
        let answer = mount::api().history(query).await;
        if !current() {
            return;
        }
        let shown = match answer {
            Ok(hits) => Results::Found(hits),
            Err(error) => Results::Failed(failure(&error)),
        };
        let again = recheck(&shown);
        // `Some` back: the view is gone.
        if results.try_set(shown).is_none() && again {
            set_timeout(
                move || {
                    if current() {
                        ask(q, results, current);
                    }
                },
                core::time::Duration::from_millis(RECHECK_MS),
            );
        }
    });
}

/// Whether to search the same words again after `results`: the bridge
/// answered while it was still indexing, so more may match later.
const fn recheck(results: &Results) -> bool {
    matches!(results, Results::Found(found) if found.indexing)
}

/// What to say for a search that failed with `error`. The bridge has no
/// search route (404) while its history is turned off.
fn failure(error: &ApiError) -> String {
    match error {
        ApiError::Status { status: 404 } => "Search is turned off on the bridge.".to_owned(),
        error => format!("Couldn't search: {error}"),
    }
}

/// Resumes `session`, unless a resume is out (`resuming`, the session it
/// is for, until its agent is open), saying why it opened no agent in
/// `said`. Both are the search's, so the answer lands however often the
/// hits are drawn again meanwhile.
fn resume(
    session: SessionRef,
    resuming: RwSignal<Option<SessionRef>>,
    said: RwSignal<Option<(SessionRef, Said)>>,
) {
    if resuming.with_untracked(Option::is_some) {
        return;
    }
    resuming.set(Some(session.clone()));
    said.set(None);
    spawn_local(async move {
        let shown = resume::run(session.clone()).await;
        let _ = resuming.try_set(None);
        let _ = said.try_set(shown.map(|shown| (session, shown)));
    });
}

/// What the last resume said, if it was for `session`: shown under its hit.
fn said_for(said: Option<&(SessionRef, Said)>, session: &SessionRef) -> Option<Said> {
    said.filter(|(of, _)| of == session)
        .map(|(_, said)| said.clone())
}

/// What the last resume said, if no hit in `results` is for its session:
/// shown above the hits, so it is not lost when the hits change.
fn unplaced(said: Option<&(SessionRef, Said)>, results: &Results) -> Option<Said> {
    let (of, said) = said?;
    let placed = matches!(results, Results::Found(found)
        if found.hits.iter().any(|hit| hit.session == *of));
    (!placed).then(|| said.clone())
}

/// One hit: a link to its session, opened at its latest message with the
/// find in it holding `q` (the words searched), and Resume.
fn hit_row(
    hit: &HistoryHit,
    q: &str,
    at: Timestamp,
    resuming: RwSignal<Option<SessionRef>>,
    said: RwSignal<Option<(SessionRef, Said)>>,
) -> impl IntoView + use<> {
    let href = AppRoute::HistorySession {
        session: hit.session.clone(),
        at: None,
        q: q.trim().to_owned(),
    }
    .href();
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
            {resume_button(hit.session.clone(), resuming, said)}
        </li>
    }
}

/// A hit's Resume, and what the last resume said if it was for this
/// session. One resume at a time: `resuming` and `said` are the search's.
fn resume_button(
    session: SessionRef,
    resuming: RwSignal<Option<SessionRef>>,
    said: RwSignal<Option<(SessionRef, Said)>>,
) -> impl IntoView + use<> {
    let mine = {
        let session = session.clone();
        move || resuming.with(|r| r.as_ref() == Some(&session))
    };
    let note = {
        let session = session.clone();
        move || {
            said.with(|said| said_for(said.as_ref(), &session))
                .map(resume_note)
        }
    };
    let on_click = move |_| resume(session.clone(), resuming, said);
    view! {
        <button
            type="button"
            class="button button-secondary button-small"
            disabled=move || resuming.with(Option::is_some)
            on:click=on_click
        >
            {move || if mine() { "Resuming…" } else { "Resume" }}
        </button>
        {note}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str) -> HistoryHit {
        serde_json::from_str(&format!(
            r#"{{"session":{{"kind":"claude","id":"{id}"}},"project":"p","updated":1,
                "snippet":"x","cursor":3,"turn":1}}"#
        ))
        .unwrap()
    }

    fn found(hits: usize, indexing: bool) -> Results {
        Results::Found(HistoryHits {
            hits: vec![hit("s1"); hits],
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
        assert_eq!(
            said(&found(2, true)),
            Some(("Indexing… older sessions may be missing.".to_owned(), true))
        );
        assert_eq!(
            said(&found(0, true)),
            Some(("Indexing… nothing matches yet.".to_owned(), true))
        );
        assert!(note(&Results::Failed("no".to_owned())).is_some_and(|n| n.failed));
        assert!(note(&Results::Searching).is_some_and(|n| n.busy));
    }

    #[test]
    fn the_same_words_are_searched_again_while_the_bridge_indexes() {
        assert!(recheck(&found(2, true)));
        assert!(recheck(&found(0, true)));
        assert!(!recheck(&found(2, false)), "the index is complete");
        assert!(!recheck(&Results::Failed("no".to_owned())));
        assert!(!recheck(&Results::Searching));
        assert!(!recheck(&Results::Idle));
    }

    #[test]
    fn a_bridge_without_search_says_it_is_turned_off() {
        assert_eq!(
            failure(&ApiError::Status { status: 404 }),
            "Search is turned off on the bridge."
        );
        assert_eq!(
            failure(&ApiError::Status { status: 500 }),
            "Couldn't search: bridge answered HTTP 500"
        );
    }

    #[test]
    fn a_resume_outcome_outlives_the_rows() {
        let s1 = hit("s1").session;
        let s2 = hit("s2").session;
        let said = (s1.clone(), Said::new("already open".to_owned()));
        assert_eq!(
            said_for(Some(&said), &s1),
            Some(said.1.clone()),
            "under its hit"
        );
        assert_eq!(said_for(Some(&said), &s2), None, "not under another");
        assert_eq!(said_for(None, &s1), None);
        // Its hit is in the new answer: said there, not above.
        assert_eq!(unplaced(Some(&said), &found(1, false)), None);
        // Gone from the hits, or while a search is out: said above them.
        let other = Results::Found(HistoryHits {
            hits: vec![hit("s2")],
            indexing: false,
        });
        assert_eq!(unplaced(Some(&said), &other), Some(said.1.clone()));
        assert_eq!(unplaced(Some(&said), &Results::Searching), Some(said.1));
        assert_eq!(unplaced(None, &Results::Searching), None);
    }
}
