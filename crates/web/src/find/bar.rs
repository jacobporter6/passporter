//! The find bar, drawn by the extras module ([`crate::extras::mount`]) where
//! the page puts it ([`super::find_bar`]): a box, "n of m", older and
//! newer, and close. A pause in typing asks the bridge which items of the
//! thread hold the words ([`DEBOUNCE_MS`]); opened with words (a search
//! hit's), it asks at once but stays where the page is until a step.
//! Steps go newest first: the first goes to the newest match, "older" (or
//! Enter) further back, "newer" forward, both wrapping. Each step asks the
//! page to reveal the item ([`Ask::Reveal`]), then marks the words in it
//! ([`super::mark`]); a step the page cannot show (the thread changed
//! since) finds again.

use core::cell::Cell;
use std::rc::Rc;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{FindQuery, FindWords, SearchText, ThreadCursor, ThreadMatches};
use wasm_bindgen::JsValue;
use web_sys::HtmlElement;

use super::{feed_of, mark};
use crate::api::{ApiError, ThreadOf};
use crate::extras::mount::{self, Mounted};
use crate::extras::{Ask, Surface};
use crate::ui::icons::{self, Icon, Paths};

/// How long typing must pause before it finds.
const DEBOUNCE_MS: u64 = 300;

/// Draws the bar in `root` for its feed ([`super::feed`]). Later feeds are
/// not used.
pub fn mount(root: HtmlElement, feed: &str) -> Mounted {
    let chat = feed_of(feed);
    Mounted::new(
        root,
        move || chat.map(|(of, q)| view! { <Bar of=of q=q /> }).into_any(),
        |_| false,
    )
}

/// Where the find is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// Nothing to find.
    Idle,
    /// The request is out.
    Finding,
    /// The bridge answered for `words`; the match stepped to is `at`, an
    /// index into the cursors.
    Matches {
        words: FindWords,
        matches: ThreadMatches,
        at: Option<usize>,
    },
    /// The words can't be searched for, or the request failed.
    Failed(String),
}

/// The newest find, step or keystroke: an older one's answer arriving
/// late is dropped.
#[derive(Debug, Clone, Default)]
struct Latest(Rc<Cell<u32>>);

impl Latest {
    /// A new turn: what an earlier one started is no longer current.
    fn next(&self) -> impl Fn() -> bool + 'static {
        let id = self.0.get().wrapping_add(1);
        self.0.set(id);
        let latest = self.0.clone();
        move || latest.get() == id
    }
}

#[component]
fn Bar(of: ThreadOf, q: String) -> impl IntoView {
    let text = RwSignal::new(q.clone());
    let found = RwSignal::new(Found::Idle);
    let (finds, steps, typing) = (Latest::default(), Latest::default(), Latest::default());

    let run = {
        let steps = steps.clone();
        move |typed: String| {
            // A step still out is for the old matches.
            let _ = steps.next();
            mark::clear();
            find(of.clone(), typed, found, finds.next());
        }
    };
    let opened_by_hand = q.trim().is_empty();
    if !opened_by_hand {
        run(q);
    }
    let on_input = {
        let run = run.clone();
        move |ev| {
            let typed = event_target_value(&ev);
            text.set(typed.clone());
            let current = typing.next();
            let run = run.clone();
            set_timeout(
                move || {
                    if current() {
                        run(typed);
                    }
                },
                core::time::Duration::from_millis(DEBOUNCE_MS),
            );
        }
    };
    let go = move |older: bool| {
        let stepped = found.try_update(|found| match found {
            Found::Matches { words, matches, at } => {
                let i = step(*at, matches.cursors.len(), older)?;
                *at = Some(i);
                Some((matches.cursors[i], words.clone()))
            }
            _ => None,
        });
        let Some((cursor, words)) = stepped.flatten() else {
            return;
        };
        let current = steps.next();
        let run = run.clone();
        spawn_local(async move {
            let shown = reveal(cursor).await;
            if !current() {
                return;
            }
            if shown {
                mark::show(&words);
            } else {
                // The thread changed since: find again.
                run(text.get_untracked());
            }
        });
    };
    let none = move || {
        !found.with(|f| matches!(f, Found::Matches { matches, .. } if !matches.cursors.is_empty()))
    };
    on_cleanup(mark::clear);
    let (submit, older) = (go.clone(), go.clone());

    view! {
        <form
            class="find-bar"
            role="search"
            on:submit=move |ev| {
                ev.prevent_default();
                submit(true);
            }
        >
            <input
                type="search"
                class="field find-input"
                placeholder="Find in this chat"
                aria-label="Find in this chat"
                autocomplete="off"
                enterkeyhint="search"
                autofocus=opened_by_hand
                prop:value=move || text.get()
                on:input=on_input
            />
            <span
                class="find-count"
                class:find-failed=move || found.with(|f| matches!(f, Found::Failed(_)))
                role="status"
            >
                {move || found.with(count)}
            </span>
            {step_button("Older match", icons::CHEVRON_UP, none, older, true)}
            {step_button("Newer match", icons::CHEVRON_DOWN, none, go, false)}
            <button type="button" class="icon-button" aria-label="Close find" on:click=|_| mount::close(Surface::Find)>
                <Icon paths=icons::CLOSE />
            </button>
        </form>
    }
}

/// The button, called `label`, that steps `older` (or newer) through `go`,
/// disabled while there is `none` to step to.
fn step_button(
    label: &'static str,
    icon: Paths,
    none: impl Fn() -> bool + Send + Sync + 'static,
    go: impl Fn(bool) + 'static,
    older: bool,
) -> impl IntoView {
    view! {
        <button type="button" class="icon-button" aria-label=label disabled=none on:click=move |_| go(older)>
            <Icon paths=icon />
        </button>
    }
}

/// Asks the bridge for the items of `of`'s thread holding `typed`, into
/// `found` while `current` says this is still the newest find.
fn find(of: ThreadOf, typed: String, found: RwSignal<Found>, current: impl Fn() -> bool + 'static) {
    if typed.trim().is_empty() {
        found.set(Found::Idle);
        return;
    }
    let q = match SearchText::new(typed) {
        Ok(q) => q,
        Err(why) => {
            found.set(Found::Failed(format!("Can't find that: {why}")));
            return;
        }
    };
    found.set(Found::Finding);
    spawn_local(async move {
        let words = FindWords::new(q.as_str());
        let answer = mount::api().find(of, FindQuery { q }).await;
        if current() {
            let _ = found.try_set(match answer {
                Ok(matches) => Found::Matches {
                    words,
                    matches,
                    at: None,
                },
                Err(error) => Found::Failed(failure(&error)),
            });
        }
    });
}

/// Has the page reveal the item at `cursor`: whether it did.
async fn reveal(cursor: ThreadCursor) -> bool {
    let at = JsValue::from_str(&cursor.0.to_string());
    mount::ask_later(Ask::Reveal, &at, &JsValue::UNDEFINED)
        .await
        .is_ok_and(|shown| shown.as_bool() == Some(true))
}

/// What to say for a find that failed with `error`.
fn failure(error: &ApiError) -> String {
    match error {
        ApiError::Status { status: 404 } => "Find is not available here.".to_owned(),
        error => format!("Couldn't find: {error}"),
    }
}

/// The match a step goes to from `at` among `len` (oldest first), going
/// `older` or newer: the newest first, wrapping at either end. `None`
/// without matches.
const fn step(at: Option<usize>, len: usize, older: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match at {
        None => len - 1,
        Some(i) if older => {
            if i == 0 {
                len - 1
            } else {
                i - 1
            }
        }
        Some(i) => (i + 1) % len,
    })
}

/// What the bar says of `found`: "3 of 12" once stepped, counted newest
/// first, or before that how many match.
fn count(found: &Found) -> String {
    let Found::Matches { matches, at, .. } = found else {
        return match found {
            Found::Finding => "…".to_owned(),
            Found::Failed(why) => why.clone(),
            _ => String::new(),
        };
    };
    let len = matches.cursors.len();
    let plus = if matches.more { "+" } else { "" };
    match (at, len) {
        (_, 0) => "No matches".to_owned(),
        (Some(i), _) => format!("{} of {len}{plus}", len - i),
        (None, 1) => "1 match".to_owned(),
        (None, _) => format!("{len}{plus} matches"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_start_at_the_newest_and_wrap() {
        assert_eq!(step(None, 0, true), None, "nothing to step to");
        assert_eq!(step(None, 3, true), Some(2), "the newest first");
        assert_eq!(step(None, 3, false), Some(2));
        assert_eq!(step(Some(2), 3, true), Some(1), "older");
        assert_eq!(step(Some(0), 3, true), Some(2), "past the oldest");
        assert_eq!(step(Some(1), 3, false), Some(2), "newer");
        assert_eq!(step(Some(2), 3, false), Some(0), "past the newest");
        assert_eq!(step(Some(0), 1, true), Some(0));
    }

    fn matches(n: u64, more: bool, at: Option<usize>) -> Found {
        Found::Matches {
            words: FindWords::new("x"),
            matches: ThreadMatches {
                cursors: (0..n).map(ThreadCursor).collect(),
                more,
            },
            at,
        }
    }

    #[test]
    fn the_count_goes_newest_first() {
        assert_eq!(count(&matches(12, false, None)), "12 matches");
        assert_eq!(count(&matches(1, false, None)), "1 match");
        assert_eq!(count(&matches(0, false, None)), "No matches");
        assert_eq!(
            count(&matches(12, false, Some(11))),
            "1 of 12",
            "the newest"
        );
        assert_eq!(count(&matches(12, false, Some(0))), "12 of 12");
        assert_eq!(count(&matches(500, true, Some(499))), "1 of 500+");
        assert_eq!(count(&matches(500, true, None)), "500+ matches");
        assert_eq!(count(&Found::Idle), "");
        assert_eq!(count(&Found::Failed("no".into())), "no");
    }

    #[test]
    fn a_thread_the_bridge_does_not_know_says_so() {
        assert_eq!(
            failure(&ApiError::Status { status: 404 }),
            "Find is not available here."
        );
    }
}
