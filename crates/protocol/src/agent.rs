//! The bridge-facing view of an agent (`GET /v1/agents`). Outbound: tolerant.

use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, Seq};
use crate::spawn::SpawnKind;
use crate::status_line::StatusLine;
use crate::time::Timestamp;

/// Most characters in an agent's [`ask`](Agent::ask).
pub const MAX_ASK_CHARS: usize = 120;

/// One agent as shown on a triage card (design §6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    /// Pane + agent session.
    pub id: AgentId,
    /// The agent's name, or the terminal title when it has none.
    pub title: String,
    /// Repository name (the main checkout's directory name).
    pub repo: String,
    /// Worktree name, when the agent runs in a linked worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Current state.
    pub status: AgentStatus,
    /// herdr `state_change_seq`; echo it as an action's `expectedSeq`.
    pub seq: Seq,
    /// When the agent entered `status`. Time in state is computed by the
    /// client against its own clock, so a cached snapshot never goes stale.
    pub status_since: Timestamp,
    /// A completion the user has not yet seen (the unread dot).
    #[serde(default)]
    pub unread: bool,
    /// Which agent CLI runs in the pane.
    pub kind: AgentKind,
    /// One line of the latest question or result, for the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    /// While it works: what it is doing now, from the turn in progress.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_line: Option<StatusLine>,
    /// While it is blocked: what it is asking, e.g. ``Run `cargo test`?``,
    /// one line of plain text of at most [`MAX_ASK_CHARS`] characters, plus
    /// an ellipsis when cut (the prompt of its pending input). Untrusted
    /// agent output: display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    /// An agent run by an orchestrator (another agent waits on it, not the
    /// user): its finished turns are not news, only its dialogs are. Sent
    /// only when true; absent (an older bridge) means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet_done: bool,
    /// What the bridge can do for this agent beyond what herdr offers. Sent
    /// only when something is set; absent (an older bridge) means nothing.
    #[serde(default, skip_serializing_if = "AgentCaps::is_default")]
    pub can: AgentCaps,
}

/// The bridge features an agent supports, which depend on its kind and the
/// bridge's configuration rather than on the agent's state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCaps {
    /// The bridge reads this agent's transcript: thread view, status line,
    /// TL;DR.
    #[serde(default)]
    pub thread: bool,
    /// The bridge started this agent (from the phone) and, as of the
    /// bridge's last look, its tab holds only it, so it may be ended
    /// (`POST /v1/agents/:id/end`). A hint: End re-checks both and refuses
    /// with `not_spawned` if the tab changed since (a split, say). Sent only
    /// when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub end: bool,
    /// The bridge started this agent (from the phone), so its title is its
    /// herdr tab's label and the phone may rename it
    /// (`POST /v1/agents/:id/rename`). A hint: Rename re-checks. Sent only
    /// when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rename: bool,
}

impl AgentCaps {
    /// Whether no capability is set (the wire omits it then).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// An agent's state, as reported by herdr (`agent_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// Waiting for input.
    Idle,
    /// Running a turn.
    Working,
    /// Waiting on a dialog (permission, question, plan approval).
    Blocked,
    /// Finished its turn.
    Done,
    /// herdr could not tell, or a newer bridge sent a state this app predates.
    #[serde(other)]
    Unknown,
}

impl AgentStatus {
    /// Whether the agent belongs in the *Done* triage segment: herdr `idle`
    /// and `done` both count as ready (design §6.1).
    #[must_use]
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Idle | Self::Done)
    }
}

/// Which agent CLI runs in the pane. Transcripts exist for Claude and
/// Codex, permission hooks for Claude only; the rest works for every kind
/// through herdr (design §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// Claude Code.
    Claude,
    /// The Codex CLI.
    Codex,
    /// opencode.
    Opencode,
    /// pi.
    Pi,
    /// Anything else.
    #[serde(other)]
    Unknown,
}

impl AgentKind {
    /// The kind herdr reports for a pane (`agent` in its pane list), or
    /// [`Unknown`](Self::Unknown) for no agent or one this build does not
    /// know.
    #[must_use]
    pub fn from_herdr(kind: Option<&str>) -> Self {
        match kind {
            Some("claude") => Self::Claude,
            Some("codex") => Self::Codex,
            Some("opencode") => Self::Opencode,
            Some("pi") => Self::Pi,
            _ => Self::Unknown,
        }
    }

    /// herdr's name for the kind, the inverse of
    /// [`from_herdr`](Self::from_herdr); `None` for
    /// [`Unknown`](Self::Unknown). Equal to the serde name.
    #[must_use]
    pub const fn herdr_name(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("claude"),
            Self::Codex => Some("codex"),
            Self::Opencode => Some("opencode"),
            Self::Pi => Some("pi"),
            Self::Unknown => None,
        }
    }
}

impl From<SpawnKind> for AgentKind {
    fn from(kind: SpawnKind) -> Self {
        match kind {
            SpawnKind::Claude => Self::Claude,
            SpawnKind::Codex => Self::Codex,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_status_and_kind_fall_back() {
        assert_eq!(
            serde_json::from_str::<AgentStatus>("\"hibernating\"").unwrap(),
            AgentStatus::Unknown
        );
        assert_eq!(
            serde_json::from_str::<AgentKind>("\"aider\"").unwrap(),
            AgentKind::Unknown
        );
    }

    #[test]
    fn quiet_done_is_sent_only_when_true_and_defaults_to_false() {
        let json = serde_json::json!({
            "id": "w1:p1", "title": "impl-t1", "repo": "passporter", "status": "done",
            "seq": 3, "statusSince": 0, "kind": "claude",
        });
        let mut agent: Agent = serde_json::from_value(json.clone()).unwrap();
        assert!(!agent.quiet_done, "an older bridge: not quiet");
        assert_eq!(
            serde_json::to_value(&agent).unwrap()["quietDone"],
            serde_json::Value::Null
        );
        agent.quiet_done = true;
        let wire = serde_json::to_value(&agent).unwrap();
        assert_eq!(wire["quietDone"], true);
        assert_eq!(serde_json::from_value::<Agent>(wire).unwrap(), agent);
    }

    #[test]
    fn the_ask_is_sent_only_when_known_and_defaults_to_none() {
        let json = serde_json::json!({
            "id": "w1:p1", "title": "impl-t1", "repo": "passporter", "status": "blocked",
            "seq": 3, "statusSince": 0, "kind": "claude",
        });
        let mut agent: Agent = serde_json::from_value(json).unwrap();
        assert_eq!(agent.ask, None, "an older bridge: no ask");
        assert!(serde_json::to_value(&agent).unwrap().get("ask").is_none());
        agent.ask = Some("Run `cargo test`?".to_owned());
        let wire = serde_json::to_value(&agent).unwrap();
        assert_eq!(wire["ask"], "Run `cargo test`?");
        assert_eq!(serde_json::from_value::<Agent>(wire).unwrap(), agent);
    }

    const KNOWN_KINDS: [AgentKind; 4] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Opencode,
        AgentKind::Pi,
    ];

    #[test]
    fn herdr_names_round_trip() {
        for kind in KNOWN_KINDS {
            let name = kind.herdr_name().unwrap();
            assert_eq!(AgentKind::from_herdr(Some(name)), kind, "{name}");
        }
        assert_eq!(AgentKind::Unknown.herdr_name(), None);
    }

    #[test]
    fn unknown_or_missing_herdr_kinds_are_unknown() {
        assert_eq!(AgentKind::from_herdr(Some("aider")), AgentKind::Unknown);
        assert_eq!(AgentKind::from_herdr(Some("")), AgentKind::Unknown);
        assert_eq!(
            AgentKind::from_herdr(Some("Claude")),
            AgentKind::Unknown,
            "case matters"
        );
        assert_eq!(AgentKind::from_herdr(None), AgentKind::Unknown);
    }

    #[test]
    fn herdr_name_is_the_serde_name() {
        for kind in KNOWN_KINDS {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                kind.herdr_name().unwrap(),
            );
        }
    }

    #[test]
    fn ready_covers_idle_and_done() {
        assert!(AgentStatus::Idle.is_ready());
        assert!(AgentStatus::Done.is_ready());
        assert!(!AgentStatus::Blocked.is_ready());
        assert!(!AgentStatus::Working.is_ready());
        assert!(!AgentStatus::Unknown.is_ready());
    }
}
