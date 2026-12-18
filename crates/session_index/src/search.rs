//! Full-text search over the indexed messages.

use std::path::PathBuf;

use protocol::{AgentKind, ThreadCursor, Timestamp, TurnIndex};
use rusqlite::Connection;
use transcripts::SessionId;

use crate::error::{Error, Result};
use crate::sync::{MARK_CLOSE, MARK_OPEN};
use crate::{int, timestamp};

/// Most characters of a [`Hit::snippet`].
pub(crate) const MAX_SNIPPET_CHARS: usize = 240;

/// Most tokens FTS5 puts in a snippet (its own cap is 64).
const SNIPPET_TOKENS: u8 = 32;

/// What marks a cut in a snippet.
const ELLIPSIS: char = '…';

/// One session that matched, at its best-matching message: one with the
/// words side by side, in order, when it has one, else the best by bm25,
/// then the newest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// The kind of agent that ran it.
    pub kind: AgentKind,
    /// Its session id.
    pub id: SessionId,
    /// The working directory it ran in, when known.
    pub cwd: Option<PathBuf>,
    /// When it started, when known.
    pub started: Option<Timestamp>,
    /// When its transcript was last written.
    pub updated: Timestamp,
    /// Text around the match: plain, untrusted text (design §8), at most
    /// 240 characters.
    pub snippet: String,
    /// The matched parts of [`snippet`](Self::snippet), as `[start, end)`
    /// ranges in characters.
    pub marks: Vec<[u32; 2]>,
    /// The matching message: the cursor a fresh reader of the transcript
    /// gives it.
    pub cursor: ThreadCursor,
    /// The turn it belongs to.
    pub turn: TurnIndex,
    /// How many more messages of the session matched.
    pub more: u32,
}

/// The matching sessions, one row each at its best message, at most `?4`:
/// `?1` is [`Query::all`], `?2` [`Query::phrase`] (null for one word),
/// `?3` a kind's herdr name or null.
///
/// Sessions rank in two tiers, then by recency: first those with a message
/// holding the words in order, side by side (the phrase), then those with
/// all the words somewhere in one message; within a tier, the most
/// recently written transcript first. One word is its own phrase, so a
/// one-word search ranks by recency alone. A session's hit is a phrase
/// match when it has one, then its best by bm25 (lower is better), then
/// its newest.
///
/// The phrase matches are looked up once, as a set (they are a subset of
/// `?1`'s), and only for two words or more.
const BEST: &str = "
WITH phrased AS MATERIALIZED (
    SELECT rowid AS item FROM items_fts WHERE items_fts MATCH ?2
),
matched AS MATERIALIZED (
    SELECT items.rowid AS item, items.session AS session, items.at AS at,
           items.cursor AS cursor, bm25(items_fts) AS score,
           (?2 IS NULL OR items.rowid IN (SELECT item FROM phrased)) AS phrase
    FROM items_fts
    JOIN items ON items.rowid = items_fts.rowid
    JOIN sessions ON sessions.rowid = items.session
    WHERE items_fts MATCH ?1 AND (?3 IS NULL OR sessions.kind = ?3)
),
ranked AS (
    SELECT item, session, phrase,
           row_number() OVER (PARTITION BY session ORDER BY phrase DESC, score, at DESC, cursor DESC) AS place,
           count(*) OVER (PARTITION BY session) AS matches
    FROM matched
)
SELECT s.kind, s.id, s.cwd, s.started, s.updated, i.rowid, i.cursor, i.turn, r.matches
FROM ranked r
JOIN items i ON i.rowid = r.item
JOIN sessions s ON s.rowid = r.session
WHERE r.place = 1
ORDER BY r.phrase DESC, s.updated DESC, s.rowid DESC
LIMIT ?4
";

/// The text around the matches in one message, matches between the mark
/// characters.
const SNIPPET: &str = "SELECT snippet(items_fts, 0, ?2, ?3, ?4, ?5) FROM items_fts WHERE items_fts MATCH ?1 AND rowid = ?6";

/// [`Index::search`](crate::Index::search).
pub(crate) fn search(
    conn: &Connection,
    text: &str,
    kind: Option<AgentKind>,
    limit: usize,
) -> Result<Vec<Hit>> {
    let kind = match kind {
        Some(kind) => match kind.herdr_name() {
            Some(name) => Some(name),
            None => return Ok(Vec::new()),
        },
        None => None,
    };
    let Some(query) = match_expression(text) else {
        return Ok(Vec::new());
    };
    if limit == 0 {
        return Ok(Vec::new());
    }
    let err = |e| Error::sqlite("searching", e);
    let mut best = conn.prepare_cached(BEST).map_err(err)?;
    let rows = best
        .query_map(
            (
                &query.all,
                &query.phrase,
                kind,
                int(u64::try_from(limit).unwrap_or(u64::MAX)),
            ),
            |row| {
                Ok((
                    Row {
                        kind: row.get(0)?,
                        id: row.get(1)?,
                        cwd: row.get(2)?,
                        started: row.get(3)?,
                        updated: row.get(4)?,
                        cursor: row.get(6)?,
                        turn: row.get(7)?,
                        matches: row.get(8)?,
                    },
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(err)?;
    let mut snippet = conn.prepare_cached(SNIPPET).map_err(err)?;
    let mut hits = Vec::with_capacity(rows.len());
    for (row, item) in rows {
        let raw: String = snippet
            .query_row(
                (
                    &query.all,
                    MARK_OPEN.to_string(),
                    MARK_CLOSE.to_string(),
                    ELLIPSIS.to_string(),
                    SNIPPET_TOKENS,
                    item,
                ),
                |r| r.get(0),
            )
            .map_err(err)?;
        if let Some(hit) = row.into_hit(&raw) {
            hits.push(hit);
        }
    }
    Ok(hits)
}

/// One row of [`BEST`], as stored.
struct Row {
    kind: String,
    id: String,
    cwd: Option<String>,
    started: Option<i64>,
    updated: i64,
    cursor: i64,
    turn: i64,
    matches: i64,
}

impl Row {
    /// The hit, with `snippet` converted; `None` for a row this build
    /// cannot have written (an unknown kind, an invalid id).
    fn into_hit(self, snippet: &str) -> Option<Hit> {
        let kind = AgentKind::from_herdr(Some(&self.kind));
        if kind == AgentKind::Unknown {
            return None;
        }
        let (snippet, marks) = marked(snippet);
        Some(Hit {
            kind,
            id: SessionId::new(self.id).ok()?,
            cwd: self.cwd.map(PathBuf::from),
            started: self.started.map(timestamp),
            updated: timestamp(self.updated),
            snippet,
            marks,
            cursor: ThreadCursor(u64::try_from(self.cursor).ok()?),
            turn: TurnIndex(u32::try_from(self.turn).ok()?),
            more: u32::try_from(self.matches.saturating_sub(1)).unwrap_or(u32::MAX),
        })
    }
}

/// The FTS5 queries for the user's words.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Query {
    /// Every word, in any order: what a message must hold to match.
    pub all: String,
    /// The words in order, side by side: a message holding them ranks its
    /// session first ([`BEST`]). `None` for one word, which every match
    /// holds.
    pub phrase: Option<String>,
}

/// The FTS5 queries for the user's `text`: every whitespace-separated word
/// as a quoted string (inner quotes doubled), the last as a prefix; all
/// required ([`Query::all`]), or all in order as one phrase
/// ([`Query::phrase`], for two words or more). Words with no letter or
/// digit are left out: the tokenizer would find nothing in them. `None`
/// when no word is left.
pub(crate) fn match_expression(text: &str) -> Option<Query> {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| word.replace([MARK_OPEN, MARK_CLOSE], ""))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .collect();
    let last = words.len().checked_sub(1)?;
    let quoted: Vec<String> = words
        .iter()
        .enumerate()
        .map(|(i, word)| {
            let star = if i == last { "*" } else { "" };
            format!("\"{}\"{star}", word.replace('"', "\"\""))
        })
        .collect();
    Some(Query {
        all: quoted.join(" "),
        phrase: (last > 0).then(|| quoted.join(" + ")),
    })
}

/// A snippet as plain text, at most [`MAX_SNIPPET_CHARS`], with the ranges
/// between the mark characters.
fn marked(raw: &str) -> (String, Vec<[u32; 2]>) {
    let mut chars: Vec<char> = Vec::with_capacity(raw.len());
    let mut marks = Vec::new();
    let mut open = None;
    for c in raw.chars() {
        let at = u32::try_from(chars.len()).unwrap_or(u32::MAX);
        match c {
            MARK_OPEN => open = open.or(Some(at)),
            MARK_CLOSE => {
                if let Some(start) = open.take()
                    && start < at
                {
                    marks.push([start, at]);
                }
            }
            _ => chars.push(c),
        }
    }
    let len = u32::try_from(chars.len()).unwrap_or(u32::MAX);
    if let Some(start) = open
        && start < len
    {
        marks.push([start, len]);
    }
    if chars.len() > MAX_SNIPPET_CHARS {
        let keep = MAX_SNIPPET_CHARS - 1;
        chars.truncate(keep);
        chars.push(ELLIPSIS);
        let keep = u32::try_from(keep).unwrap_or(u32::MAX);
        marks.retain_mut(|[start, end]| {
            *end = (*end).min(keep);
            start < end
        });
    }
    (chars.into_iter().collect(), marks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_quoted_and_the_last_is_a_prefix() {
        assert_eq!(
            match_expression("  flaky \"te\"st  mod:x "),
            Some(Query {
                all: r#""flaky" """te""st" "mod:x"*"#.to_owned(),
                phrase: Some(r#""flaky" + """te""st" + "mod:x"*"#.to_owned()),
            })
        );
        assert_eq!(match_expression("- * \" ()"), None);
        assert_eq!(match_expression(""), None);
        assert_eq!(
            match_expression("a -"),
            Some(Query {
                all: r#""a"*"#.to_owned(),
                phrase: None,
            })
        );
    }

    #[test]
    fn snippets_become_text_and_char_ranges() {
        let (text, marks) = marked("…the \u{E000}flaky\u{E001} tést \u{E000}x\u{E001}…");
        assert_eq!(text, "…the flaky tést x…");
        assert_eq!(marks, [[5, 10], [16, 17]]);
        let (_, unclosed) = marked("a \u{E000}b");
        assert_eq!(unclosed, [[2, 3]]);
        let (_, empty) = marked("\u{E000}\u{E001}a");
        assert_eq!(empty, Vec::<[u32; 2]>::new());
    }

    #[test]
    fn long_snippets_are_cut() {
        let raw = format!("{}\u{E000}{}\u{E001}", "a".repeat(230), "b".repeat(30));
        let (text, marks) = marked(&raw);
        assert_eq!(text.chars().count(), MAX_SNIPPET_CHARS);
        assert!(text.ends_with(ELLIPSIS));
        assert_eq!(marks, [[230, 239]]);
        let past = format!("{}\u{E000}b\u{E001}", "a".repeat(300));
        assert_eq!(marked(&past).1, Vec::<[u32; 2]>::new());
    }
}
