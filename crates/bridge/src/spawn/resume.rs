//! `POST /v1/history/resume`: start an indexed past session again, in a
//! new spawn tab in the folder it ran in.
//!
//! The phone names the session only ([`ResumeRequest`]: kind and id, no
//! arguments, no folder). Order: parse (400 `invalid_request`) → off
//! unless `[spawn]` is configured, `[history]` runs and its `resume` is on
//! (404 `disabled`) → idempotency ledger (its own, keyed like a spawn) →
//! kind against `[spawn] kinds` (422 `unknown_kind`) → the index knows the
//! session and its adapter owns the indexed transcript (404
//! `unknown_session`) → no agent the bridge knows of runs the session
//! (409 `session_live`, see below) → the indexed folder is safe, exists as
//! a real directory and lies in a `[spawn]` project, unless `[history]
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
//! A session is live, and not started again, while a listed agent runs it
//! as far as the bridge knows: herdr reports the session for it, or the
//! bridge matched its transcript by folder (once a thread or summary
//! looked it up), or a resume here started it and herdr still lists that
//! agent, reported session or not ([`Resuming`]). A session run outside
//! herdr, or by an agent whose transcript was never looked up, is not
//! seen.
//!
//! The agent name is `pp-<key>` in resumes' own names
//! ([`resume_name`](super::resume_name)), so a retry the ledger has
//! forgotten finds the agent herdr already has under that name: listed on
//! the session, it is handed back (replayed) without a new start, budget
//! or `execute` line; not listed yet, the launch meets herdr's
//! `agent_name_taken` and replays it the same way.
//!
//! Before the agent starts, its name and session are noted with the
//! threads ([`Threads::note_resumed`]), so a resumed agent herdr reports
//! without a session still reads its own transcript, not one guessed by
//! folder.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use herdr::{AgentName, ErrorCode};
use protocol::{AgentId, AgentKind, ResumeRequest, SessionRef, SpawnRefusal, SpawnResult};
use transcripts::{ResumableId, SessionId};

use super::audit::SpawnEntry;
use super::launch::{self, LaunchPlan};
use super::{
    MAX_ERROR_CHARS, Outcome, answer, audit_execute, audit_result, claim, launched, projects,
    refused, respond, resume_name, unnamed,
};
use crate::actions::Budget;
use crate::actions::audit::Phase;
use crate::actions::ledger::Idempotent;
use crate::config::SpawnConfig;
use crate::history::History;
use crate::registry::Hub;
use crate::server::{AppState, ClientAddr, Principal};
use crate::threads::Threads;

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

/// The sessions resumes here started, for as long as the hub may not
/// show them on their session: herdr reports a resumed agent's session
/// only once it has one (a slow start, a hook that has not fired), and
/// some agents never get one, so without this two resumes of one session
/// (two devices, or a retry under a fresh key) could both start it.
#[derive(Debug, Default)]
pub(super) struct Resuming(Mutex<HashMap<SessionRef, Resume>>);

/// A resume [`Resuming`] keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resume {
    /// Checked and being started: there is nothing in herdr to look for.
    Starting,
    /// Started (or perhaps started) as the agent with herdr name `name`:
    /// live while the hub lists that agent, with or without a session.
    Started {
        name: String,
        /// The hub has listed it: once it no longer does, it is gone.
        seen: bool,
        /// Not listed by then, it never started (or is gone).
        until: Instant,
    },
}

/// A listed agent, as the live check sees it.
#[derive(Debug, Clone)]
struct Listed {
    id: AgentId,
    kind: AgentKind,
    /// Its herdr name, if it has one.
    name: Option<String>,
    /// The session the bridge matched its transcript to by folder, if any.
    matched: Option<protocol::SessionId>,
}

/// What [`Resuming::check`] found for a session.
#[derive(Debug)]
enum Live {
    /// No agent runs it: marked as starting until the claim is settled.
    Free(ResumingClaim),
    /// Only this request's own agent runs it (an earlier try started it).
    Own(AgentId),
    /// Another agent runs it, or another resume is starting it.
    Taken,
}

impl Resuming {
    /// Whether `session` is free to start, given the agents the hub lists
    /// now and `own`, the herdr name this request starts its agent under.
    /// Marks it as starting when free; forgets a started resume whose
    /// agent is gone, moved to another session, or never appeared by its
    /// deadline.
    fn check(
        self: &Arc<Self>,
        session: &SessionRef,
        own: &str,
        listed: &[Listed],
        now: Instant,
    ) -> Live {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let started = match map.get(session).cloned() {
            None => None,
            Some(Resume::Starting) => return Live::Taken,
            Some(Resume::Started { name, seen, until }) => {
                let agent = listed.iter().find(|a| a.name.as_deref() == Some(&*name));
                match agent {
                    // It runs another session now (e.g. after `/clear`).
                    Some(agent) if agent.id.session().is_some_and(|s| *s != session.id) => {
                        map.remove(session);
                        None
                    }
                    Some(_) => {
                        let seen = Resume::Started {
                            name: name.clone(),
                            seen: true,
                            until,
                        };
                        map.insert(session.clone(), seen);
                        Some(name)
                    }
                    None if seen || now >= until => {
                        map.remove(session);
                        None
                    }
                    // Not listed yet: still live, unless this request
                    // started it (the ledger forgot); its launch replays.
                    None if name != own => return Live::Taken,
                    None => None,
                }
            }
        };
        let kind = AgentKind::from(session.kind);
        let holders: Vec<&Listed> = listed
            .iter()
            .filter(|agent| {
                agent.id.session() == Some(&session.id)
                    || (agent.kind == kind && agent.matched.as_ref() == Some(&session.id))
                    || (started.is_some() && agent.name == started)
            })
            .collect();
        match holders.as_slice() {
            [] => {
                map.insert(session.clone(), Resume::Starting);
                Live::Free(ResumingClaim {
                    set: Arc::clone(self),
                    session: session.clone(),
                    name: own.to_owned(),
                    settled: false,
                })
            }
            [first, ..] if holders.iter().all(|a| a.name.as_deref() == Some(own)) => {
                Live::Own(first.id.clone())
            }
            _ => Live::Taken,
        }
    }
}

/// A session marked as starting ([`Resuming::check`]): unmarked on drop,
/// unless [`started`](Self::started) kept it.
#[derive(Debug)]
struct ResumingClaim {
    set: Arc<Resuming>,
    session: SessionRef,
    /// The herdr name the resume starts its agent under.
    name: String,
    settled: bool,
}

impl ResumingClaim {
    /// The agent was (or may have been) started: the session stays live
    /// while the hub lists it ([`Resume::Started`]), and until `grace` has
    /// passed for one not listed yet. `listed`: the hub lists it now.
    fn started(mut self, listed: bool, grace: Duration) {
        let resume = Resume::Started {
            name: self.name.clone(),
            seen: listed,
            until: Instant::now() + grace,
        };
        self.set
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.session.clone(), resume);
        self.settled = true;
    }
}

impl Drop for ResumingClaim {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut map = self.set.0.lock().unwrap_or_else(PoisonError::into_inner);
        if map.get(&self.session) == Some(&Resume::Starting) {
            map.remove(&self.session);
        }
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
    /// A fresh start, or this request's own agent to hand back.
    start: Start,
}

/// Whether a resume starts an agent.
#[derive(Debug)]
enum Start {
    /// Yes: the session is marked as starting until the claim settles.
    Fresh(ResumingClaim),
    /// No: an earlier try of this request started the agent the hub lists
    /// on the session.
    Replay,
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
    let guard = match claim(&state.spawner.resume_ledger, &request) {
        Ok(guard) => guard,
        Err(early) => return early.respond(),
    };
    let budget = Budget::of(&principal, client);
    let answer_within = state.spawner.settings.answer_within;
    let work = tokio::spawn(async move {
        let device = principal.device.as_str();
        let (outcome, audited) =
            decide_and_resume(&state, device, &budget, &config, &history, &request).await;
        if let Some(project) = audited {
            let line = SpawnEntry::resumed(
                Phase::Result,
                device,
                &request,
                &project,
                Some(&outcome.result),
            );
            audit_result(&state.spawner, &line).await;
        }
        guard.finish(&outcome.result, outcome.decided);
        outcome
    });
    answer(answer_within, work).await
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
    let name = match resume_name(&request.idempotency_key) {
        Ok(name) => name,
        Err(error) => return (unnamed(&error), None),
    };
    let checked = {
        let (config, history) = (config.clone(), Arc::clone(history));
        let (hub, threads) = (Arc::clone(&state.hub), Arc::clone(&state.threads));
        let resuming = Arc::clone(&state.spawner.resuming);
        let (request, own) = (request.clone(), name.as_str().to_owned());
        tokio::task::spawn_blocking(move || {
            let known = Known {
                hub: &hub,
                threads: &threads,
                resuming: &resuming,
            };
            resumable(&config, &history, &known, &own, &request)
        })
        .await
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
    let Resumable {
        args,
        cwd,
        label,
        start,
    } = resumable;
    let plan = LaunchPlan {
        name: name.clone(),
        kind,
        cwd,
        tab_label: label.clone(),
        // The adapter's, over the id the index knows: the only native
        // arguments the bridge ever passes.
        args,
        first_prompt: None,
        resumes: Some(request.session.id.clone()),
    };
    // Before the agent starts, so its first thread lookup already knows
    // the session when herdr reports none.
    let settings = &state.spawner.settings;
    state.threads.note_resumed(
        name.as_str(),
        &request.session.id,
        settings.ready_wait + settings.listed_wait,
    );
    let claim = match start {
        Start::Fresh(claim) => claim,
        Start::Replay => {
            // Started already: nothing new starts, so no budget and no
            // `execute` line; the `result` line says it was handed back.
            let outcome = launched(launch::replay_started(state, &plan).await);
            return (outcome, Some(label));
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
    let line = SpawnEntry::resumed(Phase::Execute, device, request, &label, None);
    if let Err(error) = audit_execute(&state.spawner, &line).await {
        tracing::error!(%error, "cannot write the audit log; refusing to resume");
        let outcome = Outcome::undecided("The audit log is unavailable; nothing was started.");
        return (outcome, None);
    }
    // herdr's part: a tab in the session's folder with the agent started
    // on the session, no first prompt.
    let outcome = launched(launch::launch(state, plan).await);
    settle(state, claim, &name, &outcome).await;
    (outcome, Some(label))
}

/// Keeps `claim`'s session live past the request when its agent started,
/// or may have: until the hub has listed it and it is gone again
/// ([`Resuming`]). A resume that started nothing frees the session at once.
async fn settle(state: &AppState, claim: ResumingClaim, name: &AgentName, outcome: &Outcome) {
    let settings = &state.spawner.settings;
    let grace = settings.ready_wait + settings.listed_wait;
    match &outcome.result {
        SpawnResult::Spawned { agent_id, .. } => {
            claim.started(state.hub.agent_in(agent_id.pane()).is_some(), grace);
        }
        // A failure after `agent.start` may have started it anyway.
        SpawnResult::Failed { .. } if outcome.decided => {
            match state.spawner.control.agent_named(name).await {
                Err(error) if error.code().is_some_and(ErrorCode::is_not_found) => drop(claim),
                _ => claim.started(false, grace),
            }
        }
        // herdr unavailable, or the name taken by another request's agent:
        // nothing started.
        _ => drop(claim),
    }
}

/// What the bridge knows of the agents running now, for the live check.
struct Known<'a> {
    hub: &'a Hub,
    threads: &'a Threads,
    resuming: &'a Arc<Resuming>,
}

impl Known<'_> {
    /// Every listed agent, with its herdr name and folder-matched session.
    fn listed(&self) -> Vec<Listed> {
        self.hub
            .agents()
            .into_iter()
            .map(|agent| Listed {
                name: self.hub.placement(agent.id.pane()).and_then(|p| p.name),
                matched: self.threads.session_of(&agent.id),
                kind: agent.kind,
                id: agent.id,
            })
            .collect()
    }
}

/// Whether `request`'s session may start again, and how: steps 3 to 5 of
/// the module docs' order, the session marked in `known.resuming` from
/// step 4 on. `own` is the herdr name this request starts its agent
/// under. `Err` is the refusal. Blocking (the index and the file system).
fn resumable(
    config: &SpawnConfig,
    history: &History,
    known: &Known<'_>,
    own: &str,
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
    // same as a live agent's on that session: two agents under one id,
    // and two writers on one transcript. Hence no resume while an agent
    // runs it, or while another resume is starting it.
    let start = match known
        .resuming
        .check(session, own, &known.listed(), Instant::now())
    {
        Live::Free(claim) => Start::Fresh(claim),
        Live::Own(agent) => {
            tracing::info!(%agent, "a resume the ledger forgot is handed its own agent");
            Start::Replay
        }
        Live::Taken => {
            return Err(refused(
                SpawnRefusal::SessionLive,
                "An agent is running this session already; open it instead.",
            ));
        }
    };
    let (cwd, label) = place(
        config,
        indexed.cwd.as_deref(),
        history.config().resume_outside_projects,
    )?;
    Ok(Resumable {
        args: adapter.resume_args(&id),
        cwd,
        label,
        start,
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

#[cfg(test)]
mod tests {
    use protocol::{ProjectName, SpawnKind};

    use super::*;
    use crate::config::SpawnProject;

    fn outside(result: &Result<(PathBuf, String), SpawnResult>) -> bool {
        matches!(
            result,
            Err(SpawnResult::Refused {
                reason: SpawnRefusal::OutsideProjects,
                ..
            })
        )
    }

    #[test]
    fn only_a_real_existing_folder_is_a_place_to_resume_in() {
        let tmp = tempfile::tempdir().expect("tmp");
        let web = tmp.path().join("web");
        std::fs::create_dir_all(web.join("src")).expect("web");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        let link = tmp.path().join("web-link");
        std::os::unix::fs::symlink(&web, &link).expect("symlink");
        let config = SpawnConfig {
            workspace: "passporter".to_owned(),
            projects: vec![SpawnProject {
                name: ProjectName::new("web").expect("name"),
                path: web.clone(),
            }],
            projects_root: None,
            create_projects: false,
            kinds: vec![SpawnKind::Claude],
            reap_after: None,
        };
        let real = |p: &Path| std::fs::canonicalize(p).expect("canonical");

        let (cwd, label) = place(&config, Some(&web.join("src")), false).expect("in web");
        assert_eq!((cwd, label.as_str()), (real(&web.join("src")), "web"));
        assert!(outside(&place(&config, Some(&elsewhere), false)));
        let (cwd, label) = place(&config, Some(&elsewhere), true).expect("opted in");
        assert_eq!((cwd, label.as_str()), (real(&elsewhere), "elsewhere"));

        // Refused even when outside folders are allowed.
        for outside_ok in [false, true] {
            for cwd in [
                // A symlink, even to a project: it could point anywhere.
                link.clone(),
                // Gone since the session ran.
                tmp.path().join("deleted"),
                // Not absolute, or climbing out.
                PathBuf::from("web"),
                web.join("src/../src"),
            ] {
                assert!(
                    outside(&place(&config, Some(&cwd), outside_ok)),
                    "{} ({outside_ok})",
                    cwd.display()
                );
            }
            assert!(outside(&place(&config, None, outside_ok)), "no folder");
        }
    }

    const OWN: &str = "pp-80000000040008000000000000001";
    const OTHER: &str = "pp-80000000040008000000000000002";
    const S: &str = "bcb59b47-a307-4f07-9239-9e7513f93895";

    fn session(kind: SpawnKind) -> SessionRef {
        SessionRef {
            kind,
            id: protocol::SessionId::new(S).expect("id"),
        }
    }

    /// A listed Claude agent in pane `pane`, herdr reporting `session`.
    fn listed(pane: &str, session: Option<&str>, name: Option<&str>) -> Listed {
        let id = match session {
            Some(session) => format!("{pane}~{session}"),
            None => pane.to_owned(),
        };
        Listed {
            id: id.parse().expect("id"),
            kind: AgentKind::Claude,
            name: name.map(str::to_owned),
            matched: session.map(|s| protocol::SessionId::new(s).expect("id")),
        }
    }

    fn free(live: Live) -> ResumingClaim {
        match live {
            Live::Free(claim) => claim,
            other => panic!("not free: {other:?}"),
        }
    }

    fn taken(live: &Live) -> bool {
        matches!(live, Live::Taken)
    }

    #[test]
    fn a_session_is_resumed_once_at_a_time() {
        let resuming = Arc::new(Resuming::default());
        let now = Instant::now();
        let claude = session(SpawnKind::Claude);
        let first = free(resuming.check(&claude, OWN, &[], now));
        assert!(
            taken(&resuming.check(&claude, OTHER, &[], now)),
            "under way"
        );
        assert!(
            matches!(
                resuming.check(&session(SpawnKind::Codex), OTHER, &[], now),
                Live::Free(_)
            ),
            "another kind's"
        );
        drop(first);
        drop(free(resuming.check(&claude, OTHER, &[], now)));
    }

    #[test]
    fn a_started_resume_stays_live_while_its_agent_is_listed() {
        let resuming = Arc::new(Resuming::default());
        let claude = session(SpawnKind::Claude);
        let now = Instant::now();
        let grace = Duration::from_secs(60);
        free(resuming.check(&claude, OWN, &[], now)).started(false, grace);

        // Not listed yet, within the grace: live for every other key.
        assert!(taken(&resuming.check(&claude, OTHER, &[], now)));
        // Listed without a session: still live.
        let ours = [listed("w1:p3", None, Some(OWN))];
        assert!(taken(&resuming.check(&claude, OTHER, &ours, now)));
        // Gone once seen: free again.
        drop(free(resuming.check(&claude, OTHER, &[], now)));

        // Never listed by the deadline: it never started.
        free(resuming.check(&claude, OWN, &[], now)).started(false, grace);
        let later = Instant::now() + grace;
        drop(free(resuming.check(&claude, OTHER, &[], later)));

        // On another session now: free.
        free(resuming.check(&claude, OWN, &[], now)).started(true, grace);
        let moved = [listed(
            "w1:p3",
            Some("a1b2c3d4-0000-4000-8000-000000000000"),
            Some(OWN),
        )];
        drop(free(resuming.check(&claude, OTHER, &moved, now)));
    }

    #[test]
    fn only_this_requests_own_agent_is_handed_back() {
        let resuming = Arc::new(Resuming::default());
        let claude = session(SpawnKind::Claude);
        let now = Instant::now();
        let ours = listed("w1:p3", Some(S), Some(OWN));
        assert!(matches!(
            resuming.check(&claude, OWN, std::slice::from_ref(&ours), now),
            Live::Own(id) if id == ours.id
        ));
        assert!(taken(&resuming.check(
            &claude,
            OTHER,
            std::slice::from_ref(&ours),
            now
        )));
        // Ours and someone else's on it: live.
        let both = [ours.clone(), listed("w1:p4", Some(S), Some("desk"))];
        assert!(taken(&resuming.check(&claude, OWN, &both, now)));
        // An unnamed agent the bridge matched to it by folder: live.
        let mut matched = listed("w1:p5", None, None);
        matched.matched = Some(protocol::SessionId::new(S).expect("id"));
        assert!(taken(&resuming.check(
            &claude,
            OWN,
            &[matched.clone()],
            now
        )));
        // ... but not for another kind's session of that id.
        matched.kind = AgentKind::Codex;
        assert!(matches!(
            resuming.check(&claude, OWN, &[matched], now),
            Live::Free(_)
        ));
    }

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
