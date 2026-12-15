//! Past agent sessions: searching them and reading one.
//!
//! - this module: the search page at `/history?q=`, which hosts the
//!   search view, and the triage dock's button that opens it.
//! - [`search`]: the search box and its hits, drawn by the extras module
//!   ([`crate::extras`]; [`Surface::History`]). Its feed is the query the
//!   page opened with; it reports what the user searched for
//!   ([`crate::extras::Ask::Searched`]) so the URL keeps it for Back.
//! - [`view`](mod@view): one past session, read-only, at
//!   `/history/:kind/:id#c:cursor`, in the app itself.
//! - [`resume`]: starting a past session again, from that view or a hit:
//!   the request, its retries and what each answer means (host-tested).
//!
//! Snippets and threads are agent output, untrusted (design §8): a
//! snippet is split by its marks into plain text spans ([`spans`]), never
//! read as Markdown or HTML.

pub mod resume;
pub mod search;
pub mod view;

use leptos::prelude::*;
use protocol::Timestamp;

use self::resume::Said;
use crate::extras::Surface;
use crate::extras::page::Extra;
use crate::nav::use_nav;
use crate::routes::AppRoute;
use crate::ui::PageHeader;
use crate::ui::format::time_in_state;
use crate::ui::icons::{Icon, Paths};

/// A magnifier: past sessions' search.
pub const SEARCH_ICON: Paths = &[
    "M10.5 4a6.5 6.5 0 1 1 0 13 6.5 6.5 0 0 1 0-13z",
    "M15.5 15.5L20 20",
];

/// The search screen, at `/history?q=`.
#[component]
pub fn HistoryPage() -> impl IntoView {
    // The query it opened with; the view keeps what is typed after.
    let q = use_nav().route().with_untracked(|route| match route {
        Some(AppRoute::History { q }) => q.clone(),
        _ => String::new(),
    });
    view! {
        <section class="page page-history">
            <PageHeader title="Past sessions" back=AppRoute::Triage />
            <Extra surface=Surface::History feed=q />
        </section>
    }
}

/// The triage dock's way into the search, beside "New agent".
#[component]
pub fn HistoryButton(shown: Signal<bool>) -> impl IntoView {
    view! {
        <a
            class="history-button"
            href=AppRoute::History { q: String::new() }.href()
            hidden=move || !shown.get()
            aria-label="Search past sessions"
        >
            <Icon paths=SEARCH_ICON />
        </a>
    }
}

/// What a Resume that opened no agent said, with a link to the agent that
/// has the session when it is already open.
fn resume_note(said: Said) -> impl IntoView {
    let link = said
        .agent
        .map(|id| view! { " " <a href=AppRoute::Agent(id).href()>"Open it"</a> });
    view! {
        <p class="history-note history-failed" role="alert">
            {said.text}
            {link}
        </p>
    }
}

/// A run of a snippet's text: matched (`marked`) or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// The text, shown as text.
    pub text: String,
    /// Whether it is part of the match.
    pub marked: bool,
}

/// `snippet` split by `marks`, `[start, end)` ranges in characters: the
/// unmarked and marked runs in order, none empty. The bridge sends marks
/// in order; one reaching back into an earlier one, or past the end, is
/// clipped, and what is left of an empty or backwards one is dropped.
#[must_use]
pub fn spans(snippet: &str, marks: &[[u32; 2]]) -> Vec<Span> {
    let chars: Vec<char> = snippet.chars().collect();
    let len = chars.len();
    let at = |n: u32| usize::try_from(n).map_or(len, |n| n.min(len));
    let mut out = Vec::new();
    let mut push = |from: usize, to: usize, marked: bool| {
        if from < to {
            out.push(Span {
                text: chars[from..to].iter().collect(),
                marked,
            });
        }
    };
    let mut done = 0;
    for [start, end] in marks {
        let (start, end) = (at(*start).max(done), at(*end));
        if start >= end {
            continue;
        }
        push(done, start, false);
        push(start, end, true);
        done = end;
    }
    push(done, len, false);
    out
}

/// How long ago `at` was, for a hit: "now" or "4m ago".
#[must_use]
pub fn ago(at: Timestamp, now: Timestamp) -> String {
    match time_in_state(at, now) {
        just if just == "now" => just,
        span => format!("{span} ago"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(spans: &[Span]) -> String {
        spans
            .iter()
            .map(|s| {
                if s.marked {
                    format!("[{}]", s.text)
                } else {
                    s.text.clone()
                }
            })
            .collect()
    }

    #[test]
    fn marks_split_the_snippet_into_spans() {
        assert_eq!(shown(&spans("a flaky test", &[[2, 7]])), "a [flaky] test");
        assert_eq!(shown(&spans("flaky", &[[0, 5]])), "[flaky]");
        assert_eq!(
            shown(&spans("one two three", &[[0, 3], [8, 13]])),
            "[one] two [three]"
        );
        assert_eq!(
            shown(&spans("one two three", &[[8, 13], [0, 3]])),
            "one two [three]",
            "out of order: the later one is dropped"
        );
        assert_eq!(shown(&spans("plain", &[])), "plain");
        assert_eq!(spans("", &[[0, 3]]), Vec::new());
        assert!(
            spans("ab", &[[0, 1], [1, 2]])
                .iter()
                .all(|s| !s.text.is_empty())
        );
    }

    #[test]
    fn marks_count_characters_not_bytes() {
        assert_eq!(
            shown(&spans("über café", &[[0, 4], [5, 9]])),
            "[über] [café]"
        );
    }

    #[test]
    fn bad_marks_are_clamped_or_dropped() {
        assert_eq!(shown(&spans("abc", &[[1, 99]])), "a[bc]", "past the end");
        assert_eq!(shown(&spans("abc", &[[7, 9]])), "abc", "wholly past it");
        assert_eq!(shown(&spans("abc", &[[2, 1]])), "abc", "backwards");
        assert_eq!(shown(&spans("abc", &[[1, 1]])), "abc", "empty");
        assert_eq!(
            shown(&spans("abcdef", &[[0, 3], [2, 5]])),
            "[abc][de]f",
            "overlapping"
        );
        assert_eq!(
            shown(&spans("abc", &[[0, u32::MAX]])),
            "[abc]",
            "a huge end"
        );
    }

    #[test]
    fn markup_in_a_snippet_stays_text() {
        let s = spans("<b>x</b> **y**", &[[3, 4]]);
        assert_eq!(s[0].text, "<b>");
        assert_eq!(
            s[1],
            Span {
                text: "x".to_owned(),
                marked: true
            }
        );
    }

    #[test]
    fn hits_say_how_long_ago() {
        let t = Timestamp::from_unix_millis;
        assert_eq!(ago(t(0), t(1_000)), "now");
        assert_eq!(ago(t(0), t(240_000)), "4m ago");
    }
}
