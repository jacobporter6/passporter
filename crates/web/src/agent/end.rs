//! Ending an agent the phone started: when the End control shows, when it
//! asks first, and what each bridge answer leads to. The view lives in the
//! agent page ([`super`]); this is the pure part.
//!
//! An end is sent straight to the bridge, never through the outbox: an end
//! that arrives late could close a tab the user has since gone back to.

use protocol::{AgentCaps, AgentStatus, EndRefusal, EndResult};

use crate::api::ApiError;

/// Whether the header shows End: the bridge says this agent may be ended,
/// and this device has not already ended it.
#[must_use]
pub const fn shows(can: AgentCaps, ended_here: bool) -> bool {
    can.end && !ended_here
}

/// Why the user is asked before the end is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// It is running a turn.
    Working,
    /// It is waiting on a dialog.
    Blocked,
    /// The bridge found it busy, though this device had not seen that.
    Busy,
    /// It changed since the user decided; asked again on what it is now.
    Stale,
}

impl Ask {
    /// The confirm's question.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Working => {
                "End the agent? It's still working: ending stops it and closes its tab."
            }
            Self::Blocked => {
                "End the agent? It's waiting on a dialog: ending closes its tab unanswered."
            }
            Self::Busy => "End the agent? It's busy: ending stops it and closes its tab.",
            Self::Stale => "The agent changed since you looked. End it anyway? Its tab closes.",
        }
    }
}

/// What tapping End does for an agent in `status`: ask first while it is
/// working or waiting on a dialog, otherwise send at once (unconfirmed).
#[must_use]
pub const fn first_step(status: AgentStatus) -> Option<Ask> {
    match status {
        AgentStatus::Working => Some(Ask::Working),
        AgentStatus::Blocked => Some(Ask::Blocked),
        AgentStatus::Idle | AgentStatus::Done | AgentStatus::Unknown => None,
    }
}

/// What the End control does with a bridge answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The tab is closed.
    Ended,
    /// Ask the user, then send a new, confirmed request.
    Ask(Ask),
    /// The agent moved on: re-read it, then ask again.
    Refresh,
    /// No answer: show this; trying again resends the same request (same
    /// key), which never ends twice.
    Retry(String),
    /// Decided; nothing was ended (or it is unclear). Show this.
    Show(String),
}

/// Maps an end's outcome to what the control does next.
#[must_use]
pub fn next(outcome: Result<EndResult, ApiError>) -> Next {
    match outcome {
        Ok(EndResult::Ended) => Next::Ended,
        Ok(EndResult::Refused { reason, .. }) => match reason {
            EndRefusal::Busy => Next::Ask(Ask::Busy),
            EndRefusal::Stale => Next::Refresh,
            other => Next::Show(refusal_text(other).to_owned()),
        },
        Ok(EndResult::Unknown) => Next::Show(
            "Unreadable answer from the bridge; the agent may have ended. Look in herdr."
                .to_owned(),
        ),
        Err(error)
            if error.is_retryable() || matches!(error, ApiError::Status { status: 408 | 504 }) =>
        {
            Next::Retry("No answer from the bridge. Try again: it won't end twice.".to_owned())
        }
        Err(error) => Next::Show(format!("Couldn't end it: {error}")),
    }
}

/// Plain copy for a refusal that needs no further question.
#[must_use]
pub const fn refusal_text(reason: EndRefusal) -> &'static str {
    match reason {
        EndRefusal::NotSpawned => {
            "Only agents started from this app, alone in their tab, can be ended here. Close it in herdr."
        }
        EndRefusal::Gone => "This agent has already gone.",
        EndRefusal::Disabled => "Ending agents is off on the bridge: it has no [spawn] settings.",
        EndRefusal::Busy => "The agent is busy. Nothing was ended.",
        EndRefusal::Stale => "The agent changed before your end arrived. Nothing was ended.",
        EndRefusal::IdempotencyConflict | EndRefusal::Other => {
            "The bridge refused to end it. Nothing was ended."
        }
    }
}

/// The "agent is gone" state's title and text: it reads "Ended" when this
/// device ended it.
#[must_use]
pub const fn gone_copy(ended_here: bool) -> (&'static str, &'static str) {
    if ended_here {
        ("Ended", "You ended this agent; its tab is closed.")
    } else {
        (
            "This agent is gone",
            "Its pane closed or its session ended.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(reason: EndRefusal) -> EndResult {
        EndResult::Refused {
            reason,
            message: "from the bridge".to_owned(),
        }
    }

    #[test]
    fn end_shows_only_when_the_bridge_allows_it_and_not_after_ending() {
        let mut can = AgentCaps::default();
        assert!(!shows(can, false));
        can.end = true;
        assert!(shows(can, false));
        assert!(!shows(can, true));
    }

    #[test]
    fn working_and_blocked_agents_are_confirmed_first() {
        assert_eq!(first_step(AgentStatus::Working), Some(Ask::Working));
        assert_eq!(first_step(AgentStatus::Blocked), Some(Ask::Blocked));
        for status in [AgentStatus::Idle, AgentStatus::Done, AgentStatus::Unknown] {
            assert_eq!(first_step(status), None, "{status:?}");
        }
    }

    #[test]
    fn busy_asks_and_stale_refreshes() {
        assert_eq!(next(Ok(refused(EndRefusal::Busy))), Next::Ask(Ask::Busy));
        assert_eq!(next(Ok(refused(EndRefusal::Stale))), Next::Refresh);
        assert_eq!(next(Ok(EndResult::Ended)), Next::Ended);
    }

    #[test]
    fn final_refusals_show_plain_copy_not_the_bridge_message() {
        for reason in [
            EndRefusal::NotSpawned,
            EndRefusal::Gone,
            EndRefusal::Disabled,
            EndRefusal::IdempotencyConflict,
            EndRefusal::Other,
        ] {
            assert_eq!(
                next(Ok(refused(reason))),
                Next::Show(refusal_text(reason).to_owned()),
                "{reason:?}"
            );
        }
        assert_eq!(
            refusal_text(EndRefusal::NotSpawned),
            "Only agents started from this app, alone in their tab, can be ended here. Close it in herdr."
        );
        assert_eq!(
            refusal_text(EndRefusal::Gone),
            "This agent has already gone."
        );
        assert_eq!(
            refusal_text(EndRefusal::Disabled),
            "Ending agents is off on the bridge: it has no [spawn] settings."
        );
        assert_eq!(
            refusal_text(EndRefusal::Other),
            "The bridge refused to end it. Nothing was ended."
        );
    }

    #[test]
    fn no_answer_retries_and_other_errors_show() {
        let retry = Next::Retry("No answer from the bridge. Try again: it won't end twice.".into());
        assert_eq!(next(Err(ApiError::Transport("offline".into()))), retry);
        assert_eq!(next(Err(ApiError::Status { status: 503 })), retry);
        assert_eq!(next(Err(ApiError::Status { status: 408 })), retry);
        assert!(matches!(
            next(Err(ApiError::Status { status: 403 })),
            Next::Show(text) if text.starts_with("Couldn't end it")
        ));
        assert!(matches!(next(Ok(EndResult::Unknown)), Next::Show(_)));
    }

    #[test]
    fn the_gone_state_reads_ended_when_this_device_ended_it() {
        assert_eq!(gone_copy(true).0, "Ended");
        assert_eq!(gone_copy(false).0, "This agent is gone");
    }
}
