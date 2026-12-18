//! Finding words in one thread: `GET /v1/agents/{id}/thread/find?q=` (a
//! live agent's) and `GET /v1/history/{kind}/{id}/find?q=` (a past
//! session's) answer the [`ThreadMatches`] for a [`FindQuery`], and
//! [`FindWords`] is how both the bridge and the app match: the bridge to
//! pick the items, the app to mark the words in the item it shows.
//!
//! Only what the user and the agent wrote is searched (user and assistant
//! messages), as in the search of past sessions. Every word of the query
//! must be in the message, in any order, case ignored, each at the start
//! of a word (`deploy` finds *deployment*, not *redeploy*). Accents are
//! ignored as the history index's tokenizer ignores them (`unicode61
//! remove_diacritics 2`): `cafe` finds *café* and `café` finds *cafe*, so
//! a search hit's words always find its message ([`fold`]). Words are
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
                .map(|word| word.chars().flat_map(folded).collect())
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
/// and accents ignored ([`folded`]). The end is a byte offset in `text`
/// itself, so ranges mark the text as written.
fn match_at(text: &str, at: usize, word: &[char]) -> Option<usize> {
    let mut want = word.iter();
    let mut end = at;
    for c in text.get(at..)?.chars() {
        // Done, but for the accents on its last letter.
        if want.as_slice().is_empty() && folded(c).next().is_some() {
            break;
        }
        for folded in folded(c) {
            if want.next() != Some(&folded) {
                return None;
            }
        }
        end += c.len_utf8();
    }
    want.as_slice().is_empty().then_some(end)
}

/// `c` as matched: lower case, then without its accent ([`fold`]); a
/// combining accent on its own is dropped.
fn folded(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().filter_map(fold)
}

/// The letters of Latin-1 Supplement and Latin Extended-A
/// (U+00C0..=U+017F) that decompose to an ASCII letter and accents, as
/// that letter (`.`: kept as is).
const LATIN_1_A: &[u8; 192] = b"aaaaaa.ceeeeiiii.nooooo..uuuuy..aaaaaa.ceeeeiiii.nooooo..uuuuy.yaaaaaaccccccccdd..eeeeeeeeeegggggggghh..iiiiiiiii...jjkk.llllll....nnnnnn...oooooo..rrrrrrsssssssstttt..uuuuuuuuuuuuwwyyyzzzzzz.";
/// The same for Latin Extended Additional (U+1E00..=U+1EFF), which holds
/// Vietnamese.
const LATIN_ADDITIONAL: &[u8; 256] = b"aabbbbbbccddddddddddeeeeeeeeeeffgghhhhhhhhhhiiiikkkkkkllllllllmmmmmmnnnnnnnnoooooooopppprrrrrrrrssssssssssttttttttuuuuuuuuuuvvvvwwwwwwwwwwxxxxyyzzzzzzhtwy......aaaaaaaaaaaaaaaaaaaaaaaaeeeeeeeeeeeeeeeeiiiioooooooooooooooooooooooouuuuuuuuuuuuuuyyyyyyyy......";

/// `c` without its accent, as SQLite's `unicode61 remove_diacritics 2`
/// folds the Latin letters with one (`é` → `e`); `None` for a combining
/// accent (U+0300..=U+036F), which it drops. Other characters, letters
/// without a decomposition (`ø`, `ł`, `ß`) among them, are kept. Two
/// small tables, not Unicode's: the scripts the index folds that agents
/// and their users write in.
fn fold(c: char) -> Option<char> {
    let table = |table: &[u8], from: u32| {
        let at = usize::try_from(u32::from(c).checked_sub(from)?).ok()?;
        table
            .get(at)
            .filter(|b| **b != b'.')
            .map(|b| char::from(*b))
    };
    match u32::from(c) {
        0x300..=0x36F => None,
        0xC0..=0x17F => Some(table(LATIN_1_A, 0xC0).unwrap_or(c)),
        0x1E00..=0x1EFF => Some(table(LATIN_ADDITIONAL, 0x1E00).unwrap_or(c)),
        _ => Some(c),
    }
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
    fn accents_are_ignored_both_ways_as_the_index_ignores_them() {
        assert_eq!(found("cafe", "Le Café ouvre"), ["Café"]);
        assert_eq!(found("café", "the cafe opens"), ["cafe"]);
        assert_eq!(found("CAFÉ", "café"), ["café"]);
        // A combining accent (e + U+0301) is dropped, and marked with its
        // letter: the range is in the text as written.
        assert_eq!(found("cafe", "a cafe\u{301} b"), ["cafe\u{301}"]);
        assert_eq!(found("café", "cafe\u{301}s"), ["cafe\u{301}"]);
        assert_eq!(found("nguyen", "Nguyễn"), ["Nguyễn"]);
        assert_eq!(found("zurich", "Zürich"), ["Zürich"]);
        assert!(!FindWords::new("o").matches("ø"), "no decomposition: kept");
        assert!(FindWords::new("straße").matches("Straße"));
    }

    #[test]
    fn the_fold_tables_are_the_latin_decompositions() {
        let kept = |c| fold(c).expect("kept");
        assert_eq!(kept('À'), 'a');
        assert_eq!(kept('ÿ'), 'y');
        assert_eq!(kept('Ž'), 'z');
        assert_eq!(kept('ž'), 'z');
        assert_eq!(kept('ſ'), 'ſ', "the long s has no accent");
        assert_eq!(kept('Æ'), 'Æ');
        assert_eq!(kept('ḁ'), 'a');
        assert_eq!(kept('ỹ'), 'y');
        assert_eq!(kept('ẞ'), 'ẞ');
        assert_eq!(fold('\u{301}'), None);
        assert_eq!(kept('a'), 'a');
    }

    #[test]
    fn a_word_whose_case_folds_longer_still_matches() {
        // 'İ' folds to "i̇" (two chars): the word must take both.
        assert!(FindWords::new("i̇stanbul").matches("İstanbul"));
        assert!(
            FindWords::new("i").matches("İ"),
            "its dot above is an accent, dropped"
        );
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
