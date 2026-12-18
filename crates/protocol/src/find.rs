//! Finding words in one thread: `GET /v1/agents/{id}/thread/find?q=` (a
//! live agent's) and `GET /v1/history/{kind}/{id}/find?q=` (a past
//! session's) answer the [`ThreadMatches`] for a [`FindQuery`], and
//! [`FindWords`] is how both the bridge and the app match: the bridge to
//! pick the items, the app to mark the words in the item it shows.
//!
//! Only what the user and the agent wrote is searched (user and assistant
//! messages), as in the search of past sessions. Every word of the query
//! must be in the message, in any order, case ignored, each at the start
//! of a word (`deploy` finds *deployment*, not *redeploy*). Words are
//! literal text, never query syntax.

use core::ops::Range;

use serde::{Deserialize, Serialize};

use crate::history::SearchText;
use crate::thread::{ThreadContent, ThreadCursor};

/// Most cursors one [`ThreadMatches`] lists: the newest matches.
pub const MAX_THREAD_MATCHES: usize = 500;

/// The query string of both find routes. Inbound: strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FindQuery {
    /// The words to find.
    pub q: SearchText,
}

/// The items of one thread that match a [`FindQuery`], as the bridge
/// numbers them now. Outbound: tolerant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadMatches {
    /// The matching items, oldest first: the newest
    /// [`MAX_THREAD_MATCHES`] at most.
    #[serde(default)]
    pub cursors: Vec<ThreadCursor>,
    /// Older items match too, beyond [`Self::cursors`].
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub more: bool,
}

/// The words to find, folded to lower case. Words with no letter or digit
/// are left out: they would match almost anywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindWords(Vec<Vec<char>>);

impl FindWords {
    /// The words of `text`, split on whitespace.
    #[must_use]
    pub fn new(text: &str) -> Self {
        Self(
            text.split_whitespace()
                .filter(|word| word.chars().any(char::is_alphanumeric))
                .map(|word| word.chars().flat_map(char::to_lowercase).collect())
                .collect(),
        )
    }

    /// Whether there is nothing to find.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `text` holds every word, each at the start of a word.
    #[must_use]
    pub fn matches(&self, text: &str) -> bool {
        !self.is_empty()
            && self
                .0
                .iter()
                .all(|word| starts(text).any(|at| match_at(text, at, word).is_some()))
    }

    /// Whether `content` is a message (the user's or the agent's) that
    /// [`matches`](Self::matches).
    #[must_use]
    pub fn matches_item(&self, content: &ThreadContent) -> bool {
        match content {
            ThreadContent::User { text } | ThreadContent::Assistant { text } => self.matches(text),
            _ => false,
        }
    }

    /// Where any of the words is in `text`, each at the start of a word:
    /// byte ranges, in order, none overlapping.
    #[must_use]
    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut found: Vec<Range<usize>> = Vec::new();
        for at in starts(text) {
            let end = self
                .0
                .iter()
                .filter_map(|word| match_at(text, at, word))
                .max();
            match (end, found.last_mut()) {
                (Some(end), Some(last)) if at < last.end => last.end = last.end.max(end),
                (Some(end), _) => found.push(at..end),
                (None, _) => {}
            }
        }
        found
    }
}

/// The byte offsets in `text` where a word may start: the start, and
/// every character after one that is not a letter or digit, or that is
/// not one itself (a word may start with punctuation, like `.env`).
fn starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut before = None::<char>;
    text.char_indices().filter_map(move |(at, c)| {
        let start = before.is_none_or(|b| !b.is_alphanumeric()) || !c.is_alphanumeric();
        before = Some(c);
        start.then_some(at)
    })
}

/// Where `word` (folded) ends in `text` if it starts at byte `at`, case
/// ignored.
fn match_at(text: &str, at: usize, word: &[char]) -> Option<usize> {
    let mut want = word.iter();
    let mut end = at;
    for c in text.get(at..)?.chars() {
        if want.as_slice().is_empty() {
            break;
        }
        for folded in c.to_lowercase() {
            if want.next() != Some(&folded) {
                return None;
            }
        }
        end += c.len_utf8();
    }
    want.as_slice().is_empty().then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found<'a>(q: &str, text: &'a str) -> Vec<&'a str> {
        FindWords::new(q)
            .ranges(text)
            .into_iter()
            .map(|r| &text[r])
            .collect()
    }

    #[test]
    fn every_word_must_be_there_in_any_order() {
        let words = FindWords::new("Flaky  test");
        assert!(words.matches("the test is flaky"));
        assert!(words.matches("FLAKY Tests"), "case and prefixes");
        assert!(!words.matches("the flaky one"));
        assert!(!FindWords::new("").matches("anything"));
        assert!(
            !FindWords::new(" - * ").matches("a - b * c"),
            "no word left"
        );
        assert!(FindWords::new("- deploy").matches("deploy"));
    }

    #[test]
    fn words_match_at_the_start_of_a_word() {
        assert_eq!(found("deploy", "redeploy deployment"), ["deploy"]);
        assert_eq!(found("rs", "main.rs and rsync"), ["rs", "rs"]);
        assert_eq!(found(".env", "read the .env file"), [".env"]);
        assert_eq!(found("c++", "use C++ here"), ["C++"]);
        assert_eq!(found("ü", "Über über"), ["Ü", "ü"]);
    }

    #[test]
    fn ranges_are_in_order_and_never_overlap() {
        assert_eq!(found("test tes", "a test"), ["test"]);
        assert_eq!(found("b a", "a b a"), ["a", "b", "a"]);
        assert_eq!(found("ab abc", "abcd"), ["abc"]);
        assert_eq!(found("x", ""), Vec::<&str>::new());
    }

    #[test]
    fn a_word_whose_case_folds_longer_still_matches() {
        // 'İ' folds to "i̇" (two chars): the word must take both.
        assert!(FindWords::new("i̇stanbul").matches("İstanbul"));
        assert!(!FindWords::new("i").matches("İ"), "half a folded char");
    }

    #[test]
    fn only_messages_are_searched() {
        let words = FindWords::new("cargo");
        assert!(words.matches_item(&ThreadContent::User {
            text: "run cargo".into()
        }));
        assert!(words.matches_item(&ThreadContent::Assistant {
            text: "Cargo ran".into()
        }));
        assert!(!words.matches_item(&ThreadContent::Aside {
            label: "cargo".into(),
            text: "cargo".into(),
        }));
    }

    #[test]
    fn queries_are_strict() {
        let parsed: FindQuery = serde_json::from_str(r#"{"q":" zeppelin "}"#).unwrap();
        assert_eq!(parsed.q.as_str(), "zeppelin");
        for bad in [r#"{"q":""}"#, "{}", r#"{"q":"x","limit":3}"#] {
            assert!(serde_json::from_str::<FindQuery>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn matches_tolerate_what_this_app_predates() {
        let parsed: ThreadMatches =
            serde_json::from_str(r#"{"cursors":[3,9],"epoch":"e","score":[1]}"#).unwrap();
        assert_eq!(parsed.cursors, [ThreadCursor(3), ThreadCursor(9)]);
        assert!(!parsed.more);
        assert_eq!(
            serde_json::from_str::<ThreadMatches>("{}").unwrap(),
            ThreadMatches::default()
        );
    }
}
