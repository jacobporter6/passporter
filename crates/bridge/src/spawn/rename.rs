//! Renaming an agent the phone started: `POST /v1/agents/{id}/rename`
//! (protocol `rename`) relabels its herdr tab.
//!
//! The registry titles the bridge's own agents with their tab's label
//! (`registry::driver`), so a rename here and one made in herdr are the
//! same thing: the tab's label. Other agents keep the title they report
//! and are never renamed: their tabs are the user's, and their titles do
//! not come from the tab.
//!
//! Order: parse (400) → off without `[spawn]` (404 `disabled`) → the
//! agent, re-read from herdr by pane and session (`gone`) → its name and
//! workspace pass [`is_spawned`] (403 `not_spawned`) → audit `execute`
//! line → `tab.rename` → audit `result` line → the registry re-reads the
//! agent at once ([`Hub::reread`](crate::registry::Hub::reread)), so the phone sees the new title
//! without waiting for a status change.
//!
//! The label is set outright, so a repeat leaves the same label: no
//! idempotency key or ledger. herdr failing is a 503 with `Retry-After`,
//! and a retry is safe. Never from the car (not a car route).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use herdr::ErrorCode;
use protocol::{AgentId, RenameRefusal, RenameRequest, RenameResult, Timestamp};
use serde::Serialize;

use super::MAX_ERROR_CHARS;
use super::end::fresh_placement;
use crate::actions::audit::Phase;
use crate::control::{Resolved, resolve};
use crate::registry::is_spawned;
use crate::server::{AppState, Principal};

/// How long the client is told to wait before trying a rename herdr could
/// not do.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// What the client is told when herdr fails.
const UNAVAILABLE: &str = "herdr is unavailable; the agent was not renamed.";

/// Why a rename did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameError {
    /// Decided: nothing was renamed.
    Refused(RenameRefusal),
    /// herdr or the audit log failed; the client may retry.
    Unavailable(&'static str),
}

/// `POST /v1/agents/{id}/rename`.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(raw): Path<String>,
    body: Bytes,
) -> Response {
    let request: RenameRequest = match serde_json::from_slice(&body) {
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
            RenameRefusal::Disabled,
            "Renaming agents is off: the bridge config has no [spawn] table.",
        ));
    }
    // In its own task, so a client hanging up cannot leave a rename
    // without its audit result line.
    let work =
        tokio::spawn(async move { rename(&state, &principal.device, &agent, &request).await });
    match work.await {
        Ok(Ok(())) => respond(&RenameResult::Renamed),
        Ok(Err(RenameError::Refused(reason))) => respond(&refused(reason, message(reason))),
        Ok(Err(RenameError::Unavailable(message))) => unavailable(message),
        Err(error) => {
            tracing::error!(%error, "rename task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Relabels the tab of `agent` with the request's name, if the bridge
/// started it, audited around `tab.rename`; then has the registry re-read
/// it.
async fn rename(
    state: &AppState,
    device: &str,
    agent: &AgentId,
    request: &RenameRequest,
) -> Result<(), RenameError> {
    let current = spawned(state, agent).await?;
    let name = request.name.as_str();
    let entry = |phase, outcome| RenameEntry {
        at: crate::registry::now(),
        phase,
        kind: "rename",
        device: device.to_owned(),
        agent_id: agent.to_string(),
        name: name.to_owned(),
        outcome,
    };
    if let Err(error) = append(state, entry(Phase::Execute, None)).await {
        tracing::error!(%error, "cannot write the audit log; refusing to rename an agent");
        return Err(RenameError::Unavailable(
            "The audit log is unavailable; the agent was not renamed.",
        ));
    }
    let result = match state
        .spawner
        .control
        .rename_tab(&current.tab_id, name)
        .await
    {
        Ok(()) => Ok(()),
        Err(error) if error.code().is_some_and(ErrorCode::is_not_found) => {
            Err(RenameError::Refused(RenameRefusal::Gone))
        }
        Err(error) => {
            tracing::warn!(%error, tab = %current.tab_id, "renaming an agent's tab failed");
            Err(RenameError::Unavailable(UNAVAILABLE))
        }
    };
    let outcome = match result {
        Ok(()) => "renamed".to_owned(),
        Err(RenameError::Refused(reason)) => format!("refused: {}", reason.as_str()),
        Err(RenameError::Unavailable(_)) => "unavailable".to_owned(),
    };
    if let Err(error) = append(state, entry(Phase::Result, Some(outcome))).await {
        tracing::error!(%error, "cannot write a rename audit result line");
    }
    // Even after a failure: herdr may have renamed it anyway.
    state.hub.reread(&current.pane_id);
    result
}

/// Appends `entry` to the audit log off the runtime (it syncs).
async fn append(state: &AppState, entry: RenameEntry) -> std::io::Result<()> {
    let audit = std::sync::Arc::clone(&state.spawner.audit);
    tokio::task::spawn_blocking(move || audit.append(&entry))
        .await
        .map_err(std::io::Error::other)?
}

/// The agent `id` names as herdr has it now, if the bridge started it:
/// its name and workspace pass [`is_spawned`].
async fn spawned(state: &AppState, id: &AgentId) -> Result<herdr::Agent, RenameError> {
    let agent = match resolve(state.control.as_ref(), id).await {
        Ok(Resolved::Current(agent)) => agent,
        // Another session in its pane: the agent the user meant is gone.
        Ok(Resolved::Moved(_) | Resolved::Gone) => {
            return Err(RenameError::Refused(RenameRefusal::Gone));
        }
        Err(error) => {
            tracing::warn!(%error, "herdr agent lookup failed");
            return Err(RenameError::Unavailable(UNAVAILABLE));
        }
    };
    let spawn_workspace = state
        .spawner
        .settings
        .config
        .as_ref()
        .map(|c| c.workspace.as_str());
    let spawned = state
        .hub
        .placement(id.pane())
        .map(|known| fresh_placement(known, &agent))
        .is_some_and(|placement| is_spawned(&placement, spawn_workspace));
    if spawned {
        Ok(agent)
    } else {
        Err(RenameError::Refused(RenameRefusal::NotSpawned))
    }
}

/// One audit line for a rename (design §8): `execute` before herdr is
/// asked, `result` after.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RenameEntry {
    at: Timestamp,
    phase: Phase,
    /// Always `"rename"`: tells these lines from the others.
    kind: &'static str,
    device: String,
    agent_id: String,
    /// The new name (short, one line, checked like the spawn's).
    name: String,
    /// How it went, for `result` lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
}

fn refused(reason: RenameRefusal, message: impl Into<String>) -> RenameResult {
    RenameResult::Refused {
        reason,
        message: message.into(),
    }
}

/// The text for a refusal.
fn message(reason: RenameRefusal) -> &'static str {
    match reason {
        RenameRefusal::NotSpawned => {
            "Only agents started from the phone can be renamed here; rename the tab in herdr."
        }
        RenameRefusal::Gone => "That agent is gone.",
        RenameRefusal::Disabled | RenameRefusal::Other => "The agent was not renamed.",
    }
}

/// 400 for a request the bridge cannot read.
fn invalid(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(refused(RenameRefusal::Other, message)),
    )
        .into_response()
}

/// 503 with `Retry-After`: herdr or the audit log failed; a retry is safe.
fn unavailable(message: &str) -> Response {
    let body = serde_json::json!({ "status": "unavailable", "message": message });
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(crate::actions::retry_after_secs(RETRY_AFTER)),
    );
    response
}

fn respond(result: &RenameResult) -> Response {
    (status_for(result), Json(result)).into_response()
}

fn status_for(result: &RenameResult) -> StatusCode {
    match result {
        RenameResult::Renamed => StatusCode::OK,
        RenameResult::Refused { reason, .. } => match reason {
            RenameRefusal::NotSpawned => StatusCode::FORBIDDEN,
            RenameRefusal::Gone | RenameRefusal::Disabled => StatusCode::NOT_FOUND,
            RenameRefusal::Other => StatusCode::BAD_REQUEST,
        },
        RenameResult::Unknown => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_has_a_client_error_status() {
        for reason in RenameRefusal::ALL {
            assert!(
                status_for(&refused(reason, "")).is_client_error(),
                "{reason:?}"
            );
        }
        assert_eq!(status_for(&RenameResult::Renamed), StatusCode::OK);
    }

    #[test]
    fn audit_lines_name_the_device_agent_and_name() {
        let line = serde_json::to_value(RenameEntry {
            at: Timestamp::from_unix_millis(5),
            phase: Phase::Result,
            kind: "rename",
            device: "dev".to_owned(),
            agent_id: "w1:p2".to_owned(),
            name: "Login bug".to_owned(),
            outcome: Some("renamed".to_owned()),
        })
        .expect("json");
        assert_eq!(line["kind"], "rename");
        assert_eq!(line["phase"], "result");
        assert_eq!(line["device"], "dev");
        assert_eq!(line["agentId"], "w1:p2");
        assert_eq!(line["name"], "Login bug");
        assert_eq!(line["outcome"], "renamed");
    }
}
