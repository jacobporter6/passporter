//! Starting a new agent from the phone: `GET /v1/projects` and
//! `POST /v1/agents` (protocol `spawn`).
//!
//! The phone names a project from the `[spawn]` allowlist (the configured
//! projects and the repositories under the projects root, see
//! [`projects`]) and an agent kind; everything herdr is asked to do comes
//! from the config. `POST /v1/projects` makes a new project there, when
//! the config allows it. Order:
//! parse (400 `invalid_request`) → off without `[spawn]` (404 `disabled`)
//! → idempotency ledger (replay, in flight or `idempotency_conflict`) →
//! per-device rate limit for a fresh key (429 `rate_limited`, key
//! released) → project and kind against the config (422) → policy: a first
//! prompt starting with `!`, `/` or `#` needs step-up, which the MVP does
//! not have (403 `step_up_required`) → the prompt's attachments must be the
//! device's own and still stored (422 `unknown_attachment`), and come with a
//! prompt (400) → the project folder must exist →
//! audit `execute` line → herdr → audit `result` line.
//!
//! In herdr: a tab in the `[spawn] workspace` (made on first use, unfocused)
//! with its shell in the project folder, labelled with the request's
//! session name (else the project's; the phone shows that label as the
//! agent's title, see `registry::driver`); once that shell is at its prompt,
//! `agent.start` with the name `pp-<key>`, the kind and **no
//! native arguments**, so Claude starts in its normal permission mode and
//! no client input ever reaches a command line. Then wait (boundedly) for
//! the agent to settle (idle, done or blocked), so its id carries Claude's
//! session, and with a first prompt send it with `agent.prompt`, its
//! attachments named before it as for any prompt
//! ([`crate::attachments::prompt_text`]); a
//! prompt that cannot be sent (the agent asks something first, or is not
//! ready in time) is reported in the result, never retried blindly. Last,
//! wait briefly for the registry to list the agent, so the phone can open
//! it straight away, and answer with its id.
//!
//! The agent name comes from the idempotency key, so a retry the ledger
//! has forgotten (a bridge restart) finds herdr's `agent_name_taken`,
//! looks the agent up and replays instead of starting a second one. A tab
//! the spawn made and could not use is closed again. The work after the
//! ledger runs in its own task, so a client hanging up cannot leave a
//! spawn half-recorded. The handler answers within
//! [`SpawnSettings::answer_within`]: with the result, or, for a spawn still
//! under way, a transient "still starting" that the client retries with
//! the same key; the route's own timeout lies beyond that.
//!
//! `POST /v1/agents/{id}/end` closes the tab of an agent started here
//! ([`end`]); `POST /v1/agents/{id}/rename` relabels it ([`rename`]). `POST /v1/history/resume` starts an indexed past session
//! again in a spawn tab ([`resume`]), the same way.

mod audit;
pub mod control;
pub(crate) mod end;
mod launch;
pub(crate) mod projects;
mod rename;
mod resume;
pub(crate) mod tabs;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use herdr::{AgentName, ShellWait};
use protocol::{AgentKind, SpawnOptions, SpawnRefusal, SpawnRequest, SpawnResult};

use self::audit::SpawnEntry;
pub use self::control::SpawnControl;
use self::end::Ending;
use self::launch::{LaunchError, LaunchPlan};
pub use self::projects::Init;
use self::tabs::Tabs;
use crate::actions::Budget;
use crate::actions::audit::{AuditLog, Phase};
use crate::actions::ledger::{Claim, Guard, Idempotent, Ledger};
use crate::actions::retry_after_secs;
use crate::attachments::{self, Attached};
use crate::auth::{RateLimit, RateLimiter};
use crate::config::{SpawnConfig, SpawnProject};
use crate::server::{AppState, ClientAddr, Principal};

/// Longest parse error echoed back to the client.
const MAX_ERROR_CHARS: usize = 200;

/// Prefix of every agent name the bridge gives herdr.
const NAME_PREFIX: &str = "pp";

/// How many hex digits of the idempotency key go into the agent name:
/// all herdr's 32-character limit leaves after the prefix (116 random bits
/// of a v4 key), so two spawns never share a name.
const NAME_KEY_CHARS: usize = AgentName::MAX_LEN - NAME_PREFIX.len() - 1;

/// Settings for starting agents.
#[derive(Debug, Clone)]
pub struct SpawnSettings {
    /// The `[spawn]` table; `None` turns spawning off.
    pub config: Option<SpawnConfig>,
    /// Most finished results remembered for idempotent replay.
    pub idempotency_capacity: usize,
    /// Spawns each device may ask for (design §8: per-device rate limits).
    pub rate: RateLimit,
    /// New projects each device may make.
    pub create_rate: RateLimit,
    /// How a new project's repository is made.
    pub init: Init,
    /// How long a new tab's shell may take to reach its prompt.
    pub shell: ShellWait,
    /// herdr's startup timeout for the agent (`agent.start`).
    pub start_timeout: Duration,
    /// How long the new agent may take to settle before the first prompt.
    pub ready_wait: Duration,
    /// How long to wait for the registry to list the new agent.
    pub listed_wait: Duration,
    /// How often to look again while waiting (not-ready prompts, listing).
    pub poll: Duration,
    /// How long `POST /v1/agents` waits for the spawn before answering
    /// "still starting" (transient: the client asks again with the same
    /// key, and gets the stored result once there is one). [`Self::new`]
    /// makes it every configured wait plus slack, so a typical spawn
    /// answers with its result; a slow herdr (its per-call timeouts come
    /// on top) only costs one more round trip, never a second agent.
    pub answer_within: Duration,
}

impl SpawnSettings {
    /// Defaults: remember 256 results; 6 spawns per 10 minutes and 10 new
    /// projects per hour per device (far above what a person starts, far
    /// below a runaway client); a
    /// 30 s shell wait, herdr's 30 s startup timeout, 60 s for the agent to
    /// settle and 5 s for the registry.
    #[must_use]
    pub fn new(config: Option<SpawnConfig>) -> Self {
        let shell = ShellWait::default();
        let start_timeout = Duration::from_secs(30);
        let ready_wait = Duration::from_secs(60);
        let listed_wait = Duration::from_secs(5);
        Self {
            config,
            idempotency_capacity: 256,
            rate: RateLimit {
                requests: 6,
                window: Duration::from_secs(600),
            },
            create_rate: RateLimit {
                requests: 10,
                window: Duration::from_secs(3600),
            },
            init: Init::default(),
            shell,
            start_timeout,
            ready_wait,
            listed_wait,
            poll: Duration::from_millis(250),
            answer_within: shell.timeout
                + start_timeout
                + ready_wait
                + listed_wait
                + Duration::from_secs(10),
        }
    }

    /// The route's request timeout: comfortably past
    /// [`answer_within`](Self::answer_within), so the handler always
    /// answers first and the client never sees a bare 408.
    #[must_use]
    pub fn route_timeout(&self) -> Duration {
        self.answer_within + Duration::from_secs(10)
    }
}

impl Idempotent for SpawnRequest {
    type Outcome = SpawnResult;

    fn idempotency_key(&self) -> &protocol::IdempotencyKey {
        &self.idempotency_key
    }

    fn replayed(outcome: SpawnResult) -> SpawnResult {
        match outcome {
            SpawnResult::Spawned {
                agent_id,
                prompt_error,
                ..
            } => SpawnResult::Spawned {
                agent_id,
                replayed: true,
                prompt_error,
            },
            other => other,
        }
    }

    fn is_transient(outcome: &SpawnResult) -> bool {
        matches!(outcome, SpawnResult::Refused { reason, .. } if reason.is_transient())
    }
}

/// The ledger, limiter and herdr seam behind the spawn routes.
pub struct Spawner {
    settings: SpawnSettings,
    control: Arc<dyn SpawnControl>,
    ledger: Arc<Ledger<SpawnRequest>>,
    /// Ends of agents started here (`POST /v1/agents/{id}/end`).
    end_ledger: Arc<Ledger<Ending>>,
    /// Resumed past sessions (`POST /v1/history/resume`).
    resume_ledger: Arc<Ledger<protocol::ResumeRequest>>,
    /// The sessions a resume is starting now.
    resuming: Arc<resume::Resuming>,
    limit: RateLimiter<Budget>,
    /// Per-device budget for new projects.
    create_limit: RateLimiter<Budget>,
    audit: Arc<AuditLog>,
    /// Tabs in the spawn workspace, shared with runbook runs.
    tabs: Arc<Tabs>,
}

impl std::fmt::Debug for Spawner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spawner")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl Spawner {
    /// A spawner writing to `audit` (the actions' log, see
    /// [`crate::actions::Actions`]), opening tabs with `tabs` (whose
    /// workspace is the `[spawn]` one).
    pub(crate) fn new(
        settings: SpawnSettings,
        control: Arc<dyn SpawnControl>,
        audit: Arc<AuditLog>,
        tabs: Arc<Tabs>,
    ) -> Self {
        Self {
            ledger: Ledger::new(settings.idempotency_capacity),
            end_ledger: Ledger::new(settings.idempotency_capacity),
            resume_ledger: Ledger::new(settings.idempotency_capacity),
            resuming: Arc::default(),
            limit: RateLimiter::new(settings.rate),
            create_limit: RateLimiter::new(settings.create_rate),
            settings,
            control,
            audit,
            tabs,
        }
    }

    /// The settings it runs with.
    #[must_use]
    pub fn settings(&self) -> &SpawnSettings {
        &self.settings
    }

    /// What the phone may start, looking in the projects root now.
    /// Blocking.
    fn options(&self) -> SpawnOptions {
        let config = self.settings.config.as_ref();
        let listed = config.map(projects::list).unwrap_or_default();
        self.settings
            .config
            .as_ref()
            .map_or_else(SpawnOptions::default, |config| SpawnOptions {
                projects: listed.projects,
                worktrees: listed.worktrees,
                kinds: config.kinds.clone(),
                can_create: config.create_projects,
                templates: if config.create_projects {
                    self.settings.init.templates()
                } else {
                    Vec::new()
                },
            })
    }
}

/// The routes for agents in a spawn tab: starting one (`POST /v1/agents`),
/// ending one (`POST /v1/agents/{id}/end`), renaming one
/// (`POST /v1/agents/{id}/rename`) and resuming a past session
/// (`POST /v1/history/resume`), all waiting on herdr: the
/// server gives them their own timeout ([`SpawnSettings::route_timeout`])
/// and authentication.
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/agents", axum::routing::post(post))
        .route("/agents/{id}/end", axum::routing::post(end::post))
        .route("/agents/{id}/rename", axum::routing::post(rename::post))
        .route("/history/resume", axum::routing::post(resume::post))
}

/// `GET /v1/projects`: the projects and kinds this device may start, and
/// whether it may make a project; all empty when spawning is off.
pub(crate) async fn options(State(state): State<AppState>) -> Response {
    let spawner = Arc::clone(&state.spawner);
    match tokio::task::spawn_blocking(move || spawner.options()).await {
        Ok(options) => Json(options).into_response(),
        Err(error) => {
            tracing::error!(%error, "listing spawn projects failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The project `name` names now ([`projects::resolve`], off the runtime).
async fn resolve(config: &SpawnConfig, name: &protocol::ProjectName) -> Option<SpawnProject> {
    let config = config.clone();
    let name = name.clone();
    tokio::task::spawn_blocking(move || projects::resolve(&config, &name))
        .await
        .ok()
        .flatten()
}

/// An outcome plus whether it is final for the key.
struct Outcome {
    result: SpawnResult,
    /// False when nothing happened and nothing was decided (herdr or the
    /// audit log unavailable first): 503, the same key may be retried.
    decided: bool,
    /// For a rate-limited request: when to try again (`Retry-After`).
    retry_after: Option<Duration>,
}

impl Outcome {
    fn decided(result: SpawnResult) -> Self {
        Self {
            result,
            decided: true,
            retry_after: None,
        }
    }

    fn undecided(message: &str) -> Self {
        Self {
            result: SpawnResult::Failed {
                message: message.to_owned(),
            },
            decided: false,
            retry_after: None,
        }
    }

    fn rate_limited(message: &str, wait: Duration) -> Self {
        Self {
            result: refused(SpawnRefusal::RateLimited, message),
            decided: true,
            retry_after: Some(wait),
        }
    }

    fn respond(&self) -> Response {
        let mut response = respond(&self.result, self.decided);
        if let Some(wait) = self.retry_after {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(retry_after_secs(wait)),
            );
        }
        response
    }
}

/// How long the client is told to wait before asking again about a spawn
/// still under way.
const STILL_STARTING_RETRY: Duration = Duration::from_secs(3);

/// `POST /v1/agents`.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    body: Bytes,
) -> Response {
    let request: SpawnRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
            return respond(&refused(SpawnRefusal::InvalidRequest, message), true);
        }
    };
    let Some(config) = state.spawner.settings.config.clone() else {
        let result = refused(
            SpawnRefusal::Disabled,
            "Starting agents is off: the bridge config has no [spawn] table.",
        );
        return respond(&result, true);
    };
    let guard = match claim(&state.spawner.ledger, &request) {
        Ok(guard) => guard,
        Err(early) => return early.respond(),
    };
    let budget = Budget::of(&principal, client);
    let answer_within = state.spawner.settings.answer_within;
    let work = tokio::spawn(async move {
        let outcome = decide_and_spawn(&state, &principal.device, &budget, &config, &request).await;
        let line = SpawnEntry::new(
            Phase::Result,
            &principal.device,
            &request,
            Some(&outcome.result),
        );
        audit_result(&state.spawner, &line).await;
        guard.finish(&outcome.result, outcome.decided);
        outcome
    });
    answer(answer_within, work).await
}

/// Claims `request`'s key in `ledger`: the guard for a fresh request, else
/// the outcome to answer with (a replay, a conflict or "still starting").
fn claim<R: Idempotent<Outcome = SpawnResult>>(
    ledger: &Arc<Ledger<R>>,
    request: &R,
) -> Result<Guard<R>, Outcome> {
    match ledger.claim(request) {
        Claim::Fresh(guard) => Ok(guard),
        Claim::Replay(result) => Err(Outcome::decided(result)),
        Claim::Conflict => Err(Outcome::decided(refused(
            SpawnRefusal::IdempotencyConflict,
            "This idempotency key was already used for a different request.",
        ))),
        Claim::InFlight => Err(still_starting()),
    }
}

/// The answer for `work`, a start under way in its own task (so a client
/// hanging up cannot leave it half-recorded). Always before the route's
/// timeout: a start still under way keeps its key in flight, and the
/// client asks again with it until the stored result replays (a 408 would
/// leave it guessing).
async fn answer(answer_within: Duration, mut work: tokio::task::JoinHandle<Outcome>) -> Response {
    match tokio::time::timeout(answer_within, &mut work).await {
        Ok(Ok(outcome)) => outcome.respond(),
        Ok(Err(error)) => {
            tracing::error!(%error, "agent start task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => {
            tracing::info!("agent still starting; the client will ask again");
            still_starting().respond()
        }
    }
}

/// The answer for a key whose spawn is still under way: transient, so the
/// client retries the same key and gets the result once it is stored.
fn still_starting() -> Outcome {
    Outcome::rate_limited(
        "This agent is still starting; retry shortly.",
        STILL_STARTING_RETRY,
    )
}

/// Checks `request` against the config and policy, spends the device's
/// rate-limit budget only for a request that passes (so refusals never
/// lock out good spawns), then audits and spawns.
async fn decide_and_spawn(
    state: &AppState,
    device: &str,
    budget: &Budget,
    config: &SpawnConfig,
    request: &SpawnRequest,
) -> Outcome {
    let spawner = &state.spawner;
    let Some(project) = resolve(config, &request.project).await else {
        return Outcome::decided(refused(
            SpawnRefusal::UnknownProject,
            "The bridge has no project by that name.",
        ));
    };
    if !config.kinds.contains(&request.kind) {
        return Outcome::decided(refused(
            SpawnRefusal::UnknownKind,
            format!("The bridge does not start {} agents.", request.kind.label()),
        ));
    }
    if request
        .prompt
        .as_ref()
        .is_some_and(protocol::PromptText::is_elevated)
    {
        return Outcome::decided(refused(
            SpawnRefusal::StepUpRequired,
            "First prompts starting with !, / or # need confirmation, which this version \
             can't do yet; send it once the agent is open.",
        ));
    }
    let attached = match attached(state, device, request) {
        Ok(attached) => attached,
        Err(refusal) => return Outcome::decided(refusal),
    };
    if !tokio::fs::metadata(&project.path)
        .await
        .is_ok_and(|meta| meta.is_dir())
    {
        tracing::warn!(project = %project.name, path = %project.path.display(), "spawn project folder missing");
        return Outcome::decided(SpawnResult::Failed {
            message: format!("The folder for {} is missing on the bridge.", project.name),
        });
    }
    if let Err(wait) = spawner.limit.check(budget) {
        // Transient: the ledger releases the key for a later retry.
        return Outcome::rate_limited(
            "Too many new agents from this device; retry in a few minutes.",
            wait,
        );
    }
    let line = SpawnEntry::new(Phase::Execute, device, request, None).attached(&attached);
    if let Err(error) = audit_execute(spawner, &line).await {
        tracing::error!(%error, "cannot write the audit log; refusing to spawn");
        return Outcome::undecided("The audit log is unavailable; nothing was started.");
    }
    state.attachments.sent(&attached);
    // herdr's part: a tab in the project's folder, labelled with the
    // session's name (else the project's), the agent started there, first
    // prompt, listing.
    let tab_label = request
        .name
        .as_ref()
        .map_or(project.name.as_str(), protocol::SessionName::as_str)
        .to_owned();
    start(state, &request.idempotency_key, |name| LaunchPlan {
        name,
        kind: request.kind,
        cwd: project.path.clone(),
        tab_label,
        // Fixed: no native arguments, ever. Claude starts in its normal
        // permission mode, and nothing from the client reaches a command.
        args: Vec::new(),
        first_prompt: request.prompt.as_ref().map(|prompt| {
            attachments::prompt_text(prompt.as_str(), AgentKind::from(request.kind), &attached)
        }),
        resumes: None,
    })
    .await
}

/// The stored attachments `request`'s first prompt carries, or the refusal:
/// one is not `device`'s or no longer stored, or there is no prompt for
/// them to go with.
fn attached(
    state: &AppState,
    device: &str,
    request: &SpawnRequest,
) -> Result<Vec<Attached>, SpawnResult> {
    if request.prompt.is_none() && !request.attachments.is_empty() {
        return Err(refused(
            SpawnRefusal::InvalidRequest,
            "Attachments need a first prompt to go with.",
        ));
    }
    state
        .attachments
        .resolve(device, request.attachments.as_slice())
        .map_err(|missing| {
            refused(
                SpawnRefusal::UnknownAttachment,
                format!(
                    "Attachment {missing} is not available (expired, or never uploaded from \
                     this device); attach it again."
                ),
            )
        })
}

/// Names the agent after `key` ([`agent_name`]) and launches `plan` with
/// that name ([`launch::launch`]): the outcome for the key.
async fn start(
    state: &AppState,
    key: &protocol::IdempotencyKey,
    plan: impl FnOnce(AgentName) -> LaunchPlan,
) -> Outcome {
    let name = match agent_name(key) {
        Ok(name) => name,
        Err(error) => return unnamed(&error),
    };
    launched(launch::launch(state, plan(name)).await)
}

/// The outcome for a key whose agent could not be named.
fn unnamed(error: &herdr::InvalidAgentName) -> Outcome {
    tracing::error!(%error, "cannot name a new agent");
    Outcome::decided(SpawnResult::Failed {
        message: "The bridge could not name the agent; nothing was started.".to_owned(),
    })
}

/// The outcome for a key from how its launch went.
fn launched(launched: Result<launch::Launched, LaunchError>) -> Outcome {
    match launched {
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

/// `pp-<the key's last 29 hex digits>`: unique per spawn request, and the
/// same for every retry of it (the tab carries the name people read). Always
/// a valid herdr name: the key is lowercase hex.
pub(crate) fn agent_name(
    key: &protocol::IdempotencyKey,
) -> Result<AgentName, herdr::InvalidAgentName> {
    name_for(key, 0)
}

/// A resume's agent name: as [`agent_name`], with the first of the 29 hex
/// digits flipped ([`RESUME_TAG`]). Resumes have their own names, so a key
/// used for a spawn and for a resume never finds the other route's agent;
/// the name keeps the shape every phone-started agent has.
pub(crate) fn resume_name(
    key: &protocol::IdempotencyKey,
) -> Result<AgentName, herdr::InvalidAgentName> {
    name_for(key, RESUME_TAG)
}

/// Combined (exclusive or) into the first hex digit of a resume's agent
/// name.
const RESUME_TAG: u32 = 0x8;

/// `pp-` and the key's last [`NAME_KEY_CHARS`] hex digits, the first one
/// combined with `tag` by exclusive or.
fn name_for(
    key: &protocol::IdempotencyKey,
    tag: u32,
) -> Result<AgentName, herdr::InvalidAgentName> {
    let hex: Vec<char> = key.as_str().chars().filter(|c| *c != '-').collect();
    let mut tail = hex[hex.len().saturating_sub(NAME_KEY_CHARS)..]
        .iter()
        .copied();
    let first = tail
        .next()
        .and_then(|c| c.to_digit(16))
        .and_then(|d| char::from_digit(d ^ tag, 16));
    let tail: String = first.into_iter().chain(tail).collect();
    AgentName::new(format!("{NAME_PREFIX}-{tail}"))
}

/// Whether some agent started from the phone could have a name starting
/// with `prefix`: every such name is `pp-` and lowercase hex
/// ([`agent_name`]). The push config refuses quiet name prefixes that do.
pub(crate) fn may_name(prefix: &str) -> bool {
    let fixed = format!("{NAME_PREFIX}-");
    match prefix.strip_prefix(fixed.as_str()) {
        Some(key) => {
            key.len() <= NAME_KEY_CHARS
                && key
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        }
        None => fixed.starts_with(prefix),
    }
}

fn refused(reason: SpawnRefusal, message: impl Into<String>) -> SpawnResult {
    SpawnResult::Refused {
        reason,
        message: message.into(),
    }
}

/// Appends `line` to the audit log and syncs it, off the runtime: for an
/// `execute` line, which must be written before herdr is asked anything.
async fn audit_execute(spawner: &Spawner, line: &SpawnEntry<'_>) -> std::io::Result<()> {
    // Serialized here, as is, so the blocking task owns it.
    let line = serde_json::value::to_raw_value(line).map_err(std::io::Error::other)?;
    let audit = Arc::clone(&spawner.audit);
    tokio::task::spawn_blocking(move || audit.append(&line))
        .await
        .map_err(std::io::Error::other)?
}

/// Appends a `result` line. Best effort: the agent already started (or
/// not).
async fn audit_result(spawner: &Spawner, line: &SpawnEntry<'_>) {
    if let Err(error) = audit_execute(spawner, line).await {
        tracing::error!(%error, "cannot write a spawn audit result line");
    }
}

fn respond(result: &SpawnResult, decided: bool) -> Response {
    let status = if decided {
        status_for(result)
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(result)).into_response()
}

fn status_for(result: &SpawnResult) -> StatusCode {
    match result {
        SpawnResult::Spawned { .. } | SpawnResult::Failed { .. } => StatusCode::OK,
        SpawnResult::Refused { reason, .. } => match reason {
            SpawnRefusal::InvalidRequest => StatusCode::BAD_REQUEST,
            SpawnRefusal::Disabled | SpawnRefusal::UnknownSession => StatusCode::NOT_FOUND,
            SpawnRefusal::StepUpRequired => StatusCode::FORBIDDEN,
            SpawnRefusal::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            SpawnRefusal::SessionLive => StatusCode::CONFLICT,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        },
        SpawnResult::Unknown => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use protocol::IdempotencyKey;

    use super::*;

    #[test]
    fn may_name_matches_exactly_the_prefixes_of_phone_agent_names() {
        let key = IdempotencyKey::new("3f2b8c1e-9d4a-4b7f-8e6c-5a1d2f3e4b5c").expect("key");
        let name = agent_name(&key).expect("name");
        for end in 0..=name.as_str().len() {
            assert!(may_name(&name.as_str()[..end]), "{}", &name.as_str()[..end]);
        }
        for other in [
            "impl-",
            "rev-",
            "ppx",
            "pp-z",
            "pp-A",
            "p-",
            &format!("{name}0"),
        ] {
            assert!(!may_name(other), "{other}");
        }
    }

    #[test]
    fn agent_names_are_valid_and_stable_per_key() {
        let key = IdempotencyKey::new("9ca09978-ef89-46fd-9a85-118b84bee7b4").expect("key");
        let name = agent_name(&key).expect("valid");
        assert_eq!(name.as_str(), "pp-09978ef8946fd9a85118b84bee7b4");
        assert_eq!(name.as_str().len(), AgentName::MAX_LEN);
        assert_eq!(agent_name(&key), Ok(name), "the same for a retry");
        let other = IdempotencyKey::new("9ca09978-ef89-46fd-9a85-118b84bee7b5").expect("key");
        assert_ne!(agent_name(&other), agent_name(&key));
    }

    #[test]
    fn resumes_have_their_own_names_of_the_same_shape() {
        let key = IdempotencyKey::new("9ca09978-ef89-46fd-9a85-118b84bee7b4").expect("key");
        let name = resume_name(&key).expect("valid");
        assert_eq!(name.as_str(), "pp-89978ef8946fd9a85118b84bee7b4");
        assert_ne!(Ok(name.clone()), agent_name(&key), "never the spawn's");
        assert_eq!(resume_name(&key), Ok(name.clone()), "the same for a retry");
        assert!(may_name(name.as_str()));
        let high = IdempotencyKey::new("9caf9978-ef89-46fd-9a85-118b84bee7b4").expect("key");
        assert_eq!(
            resume_name(&high).expect("valid").as_str(),
            "pp-79978ef8946fd9a85118b84bee7b4"
        );
    }

    #[test]
    fn the_handler_answers_before_the_route_times_out() {
        let settings = SpawnSettings::new(None);
        assert!(
            settings.answer_within
                > settings.shell.timeout
                    + settings.start_timeout
                    + settings.ready_wait
                    + settings.listed_wait
        );
        assert!(settings.route_timeout() > settings.answer_within);
    }

    #[test]
    fn replays_keep_the_agent_and_say_so() {
        let spawned = SpawnResult::Spawned {
            agent_id: "w1:p2".parse().expect("id"),
            replayed: false,
            prompt_error: None,
        };
        assert!(matches!(
            SpawnRequest::replayed(spawned),
            SpawnResult::Spawned { replayed: true, .. }
        ));
        let limited = refused(SpawnRefusal::RateLimited, "");
        assert!(SpawnRequest::is_transient(&limited));
        assert!(!SpawnRequest::is_transient(&refused(
            SpawnRefusal::UnknownProject,
            ""
        )));
    }

    #[test]
    fn resume_refusals_have_their_own_statuses() {
        for (reason, status) in [
            (SpawnRefusal::UnknownSession, StatusCode::NOT_FOUND),
            (SpawnRefusal::SessionLive, StatusCode::CONFLICT),
            (
                SpawnRefusal::OutsideProjects,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            assert_eq!(status_for(&refused(reason, "")), status, "{reason:?}");
            assert!(!SpawnRequest::is_transient(&refused(reason, "")));
        }
    }
}
