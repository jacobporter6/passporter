//! Validated agent session ids.

use std::fmt;
use std::str::FromStr;

/// The longest id accepted. Real ids are UUIDs (36 chars) or subagent ids
/// such as `agent-a68d166416019d2c0`; the slack is for future formats.
const MAX_LEN: usize = 128;

/// An agent session id of any kind (a Claude Code session, a Codex
/// rollout's id), safe to use as a file name.
///
/// Ids come from herdr's `agent_session`, i.e. from outside this process,
/// and are joined onto transcript directories such as
/// `~/.claude/projects/<slug>/`. Only ASCII letters, digits,
/// `-` and `_` are accepted, so an id can never contain a path separator,
/// `..`, a NUL or anything a filesystem treats specially.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(String);

impl SessionId {
    /// Validates `id`.
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidSessionId> {
        let id = id.into();
        let reason = if id.is_empty() {
            Some("is empty")
        } else if id.len() > MAX_LEN {
            Some("is too long")
        } else if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            Some("may only contain ASCII letters, digits, `-` and `_`")
        } else {
            None
        };
        match reason {
            Some(reason) => Err(InvalidSessionId { id, reason }),
            None => Ok(Self(id)),
        }
    }

    /// The id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the id is a lowercase hyphenated UUID (`8-4-4-4-12` hex
    /// digits), the shape of every resumable Claude Code and Codex session.
    #[must_use]
    pub fn is_uuid(&self) -> bool {
        let mut groups = self.0.split('-');
        let shaped = [8, 4, 4, 4, 12].iter().all(|&len| {
            groups.next().is_some_and(|g| {
                g.len() == len
                    && g.bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            })
        });
        shaped && groups.next().is_none()
    }
}

impl FromStr for SessionId {
    type Err = InvalidSessionId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A session id that is a UUID ([`SessionId::is_uuid`]): the only id that
/// may become a command-line argument
/// ([`resume_args`](crate::AgentAdapter::resume_args)). A UUID never starts
/// with `-`, so it can never read as a flag, whatever file name or record it
/// came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResumableId(SessionId);

impl ResumableId {
    /// Accepts `id` only if it is a UUID.
    pub fn new(id: SessionId) -> Result<Self, InvalidSessionId> {
        if id.is_uuid() {
            Ok(Self(id))
        } else {
            Err(InvalidSessionId {
                id: id.0,
                reason: "is not a lowercase hyphenated UUID",
            })
        }
    }

    /// The id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The id as a plain session id.
    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.0
    }
}

impl TryFrom<SessionId> for ResumableId {
    type Error = InvalidSessionId;

    fn try_from(id: SessionId) -> Result<Self, Self::Error> {
        Self::new(id)
    }
}

impl FromStr for ResumableId {
    type Err = InvalidSessionId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s.parse()?)
    }
}

impl fmt::Display for ResumableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A rejected session id. Its `Display` shows at most the first 64
/// characters of the (untrusted) id, debug-escaped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid session id {}: {reason}", Shown(id))]
pub struct InvalidSessionId {
    id: String,
    reason: &'static str,
}

/// Longest prefix of a rejected id shown in messages.
const SHOWN_CHARS: usize = 64;

/// Debug-escapes and truncates an untrusted id for display.
struct Shown<'a>(&'a str);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut chars = self.0.chars();
        let head: String = chars.by_ref().take(SHOWN_CHARS).collect();
        let more = if chars.next().is_some() { "…" } else { "" };
        write!(f, "{head:?}{more}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_shapes() {
        for id in [
            "bcb59b47-a307-4f07-9239-9e7513f93895",
            "agent-a68d166416019d2c0",
            "a_b",
        ] {
            assert_eq!(SessionId::new(id).expect(id).as_str(), id);
        }
    }

    #[test]
    fn rejects_anything_that_could_escape() {
        for id in [
            "",
            "..",
            "../etc/passwd",
            "a/b",
            "a\\b",
            "a.jsonl",
            "a\0b",
            " a",
            "ü",
            &"a".repeat(MAX_LEN + 1),
        ] {
            assert!(SessionId::new(id).is_err(), "{id:?}");
        }
        let err = "x/y".parse::<SessionId>().expect_err("rejected");
        assert!(err.to_string().contains("x/y"), "{err}");
        let long = SessionId::new("\u{1b}[31m".repeat(100)).expect_err("rejected");
        let shown = long.to_string();
        assert!(shown.len() < 400, "{shown}");
        assert!(!shown.contains('\u{1b}'), "escaped: {shown}");
        assert!(shown.contains('…'), "{shown}");
    }

    #[test]
    fn only_lowercase_hyphenated_uuids_are_resumable() {
        let uuid = "bcb59b47-a307-4f07-9239-9e7513f93895";
        let id: ResumableId = uuid.parse().expect("a UUID");
        assert_eq!(id.as_str(), uuid);
        assert_eq!(id.session().as_str(), uuid);
        assert_eq!(id.to_string(), uuid);
        for id in [
            "-cb59b47-a307-4f07-9239-9e7513f93895",
            "--dangerously-skip-permissions",
            "--x",
            "-",
            "BCB59B47-A307-4F07-9239-9E7513F93895",
            "bcb59b47a3074f0792399e7513f93895",
            "bcb59b47-a307-4f07-9239-9e7513f9389z",
            "bcb59b47-a307-4f07-9239-9e7513f93895-",
            "bcb59b47-a307-4f07-9239-9e7513f93895-0",
            "bcb59b47-a307-4f07-9239",
            "------------------------------------",
            "agent-a68d166416019d2c0",
            "a",
        ] {
            let session = SessionId::new(id).expect("a session id");
            assert!(!session.is_uuid(), "{id:?}");
            let err = ResumableId::new(session).expect_err(id);
            assert!(err.to_string().contains("UUID"), "{err}");
        }
        assert!("a/b".parse::<ResumableId>().is_err());
    }
}
