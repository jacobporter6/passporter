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
//! `session_live`; nor while another resume of it is under way) → the
//! indexed folder is safe, exists as a real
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

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use protocol::{ResumeRequest, SessionRef, SpawnRefusal, SpawnResult};
use transcripts::{ResumableId, SessionId};

use super::audit::SpawnEntry;
use super::launch::LaunchPlan;
use super::{
    MAX_ERROR_CHARS, Outcome, answer, audit_execute, audit_result, claim, projects, refused,
    respond, start,
};
use crate::actions::Budget;
use crate::actions::audit::Phase;
use crate::actions::ledger::Idempotent;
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

/// The sessions a resume is starting now. The hub lists a resumed agent
/// only once herdr reports it, so without this two resumes of one session
/// (two devices, or a retry under a fresh key) could both start it.
#[derive(Debug, Default)]
pub(super) struct Resuming(Mutex<HashSet<SessionRef>>);

impl Resuming {
    /// Marks `session` as being resumed until the claim drops; `None` when
    /// a resume of it is under way already.
    fn claim(self: &Arc<Self>, session: &SessionRef) -> Option<ResumingClaim> {
        let fresh = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session.clone());
        fresh.then(|| ResumingClaim {
            set: Arc::clone(self),
            session: session.clone(),
        })
    }
}

/// A session marked as being resumed ([`Resuming::claim`]); unmarked on
/// drop.
#[derive(Debug)]
struct ResumingClaim {
    set: Arc<Resuming>,
    session: SessionRef,
}

impl Drop for ResumingClaim {
    fn drop(&mut self) {
        self.set
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.session);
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
    /// Held until herdr has been asked, so no other resume starts it too.
    claim: ResumingClaim,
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
    let checked = {
        let (config, history, hub) = (config.clone(), Arc::clone(history), Arc::clone(&state.hub));
        let resuming = Arc::clone(&state.spawner.resuming);
        let request = request.clone();
        tokio::task::spawn_blocking(move || resumable(&config, &history, &hub, &resuming, &request))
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
    if let Err(wait) = state.spawner.limit.check(budget) {
        // Transient: the ledger releases the key for a later retry.
        let outcome = Outcome::rate_limited(
            "Too many new agents from this device; retry in a few minutes.",
            wait,
        );
        return (outcome, None);
    }
    let Resumable {
        args,
        cwd,
        label,
        claim: _resuming,
    } = resumable;
    let line = SpawnEntry::resumed(Phase::Execute, device, request, &label, None);
    if let Err(error) = audit_execute(&state.spawner, &line).await {
        tracing::error!(%error, "cannot write the audit log; refusing to resume");
        let outcome = Outcome::undecided("The audit log is unavailable; nothing was started.");
        return (outcome, None);
    }
    // herdr's part: a tab in the session's folder with the agent started
    // on the session, no first prompt.
    let outcome = start(state, &request.idempotency_key, |name| LaunchPlan {
        name,
        kind: request.session.kind,
        cwd,
        tab_label: label.clone(),
        // The adapter's, over the id the index knows: the only native
        // arguments the bridge ever passes.
        args,
        first_prompt: None,
    })
    .await;
    (outcome, Some(label))
}

/// Whether `request`'s session may start again, and how: steps 3 to 5 of
/// the module docs' order, the session marked in `resuming` from step 4
/// on. `Err` is the refusal. Blocking (the index and the file system).
fn resumable(
    config: &SpawnConfig,
    history: &History,
    hub: &Hub,
    resuming: &Arc<Resuming>,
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
    // Hence no resume while one has it, or while another resume is
    // starting one the hub does not list yet.
    let live = || {
        refused(
            SpawnRefusal::SessionLive,
            "An agent is running this session already; open it instead.",
        )
    };
    let claim = resuming.claim(session).ok_or_else(live)?;
    if hub
        .agents()
        .iter()
        .any(|agent| agent.id.session() == Some(&session.id))
    {
        return Err(live());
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
        claim,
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

    #[test]
    fn a_session_is_resumed_once_at_a_time() {
        let resuming = Arc::new(Resuming::default());
        let session = SessionRef {
            kind: SpawnKind::Claude,
            id: protocol::SessionId::new("bcb59b47-a307-4f07-9239-9e7513f93895").expect("id"),
        };
        let first = resuming.claim(&session).expect("first");
        assert!(resuming.claim(&session).is_none(), "under way");
        let other = SessionRef {
            kind: SpawnKind::Codex,
            ..session.clone()
        };
        assert!(resuming.claim(&other).is_some(), "another kind's");
        drop(first);
        assert!(resuming.claim(&session).is_some(), "done");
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
