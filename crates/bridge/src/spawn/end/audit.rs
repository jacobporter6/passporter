//! The audit lines of ending an agent, in the action audit log (design
//! §8): an `execute` line written and synced **before** herdr closes the
//! tab, and a `result` line once that is decided.

use protocol::{AgentId, Seq, Timestamp};
use serde::Serialize;

use super::{EndError, Ended, Trigger};
use crate::actions::audit::Phase;

/// One audit line for ending an agent.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EndEntry<'a> {
    at: Timestamp,
    phase: Phase,
    /// `"end"` for the phone's End, `"reap"` for the idle reaper: tells
    /// these lines from actions' and spawns'.
    kind: &'static str,
    /// The device that asked; none for the reaper.
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<&'a str>,
    /// The request's idempotency key; none for the reaper.
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<&'a str>,
    agent_id: String,
    /// The `seq` the agent was ended at.
    seq: Seq,
    /// Whether ending a busy agent was confirmed.
    confirm: bool,
    /// How it ended, for `result` lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
}

impl<'a> EndEntry<'a> {
    /// A line for ending `agent` at `seq`, asked by `trigger`; `result`
    /// only for [`Phase::Result`].
    pub(super) fn new(
        phase: Phase,
        trigger: &'a Trigger,
        agent: &AgentId,
        seq: Seq,
        confirm: bool,
        result: Option<&Result<Ended, EndError>>,
    ) -> Self {
        let (kind, device, idempotency_key) = match trigger {
            Trigger::Phone {
                device,
                idempotency_key,
            } => ("end", Some(device.as_str()), Some(idempotency_key.as_str())),
            Trigger::Reaper => ("reap", None, None),
        };
        Self {
            at: crate::registry::now(),
            phase,
            kind,
            device,
            idempotency_key,
            agent_id: agent.to_string(),
            seq,
            confirm,
            outcome: result.map(|result| match result {
                Ok(Ended) => "ended".to_owned(),
                Err(EndError::Refused(reason)) => format!("refused: {}", reason.as_str()),
                Err(EndError::Unavailable(_)) => "unavailable".to_owned(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::{EndRefusal, IdempotencyKey};

    use super::*;

    #[test]
    fn lines_name_the_agent_the_device_and_the_outcome() {
        let trigger = Trigger::Phone {
            device: "dev".to_owned(),
            idempotency_key: IdempotencyKey::new("00000000-0000-4000-8000-000000000001")
                .expect("key"),
        };
        let agent: AgentId = "w1:p2".parse().expect("id");
        let line = |result| {
            serde_json::to_value(EndEntry::new(
                Phase::Result,
                &trigger,
                &agent,
                Seq(4),
                true,
                result,
            ))
            .expect("json")
        };
        let execute = serde_json::to_value(EndEntry::new(
            Phase::Execute,
            &trigger,
            &agent,
            Seq(4),
            false,
            None,
        ))
        .expect("json");
        assert_eq!(execute["phase"], "execute");
        assert_eq!(execute["kind"], "end");
        assert_eq!(execute["device"], "dev");
        assert_eq!(execute["agentId"], "w1:p2");
        assert_eq!(execute["seq"], 4);
        assert_eq!(execute["confirm"], false);
        assert!(execute.get("outcome").is_none());
        assert_eq!(line(Some(&Ok(Ended)))["outcome"], "ended");
        assert_eq!(
            line(Some(&Err(EndError::Refused(EndRefusal::Gone))))["outcome"],
            "refused: gone"
        );
        assert_eq!(
            line(Some(&Err(EndError::Unavailable("x"))))["outcome"],
            "unavailable"
        );
    }

    #[test]
    fn the_reaper_writes_reap_lines_without_a_device() {
        let agent: AgentId = "w1:p2".parse().expect("id");
        let line = serde_json::to_value(EndEntry::new(
            Phase::Execute,
            &Trigger::Reaper,
            &agent,
            Seq(7),
            false,
            None,
        ))
        .expect("json");
        assert_eq!(line["kind"], "reap");
        assert_eq!(line["agentId"], "w1:p2");
        assert_eq!(line["seq"], 7);
        assert!(line.get("device").is_none());
        assert!(line.get("idempotencyKey").is_none());
    }
}
