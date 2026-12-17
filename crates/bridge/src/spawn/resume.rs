//! `POST /v1/history/resume`: start an indexed past session again, in a new
//! spawn tab in the folder it ran in.
//!
//! The phone names the session only ([`ResumeRequest`]: kind and id, no
//! arguments, no folder). Order: parse (400 `invalid_request`) → off
//! unless `[spawn]` is configured, `[history]` runs and its `resume` is on
//! (404 `disabled`) → idempotency ledger (its own, keyed like a spawn) →
//! kind against `[spawn] kinds` (422 `unknown_kind`) → the index knows the
//! session and its adapter owns the indexed transcript (404
//! `unknown_session`) → no listed agent has that session (409
//! `session_live`) → the indexed folder is safe, exists as a real
//! directory and lies in a `[spawn]` project, unless `[history]
//! resume_outside_projects` (422 `outside_projects`) → per-device rate
//! limit, spent only now (429) → audit `execute` line → herdr
//! ([`launch`](super::launch::launch)) → audit `result` line.
//!
//! The agent's native arguments are the adapter's
//! [`resume_args`](transcripts::AgentAdapter::resume_args) over the id the
//! index knows, which must be a UUID ([`ResumableId`]): nothing the client
//! sends reaches a command line as is, and no id can read as a flag. A
//! refusal before the audit line starts and audits nothing.
//!
//! The agent name is `pp-<key>` as for a spawn, so a retry the ledger has
//! forgotten replays the agent herdr already has under that name.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use protocol::{ResumeRequest, SpawnRefusal, SpawnResult};
use transcripts::{ResumableId, SessionId};

use super::audit::SpawnEntry;
use super::launch::{self, LaunchError, LaunchPlan};
use super::{MAX_ERROR_CHARS, Outcome, agent_name, projects, refused, respond, still_starting};
use crate::actions::Budget;
use crate::actions::audit::Phase;
use crate::actions::ledger::{Claim, Idempotent};
use crate::config::SpawnConfig;
use crate::history::History;
use crate::registry::Hub;
use crate::server::{AppState, ClientAddr, Principal};

/// Longest tab label made from a folder name outside the projects.
const MAX_LABEL_CHARS: usize = 32;

impl Idempotent for ResumeRequest {
    type Outcome = SpawnResult;

    fn idempotency_key(&self) -> &protocol::IdempotencyKey {
        &self.idempotency_key
    }

    fn replayed(outcome: SpawnResult) -> SpawnResult {
        protocol::SpawnRequest::replayed(outcome)
    }

    fn is_transient(outcome: &SpawnResult) -> bool {
        protocol::SpawnRequest::is_transient(outcome)
    }
}

/// A session that may be started again, and how.
#[derive(Debug)]
struct Resumable {
    /// The adapter's arguments over the index-known id.
    args: Vec<String>,
    /// The folder it ran in, canonical.
    cwd: PathBuf,
    /// The new tab's label: the project's name (or the folder's, outside
    /// the projects). Never a path.
    label: String,
}

/// `POST /v1/history/resume`.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    body: Bytes,
) -> Response {
    let request: ResumeRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
            return respond(&refused(SpawnRefusal::InvalidRequest, message), true);
        }
    };
    let Some((config, history)) = enabled(&state) else {
        let result = refused(
            SpawnRefusal::Disabled,
            "Resuming sessions is off: the bridge config needs [spawn] and [history] with \
             resume on.",
        );
        return respond(&result, true);
    };
    let guard = match state.spawner.resume_ledger.claim(&request) {
        Claim::Fresh(guard) => guard,
        Claim::Replay(result) => return respond(&result, true),
        Claim::Conflict => {
            let result = refused(
                SpawnRefusal::IdempotencyConflict,
                "This idempotency key was already used for a different request.",
            );
            return respond(&result, true);
        }
        Claim::InFlight => return still_starting(),
    };
    let budget = Budget::of(&principal, client);
    let answer_within = state.spawner.settings.answer_within;
    let mut work = tokio::spawn(async move {
        let device = principal.device.as_str();
        let (outcome, audited) =
            decide_and_resume(&state, device, &budget, &config, &history, &request).await;
        if let Some(project) = audited {
            audit_result(&state, device, &request, &project, &outcome.result).await;
        }
        guard.finish(&outcome.result, outcome.decided);
        outcome
    });
    match tokio::time::timeout(answer_within, &mut work).await {
        Ok(Ok(outcome)) => outcome.respond(),
        Ok(Err(error)) => {
            tracing::error!(%error, "resume task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => {
            tracing::info!("resume still under way; the client will ask again");
            still_starting()
        }
    }
}

/// The spawn config and the history service, when resuming is on.
fn enabled(state: &AppState) -> Option<(SpawnConfig, Arc<History>)> {
    let config = state.spawner.settings.config.clone()?;
    let history = state.history.clone()?;
    history.config().resume.then_some((config, history))
}

/// Checks the session (see the module docs for the order), spends the
/// device's rate-limit budget only for one that passes, then audits and
/// launches. With the outcome, the project the `execute` line named, once
/// one was written.
async fn decide_and_resume(
    state: &AppState,
    device: &str,
    budget: &Budget,
    config: &SpawnConfig,
    history: &Arc<History>,
    request: &ResumeRequest,
) -> (Outcome, Option<String>) {
    let kind = request.session.kind;
    if !config.kinds.contains(&kind) {
        let result = refused(
            SpawnRefusal::UnknownKind,
            format!("The bridge does not start {} agents.", kind.label()),
        );
        return (Outcome::decided(result), None);
    }
    let checked = {
        let (config, history, hub) = (config.clone(), Arc::clone(history), Arc::clone(&state.hub));
        let request = request.clone();
        tokio::task::spawn_blocking(move || resumable(&config, &history, &hub, &request)).await
    };
    let resumable = match checked {
        Ok(Ok(resumable)) => resumable,
        Ok(Err(result)) => return (Outcome::decided(result), None),
        Err(error) => {
            tracing::error!(%error, "resume check task failed");
            return (
                Outcome::undecided("The bridge could not check the session."),
                None,
            );
        }
    };
    if let Err(wait) = state.spawner.limit.check(budget) {
        // Transient: the ledger releases the key for a later retry.
        let outcome = Outcome::rate_limited(
            "Too many new agents from this device; retry in a few minutes.",
            wait,
        );
        return (outcome, None);
    }
    if let Err(error) = audit_execute(state, device, request, &resumable.label).await {
        tracing::error!(%error, "cannot write the audit log; refusing to resume");
        let outcome = Outcome::undecided("The audit log is unavailable; nothing was started.");
        return (outcome, None);
    }
    let label = resumable.label.clone();
    (launch_resumed(state, request, resumable).await, Some(label))
}

/// Whether `request`'s session may start again, and how: steps 3 to 5 of
/// the module docs' order. `Err` is the refusal. Blocking (the index and
/// the file system).
fn resumable(
    config: &SpawnConfig,
    history: &History,
    hub: &Hub,
    request: &ResumeRequest,
) -> Result<Resumable, SpawnResult> {
    let session = &request.session;
    let unknown = || {
        refused(
            SpawnRefusal::UnknownSession,
            "The bridge has no past session by that id.",
        )
    };
    // Only a UUID may become an argument; the index holds no other id, so
    // anything else is unknown.
    let id = SessionId::new(session.id.as_str())
        .ok()
        .and_then(|id| ResumableId::new(id).ok())
        .ok_or_else(unknown)?;
    let adapter = history.adapter(session.kind).ok_or_else(unknown)?;
    let indexed = history.lookup(session).ok_or_else(unknown)?;
    if !adapter.owns(&indexed.path) {
        tracing::warn!(kind = session.kind.as_str(), "indexed transcript refused");
        return Err(unknown());
    }
    // A resumed Claude agent may report the session id it had before, so
    // its `AgentId` (and the hook store, keyed by session) would be the
    // same as a live agent's on that session: two agents under one id.
    // Hence no resume while one has it.
    if hub
        .agents()
        .iter()
        .any(|agent| agent.id.session() == Some(&session.id))
    {
        return Err(refused(
            SpawnRefusal::SessionLive,
            "An agent is running this session already; open it instead.",
        ));
    }
    let (cwd, label) = place(
        config,
        indexed.cwd.as_deref(),
        history.config().resume_outside_projects,
    )?;
    Ok(Resumable {
        args: adapter.resume_args(&id),
        cwd,
        label,
    })
}

/// Where the session starts again, and its tab's label: its indexed
/// folder, canonical, which must be absolute without `..`, a real
/// directory (not a symlink) and in a `[spawn]` project, unless
/// `outside_ok`. Blocking.
fn place(
    config: &SpawnConfig,
    cwd: Option<&Path>,
    outside_ok: bool,
) -> Result<(PathBuf, String), SpawnResult> {
    let outside = || {
        refused(
            SpawnRefusal::OutsideProjects,
            "This session ran outside the bridge's projects, so it is not resumed from the phone.",
        )
    };
    let cwd = cwd
        .filter(|cwd| cwd.is_absolute() && !cwd.components().any(|c| c == Component::ParentDir))
        .filter(|cwd| std::fs::symlink_metadata(cwd).is_ok_and(|meta| meta.is_dir()))
        .and_then(|cwd| std::fs::canonicalize(cwd).ok())
        .ok_or_else(outside)?;
    if let Some(project) = projects::containing(config, &cwd) {
        return Ok((cwd, project.name.as_str().to_owned()));
    }
    if outside_ok {
        let label = folder_label(&cwd);
        return Ok((cwd, label));
    }
    Err(outside())
}

/// A tab label from `cwd`'s last component: only ASCII letters, digits,
/// `-`, `_` and `.`, at most [`MAX_LABEL_CHARS`]; `resume` when none is
/// left.
fn folder_label(cwd: &Path) -> String {
    let label: String = cwd
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(MAX_LABEL_CHARS)
        .collect();
    if label.is_empty() {
        "resume".to_owned()
    } else {
        label
    }
}

/// herdr's part: a tab in the session's folder with the agent started on
/// the session ([`launch::launch`]), no first prompt.
async fn launch_resumed(
    state: &AppState,
    request: &ResumeRequest,
    resumable: Resumable,
) -> Outcome {
    let name = match agent_name(&request.idempotency_key) {
        Ok(name) => name,
        Err(error) => {
            tracing::error!(%error, "cannot name a resumed agent");
            return Outcome::decided(SpawnResult::Failed {
                message: "The bridge could not name the agent; nothing was started.".to_owned(),
            });
        }
    };
    let plan = LaunchPlan {
        name,
        kind: request.session.kind,
        cwd: resumable.cwd,
        tab_label: resumable.label,
        // The adapter's, over the id the index knows: the only native
        // arguments the bridge ever passes.
        args: resumable.args,
        first_prompt: None,
    };
    match launch::launch(state, plan).await {
        Ok(launched) => Outcome::decided(SpawnResult::Spawned {
            agent_id: launched.agent_id,
            replayed: launched.replayed,
            prompt_error: launched.prompt_error,
        }),
        Err(LaunchError::Unavailable(message)) => Outcome::undecided(&message),
        Err(LaunchError::Conflict) => Outcome::decided(refused(
            SpawnRefusal::IdempotencyConflict,
            "This idempotency key already started an agent for a different request.",
        )),
        Err(LaunchError::Failed(message)) => Outcome::decided(SpawnResult::Failed { message }),
    }
}

/// The `execute` line, synced before herdr is asked for anything.
async fn audit_execute(
    state: &AppState,
    device: &str,
    request: &ResumeRequest,
    project: &str,
) -> std::io::Result<()> {
    let audit = Arc::clone(&state.spawner.audit);
    let (device, request, project) = (device.to_owned(), request.clone(), project.to_owned());
    tokio::task::spawn_blocking(move || {
        audit.append(&SpawnEntry::resumed(
            Phase::Execute,
            &device,
            &request,
            &project,
            None,
        ))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// The `result` line. Best effort: the resume already happened (or not).
async fn audit_result(
    state: &AppState,
    device: &str,
    request: &ResumeRequest,
    project: &str,
    result: &SpawnResult,
) {
    let audit = Arc::clone(&state.spawner.audit);
    let (device, request, project) = (device.to_owned(), request.clone(), project.to_owned());
    let result = result.clone();
    let written = tokio::task::spawn_blocking(move || {
        audit.append(&SpawnEntry::resumed(
            Phase::Result,
            &device,
            &request,
            &project,
            Some(&result),
        ))
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|written| written);
    if let Err(error) = written {
        tracing::error!(%error, "cannot write a resume audit result line");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_labels_keep_only_plain_characters() {
        assert_eq!(folder_label(Path::new("/home/me/git/alpha")), "alpha");
        assert_eq!(folder_label(Path::new("/tmp/a b\u{1b}[31m")), "ab31m");
        assert_eq!(folder_label(Path::new("/")), "resume");
        assert_eq!(folder_label(Path::new("/x/ü")), "resume");
        assert_eq!(
            folder_label(Path::new(&format!("/x/{}", "n".repeat(100)))).len(),
            MAX_LABEL_CHARS
        );
    }
}
