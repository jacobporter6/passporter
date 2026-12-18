//! Find in a chat: a bar that finds words in the thread on screen (a live
//! agent's or a past session's) and steps through the messages holding
//! them, newest first, revealing each.
//!
//! - this module (the app): [`Finder`], what the thread body
//!   ([`ThreadBody`](crate::agent::thread::ThreadBody)) and the bar share;
//!   [`find_bar`], which mounts the bar where the page puts it and lets it
//!   step ([`Ask::Reveal`], answered by [`reveal`]); [`FindButton`].
//! - [`bar`] (the extras module, [`Surface::Find`]): the box, "n of m"
//!   and the steps. It asks the bridge which items match, then the page
//!   to reveal one, then marks the words in it ([`mark`]).
//!
//! The bridge finds, not the app: the app may not hold what it shows (a
//! past session opened part way pages as the user scrolls), and the
//! extras module, which draws the bar, does not hold the thread at all.
//! The bridge reads the thread it pages ([`protocol::find`]) and answers
//! the matching cursors; the page reveals a cursor by loading what it
//! lacks, widening its window and opening the item's turn, as it does for
//! the item a view opens at.
//!
//! Thread text is untrusted (design §8): the words are marked with the CSS
//! Custom Highlight API over ranges of the row's text, never by changing
//! its HTML.

pub mod bar;
pub mod mark;

use core::cell::Cell;

use js_sys::{Function, Promise};
use leptos::prelude::*;
use protocol::{SessionRef, ThreadCursor};
use wasm_bindgen::JsValue;

use crate::api::ThreadOf;
use crate::extras::Surface;
use crate::extras::page::Extra;
use crate::history::SEARCH_ICON;
use crate::ui::icons::Icon;

thread_local! {
    /// The finder of the bar on screen, if one is.
    static OPEN: Cell<Option<Finder>> = const { Cell::new(None) };
}

/// What the find bar and the thread body share: the item the bar stepped
/// to, and the answer to the step.
#[derive(Debug, Clone, Copy)]
pub struct Finder {
    at: RwSignal<Option<ThreadCursor>>,
    /// Resolves the promise of the step that waits to be revealed.
    settle: StoredValue<Option<Function>, LocalStorage>,
    /// The host holds all of the thread it is going to hold (nothing is
    /// loading): a step to an item it does not hold finds nothing. Set by
    /// the host.
    pub complete: RwSignal<bool>,
}

impl Finder {
    /// No step yet; the host's thread complete until it says otherwise.
    #[must_use]
    pub fn new() -> Self {
        Self {
            at: RwSignal::new(None),
            settle: StoredValue::new_local(None),
            complete: RwSignal::new(true),
        }
    }

    /// The item stepped to, while the bar is open (tracked).
    #[must_use]
    pub fn at(self) -> Option<ThreadCursor> {
        self.at.get()
    }

    /// Whether a step waits to be revealed.
    #[must_use]
    pub fn waiting(self) -> bool {
        self.settle.try_with_value(Option::is_some).unwrap_or(false)
    }

    /// Answers the step that waits: `revealed` once its row is shown and
    /// scrolled to, false when the thread does not hold it.
    pub fn settle(self, revealed: bool) {
        if let Some(resolve) = self.settle.try_update_value(Option::take).flatten() {
            let _ = resolve.call1(&JsValue::NULL, &revealed.into());
        }
    }

    /// Steps to `cursor`: a promise of whether its row was revealed. An
    /// earlier step still waiting is answered false.
    fn step(self, cursor: ThreadCursor) -> Promise {
        self.settle(false);
        let promise = Promise::new(&mut |resolve, _| {
            self.settle.set_value(Some(resolve));
        });
        self.at.set(Some(cursor));
        promise
    }

    /// No step: the bar closed.
    fn clear(self) {
        self.settle(false);
        let _ = self.at.try_set(None);
    }
}

impl Default for Finder {
    fn default() -> Self {
        Self::new()
    }
}

/// The page's answer to [`Ask::Reveal`](crate::extras::Ask::Reveal) for
/// `cursor` (its number as text): a promise of whether the open bar's
/// thread revealed it.
#[must_use]
pub fn reveal(cursor: &str) -> JsValue {
    match (OPEN.get(), cursor.parse()) {
        (Some(finder), Ok(n)) => finder.step(ThreadCursor(n)).into(),
        _ => Promise::resolve(&JsValue::FALSE).into(),
    }
}

/// The find bar for `of`'s thread, opened with the words `q` (a search
/// hit's, or none), which the page shows through `finder`. Its close
/// button sets `open` false.
pub fn find_bar(
    of: &ThreadOf,
    q: &str,
    finder: Finder,
    open: RwSignal<bool>,
) -> impl IntoView + use<> {
    OPEN.set(Some(finder));
    on_cleanup(move || {
        if OPEN.get().is_some_and(|f| f.at == finder.at) {
            OPEN.set(None);
        }
        finder.clear();
    });
    view! {
        <div class="find-dock">
            <Extra surface=Surface::Find feed=feed(of, q) on_close=Callback::new(move |()| open.set(false)) />
        </div>
    }
}

/// The bar's feed: whose thread (`agent/<id>`, or a past session's
/// `<kind>/<id>`), then the words to open with, a line each.
fn feed(of: &ThreadOf, q: &str) -> String {
    match of {
        ThreadOf::Agent(id) => format!("agent/{id}\n{q}"),
        ThreadOf::Session(session) => format!("{}\n{q}", session.path_segment()),
    }
}

/// Whose thread and which words a [`feed`] names; `None` for one this
/// build cannot read.
fn feed_of(feed: &str) -> Option<(ThreadOf, String)> {
    let (of, q) = feed.split_once('\n')?;
    let of = match of.split_once('/')? {
        ("agent", id) => ThreadOf::Agent(id.parse().ok()?),
        (kind, id) => ThreadOf::Session(SessionRef::from_segments(kind, id).ok()?),
    };
    Some((of, q.to_owned()))
}

/// The magnifier that opens and closes the find bar (`open`).
#[component]
pub fn FindButton(open: RwSignal<bool>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="icon-button find-button"
            aria-label="Find in this chat"
            aria-pressed=move || open.get().to_string()
            on:click=move |_| open.update(|o| *o = !*o)
        >
            <Icon paths=SEARCH_ICON />
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_feed_names_the_thread_and_the_words() {
        let agent = ThreadOf::Agent("w1:p2~9ca09978-ef89".parse().unwrap());
        let session = ThreadOf::Session(SessionRef::from_segments("codex", "s:1").unwrap());
        for (of, q) in [(agent, ""), (session, "zeppelin dock/x\ny")] {
            assert_eq!(feed_of(&feed(&of, q)), Some((of, q.to_owned())));
        }
        for bad in [
            "",
            "agent/w1:p2",
            "agent/a b\nx",
            "pi/s1\nx",
            "claude/..\nx",
        ] {
            assert_eq!(feed_of(bad), None, "{bad:?}");
        }
    }
}
