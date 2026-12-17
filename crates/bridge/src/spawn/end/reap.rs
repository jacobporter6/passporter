//! The idle reaper (`[spawn] reap_after_secs`): ends agents the phone
//! started once they have sat idle or done for that long, so forgotten
//! ones do not pile up in herdr.
//!
//! Every [`ReapSettings::tick`] it looks over the hub's placed agents and
//! picks those offered to End (`can.end`), idle or done, with no pending
//! input, in that state for longer than [`ReapSettings::after`]. Each goes
//! through the same guard as the phone's End ([`close_spawned`]) at the
//! `seq` it was picked at and without confirmation, so an agent that
//! started a turn (or changed at all) since is left alone, and so is a tab
//! the user split. Audited as `reap`.

use std::sync::Arc;
use std::time::Duration;

use protocol::{Agent, Timestamp};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use super::{Close, EndError, Ended, Trigger, close_spawned};
use crate::control::AgentControl;
use crate::registry::Hub;
use crate::shutdown::Shutdown;
use crate::spawn::{SpawnSettings, Spawner};

/// How often the reaper looks, unless a test asks for faster.
pub(crate) const DEFAULT_TICK: Duration = Duration::from_secs(60);

/// When the reaper ends an agent, and how often it looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReapSettings {
    /// How long an agent must have been idle or done (`[spawn]
    /// reap_after_secs`).
    pub(crate) after: Duration,
    /// How often to look.
    pub(crate) tick: Duration,
}

impl ReapSettings {
    /// The reaper's settings, looking every `tick`: `None` (no reaper)
    /// without `[spawn]` or its `reap_after_secs`.
    pub(crate) fn new(spawn: &SpawnSettings, tick: Duration) -> Option<Self> {
        let after = spawn.config.as_ref()?.reap_after?;
        Some(Self { after, tick })
    }
}

/// Starts the reaper; it stops on `shutdown`. The first look is one tick
/// after the start.
pub(crate) fn spawn_reaper(
    settings: ReapSettings,
    spawner: &Arc<Spawner>,
    control: &Arc<dyn AgentControl>,
    hub: &Arc<Hub>,
    shutdown: &Shutdown,
) -> JoinHandle<()> {
    let (spawner, control, hub) = (Arc::clone(spawner), Arc::clone(control), Arc::clone(hub));
    let mut shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(Instant::now() + settings.tick, settings.tick);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = shutdown.wait() => break,
            }
            reap(settings.after, &spawner, control.as_ref(), &hub).await;
        }
    })
}

/// One look: ends every agent [`is_due`] now, one at a time.
async fn reap(after: Duration, spawner: &Spawner, control: &dyn AgentControl, hub: &Hub) {
    let now = crate::registry::now();
    let due: Vec<Close> = hub
        .placed_agents()
        .into_iter()
        .map(|(agent, _)| agent)
        .filter(|agent| is_due(agent, hub.pending(&agent.id).is_some(), now, after))
        .map(|agent| Close {
            agent: agent.id,
            expected_seq: agent.seq,
            confirm: false,
            trigger: Trigger::Reaper,
        })
        .collect();
    for close in due {
        match close_spawned(spawner, control, hub, &close).await {
            Ok(Ended) => tracing::info!(agent = %close.agent, "ended an idle agent"),
            Err(EndError::Refused(reason)) => {
                tracing::debug!(agent = %close.agent, reason = reason.as_str(), "left an agent running");
            }
            Err(EndError::Unavailable(message)) => {
                tracing::warn!(agent = %close.agent, message, "could not end an idle agent");
            }
        }
    }
}

/// Whether `agent` is one to end at `now`: offered to End, idle or done,
/// nothing pending, and in that state for longer than `after`.
fn is_due(agent: &Agent, pending: bool, now: Timestamp, after: Duration) -> bool {
    let after = u64::try_from(after.as_millis()).unwrap_or(u64::MAX);
    agent.can.end
        && agent.status.is_ready()
        && !pending
        && agent.status_since.millis_until(now) > after
}

#[cfg(test)]
mod tests {
    use protocol::{AgentCaps, AgentKind, AgentStatus, Seq};

    use super::*;

    fn agent(status: AgentStatus, since: u64, end: bool) -> Agent {
        Agent {
            id: "w1:p1".parse().expect("id"),
            title: "pp".to_owned(),
            repo: "web".to_owned(),
            worktree: None,
            status,
            seq: Seq(3),
            status_since: Timestamp::from_unix_millis(since),
            unread: false,
            kind: AgentKind::Claude,
            headline: None,
            status_line: None,
            ask: None,
            quiet_done: false,
            can: AgentCaps {
                end,
                ..AgentCaps::default()
            },
        }
    }

    #[test]
    fn only_old_idle_endable_agents_without_pending_input_are_due() {
        let now = Timestamp::from_unix_millis(10_000);
        let after = Duration::from_secs(5);
        for status in [AgentStatus::Idle, AgentStatus::Done] {
            assert!(is_due(&agent(status, 4_999, true), false, now, after));
        }
        assert!(
            !is_due(&agent(AgentStatus::Idle, 5_000, true), false, now, after),
            "exactly `after` is not yet past it"
        );
        assert!(!is_due(
            &agent(AgentStatus::Idle, 9_000, true),
            false,
            now,
            after
        ));
        assert!(!is_due(
            &agent(AgentStatus::Idle, 0, false),
            false,
            now,
            after
        ));
        assert!(!is_due(
            &agent(AgentStatus::Idle, 0, true),
            true,
            now,
            after
        ));
        for status in [
            AgentStatus::Working,
            AgentStatus::Blocked,
            AgentStatus::Unknown,
        ] {
            assert!(
                !is_due(&agent(status, 0, true), false, now, after),
                "{status:?}"
            );
        }
        assert!(
            !is_due(&agent(AgentStatus::Idle, 20_000, true), false, now, after),
            "a clock that went back never makes an agent due"
        );
    }
}
