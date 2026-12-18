//! Renaming an agent the phone started: `POST /v1/agents/:id/rename`
//! relabels its herdr tab, whose label is the agent's title (as it is for
//! a tab renamed in herdr itself). Only agents whose
//! [`AgentCaps::rename`](crate::AgentCaps::rename) is set may be renamed;
//! the bridge checks again. Wire shape of the request (inbound, strict):
//!
//! ```json
//! { "name": "Fix login bug" }
//! ```
//!
//! The name is a [`SessionName`], as at spawn. Renaming sets the label
//! outright, so sending the same request twice leaves the same label: it
//! needs no idempotency key, and a retry after no answer is safe.

use serde::{Deserialize, Serialize};

use crate::spawn::SessionName;

/// The body of `POST /v1/agents/:id/rename`. Inbound: strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenameRequest {
    /// The agent's new name: its tab's label, and its title on the phone.
    pub name: SessionName,
}

/// What happened to a [`RenameRequest`], tagged by `"status"`. Outbound:
/// tolerant, through a flat wire struct (the WASM size budget).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    from = "RenameResultWire"
)]
pub enum RenameResult {
    /// The tab carries the new name; the agent list follows at once.
    Renamed,
    /// The bridge refused. Nothing was renamed.
    Refused {
        /// Machine-readable reason.
        reason: RenameRefusal,
        /// Human-readable text. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// A status this app predates; the agent may or may not be renamed.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct RenameResultWire {
    status: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl From<RenameResultWire> for RenameResult {
    fn from(wire: RenameResultWire) -> Self {
        match wire.status.as_str() {
            "renamed" => Self::Renamed,
            "refused" => Self::Refused {
                reason: wire
                    .reason
                    .as_deref()
                    .map_or(RenameRefusal::Other, RenameRefusal::from_wire),
                message: wire.message.unwrap_or_default(),
            },
            _ => Self::Unknown,
        }
    }
}

/// Why a rename was [`RenameResult::Refused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenameRefusal {
    /// The phone did not start this agent: its tab is the user's.
    NotSpawned,
    /// No such agent: it has gone, or another session runs in its pane.
    Gone,
    /// The bridge has no `[spawn]` table.
    Disabled,
    /// A reason this app predates, or a request the bridge could not read.
    #[serde(other)]
    Other,
}

impl RenameRefusal {
    /// Every known reason.
    pub const ALL: [Self; 3] = [Self::NotSpawned, Self::Gone, Self::Disabled];

    /// The reason's wire name, as serde writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotSpawned => "not_spawned",
            Self::Gone => "gone",
            Self::Disabled => "disabled",
            Self::Other => "other",
        }
    }

    /// A wire name back to its reason, [`Self::Other`] for one this app
    /// predates.
    #[must_use]
    pub fn from_wire(name: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == name)
            .unwrap_or(Self::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_strict_and_take_a_session_name() {
        let parse = |json: &str| serde_json::from_str::<RenameRequest>(json);
        let ok = parse(r#"{"name":"  Fix login bug "}"#).unwrap();
        assert_eq!(ok.name.as_str(), "Fix login bug", "trimmed");
        for bad in [
            r#"{"name":"x","tab":"w1:t1"}"#,
            r#"{"name":""}"#,
            r#"{"name":"a\u001b[2J"}"#,
            r#"{"name":"two\nlines"}"#,
            r"{}",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!(r#"{{"name":"{}"}}"#, "n".repeat(41));
        assert!(parse(&long).is_err());
    }

    #[test]
    fn results_are_tolerant() {
        let parse = |json: &str| serde_json::from_str::<RenameResult>(json).unwrap();
        assert_eq!(
            parse(r#"{"status":"renamed","took":4}"#),
            RenameResult::Renamed
        );
        assert_eq!(parse(r#"{"status":"vanished"}"#), RenameResult::Unknown);
        assert_eq!(
            parse(r#"{"status":"refused","reason":"moon"}"#),
            RenameResult::Refused {
                reason: RenameRefusal::Other,
                message: String::new()
            }
        );
        assert!(serde_json::from_str::<RenameResult>("{}").is_err());
    }

    #[test]
    fn wire_names_match_serde() {
        for reason in RenameRefusal::ALL.into_iter().chain([RenameRefusal::Other]) {
            assert_eq!(serde_json::to_value(reason).unwrap(), reason.as_str());
            assert_eq!(RenameRefusal::from_wire(reason.as_str()), reason);
        }
        assert_eq!(RenameRefusal::from_wire("moon"), RenameRefusal::Other);
    }
}
