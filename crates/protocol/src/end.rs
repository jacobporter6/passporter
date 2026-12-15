//! Ending an agent the phone started: `POST /v1/agents/:id/end` closes its
//! herdr tab. Only agents whose [`AgentCaps::end`](crate::AgentCaps::end)
//! is set may be ended; the bridge checks again. Wire shape of the request
//! (inbound, strict):
//!
//! ```json
//! { "idempotencyKey": "9ca09978-ef89-46fd-9a85-118b84bee7b4", "expectedSeq": 12, "confirm": false }
//! ```
//!
//! # Outbox contract
//!
//! As for spawns ([`crate::spawn`]): no response means retry the same key;
//! any 2xx is final for the key. Every [`EndRefusal`] is final for its key.

use serde::{Deserialize, Serialize};

use crate::ids::{IdempotencyKey, Seq};

/// The body of `POST /v1/agents/:id/end`. Inbound: strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EndRequest {
    /// Generated on the device when the user taps End; a retry reuses it.
    pub idempotency_key: IdempotencyKey,
    /// The agent's `seq` the user saw: the bridge refuses as
    /// [`EndRefusal::Stale`] if it has moved on.
    pub expected_seq: Seq,
    /// The user confirmed ending an agent that is working or waiting on a
    /// dialog. Without it such an agent is refused as [`EndRefusal::Busy`].
    #[serde(default)]
    pub confirm: bool,
}

/// What happened to an [`EndRequest`], tagged by `"status"`. Outbound:
/// tolerant, through a flat wire struct (the WASM size budget).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    from = "EndResultWire"
)]
pub enum EndResult {
    /// The agent's tab is closed.
    Ended,
    /// The bridge refused. Nothing was closed.
    Refused {
        /// Machine-readable reason.
        reason: EndRefusal,
        /// Human-readable text. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// A status this app predates; the agent may or may not be gone.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct EndResultWire {
    status: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl From<EndResultWire> for EndResult {
    fn from(wire: EndResultWire) -> Self {
        match wire.status.as_str() {
            "ended" => Self::Ended,
            "refused" => Self::Refused {
                reason: wire
                    .reason
                    .as_deref()
                    .map_or(EndRefusal::Other, EndRefusal::from_wire),
                message: wire.message.unwrap_or_default(),
            },
            _ => Self::Unknown,
        }
    }
}

/// Why an end was [`EndResult::Refused`]. Every reason is final for its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndRefusal {
    /// The agent is working or waiting on a dialog and the request did not
    /// [`confirm`](EndRequest::confirm). Ask the user, then send a new key.
    Busy,
    /// The phone did not start this agent, or its tab holds other panes.
    NotSpawned,
    /// The agent's `seq` moved on since the user decided.
    Stale,
    /// No such agent: it has already gone.
    Gone,
    /// The bridge has no `[spawn]` table.
    Disabled,
    /// The idempotency key was already used for a different request.
    IdempotencyConflict,
    /// A reason this app predates.
    #[serde(other)]
    Other,
}

impl EndRefusal {
    /// Every known reason.
    pub const ALL: [Self; 6] = [
        Self::Busy,
        Self::NotSpawned,
        Self::Stale,
        Self::Gone,
        Self::Disabled,
        Self::IdempotencyConflict,
    ];

    /// The reason's wire name, as serde writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::NotSpawned => "not_spawned",
            Self::Stale => "stale",
            Self::Gone => "gone",
            Self::Disabled => "disabled",
            Self::IdempotencyConflict => "idempotency_conflict",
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

    const KEY: &str = "9ca09978-ef89-46fd-9a85-118b84bee7b4";

    #[test]
    fn requests_are_strict() {
        let parse = |json: &str| serde_json::from_str::<EndRequest>(json);
        let ok = parse(&format!(r#"{{"idempotencyKey":"{KEY}","expectedSeq":3}}"#)).unwrap();
        assert!(!ok.confirm, "unconfirmed unless said");
        assert!(
            parse(&format!(
                r#"{{"idempotencyKey":"{KEY}","expectedSeq":3,"confirm":true,"force":true}}"#
            ))
            .is_err()
        );
        assert!(parse(r#"{"idempotencyKey":"nope","expectedSeq":3}"#).is_err());
        assert!(parse(&format!(r#"{{"idempotencyKey":"{KEY}"}}"#)).is_err());
    }

    #[test]
    fn results_are_tolerant() {
        let parse = |json: &str| serde_json::from_str::<EndResult>(json).unwrap();
        assert_eq!(parse(r#"{"status":"ended","took":4}"#), EndResult::Ended);
        assert_eq!(parse(r#"{"status":"vanished"}"#), EndResult::Unknown);
        assert_eq!(
            parse(r#"{"status":"refused","reason":"moon"}"#),
            EndResult::Refused {
                reason: EndRefusal::Other,
                message: String::new()
            }
        );
        assert!(serde_json::from_str::<EndResult>("{}").is_err());
    }

    #[test]
    fn wire_names_match_serde() {
        for reason in EndRefusal::ALL.into_iter().chain([EndRefusal::Other]) {
            assert_eq!(serde_json::to_value(reason).unwrap(), reason.as_str());
            assert_eq!(EndRefusal::from_wire(reason.as_str()), reason);
        }
        assert_eq!(EndRefusal::from_wire("moon"), EndRefusal::Other);
    }
}
