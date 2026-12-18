//! Renaming an agent the phone started: what the field sends and what each
//! bridge answer means. The bridge relabels the agent's herdr tab, which
//! is its title, and the new title reaches the list through the stream.
//! The header's title opens the field (in the agent page, [`super`]);
//! the field itself is drawn by the extras module ([`super::rename_view`]).
//!
//! A rename is sent straight to the bridge, never through the outbox, and
//! a retry is safe: it sets the same label again.

use protocol::{AgentId, RenameRefusal, RenameResult, SessionName, ValidationError};

use crate::api::ApiError;

/// The field's feed: the agent and its title now (titles are one line,
/// so a newline divides them).
#[must_use]
pub fn feed(agent: &AgentId, title: &str) -> String {
    format!("{agent}\n{title}")
}

/// A [`feed`] back to the agent and its title.
#[must_use]
pub fn read_feed(feed: &str) -> Option<(AgentId, String)> {
    let (agent, title) = feed.split_once('\n')?;
    Some((agent.parse().ok()?, title.to_owned()))
}

/// What Save does with what was typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// The same name as now: nothing to send, close.
    Unchanged,
    /// Send this name.
    Send(SessionName),
    /// Not a name; show this.
    Invalid(&'static str),
}

/// Checks `typed` against the rules for a name, and the `current` title.
#[must_use]
pub fn check(typed: &str, current: &str) -> Checked {
    match SessionName::new(typed) {
        Ok(name) if name.as_str() == current => Checked::Unchanged,
        Ok(name) => Checked::Send(name),
        Err(ValidationError::Empty { .. }) => Checked::Invalid("Give it a name."),
        Err(_) => Checked::Invalid("Names are one line of at most 40 characters."),
    }
}

/// What the field does with the bridge's answer: close (`Ok`), or show
/// why not and stay open, so Save tries again.
///
/// # Errors
///
/// The text to show when nothing was renamed, or it is unclear.
pub fn answer(outcome: Result<RenameResult, ApiError>) -> Result<(), String> {
    let text = match outcome {
        Ok(RenameResult::Renamed) => return Ok(()),
        Ok(RenameResult::Refused { reason, .. }) => refusal_text(reason).to_owned(),
        Ok(RenameResult::Unknown) => {
            "Unreadable answer from the bridge; the name may have changed.".to_owned()
        }
        Err(error)
            if error.is_retryable() || matches!(error, ApiError::Status { status: 408 | 504 }) =>
        {
            "No answer from the bridge. Try again.".to_owned()
        }
        Err(error) => format!("Couldn't rename it: {error}"),
    };
    Err(text)
}

/// Plain copy for a refusal.
#[must_use]
pub const fn refusal_text(reason: RenameRefusal) -> &'static str {
    match reason {
        RenameRefusal::NotSpawned => {
            "Only agents started from this app can be renamed here. Rename its tab in herdr."
        }
        RenameRefusal::Gone => "This agent has gone.",
        RenameRefusal::Disabled => "Renaming is off on the bridge: it has no [spawn] settings.",
        RenameRefusal::Other => "The bridge refused the name. Nothing was renamed.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feed_carries_the_agent_and_its_title() {
        let agent: AgentId = "w1:p2~0e2e0000".parse().expect("id");
        let fed = feed(&agent, "home-automation");
        assert_eq!(read_feed(&fed), Some((agent, "home-automation".to_owned())));
        assert_eq!(read_feed("no newline"), None);
        assert_eq!(read_feed("not an id!\ntitle"), None);
    }

    #[test]
    fn save_sends_a_new_valid_name_only() {
        assert_eq!(check("  web ", "web"), Checked::Unchanged, "trimmed first");
        assert_eq!(
            check("Fix login bug", "web"),
            Checked::Send(SessionName::new("Fix login bug").expect("name"))
        );
        assert_eq!(check("   ", "web"), Checked::Invalid("Give it a name."));
        for bad in ["a\u{1b}[2J", &"n".repeat(41)] {
            assert_eq!(
                check(bad, "web"),
                Checked::Invalid("Names are one line of at most 40 characters."),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn answers_close_the_field_or_say_why_not() {
        assert_eq!(answer(Ok(RenameResult::Renamed)), Ok(()));
        for reason in RenameRefusal::ALL.into_iter().chain([RenameRefusal::Other]) {
            let refused = RenameResult::Refused {
                reason,
                message: "from the bridge".to_owned(),
            };
            assert_eq!(answer(Ok(refused)), Err(refusal_text(reason).to_owned()));
        }
        let retry = Err("No answer from the bridge. Try again.".to_owned());
        assert_eq!(answer(Err(ApiError::Transport("offline".into()))), retry);
        assert_eq!(answer(Err(ApiError::Status { status: 503 })), retry);
        assert!(matches!(
            answer(Err(ApiError::Status { status: 403 })),
            Err(text) if text.starts_with("Couldn't rename it")
        ));
        assert!(answer(Ok(RenameResult::Unknown)).is_err());
    }
}
