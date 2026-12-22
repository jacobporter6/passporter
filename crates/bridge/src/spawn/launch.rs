//! The herdr half of starting an agent, whatever asked for it: a tab in
//! the spawn workspace, `agent.start` in it, a bounded wait for the agent
//! to settle, the first prompt and the id the phone's list knows it by.
//!
//! The caller has already decided the agent may start (config, policy,
//! rate limit) and written its audit `execute` line; everything in the
//! [`LaunchPlan`] comes from the bridge, never from the client as is.

use std::path::{Path, PathBuf};
use std::time::Duration;

use herdr::{AgentName, ErrorCode, PaneId, StartAgent};
use protocol::{AgentId, AgentKind, SessionId, SpawnKind};

use crate::server::AppState;

/// What to start, and where.
#[derive(Debug, Clone)]
pub(crate) struct LaunchPlan {
    /// The agent's herdr name: the same for every retry of one request, so
    /// a retry finds the agent an earlier try started.
    pub(crate) name: AgentName,
    /// The agent kind herdr starts.
    pub(crate) kind: SpawnKind,
    /// The folder the tab's shell (and so the agent) starts in.
    pub(crate) cwd: PathBuf,
    /// The new tab's label.
    pub(crate) tab_label: String,
    /// The agent CLI's native arguments; the bridge builds them, never
    /// the client.
    pub(crate) args: Vec<String>,
    /// What is typed into the agent once it has settled, if anything: the
    /// user's prompt after a line per attachment
    /// ([`crate::attachments::prompt_text`]).
    pub(crate) first_prompt: Option<String>,
    /// For a resume, the session `args` start again: an agent found under
    /// the name that herdr reports on another session is not this plan's.
    pub(crate) resumes: Option<SessionId>,
}

/// An agent that is running, by the id the phone opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Launched {
    /// The id the phone's list shows it under.
    pub(crate) agent_id: AgentId,
    /// Whether an earlier try with the same name started it.
    pub(crate) replayed: bool,
    /// Why the first prompt was not (or may not have been) sent.
    pub(crate) prompt_error: Option<String>,
}

/// Why no agent could be handed back.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LaunchError {
    /// herdr could not be reached and nothing happened: the same request
    /// may be tried again.
    #[error("{0}")]
    Unavailable(String),
    /// The agent's name is taken by an agent that does not fit this plan
    /// (another kind, or another folder).
    #[error("the agent's name is taken by an agent for a different request")]
    Conflict,
    /// Something went wrong that the user should hear about; nothing is
    /// retried.
    #[error("{0}")]
    Failed(String),
}

/// Opens a tab, starts the agent in it with `plan.args`, waits for it to
/// settle, sends the first prompt and waits briefly for the registry to
/// list it. A name herdr already knows replays that agent if it fits the
/// plan; a tab the launch made and could not use is closed again.
pub(crate) async fn launch(state: &AppState, plan: LaunchPlan) -> Result<Launched, LaunchError> {
    let spawner = &state.spawner;
    let (tab, pane) = match spawner.tabs.open(&plan.tab_label, &plan.cwd).await {
        Ok((tab, pane)) => (tab, pane.pane_id),
        Err(error) if !error.may_have_taken_effect() => {
            tracing::warn!(%error, "herdr could not open a tab for a new agent");
            return Err(LaunchError::Unavailable(
                "herdr is unavailable; nothing was started.".to_owned(),
            ));
        }
        Err(error) => {
            // herdr may have made the tab without saying so. herdr 0.9.1
            // has tab.get and tab.list to find it by, but the bridge does
            // not look yet: say so rather than guess.
            tracing::warn!(%error, "opening a tab for a new agent failed");
            return Err(LaunchError::Failed(format!(
                "herdr: {error}. No agent was started, but herdr may have opened an empty \
                 {} tab in the {} workspace; close it if so.",
                plan.tab_label,
                spawner.tabs.workspace()
            )));
        }
    };
    let spec = StartAgent {
        name: plan.name.clone(),
        kind: plan.kind.as_str().to_owned(),
        pane,
        args: plan.args.clone(),
        timeout: Some(spawner.settings.start_timeout),
    };
    let started = match spawner.control.start(&spec, spawner.settings.shell).await {
        Ok(agent) => agent,
        Err(error) if error.code() == Some(&ErrorCode::AgentNameTaken) => {
            // An earlier try of this same request started it (the ledger
            // forgot across a restart): open that one, start nothing new.
            spawner.tabs.close(&tab).await;
            return replay_started(state, &plan).await;
        }
        Err(error) if error.may_have_taken_effect() => {
            match spawner.control.agent_named(&plan.name).await {
                Ok(agent) => agent,
                Err(lookup) => {
                    tracing::warn!(%error, %lookup, "agent start was ambiguous and the agent is not there");
                    if lookup.code().is_some_and(ErrorCode::is_not_found) {
                        spawner.tabs.close(&tab).await;
                    }
                    return Err(LaunchError::Failed(format!("herdr: {error}")));
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "agent start failed");
            spawner.tabs.close(&tab).await;
            return Err(LaunchError::Failed(format!("herdr: {error}")));
        }
    };
    tracing::info!(agent = %plan.name, pane = %started.pane_id, tab = %plan.tab_label, kind = plan.kind.as_str(), "agent started from the phone");
    // Settled, a Claude agent has its session, which its id carries: the
    // id the phone opens is the one its list keeps. One deadline covers
    // settling and the first prompt, so the route's budget holds.
    let ready_by = tokio::time::Instant::now() + spawner.settings.ready_wait;
    let settled = spawner
        .control
        .wait_settled(&started.pane_id, spawner.settings.ready_wait)
        .await;
    let prompt_error = match &plan.first_prompt {
        Some(prompt) => first_prompt(state, &started.pane_id, prompt, settled, ready_by)
            .await
            .err(),
        None => None,
    };
    let agent = state
        .control
        .agent(&started.pane_id)
        .await
        .unwrap_or(started);
    launched(state, &agent, false, prompt_error).await
}

/// The launch of `agent`, by the id the phone's list shows.
async fn launched(
    state: &AppState,
    agent: &herdr::Agent,
    replayed: bool,
    prompt_error: Option<String>,
) -> Result<Launched, LaunchError> {
    match listed_id(state, agent).await {
        Some(agent_id) => Ok(Launched {
            agent_id,
            replayed,
            prompt_error,
        }),
        None => Err(LaunchError::Failed(format!(
            "The agent started in herdr pane {}, which the app cannot open.",
            agent.pane_id
        ))),
    }
}

/// Sends the first prompt to the agent in `pane`, given how waiting for
/// it to settle went, retrying a not-yet-ready agent until `deadline`.
/// `Err` says, for the user, why it was not (or may not have been) sent.
async fn first_prompt(
    state: &AppState,
    pane: &PaneId,
    text: &str,
    settled: herdr::Result<herdr::Agent>,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let settings = &state.spawner.settings;
    let asked = || {
        "The agent asked something before it was ready for your prompt: answer it, then send the prompt.".to_owned()
    };
    let not_ready = || {
        "The agent was not ready for your prompt in time; send it from the agent screen.".to_owned()
    };
    match settled {
        Ok(agent) if agent.agent_status == herdr::AgentStatus::Blocked => return Err(asked()),
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(%error, "waiting for a new agent to settle failed");
            return Err(not_ready());
        }
    }
    loop {
        match state.control.prompt(pane, text).await {
            Ok(_) => return Ok(()),
            Err(error) if error.code() == Some(&ErrorCode::AgentBlocked) => return Err(asked()),
            Err(error) if error.may_have_taken_effect() => {
                tracing::warn!(%error, "first prompt delivery is uncertain");
                return Err(format!(
                    "herdr could not confirm your prompt arrived ({error}); check the agent \
                     before sending it again."
                ));
            }
            Err(error)
                if matches!(
                    error.code(),
                    Some(ErrorCode::AgentNotReady | ErrorCode::AgentLaunchPending)
                ) && tokio::time::Instant::now() + settings.poll < deadline =>
            {
                tokio::time::sleep(settings.poll).await;
            }
            Err(error) => {
                tracing::warn!(%error, "first prompt failed");
                return Err(not_ready());
            }
        }
    }
}

/// The answer for a plan whose agent an earlier try already started (its
/// name is taken in herdr, and the ledger forgot the result): that agent,
/// replayed, if it fits the plan; else a conflict.
pub(super) async fn replay_started(
    state: &AppState,
    plan: &LaunchPlan,
) -> Result<Launched, LaunchError> {
    match state.spawner.control.agent_named(&plan.name).await {
        Ok(agent) if !started_for(&agent, plan) => Err(LaunchError::Conflict),
        Ok(agent) => {
            // Whether that try's first prompt went out died with the
            // ledger: never claim it did, never resend it.
            let prompt_error = plan.first_prompt.as_ref().map(|_| {
                "An earlier try of this request started the agent; whether its first prompt \
                 was sent is unknown, so check the agent before sending it again."
                    .to_owned()
            });
            launched(state, &agent, true, prompt_error).await
        }
        Err(error) => {
            tracing::warn!(%error, "looking up an already started agent failed");
            Err(LaunchError::Failed(format!("herdr: {error}")))
        }
    }
}

/// Whether `agent`, found under the name an earlier try gave, fits this
/// launch: the same kind, a pane in (or under) its folder and, for a
/// resume, the session it resumes. Whatever herdr does not report yet is
/// taken to fit. (The first prompt cannot be compared: herdr does not keep
/// it.)
fn started_for(agent: &herdr::Agent, plan: &LaunchPlan) -> bool {
    let session_fits = plan.resumes.as_ref().is_none_or(|resumes| {
        crate::registry::agent_id(agent)
            .ok()
            .and_then(|id| id.session().cloned())
            .is_none_or(|session| session == *resumes)
    });
    session_fits && fits(agent, plan.kind, &plan.cwd)
}

/// Whether `agent` is of `kind` with a pane in (or under) `cwd`, as far as
/// herdr reports either.
fn fits(agent: &herdr::Agent, kind: SpawnKind, cwd: &Path) -> bool {
    let kind_fits = agent
        .kind
        .as_deref()
        .is_none_or(|k| AgentKind::from_herdr(Some(k)) == AgentKind::from(kind));
    let place_fits = agent
        .cwd
        .as_ref()
        .or(agent.foreground_cwd.as_ref())
        .is_none_or(|agent_cwd| agent_cwd.starts_with(cwd));
    kind_fits && place_fits
}

/// The new agent's id as the phone's list will know it. Waits (briefly)
/// for the registry to list the pane under the id herdr's answer gives
/// (with Claude's session, once it has one); at the deadline, the id the
/// registry lists the pane under, if any, else the derived one. `None`
/// for a pane id outside the protocol's charset.
async fn listed_id(state: &AppState, agent: &herdr::Agent) -> Option<AgentId> {
    let settings = &state.spawner.settings;
    let derived = crate::registry::agent_id(agent).ok()?;
    let deadline = tokio::time::Instant::now() + settings.listed_wait;
    loop {
        let listed = state.hub.agent_in(derived.pane()).map(|listed| listed.id);
        if listed.as_ref() == Some(&derived) {
            return Some(derived);
        }
        if tokio::time::Instant::now() >= deadline {
            return Some(listed.unwrap_or(derived));
        }
        tokio::time::sleep(settings.poll.min(Duration::from_millis(50))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(kind: &str, cwd: &str) -> herdr::Agent {
        serde_json::from_value(serde_json::json!({
            "terminal_id": "t1", "pane_id": "w1:p2", "tab_id": "w1:t1", "workspace_id": "w1",
            "agent": kind, "agent_status": "idle", "revision": 1, "focused": false,
            "cwd": cwd,
        }))
        .expect("agent")
    }

    #[test]
    fn an_agent_of_the_same_kind_in_the_folder_fits() {
        let project = Path::new("/home/me/git/gadget");
        assert!(fits(
            &agent("claude", "/home/me/git/gadget"),
            SpawnKind::Claude,
            project
        ));
        assert!(
            fits(
                &agent("claude", "/home/me/git/gadget/src"),
                SpawnKind::Claude,
                project
            ),
            "a folder under it"
        );
    }

    #[test]
    fn an_agent_of_another_kind_does_not_fit() {
        assert!(!fits(
            &agent("codex", "/home/me/git/gadget"),
            SpawnKind::Claude,
            Path::new("/home/me/git/gadget")
        ));
    }

    #[test]
    fn kinds_compare_as_agent_kinds() {
        let project = Path::new("/home/me/git/gadget");
        assert!(fits(
            &agent("codex", "/home/me/git/gadget"),
            SpawnKind::Codex,
            project
        ));
        assert!(
            !fits(
                &agent("aider", "/home/me/git/gadget"),
                SpawnKind::Claude,
                project
            ),
            "an unknown kind"
        );
        let mut unreported = agent("claude", "/home/me/git/gadget");
        unreported.kind = None;
        assert!(
            fits(&unreported, SpawnKind::Claude, project),
            "a kind herdr does not report yet"
        );
    }

    #[test]
    fn a_resume_fits_only_its_own_session() {
        let plan = |resumes: Option<&str>| LaunchPlan {
            name: AgentName::new("pp-89978ef8946fd9a85118b84bee7b4").expect("name"),
            kind: SpawnKind::Claude,
            cwd: PathBuf::from("/home/me/git/gadget"),
            tab_label: "gadget".to_owned(),
            args: Vec::new(),
            first_prompt: None,
            resumes: resumes.map(|id| SessionId::new(id).expect("id")),
        };
        let on = |session: Option<&str>| {
            let mut agent = agent("claude", "/home/me/git/gadget");
            agent.agent_session = session.map(|value| herdr::AgentSession {
                source: "herdr:claude".to_owned(),
                agent: "claude".to_owned(),
                kind: "id".to_owned(),
                value: value.to_owned(),
            });
            agent
        };
        let (s, other) = (
            "bcb59b47-a307-4f07-9239-9e7513f93895",
            "a-different-session",
        );
        assert!(started_for(&on(Some(s)), &plan(Some(s))));
        assert!(started_for(&on(None), &plan(Some(s))), "not reported yet");
        assert!(!started_for(&on(Some(other)), &plan(Some(s))));
        assert!(started_for(&on(Some(other)), &plan(None)), "a spawn");
    }

    #[test]
    fn an_agent_in_another_folder_does_not_fit() {
        let project = Path::new("/home/me/git/gadget");
        assert!(!fits(
            &agent("claude", "/home/me/git/widget"),
            SpawnKind::Claude,
            project
        ));
        assert!(
            !fits(
                &agent("claude", "/home/me/git/gadget-old"),
                SpawnKind::Claude,
                project
            ),
            "a sibling sharing the prefix"
        );
    }
}
