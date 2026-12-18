//! Past agent sessions: searching them (`GET /v1/history?q=&kind=&limit=`),
//! reading one (`GET /v1/history/{kind}/{id}/thread?since=&limit=`, which
//! answers a plain [`ThreadPage`](crate::ThreadPage)) and starting it again
//! (`POST /v1/history/resume`, answered by a
//! [`SpawnResult`](crate::SpawnResult)).
//!
//! A past session is named by a [`SessionRef`]: its kind and its id, never
//! a path. The bridge maps the pair to a transcript through its own index.
//! A resume names only the session: there is no field for arguments, so the
//! phone cannot choose what the agent is started with.
//!
//! Wire shape of a resume (inbound, strict):
//!
//! ```json
//! {
//!   "idempotencyKey": "9ca09978-ef89-46fd-9a85-118b84bee7b4",
//!   "session": { "kind": "codex", "id": "019a5c3e-7f21-7c40-9d3b-2f1e0a9b8c7d" },
//!   "createdAt": 1762500000000
//! }
//! ```

use core::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::error::ValidationError;
use crate::ids::{IdempotencyKey, SessionId};
use crate::spawn::SpawnKind;
use crate::text::check_text;
use crate::thread::{ThreadCursor, TurnIndex};
use crate::time::Timestamp;

/// Longest [`SearchText`], in UTF-8 bytes.
pub const MAX_SEARCH_BYTES: usize = 200;

/// Most hits one search may ask for ([`HistoryQuery::limit`]).
pub const MAX_HISTORY_LIMIT: u16 = 50;

/// One past session: the agent kind it ran under and its session id.
/// Inbound and outbound; strict.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRef {
    /// The kind of agent that ran it.
    pub kind: SpawnKind,
    /// Its session id, as the agent recorded it.
    pub id: SessionId,
}

impl SessionRef {
    /// The session as two URL path segments, `{kind}/{id}`. Both parts are
    /// URL-path safe, so neither is escaped.
    #[must_use]
    pub fn path_segment(&self) -> String {
        format!("{}/{}", self.kind.as_str(), self.id)
    }

    /// The session named by the two path segments `kind` and `id`, as
    /// [`path_segment`](Self::path_segment) writes them.
    pub fn from_segments(kind: &str, id: &str) -> Result<Self, ValidationError> {
        let kind = SpawnKind::ALL
            .into_iter()
            .find(|k| k.as_str() == kind)
            .ok_or(ValidationError::InvalidCharacter { field: "kind" })?;
        Ok(Self {
            kind,
            id: SessionId::new(id)?,
        })
    }
}

/// What to search past sessions for: the user's words, trimmed, not blank,
/// at most [`MAX_SEARCH_BYTES`], and free of the characters
/// [`crate::text`] rejects in single-line text. The bridge treats every
/// word as a literal, never as query syntax.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SearchText(String);

impl SearchText {
    /// Trims `value`, then validates it; the rules are in the type's docs.
    pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        let trimmed = value.trim();
        check_text("q", MAX_SEARCH_BYTES, false, trimmed)?;
        Ok(Self(if trimmed.len() == value.len() {
            value
        } else {
            trimmed.to_owned()
        }))
    }

    /// The validated, trimmed text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SearchText {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SearchText> for String {
    fn from(value: SearchText) -> Self {
        value.0
    }
}

impl fmt::Display for SearchText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The query string of `GET /v1/history`. Inbound: strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "HistoryQueryWire")]
pub struct HistoryQuery {
    /// What to search for.
    pub q: SearchText,
    /// Only sessions of this kind; every kind when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SpawnKind>,
    /// At most this many hits, 1 to [`MAX_HISTORY_LIMIT`]; the bridge picks
    /// when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryQueryWire {
    q: SearchText,
    #[serde(default)]
    kind: Option<SpawnKind>,
    #[serde(default)]
    limit: Option<u16>,
}

impl TryFrom<HistoryQueryWire> for HistoryQuery {
    type Error = ValidationError;

    fn try_from(wire: HistoryQueryWire) -> Result<Self, Self::Error> {
        if let Some(limit) = wire.limit
            && !(1..=MAX_HISTORY_LIMIT).contains(&limit)
        {
            return Err(ValidationError::OutOfRange {
                field: "limit",
                max: MAX_HISTORY_LIMIT.into(),
                actual: limit.into(),
            });
        }
        Ok(Self {
            q: wire.q,
            kind: wire.kind,
            limit: wire.limit,
        })
    }
}

/// The response of `GET /v1/history`. Outbound: tolerant (a hit this app
/// cannot parse is skipped).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryHits {
    /// The matching sessions, one hit each: those with a message holding
    /// the words side by side, in order, first, then the rest; most
    /// recently written first within each.
    #[serde(default, deserialize_with = "crate::tolerant::skip_invalid")]
    pub hits: Vec<HistoryHit>,
    /// The bridge is still indexing, so older sessions may be missing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indexing: bool,
}

/// One past session that matched, at its best-matching item. Outbound:
/// tolerant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryHit {
    /// The session, to open or resume. A kind this app predates makes the
    /// hit unparseable, so it is skipped.
    #[serde(deserialize_with = "tolerant_session")]
    pub session: SessionRef,
    /// The project it ran in, as a display name only (the folder's last
    /// component), never a path.
    pub project: String,
    /// When the session started, if its transcript says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<Timestamp>,
    /// When it last changed.
    pub updated: Timestamp,
    /// Text around the match. Untrusted agent output (design §8): plain
    /// text, never HTML.
    pub snippet: String,
    /// The matched parts of [`Self::snippet`], as `[start, end)` ranges in
    /// characters (Unicode scalar values).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<[u32; 2]>,
    /// The matching item in the session's thread, to scroll to.
    pub cursor: ThreadCursor,
    /// The turn the matching item belongs to.
    pub turn: TurnIndex,
    /// How many more items in this session matched.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: u32,
}

// serde's `skip_serializing_if` passes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A [`SessionRef`] in a response: unknown fields ignored, unlike a
/// request's.
fn tolerant_session<'de, D: Deserializer<'de>>(deserializer: D) -> Result<SessionRef, D::Error> {
    #[derive(Deserialize)]
    struct Wire {
        kind: String,
        id: String,
    }
    let wire = Wire::deserialize(deserializer)?;
    SessionRef::from_segments(&wire.kind, &wire.id).map_err(serde::de::Error::custom)
}

/// The body of `POST /v1/history/resume`: start a past session again, in
/// the folder it ran in. Inbound: strict. It names the session only; the
/// bridge picks the command and its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResumeRequest {
    /// Generated on the device when the user taps Resume; a retry reuses it.
    pub idempotency_key: IdempotencyKey,
    /// The session to resume.
    pub session: SessionRef,
    /// When the user tapped Resume (device clock).
    pub created_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "9ca09978-ef89-46fd-9a85-118b84bee7b4";

    fn query(json: &str) -> Result<HistoryQuery, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn session_refs_round_trip_through_the_path() {
        let session = SessionRef {
            kind: SpawnKind::Codex,
            id: SessionId::new(KEY).unwrap(),
        };
        let path = session.path_segment();
        assert_eq!(path, format!("codex/{KEY}"));
        let (kind, id) = path.split_once('/').unwrap();
        assert_eq!(SessionRef::from_segments(kind, id).unwrap(), session);
        assert!(SessionRef::from_segments("pi", KEY).is_err());
        assert!(SessionRef::from_segments("claude", "..").is_err());
        assert!(SessionRef::from_segments("claude", "a/b").is_err());
        assert!(SessionRef::from_segments("Claude", KEY).is_err());
    }

    #[test]
    fn search_text_is_trimmed_and_checked() {
        assert_eq!(
            SearchText::new("  flaky test \n").unwrap().as_str(),
            "flaky test"
        );
        assert_eq!(
            SearchText::new("   "),
            Err(ValidationError::Empty { field: "q" })
        );
        assert!(SearchText::new("a".repeat(MAX_SEARCH_BYTES)).is_ok());
        assert!(SearchText::new("a".repeat(MAX_SEARCH_BYTES + 1)).is_err());
        assert!(SearchText::new(format!(" {} ", "a".repeat(MAX_SEARCH_BYTES))).is_ok());
        assert!(SearchText::new("a\nb").is_err(), "single-line");
        assert!(SearchText::new("a\u{202E}b").is_err(), "no bidi controls");
        assert!(SearchText::new("a\u{1b}b").is_err());
    }

    #[test]
    fn queries_are_strict() {
        let parsed = query(r#"{"q":" flaky ","kind":"claude","limit":50}"#).unwrap();
        assert_eq!(parsed.q.as_str(), "flaky");
        assert_eq!(parsed.kind, Some(SpawnKind::Claude));
        assert_eq!(parsed.limit, Some(50));
        assert_eq!(query(r#"{"q":"x"}"#).unwrap().limit, None);
        for bad in [
            r#"{"q":"x","limit":0}"#,
            r#"{"q":"x","limit":51}"#,
            r#"{"q":"x","kind":"pi"}"#,
            r#"{"q":"x","path":"/etc"}"#,
            r#"{"q":""}"#,
            r#"{"kind":"claude"}"#,
        ] {
            assert!(query(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn resume_requests_are_strict_and_carry_no_arguments() {
        let ok = format!(
            r#"{{"idempotencyKey":"{KEY}","session":{{"kind":"claude","id":"{KEY}"}},"createdAt":5}}"#
        );
        let parsed: ResumeRequest = serde_json::from_str(&ok).unwrap();
        assert_eq!(parsed.session.kind, SpawnKind::Claude);
        for extra in [
            r#","args":["--dangerously-skip-permissions"]"#,
            r#","cwd":"/""#,
        ] {
            let bad = ok.replacen(r#","createdAt""#, &format!(r#"{extra},"createdAt""#), 1);
            assert!(
                serde_json::from_str::<ResumeRequest>(&bad).is_err(),
                "{bad}"
            );
        }
        let nested = ok.replacen(r#""id":"#, r#""path":"/tmp","id":"#, 1);
        assert!(serde_json::from_str::<ResumeRequest>(&nested).is_err());
    }

    #[test]
    fn hits_skip_what_this_app_cannot_parse() {
        let hits: HistoryHits = serde_json::from_str(
            r#"{"hits":[
                {"session":{"kind":"pi","id":"s1"},"project":"p","updated":1,"snippet":"",
                 "cursor":1,"turn":0},
                {"session":{"kind":"claude","id":"s2","host":"x"},"project":"p","updated":2,
                 "snippet":"hi","cursor":3,"turn":1,"score":0.5}
            ],"indexing":true,"eta":9}"#,
        )
        .unwrap();
        assert!(hits.indexing);
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].session.id.as_str(), "s2");
        assert_eq!(hits.hits[0].more, 0);
        assert_eq!(
            serde_json::from_str::<HistoryHits>("{}").unwrap(),
            HistoryHits::default()
        );
    }
}
