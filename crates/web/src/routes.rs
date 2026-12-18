//! The app's routes, as one typed enum.
//!
//! Every in-app link is built from [`AppRoute::href`] and every path parameter
//! is parsed back through [`AppRoute::parse`], so a link and the router can
//! never disagree ([`crate::nav`] routes by it); the tests below pin the
//! round trip.

use core::fmt;

use protocol::{AgentId, SessionRef, ThreadCursor};

use crate::api::request::path_segment;

/// Path segment of an agent's detail screen: `/agent/:id`.
pub const AGENT_SEGMENT: &str = "agent";
/// Path segment of the pairing screen.
pub const PAIR_SEGMENT: &str = "pair";
/// Path segment of the settings screen.
pub const SETTINGS_SEGMENT: &str = "settings";
/// Path segment of past sessions: their search (`/history?q=`) and one
/// session, read-only (`/history/:kind/:id?q=#c:cursor`).
pub const HISTORY_SEGMENT: &str = "history";

/// A screen of the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppRoute {
    /// Blocked / Working / Done segments (design §6.1).
    Triage,
    /// One agent's thread and reply surface.
    Agent(AgentId),
    /// Device pairing: QR scan or manual code entry (design §8).
    Pair,
    /// Device, storage and app information.
    Settings,
    /// Searching past sessions, for `q` (empty: nothing searched yet).
    History {
        /// What the user searched for, as typed.
        q: String,
    },
    /// One past session, read-only, opened at a cursor or, without one,
    /// at its latest message.
    HistorySession {
        /// The session.
        session: SessionRef,
        /// Where it opens (`#c<cursor>`), if not at its latest message.
        at: Option<ThreadCursor>,
        /// The words its find in the thread opens with (`?q=`; empty: it
        /// opens closed): a search hit's.
        q: String,
    },
}

impl AppRoute {
    /// The path to link to.
    #[must_use]
    pub fn href(&self) -> String {
        self.to_string()
    }

    /// Parses an in-app path. Query strings and fragments are ignored,
    /// except the `q` of the search and of a past session, and a past
    /// session's `#c<cursor>` (one that is not a cursor is ignored too); a trailing slash is tolerated.
    /// Returns `None` for unknown paths and for ids that fail validation,
    /// which the router renders as "not found".
    #[must_use]
    pub fn parse(url: &str) -> Option<Self> {
        let (url, fragment) = url.split_once('#').unwrap_or((url, ""));
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let path = match path.strip_suffix('/') {
            Some(trimmed) if !trimmed.is_empty() => trimmed,
            _ => path,
        };
        let rest = path.strip_prefix('/')?;
        match rest.split_once('/') {
            None if rest.is_empty() => Some(Self::Triage),
            None if rest == PAIR_SEGMENT => Some(Self::Pair),
            None if rest == SETTINGS_SEGMENT => Some(Self::Settings),
            None if rest == HISTORY_SEGMENT => Some(Self::History {
                q: query_param(query, "q").unwrap_or_default(),
            }),
            Some((AGENT_SEGMENT, id)) => Self::agent_from_param(id).map(Self::Agent),
            Some((HISTORY_SEGMENT, session)) => {
                let (kind, id) = session.split_once('/')?;
                Some(Self::HistorySession {
                    session: SessionRef::from_segments(kind, id).ok()?,
                    at: cursor_fragment(fragment),
                    q: query_param(query, "q").unwrap_or_default(),
                })
            }
            _ => None,
        }
    }

    /// Parses the `:id` parameter of the agent route. The [`AgentId`]
    /// charset is URL-path safe, so no percent-decoding is needed, and
    /// anything outside it (including `/`) is rejected.
    #[must_use]
    pub fn agent_from_param(param: &str) -> Option<AgentId> {
        param.parse().ok()
    }
}

impl fmt::Display for AppRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Triage => f.write_str("/"),
            Self::Agent(id) => write!(f, "/{AGENT_SEGMENT}/{id}"),
            Self::Pair => write!(f, "/{PAIR_SEGMENT}"),
            Self::Settings => write!(f, "/{SETTINGS_SEGMENT}"),
            Self::History { q } if q.is_empty() => write!(f, "/{HISTORY_SEGMENT}"),
            Self::History { q } => write!(f, "/{HISTORY_SEGMENT}?q={}", path_segment(q)),
            Self::HistorySession { session, at, q } => {
                write!(f, "/{HISTORY_SEGMENT}/{}", session.path_segment())?;
                if !q.is_empty() {
                    write!(f, "?q={}", path_segment(q))?;
                }
                match at {
                    Some(ThreadCursor(n)) => write!(f, "#c{n}"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// The value of `name` in `query` (`a=1&b=2`, no `?`), percent-decoded
/// with `+` as a space. `None` when it is absent or does not decode to
/// UTF-8.
fn query_param(query: &str, name: &str) -> Option<String> {
    let (_, value) = query
        .split('&')
        .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
        .find(|(key, _)| *key == name)?;
    percent_decode(value)
}

/// `text` with `%XX` escapes decoded and `+` read as a space; `None` for a
/// broken escape or bytes that are not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        bytes.push(match byte {
            b'+' => b' ',
            b'%' => {
                let digit = |b: Option<u8>| char::from(b?).to_digit(16);
                let high = digit(rest.next())?;
                let low = digit(rest.next())?;
                u8::try_from(high * 16 + low).ok()?
            }
            other => other,
        });
    }
    String::from_utf8(bytes).ok()
}

/// The cursor in a `c<n>` fragment (no `#`), if it is one.
fn cursor_fragment(fragment: &str) -> Option<ThreadCursor> {
    let digits = fragment.strip_prefix('c')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().map(ThreadCursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str) -> AgentId {
        id.parse().unwrap()
    }

    fn session(kind: &str, id: &str) -> SessionRef {
        SessionRef::from_segments(kind, id).unwrap()
    }

    fn past(session: SessionRef, at: Option<ThreadCursor>, q: &str) -> AppRoute {
        AppRoute::HistorySession {
            session,
            at,
            q: q.to_owned(),
        }
    }

    #[test]
    fn hrefs_round_trip() {
        let routes = [
            AppRoute::History { q: String::new() },
            AppRoute::History {
                q: "flaky test & 100% ü?#/+".to_owned(),
            },
            past(session("claude", "583dc90c-aa"), None, ""),
            past(
                session("codex", "019a5c3e-7f21-7c40-9d3b-2f1e0a9b8c7d"),
                Some(ThreadCursor(1234)),
                "",
            ),
            past(session("claude", "s:1.x_y"), Some(ThreadCursor(0)), ""),
            past(session("claude", "s1"), None, "zeppelin & 100% ü?#/+"),
            past(session("claude", "s1"), Some(ThreadCursor(9)), "a b"),
            AppRoute::Triage,
            AppRoute::Pair,
            AppRoute::Settings,
            AppRoute::Agent(agent("w6:p1")),
            AppRoute::Agent(agent("w6:p1~9ca09978-ef89-46fd-9a85-118b84bee7b4")),
        ];
        for route in routes {
            assert_eq!(
                AppRoute::parse(&route.href()),
                Some(route.clone()),
                "{route}"
            );
        }
    }

    #[test]
    fn agent_href_embeds_the_wire_id() {
        let route = AppRoute::Agent(agent("w6:p1~abc"));
        assert_eq!(route.href(), "/agent/w6:p1~abc");
    }

    #[test]
    fn history_hrefs_carry_the_query_and_the_cursor() {
        assert_eq!(AppRoute::History { q: String::new() }.href(), "/history");
        assert_eq!(
            AppRoute::History {
                q: "a b".to_owned()
            }
            .href(),
            "/history?q=a%20b"
        );
        assert_eq!(
            past(session("codex", "s1"), Some(ThreadCursor(7)), "").href(),
            "/history/codex/s1#c7"
        );
        assert_eq!(
            past(session("codex", "s1"), None, "zeppelin dock").href(),
            "/history/codex/s1?q=zeppelin%20dock"
        );
    }

    #[test]
    fn history_queries_decode_leniently() {
        let q = |url: &str| match AppRoute::parse(url) {
            Some(AppRoute::History { q }) => q,
            other => panic!("{url}: {other:?}"),
        };
        assert_eq!(q("/history?q=a+b"), "a b");
        assert_eq!(q("/history?x=1&q=%C3%BC&q=no"), "ü");
        assert_eq!(q("/history/?q=x#top"), "x");
        assert_eq!(q("/history?q"), "");
        assert_eq!(q("/history?q=%zz"), "", "a broken escape");
        assert_eq!(q("/history?q=%FF"), "", "not UTF-8");
        assert_eq!(q("/history?q=%4"), "", "a short escape");
    }

    #[test]
    fn a_session_fragment_that_is_no_cursor_is_ignored() {
        let s = session("claude", "s1");
        for (url, cursor) in [
            ("/history/claude/s1", None),
            ("/history/claude/s1/", None),
            ("/history/claude/s1#c12", Some(ThreadCursor(12))),
            ("/history/claude/s1?x=1#c3", Some(ThreadCursor(3))),
            ("/history/claude/s1#c", None),
            ("/history/claude/s1#12", None),
            ("/history/claude/s1#c-1", None),
            ("/history/claude/s1#c+1", None),
            ("/history/claude/s1#c99999999999999999999999", None),
        ] {
            assert_eq!(
                AppRoute::parse(url),
                Some(past(s.clone(), cursor, "")),
                "{url}"
            );
        }
    }

    #[test]
    fn query_fragment_and_trailing_slash_are_ignored() {
        assert_eq!(AppRoute::parse("/pair?code=x"), Some(AppRoute::Pair));
        assert_eq!(AppRoute::parse("/settings/"), Some(AppRoute::Settings));
        assert_eq!(AppRoute::parse("/#top"), Some(AppRoute::Triage));
        assert_eq!(
            AppRoute::parse("/agent/w1:p2/"),
            Some(AppRoute::Agent(agent("w1:p2")))
        );
    }

    #[test]
    fn unknown_paths_and_bad_ids_do_not_match() {
        for path in [
            "",
            "/nope",
            "/agent/",
            "/agent/..",
            "/agent/a/b",
            "/agent/<script>",
            "/agent/w1:p1~",
            "/agent/%2e%2e",
            "/history/claude",
            "/history/pi/s1",
            "/history/Claude/s1",
            "/history//s1",
            "/history/claude/",
            "/history/claude/..",
            "/history/claude/a/b",
            "/history/claude/%2e%2e",
            "/history/claude/<script>",
            "/historyx",
        ] {
            assert_eq!(AppRoute::parse(path), None, "{path:?}");
        }
    }
}
