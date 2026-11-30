//! Where agents may start: the configured `[spawn] projects`, plus every
//! git repository directly under `[spawn] projects_root`, found each time
//! the phone asks (so a fresh clone shows up without a restart); and
//! making a new, empty project there (`POST /v1/projects`, opt-in with
//! `create_projects`).
//!
//! The phone only ever sends a [`ProjectName`]: a lowercase slug with no
//! `/` or `.`, so `<root>/<name>` is always a direct child of the root.
//! A child counts as a project only if it is a real directory (not a
//! symlink, which could point anywhere) holding a `.git` directory or file
//! (a worktree's). Folders whose names are not valid project names are
//! skipped, never renamed. Paths never leave the bridge.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use protocol::{CreateProjectRequest, CreateProjectResult, ProjectName, SpawnRefusal};
use tokio::process::Command;

use super::audit::ProjectEntry;
use crate::actions::Budget;
use crate::actions::audit::Phase;
use crate::actions::retry_after_secs;
use crate::config::{SpawnConfig, SpawnProject};
use crate::server::{AppState, ClientAddr, Principal};

/// Most repositories listed from the projects root (the first by name).
pub(crate) const MAX_FOUND: usize = 200;

/// Most entries of the projects root looked at, so a huge folder cannot
/// stall a listing.
const MAX_SCANNED: usize = 4096;

/// Longest parse error echoed back to the client.
const MAX_ERROR_CHARS: usize = 200;

/// Every project the phone may pick: the configured ones in config order,
/// then the repositories under the root by name, without the names a
/// configured project already has. Blocking (reads the root).
pub(crate) fn names(config: &SpawnConfig) -> Vec<ProjectName> {
    let mut names: Vec<ProjectName> = config.projects.iter().map(|p| p.name.clone()).collect();
    if let Some(root) = &config.projects_root {
        let configured = names.clone();
        names.extend(
            found(root)
                .into_iter()
                .filter(|name| !configured.contains(name)),
        );
    }
    names
}

/// The project called `name`: a configured one, else a repository under
/// the root. `None` when there is no such project. Blocking.
pub(crate) fn resolve(config: &SpawnConfig, name: &ProjectName) -> Option<SpawnProject> {
    if let Some(project) = config.projects.iter().find(|p| &p.name == name) {
        return Some(project.clone());
    }
    let path = config.projects_root.as_ref()?.join(name.as_str());
    is_repo(&path).then(|| SpawnProject {
        name: name.clone(),
        path,
    })
}

/// The repositories directly under `root`, by name, at most [`MAX_FOUND`].
/// An unreadable root lists none (and says so in the log).
fn found(root: &Path) -> Vec<ProjectName> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, root = %root.display(), "cannot list the spawn projects root");
            return Vec::new();
        }
    };
    let mut names: Vec<ProjectName> = entries
        .take(MAX_SCANNED)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = ProjectName::new(entry.file_name().to_str()?).ok()?;
            is_repo(&entry.path()).then_some(name)
        })
        .collect();
    names.sort();
    names.truncate(MAX_FOUND);
    names
}

/// Whether `path` is a real directory (not a symlink) holding a `.git`
/// directory or file.
fn is_repo(path: &Path) -> bool {
    let real_dir = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    real_dir
        && std::fs::symlink_metadata(path.join(".git"))
            .is_ok_and(|meta| meta.is_dir() || meta.is_file())
}

/// Why a new project was not made.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CreateError {
    /// Something by that name is there already; nothing was touched.
    #[error("it exists already")]
    Exists,
    /// The folder could not be made.
    #[error("cannot make the folder: {0}")]
    Folder(#[source] io::Error),
    /// `git init` failed; the folder was removed again.
    #[error("git init failed: {0}")]
    Git(String),
}

/// How a new project is made: the `git` to run and how long it may take.
#[derive(Debug, Clone)]
pub struct Init {
    /// The `git` executable (a `PATH` lookup by default).
    pub git: PathBuf,
    /// Limit on `git init`.
    pub timeout: Duration,
}

impl Default for Init {
    fn default() -> Self {
        Self {
            git: PathBuf::from("git"),
            timeout: Duration::from_secs(30),
        }
    }
}

/// Makes `<root>/<name>` (failing if anything is there, so two racing
/// requests make it once) and runs `git init` in it, with fixed arguments.
/// A failed `git init` removes the folder again.
pub(crate) async fn create(
    root: &Path,
    name: &ProjectName,
    init: &Init,
) -> Result<SpawnProject, CreateError> {
    let path = root.join(name.as_str());
    match tokio::fs::create_dir(&path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(CreateError::Exists);
        }
        Err(error) => return Err(CreateError::Folder(error)),
    }
    if let Err(why) = git_init(&path, init).await {
        if let Err(error) = tokio::fs::remove_dir_all(&path).await {
            tracing::warn!(%error, path = %path.display(), "cannot remove a half-made project");
        }
        return Err(CreateError::Git(why));
    }
    Ok(SpawnProject {
        name: name.clone(),
        path,
    })
}

/// `git init --quiet` in `path`, ignoring any `GIT_DIR` or `GIT_WORK_TREE`
/// the bridge inherited (which would point it elsewhere).
async fn git_init(path: &Path, init: &Init) -> Result<(), String> {
    let run = Command::new(&init.git)
        .args(["init", "--quiet"])
        .current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(init.timeout, run).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr.lines().next().unwrap_or_default().trim();
            let first: String = first.chars().take(MAX_ERROR_CHARS).collect();
            Err(format!("{} {first}", output.status).trim_end().to_owned())
        }
        Ok(Err(error)) => Err(format!("cannot run {}: {error}", init.git.display())),
        Err(_) => Err(format!("timed out after {}s", init.timeout.as_secs())),
    }
}

/// `POST /v1/projects`: makes a new, empty git repository in the projects
/// root for agents to start in, if the config allows it (`create_projects`).
/// Order: parse (400) → off (404 `disabled`) → name taken (409
/// `project_exists`) → per-device rate limit (429) → audit `execute` line
/// → folder and `git init` → audit `result` line.
pub(crate) async fn post(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(client): Extension<ClientAddr>,
    body: Bytes,
) -> Response {
    let request: CreateProjectRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message: String = error.to_string().chars().take(MAX_ERROR_CHARS).collect();
            return respond(&refused(SpawnRefusal::InvalidRequest, message), None);
        }
    };
    let spawner = Arc::clone(&state.spawner);
    let config = spawner.settings().config.as_ref();
    let Some(root) = config
        .filter(|config| config.create_projects)
        .and_then(|config| config.projects_root.clone())
    else {
        let result = refused(
            SpawnRefusal::Disabled,
            "Making projects is off: the bridge config needs [spawn] projects_root and \
             create_projects = true.",
        );
        return respond(&result, None);
    };
    let name = request.name;
    let configured = config.is_some_and(|c| c.projects.iter().any(|p| p.name == name));
    if configured
        || tokio::fs::symlink_metadata(root.join(name.as_str()))
            .await
            .is_ok()
    {
        return respond(&exists(&name), None);
    }
    if let Err(wait) = spawner.create_limit.check(&Budget::of(&principal, client)) {
        let result = refused(
            SpawnRefusal::RateLimited,
            "Too many new projects from this device; retry later.",
        );
        return respond(&result, Some(wait));
    }
    let device = principal.device.clone();
    let audit = Arc::clone(&spawner.audit);
    let line_name = name.clone();
    let written = tokio::task::spawn_blocking(move || {
        audit.append(&ProjectEntry::new(
            Phase::Execute,
            &device,
            &line_name,
            None,
        ))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|written| written);
    if let Err(error) = written {
        tracing::error!(%error, "cannot write the audit log; refusing to make a project");
        let result = CreateProjectResult::Failed {
            message: "The audit log is unavailable; nothing was made.".to_owned(),
        };
        return (StatusCode::SERVICE_UNAVAILABLE, Json(result)).into_response();
    }
    let result = match create(&root, &name, &spawner.settings().init).await {
        Ok(project) => {
            tracing::info!(project = %project.name, "project made from the phone");
            CreateProjectResult::Created {
                project: project.name,
            }
        }
        Err(CreateError::Exists) => exists(&name),
        Err(error) => {
            tracing::warn!(%error, project = %name, "making a project failed");
            CreateProjectResult::Failed {
                message: format!("Couldn't make {name}: {error}"),
            }
        }
    };
    let audit = Arc::clone(&spawner.audit);
    let device = principal.device;
    let line = result.clone();
    let written = tokio::task::spawn_blocking(move || {
        audit.append(&ProjectEntry::new(
            Phase::Result,
            &device,
            &name,
            Some(&line),
        ))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|written| written);
    if let Err(error) = written {
        tracing::error!(%error, "cannot write a project audit result line");
    }
    respond(&result, None)
}

fn exists(name: &ProjectName) -> CreateProjectResult {
    refused(
        SpawnRefusal::ProjectExists,
        format!("There is already a project or folder called {name}."),
    )
}

fn refused(reason: SpawnRefusal, message: impl Into<String>) -> CreateProjectResult {
    CreateProjectResult::Refused {
        reason,
        message: message.into(),
    }
}

fn respond(result: &CreateProjectResult, retry_after: Option<Duration>) -> Response {
    let status = match result {
        CreateProjectResult::Created { .. } | CreateProjectResult::Failed { .. } => StatusCode::OK,
        CreateProjectResult::Refused { reason, .. } => match reason {
            SpawnRefusal::InvalidRequest => StatusCode::BAD_REQUEST,
            SpawnRefusal::Disabled => StatusCode::NOT_FOUND,
            SpawnRefusal::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            SpawnRefusal::ProjectExists => StatusCode::CONFLICT,
            _ => StatusCode::UNPROCESSABLE_ENTITY,
        },
        CreateProjectResult::Unknown => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut response = (status, Json(result)).into_response();
    if let Some(wait) = retry_after {
        response.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from(retry_after_secs(wait)),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use std::fs;

    use protocol::SpawnKind;

    use super::*;

    fn name(s: &str) -> ProjectName {
        ProjectName::new(s).expect("name")
    }

    fn repo(root: &Path, dir: &str) -> PathBuf {
        let path = root.join(dir);
        fs::create_dir_all(path.join(".git")).expect("repo");
        path
    }

    fn config(root: &Path, configured: &[(&str, PathBuf)]) -> SpawnConfig {
        SpawnConfig {
            workspace: "passporter".to_owned(),
            projects: configured
                .iter()
                .map(|(n, path)| SpawnProject {
                    name: name(n),
                    path: path.clone(),
                })
                .collect(),
            projects_root: Some(root.to_owned()),
            create_projects: true,
            kinds: vec![SpawnKind::Claude],
        }
    }

    #[test]
    fn lists_configured_projects_then_repositories_by_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("git");
        repo(&root, "zeta");
        repo(&root, "alpha");
        let web = repo(&root, "web");
        // A worktree's `.git` is a file.
        fs::create_dir_all(root.join("tree")).expect("dir");
        fs::write(root.join("tree/.git"), "gitdir: /elsewhere").expect("file");
        let elsewhere = repo(tmp.path(), "outside");
        let config = config(&root, &[("web", web), ("other", elsewhere)]);
        let listed: Vec<String> = names(&config).iter().map(ToString::to_string).collect();
        assert_eq!(listed, ["web", "other", "alpha", "tree", "zeta"]);
    }

    #[test]
    fn skips_what_is_not_a_plain_repository_with_a_project_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("git");
        repo(&root, "ok");
        // Not a repository, names the phone cannot carry, a hidden folder.
        fs::create_dir_all(root.join("plain")).expect("dir");
        repo(&root, "Upper");
        repo(&root, "snake_case");
        repo(&root, "a-name-that-is-far-too-long");
        repo(&root, ".hidden");
        fs::write(root.join("file"), "x").expect("file");
        // A symlink to a repository outside the root is not followed.
        let outside = repo(tmp.path(), "outside");
        std::os::unix::fs::symlink(&outside, root.join("link")).expect("symlink");
        let config = config(&root, &[]);
        let listed: Vec<String> = names(&config).iter().map(ToString::to_string).collect();
        assert_eq!(listed, ["ok"]);
        assert!(resolve(&config, &name("link")).is_none(), "symlink");
        assert!(resolve(&config, &name("plain")).is_none(), "no .git");
        assert!(resolve(&config, &name("nope")).is_none(), "missing");
        let ok = resolve(&config, &name("ok")).expect("found");
        assert_eq!(ok.path, root.join("ok"));
    }

    #[test]
    fn a_configured_project_wins_and_a_missing_root_lists_only_those() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("git");
        repo(&root, "web");
        let pinned = tmp.path().join("srv/web");
        let config = config(&root, &[("web", pinned.clone())]);
        assert_eq!(names(&config), [name("web")], "listed once");
        assert_eq!(resolve(&config, &name("web")).expect("web").path, pinned);

        let gone = self::config(&tmp.path().join("no-such-root"), &[("web", pinned)]);
        assert_eq!(names(&gone), [name("web")]);
        let no_root = SpawnConfig {
            projects_root: None,
            ..gone
        };
        assert!(resolve(&no_root, &name("zeta")).is_none());
    }

    #[test]
    fn lists_at_most_max_found() {
        let tmp = tempfile::tempdir().expect("tmp");
        for n in 0..=MAX_FOUND {
            repo(tmp.path(), &format!("r{n:04}"));
        }
        let listed = names(&config(tmp.path(), &[]));
        assert_eq!(listed.len(), MAX_FOUND);
        assert_eq!(listed[0], name("r0000"), "the first by name");
    }

    #[tokio::test]
    async fn creates_an_empty_repository_once() {
        let tmp = tempfile::tempdir().expect("tmp");
        let made = create(tmp.path(), &name("fresh"), &Init::default())
            .await
            .expect("made");
        assert_eq!(made.path, tmp.path().join("fresh"));
        assert!(is_repo(&made.path), "git init ran");
        let again = create(tmp.path(), &name("fresh"), &Init::default()).await;
        assert!(matches!(again, Err(CreateError::Exists)), "{again:?}");
    }

    #[tokio::test]
    async fn a_failed_git_init_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().expect("tmp");
        let init = Init {
            git: tmp.path().join("no-git-here"),
            ..Init::default()
        };
        let failed = create(tmp.path(), &name("fresh"), &init).await;
        assert!(matches!(failed, Err(CreateError::Git(_))), "{failed:?}");
        assert!(!tmp.path().join("fresh").exists());
        let no_root = create(&tmp.path().join("missing"), &name("x"), &Init::default()).await;
        assert!(
            matches!(no_root, Err(CreateError::Folder(_))),
            "{no_root:?}"
        );
    }
}
