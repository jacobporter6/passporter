//! Ending an agent the phone started: `POST /v1/agents/{id}/end`
//! (protocol `end`) closes its herdr tab.
//!
//! Order: parse (400) → off without `[spawn]` (404 `disabled`) →
//! idempotency ledger (replay, in flight or `idempotency_conflict`) → the
//! close guard ([`close_spawned`]), in its own task so a client hanging up
//! cannot leave an end half-recorded.
//!
//! The guard is the only way the bridge closes an agent's tab, and it
//! closes only a tab the spawn route made: the agent's name and workspace
//! pass [`is_spawned`], and the tab holds that one pane, so a user's split
//! is never closed. It never writes to the [`Hub`]: the agent leaves the
//! list through herdr's `TabClosed` event and the registry's resync. When
//! that was the workspace's last tab and herdr removed the workspace too,
//! the next spawn finds it gone and makes it again
//! ([`Tabs::open`](super::tabs::Tabs::open)).
//!
//! The idle reaper ([`reap`]) ends forgotten agents through the same guard.

mod audit;
pub(crate) mod reap;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use herdr::{AgentStatus, ErrorCode};
use protocol::{AgentId, EndRefusal, EndRequest, EndResult, IdempotencyKey, Seq};

use self::audit::EndEntry;
use super::{MAX_ERROR_CHARS, Spawner};
use crate::actions::audit::Phase;
use crate::actions::ledger::{Claim, Idempotent};
use crate::control::{AgentControl, Resolved, resolve};
use crate::registry::{Hub, Placement, is_spawned};
use crate::server::{AppState, Principal};

/// How long the client is told to wait before asking again about an end
/// still under way, or one herdr could not decide.
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// An [`EndRequest`] for the agent its path names: what the ledger keeps,
/// so one key can never end two agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ending {
    agent: AgentId,
    request: EndRequest,
}

impl Idempotent for Ending {
    type Outcome = EndResult;

    fn idempotency_key(&self) -> &IdempotencyKey {
        &self.request.idempotency_key
    }

    fn replayed(outcome: EndResult) -> EndResult {
        outcome
    }

    /// Every refusal is final for its key (protocol `end`); only an
    /// undecided end, never recorded, leaves it free.
    fn is_transient(_: &EndResult) -> bool {
        false
    }
}

/// Who asked for an end; it names the audit lines.
#[derive(Debug, Clone)]
pub(crate) enum Trigger {
    /// The phone's End control (`POST /v1/agents/{id}/end`).
    Phone {
        /// The device that asked.
        device: String,
        /// The request's idempotency key.
        idempotency_key: IdempotencyKey,
    },
    /// The idle reaper (`[spawn] reap_after_secs`).
    Reaper,
}

/// What [`close_spawned`] is asked to close.
#[derive(Debug, Clone)]
pub(crate) struct Close {
    /// The agent, by pane and session.
    pub(crate) agent: AgentId,
    /// The agent's `seq` the decision was made at.
    pub(crate) expected_seq: Seq,
    /// Ending a working or blocked agent was confirmed.
    pub(crate) confirm: bool,
    /// Who asked.
    pub(crate) trigger: Trigger,
}

/// The agent's tab is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ended;

/// Why [`close_spawned`] did not end the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndError {
    /// Decided: nothing was closed, and the same request never will be.
    Refused(EndRefusal),
    /// herdr or the audit log failed, or herdr could not say whether the
    /// tab closed: undecided, the same key may be retried. The text is for
    /// the client.
    Unavailable(&'static str),
}

/// Closes the tab of the agent `close` names, if the bridge started it and
/// it is still as the caller saw it. In order:
///
/// 1. the agent, re-read from herdr by pane and session (`gone`, or
///    `stale` for another session in the pane);
/// 2. its name and workspace pass [`is_spawned`] (`not_spawned`);
/// 3. its tab holds exactly its own pane (`not_spawned`): never a user's
///    split;
/// 4. its `seq` is the expected one (`stale`);
/// 5. working or blocked only when confirmed (`busy`);
/// 6. audit `execute` line;
/// 7. steps 1 to 5 again, now also requiring the same tab, since herdr
///    may have moved on while the line was synced (a refusal here gets
///    its `result` line);
/// 8. `tab.close`;
/// 9. a close that may have happened counts if `agent.get` no longer
///    finds the agent;
/// 10. audit `result` line.
///
/// herdr has no conditional close, so what changes between the last read
/// in step 7 and `tab.close` is still not seen; step 7 keeps that window
/// to two herdr calls.
///
/// Never writes to the [`Hub`]; it only reads the agent's placement there.
pub(crate) async fn close_spawned(
    spawner: &Spawner,
    control: &dyn AgentControl,
    hub: &Hub,
    close: &Close,
) -> Result<Ended, EndError> {
    let seen = check(spawner, control, hub, close, None).await?;
    if let Err(error) = append(spawner, close, Phase::Execute, None).await {
        tracing::error!(%error, "cannot write the audit log; refusing to end an agent");
        return Err(EndError::Unavailable(
            "The audit log is unavailable; nothing was closed.",
        ));
    }
    let result = match check(spawner, control, hub, close, Some(&seen.tab_id)).await {
        Ok(agent) => close_tab(spawner, control, &agent.tab_id, &close.agent).await,
        Err(refused) => Err(refused),
    };
    if let Err(error) = append(spawner, close, Phase::Result, Some(&result)).await {
        tracing::error!(%error, "cannot write an end audit result line");
    }
    result
}

/// Steps 1 to 5 of [`close_spawned`]: the agent as herdr has it now, if
/// it may be ended as `close` asks. With `tab`, its tab must still be that
/// one (`stale`).
async fn check(
    spawner: &Spawner,
    control: &dyn AgentControl,
    hub: &Hub,
    close: &Close,
    tab: Option<&herdr::TabId>,
) -> Result<herdr::Agent, EndError> {
    let agent = current(control, &close.agent).await?;
    if tab.is_some_and(|tab| *tab != agent.tab_id) {
        return Err(EndError::Refused(EndRefusal::Stale));
    }
    let spawn_workspace = spawner
        .settings
        .config
        .as_ref()
        .map(|c| c.workspace.as_str());
    let placement = hub
        .placement(close.agent.pane())
        .map(|known| fresh_placement(known, &agent));
    if !placement.is_some_and(|placement| is_spawned(&placement, spawn_workspace)) {
        return Err(EndError::Refused(EndRefusal::NotSpawned));
    }
    let tab = match spawner.control.tab(&agent.tab_id).await {
        Ok(tab) => tab,
        Err(error) if error.code().is_some_and(ErrorCode::is_not_found) => {
            return Err(EndError::Refused(EndRefusal::Gone));
        }
        Err(error) => {
            tracing::warn!(%error, "herdr tab lookup failed");
            return Err(EndError::Unavailable(UNAVAILABLE));
        }
    };
    if tab.pane_count != 1 {
        return Err(EndError::Refused(EndRefusal::NotSpawned));
    }
    if Seq(agent.state_change_seq) != close.expected_seq {
        return Err(EndError::Refused(EndRefusal::Stale));
    }
    if matches!(
        agent.agent_status,
        AgentStatus::Working | AgentStatus::Blocked
    ) && !close.confirm
    {
        return Err(EndError::Refused(EndRefusal::Busy));
    }
    Ok(agent)
}

/// What the client is told when herdr fails before anything was closed.
const UNAVAILABLE: &str = "herdr is unavailable; nothing was closed.";

/// Step 1: the agent `id` names, as herdr has it now.
async fn current(control: &dyn AgentControl, id: &AgentId) -> Result<herdr::Agent, EndError> {
    match resolve(control, id).await {
        Ok(Resolved::Current(agent)) => Ok(agent),
        Ok(Resolved::Moved(_)) => Err(EndError::Refused(EndRefusal::Stale)),
        Ok(Resolved::Gone) => Err(EndError::Refused(EndRefusal::Gone)),
        Err(error) => {
            tracing::warn!(%error, "herdr agent lookup failed");
            Err(EndError::Unavailable(UNAVAILABLE))
        }
    }
}

/// The agent's placement as herdr has it now: its live name, tab and
/// workspace, with the workspace label the hub knows only while the
/// workspace is the same one (unknown otherwise, which fails closed).
fn fresh_placement(known: Placement, agent: &herdr::Agent) -> Placement {
    Placement {
        workspace: known
            .workspace
            .filter(|_| known.workspace_id == agent.workspace_id),
        name: agent.name.as_ref().map(|name| name.as_str().to_owned()),
        tab: agent.tab_id.clone(),
        workspace_id: agent.workspace_id.clone(),
    }
}

/// Steps 8 and 9: `tab.close`; a failure that may have closed it anyway
/// (or a tab already gone) is an end if herdr no longer has the agent.
async fn close_tab(
    spawner: &Spawner,
    control: &dyn AgentControl,
    tab: &herdr::TabId,
    agent: &AgentId,
) -> Result<Ended, EndError> {
    let error = match spawner.control.close_tab(tab).await {
        Ok(()) => return Ok(Ended),
        Err(error) => error,
    };
    let unsure = error.may_have_taken_effect() || error.code().is_some_and(ErrorCode::is_not_found);
    if !unsure {
        tracing::warn!(%error, %tab, "closing an agent's tab failed");
        return Err(EndError::Unavailable(UNAVAILABLE));
    }
    match resolve(control, agent).await {
        Ok(Resolved::Gone) => Ok(Ended),
        Ok(Resolved::Current(_) | Resolved::Moved(_)) => {
            tracing::warn!(%error, %tab, "closing an agent's tab failed; the agent is still there");
            Err(EndError::Unavailable(
                "herdr did not close the agent's tab; try again.",
            ))
        }
        Err(recheck) => {
            tracing::warn!(%error, %recheck, %tab, "closing an agent's tab may have failed");
            Err(EndError::Unavailable(
                "herdr did not say whether the agent's tab closed; try again.",
            ))
        }
    }
}

/// Appends an audit line for `close` off the runtime.
async fn append(
    spawner: &Spawner,
    close: &Close,
    phase: Phase,
    result: Option<&Result<Ended, EndError>>,
) -> std::io::Result<()> {
    let audit = Arc::clone(&spawner.audit);
    let close = close.clone();
    let result = result.cloned();
    tokio::task::spawn_blocking(move || {
        audit.append(&EndEntry::new(
            phase,
            &close.trigger,
            &close.agent,
            close.expected_seq,
            close.confirm,
            result.as_ref(),
        ))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// `POST /v1/agents/{id}/end`.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(raw): Path<String>,
    body: Bytes,
) -> Response {
    let request: EndRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
            return invalid(message);
        }
    };
    let Ok(agent) = raw.parse::<AgentId>() else {
        return invalid("That is not an agent id.".to_owned());
    };
    if state.spawner.settings.config.is_none() {
        return respond(&refused(
            EndRefusal::Disabled,
            "Ending agents is off: the bridge config has no [spawn] table.",
        ));
    }
    let ending = Ending { agent, request };
    let guard = match state.spawner.end_ledger.claim(&ending) {
        Claim::Fresh(guard) => guard,
        Claim::Replay(result) => return respond(&result),
        Claim::Conflict => {
            return respond(&refused(
                EndRefusal::IdempotencyConflict,
                "This idempotency key was already used for a different request.",
            ));
        }
        Claim::InFlight => return unavailable("This agent is still being ended; retry shortly."),
    };
    let work = tokio::spawn(async move {
        let close = Close {
            agent: ending.agent,
            expected_seq: ending.request.expected_seq,
            confirm: ending.request.confirm,
            trigger: Trigger::Phone {
                device: principal.device,
                idempotency_key: ending.request.idempotency_key,
            },
        };
        let ended = close_spawned(&state.spawner, state.control.as_ref(), &state.hub, &close).await;
        match ended {
            Ok(Ended) => {
                guard.finish(&EndResult::Ended, true);
                Ok(EndResult::Ended)
            }
            Err(EndError::Refused(reason)) => {
                let result = refused(reason, message(reason));
                guard.finish(&result, true);
                Ok(result)
            }
            Err(EndError::Unavailable(message)) => {
                guard.finish(&EndResult::Unknown, false);
                Err(message)
            }
        }
    });
    match work.await {
        Ok(Ok(result)) => respond(&result),
        Ok(Err(message)) => unavailable(message),
        Err(error) => {
            tracing::error!(%error, "end task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn refused(reason: EndRefusal, message: impl Into<String>) -> EndResult {
    EndResult::Refused {
        reason,
        message: message.into(),
    }
}

/// The text for a refusal the guard decided.
fn message(reason: EndRefusal) -> &'static str {
    match reason {
        EndRefusal::Busy => "The agent is busy; confirm to end it anyway.",
        EndRefusal::NotSpawned => {
            "Only agents started from the phone, alone in their tab, can be ended here."
        }
        EndRefusal::Stale => "The agent changed since you looked; check it and try again.",
        EndRefusal::Gone => "That agent is gone.",
        EndRefusal::Disabled | EndRefusal::IdempotencyConflict | EndRefusal::Other => {
            "The agent was not ended."
        }
    }
}

/// 400 for a request the bridge cannot read.
fn invalid(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(refused(EndRefusal::Other, message)),
    )
        .into_response()
}

/// 503 with `Retry-After`: nothing was decided, retry the same key. The
/// body is a status clients do not know (they read it as undecided).
fn unavailable(message: &str) -> Response {
    let body = serde_json::json!({ "status": "unavailable", "message": message });
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(crate::actions::retry_after_secs(RETRY_AFTER)),
    );
    response
}

fn respond(result: &EndResult) -> Response {
    (status_for(result), Json(result)).into_response()
}

fn status_for(result: &EndResult) -> StatusCode {
    match result {
        EndResult::Ended => StatusCode::OK,
        EndResult::Refused { reason, .. } => match reason {
            EndRefusal::Busy | EndRefusal::Stale => StatusCode::CONFLICT,
            EndRefusal::NotSpawned => StatusCode::FORBIDDEN,
            EndRefusal::Gone | EndRefusal::Disabled => StatusCode::NOT_FOUND,
            EndRefusal::IdempotencyConflict => StatusCode::UNPROCESSABLE_ENTITY,
            EndRefusal::Other => StatusCode::BAD_REQUEST,
        },
        EndResult::Unknown => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> IdempotencyKey {
        IdempotencyKey::new("00000000-0000-4000-8000-000000000001").expect("key")
    }

    #[test]
    fn one_key_never_ends_two_agents() {
        let request = EndRequest {
            idempotency_key: key(),
            expected_seq: Seq(3),
            confirm: false,
        };
        let a = Ending {
            agent: "w1:p1".parse().expect("id"),
            request: request.clone(),
        };
        let b = Ending {
            agent: "w1:p2".parse().expect("id"),
            request,
        };
        assert_eq!(a.idempotency_key(), b.idempotency_key());
        assert_ne!(a, b, "the ledger sees a conflict");
    }

    #[test]
    fn every_refusal_is_final_and_has_its_status() {
        for reason in EndRefusal::ALL {
            assert!(!Ending::is_transient(&refused(reason, "")));
            assert!(
                status_for(&refused(reason, "")).is_client_error(),
                "{reason:?}"
            );
        }
        assert_eq!(status_for(&EndResult::Ended), StatusCode::OK);
    }

    #[tokio::test]
    async fn placements_lose_their_label_when_the_workspace_changed() {
        use herdr::Herdr;
        let fake = herdr::FakeHerdr::new();
        let pane = fake.add_agent("pp-new", "claude", AgentStatus::Idle);
        let agent = fake
            .agent(&herdr::Target::from(&pane))
            .await
            .expect("agent");
        let known = Placement {
            workspace: Some("passporter".to_owned()),
            name: Some("pp-old".to_owned()),
            tab: herdr::TabId::new("w1:t1"),
            workspace_id: agent.workspace_id.clone(),
        };
        let fresh = fresh_placement(known.clone(), &agent);
        assert_eq!(fresh.workspace.as_deref(), Some("passporter"));
        assert_eq!(fresh.name.as_deref(), Some("pp-new"), "the live name");
        assert_eq!(fresh.tab, agent.tab_id);
        let moved = herdr::Agent {
            workspace_id: herdr::WorkspaceId::new("w9"),
            ..agent
        };
        assert_eq!(fresh_placement(known, &moved).workspace, None);
    }
}
