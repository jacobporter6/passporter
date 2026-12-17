//! Where agents may start: the configured `[spawn] projects`, plus every
//! git repository directly under `[spawn] projects_root`, found each time
//! the phone asks (so a fresh clone shows up without a restart), most
//! recently worked on first; and making a new project there
//! (`POST /v1/projects`, opt-in with `create_projects`), empty or from a
//! [`ProjectTemplate`].
//!
//! The phone only ever sends a [`ProjectName`]: a lowercase slug with no
//! `/` or `.`, so `<root>/<name>` is always a direct child of the root.
//! A child counts as a project only if it is a real directory (not a
//! symlink, which could point anywhere) holding a `.git` directory or file
//! (a worktree's). Folders whose names are not valid project names are
//! skipped, never renamed. Paths never leave the bridge.
//!
//! "Recently worked on" needs no state of its own: it is the newest change
//! git records in the repository (a commit or checkout moves
//! `.git/logs/HEAD`, staging moves `.git/index`), whoever made it, phone or
//! desk. A new project is newest, so it lists first.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use protocol::{
    CreateProjectRequest, CreateProjectResult, ProjectName, ProjectTemplate, SpawnRefusal,
};
use tokio::process::Command;

use super::audit::ProjectEntry;
use crate::actions::Budget;
use crate::actions::audit::{AuditLog, Phase};
use crate::actions::retry_after_secs;
use crate::config::{SpawnConfig, SpawnProject};
use crate::server::{AppState, ClientAddr, Principal};

/// Most repositories listed from the projects root (the most recent).
pub(crate) const MAX_FOUND: usize = 200;

/// Most entries of the projects root looked at, so a huge folder cannot
/// stall a listing.
const MAX_SCANNED: usize = 4096;

/// Longest parse error echoed back to the client.
const MAX_ERROR_CHARS: usize = 200;

/// The files git touches as work happens in a repository, under `.git`.
const ACTIVITY: [&str; 3] = ["logs/HEAD", "index", "HEAD"];

/// Every project the phone may pick, most recently worked on first: the
/// configured ones and the repositories under the root, without the names
/// a configured project already has. Ties keep configured projects first,
/// in config order, then go by name. Blocking (reads the root).
pub(crate) fn names(config: &SpawnConfig) -> Vec<ProjectName> {
    let mut listed: Vec<(SystemTime, ProjectName)> = config
        .projects
        .iter()
        .map(|p| (last_worked(&p.path), p.name.clone()))
        .collect();
    if let Some(root) = &config.projects_root {
        let configured: Vec<ProjectName> = listed.iter().map(|(_, n)| n.clone()).collect();
        listed.extend(
            found(root)
                .into_iter()
                .filter(|(_, name)| !configured.contains(name)),
        );
    }
    // Stable: equal times keep the order above.
    listed.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    listed.into_iter().map(|(_, name)| name).collect()
}

/// The project called `name`: a configured one, else a repository under
/// the root. `None` when there is no such project. Blocking.
pub(crate) fn resolve(config: &SpawnConfig, name: &ProjectName) -> Option<SpawnProject> {
    if let Some(project) = config.projects.iter().find(|p| &p.name == name) {
        return Some(project.clone());
    }
    under_root(config.projects_root.as_ref()?, name.clone())
}

/// The repository `<root>/<name>`, if there is one. Blocking.
fn under_root(root: &Path, name: ProjectName) -> Option<SpawnProject> {
    let path = root.join(name.as_str());
    is_repo(&path).then_some(SpawnProject { name, path })
}

/// The project the folder `cwd` lies in (or is): a configured project,
/// else a repository directly under the root whose name no configured
/// project has (as [`names`] lists them, so resuming reaches no folder a
/// spawn could not). Both sides are compared canonical, so `cwd` should be
/// canonical; it is not resolved again. `None` when it lies in none.
/// Blocking.
pub(crate) fn containing(config: &SpawnConfig, cwd: &Path) -> Option<SpawnProject> {
    let configured = config
        .projects
        .iter()
        .find(|p| std::fs::canonicalize(&p.path).is_ok_and(|path| cwd.starts_with(path)));
    if let Some(project) = configured {
        return Some(project.clone());
    }
    let root = std::fs::canonicalize(config.projects_root.as_ref()?).ok()?;
    let first = cwd.strip_prefix(&root).ok()?.components().next()?;
    let name = ProjectName::new(first.as_os_str().to_str()?).ok()?;
    if config.projects.iter().any(|p| p.name == name) {
        return None;
    }
    under_root(&root, name)
}

/// The repositories directly under `root` with when each was last worked
/// on, newest first (then by name), at most [`MAX_FOUND`]. An unreadable
/// root lists none (and says so in the log).
fn found(root: &Path) -> Vec<(SystemTime, ProjectName)> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, root = %root.display(), "cannot list the spawn projects root");
            return Vec::new();
        }
    };
    let mut found: Vec<(SystemTime, ProjectName)> = entries
        .take(MAX_SCANNED)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = ProjectName::new(entry.file_name().to_str()?).ok()?;
            let path = entry.path();
            is_repo(&path).then(|| (last_worked(&path), name))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.truncate(MAX_FOUND);
    found
}

/// When the repository at `path` was last worked on: the newest change
/// among git's [`ACTIVITY`] files, `.git` itself and the folder. Nothing
/// is followed through a symlink. The epoch when none can be read.
fn last_worked(path: &Path) -> SystemTime {
    let git = path.join(".git");
    ACTIVITY
        .iter()
        .map(|file| git.join(file))
        .chain([git.clone(), path.to_owned()])
        .filter_map(|p| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok())
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH)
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
    /// Setting it up (`git init`, `cargo init`, `uv init`) failed; the
    /// folder was removed again.
    #[error("{0}")]
    Init(String),
}

/// How a new project is made: the tools to run and how long each may take.
#[derive(Debug, Clone)]
pub struct Init {
    /// The `git` executable (a `PATH` lookup by default).
    pub git: PathBuf,
    /// The `cargo` executable, for [`ProjectTemplate::Rust`].
    pub cargo: PathBuf,
    /// The `uv` executable, for [`ProjectTemplate::Python`].
    pub uv: PathBuf,
    /// Limit on each command.
    pub timeout: Duration,
}

impl Default for Init {
    fn default() -> Self {
        Self {
            git: PathBuf::from("git"),
            cargo: PathBuf::from("cargo"),
            uv: PathBuf::from("uv"),
            timeout: Duration::from_secs(30),
        }
    }
}

/// A new Rust project's toolchain file: stable, so `cargo` works in it
/// whatever rustup's default is (and the project says what it builds with).
const RUST_TOOLCHAIN: &str = "[toolchain]\nchannel = \"stable\"\n";

impl Init {
    /// The tool a template needs; `None` for [`ProjectTemplate::Empty`]
    /// (git, which making any project needs anyway).
    fn tool(&self, template: ProjectTemplate) -> Option<&Path> {
        match template {
            ProjectTemplate::Empty => None,
            ProjectTemplate::Rust => Some(&self.cargo),
            ProjectTemplate::Python => Some(&self.uv),
        }
    }

    /// The templates beyond empty this bridge can make: those whose tool
    /// is there now. Blocking (looks on `PATH`).
    pub(crate) fn templates(&self) -> Vec<ProjectTemplate> {
        ProjectTemplate::SCAFFOLDED
            .into_iter()
            .filter(|t| self.tool(*t).is_some_and(is_executable))
            .collect()
    }
}

/// Whether `program` runs: a path to an executable file, or a bare name
/// found as one on `PATH`.
fn is_executable(program: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |path: &Path| {
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.components().count() > 1 {
        return runs(program);
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| runs(&dir.join(program))))
}

/// Makes `<root>/<name>` (failing if anything is there, so two racing
/// requests make it once) and sets it up from `template` with fixed
/// commands, leaving a git repository. A failed setup removes the folder.
pub(crate) async fn create(
    root: &Path,
    name: &ProjectName,
    template: ProjectTemplate,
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
    let made = scaffold(&path, name, template, init).await.and_then(|()| {
        is_repo(&path)
            .then_some(())
            .ok_or_else(|| "it left no git repository".to_owned())
    });
    if let Err(why) = made {
        if let Err(error) = tokio::fs::remove_dir_all(&path).await {
            tracing::warn!(%error, path = %path.display(), "cannot remove a half-made project");
        }
        return Err(CreateError::Init(why));
    }
    Ok(SpawnProject {
        name: name.clone(),
        path,
    })
}

/// Sets up the empty folder `path` as `template`. Each tool makes the git
/// repository itself (`--vcs git`), with its own `.gitignore`.
async fn scaffold(
    path: &Path,
    name: &ProjectName,
    template: ProjectTemplate,
    init: &Init,
) -> Result<(), String> {
    match template {
        ProjectTemplate::Empty => run(&init.git, &["init", "--quiet"], path, init).await,
        ProjectTemplate::Rust => {
            tokio::fs::write(path.join("rust-toolchain.toml"), RUST_TOOLCHAIN)
                .await
                .map_err(|error| format!("cannot write rust-toolchain.toml: {error}"))?;
            let args = ["init", "--quiet", "--vcs", "git", "--name", name.as_str()];
            run(&init.cargo, &args, path, init).await
        }
        ProjectTemplate::Python => {
            let args = [
                "init",
                "--quiet",
                "--vcs",
                "git",
                "--no-workspace",
                "--name",
                name.as_str(),
            ];
            run(&init.uv, &args, path, init).await
        }
    }
}

/// Runs `program args` in `path`, without the inherited variables that
/// would point git, rustup or uv somewhere else.
async fn run(program: &Path, args: &[&str], path: &Path, init: &Init) -> Result<(), String> {
    let tool = program.file_name().map_or_else(
        || program.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let run = Command::new(program)
        .args(args)
        .current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("VIRTUAL_ENV")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(init.timeout, run).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or_default();
            let first: String = first.trim().chars().take(MAX_ERROR_CHARS).collect();
            Err(
                format!("{tool} {} failed ({}) {first}", args[0], output.status)
                    .trim_end()
                    .to_owned(),
            )
        }
        Ok(Err(error)) => Err(format!("cannot run {tool}: {error}")),
        Err(_) => Err(format!(
            "{tool} {} timed out after {}s",
            args[0],
            init.timeout.as_secs()
        )),
    }
}

/// `POST /v1/projects`: makes a new git repository in the projects root
/// for agents to start in, if the config allows it (`create_projects`).
/// Order: parse (400) → off (404 `disabled`) → template's tool missing
/// (400 `invalid_request`) → name taken (409 `project_exists`) →
/// per-device rate limit (429) → audit `execute` line → folder and setup
/// → audit `result` line.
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
    let CreateProjectRequest { name, template } = request;
    let init = spawner.settings().init.clone();
    if let Some(result) = missing_tool(&init, template).await {
        return respond(&result, None);
    }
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
    let audit = Arc::clone(&spawner.audit);
    let line = (principal.device.clone(), name.clone(), template);
    if let Err(error) = audit_line(audit, Phase::Execute, line, None).await {
        tracing::error!(%error, "cannot write the audit log; refusing to make a project");
        let result = CreateProjectResult::Failed {
            message: "The audit log is unavailable; nothing was made.".to_owned(),
        };
        return (StatusCode::SERVICE_UNAVAILABLE, Json(result)).into_response();
    }
    let result = match create(&root, &name, template, &init).await {
        Ok(project) => {
            tracing::info!(
                project = %project.name,
                template = template.as_str(),
                "project made from the phone"
            );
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
    let line = (principal.device, name, template);
    if let Err(error) = audit_line(audit, Phase::Result, line, Some(result.clone())).await {
        tracing::error!(%error, "cannot write a project audit result line");
    }
    respond(&result, None)
}

/// Appends a [`ProjectEntry`] for `(device, project, template)` to the
/// audit log, off the runtime.
async fn audit_line(
    audit: Arc<AuditLog>,
    phase: Phase,
    (device, project, template): (String, ProjectName, ProjectTemplate),
    result: Option<CreateProjectResult>,
) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        audit.append(&ProjectEntry::new(
            phase,
            &device,
            &project,
            template,
            result.as_ref(),
        ))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|written| written)
}

/// The refusal for a template whose tool is not there, if it is not.
async fn missing_tool(init: &Init, template: ProjectTemplate) -> Option<CreateProjectResult> {
    let tool = init.tool(template)?.to_owned();
    let shown = tool.display().to_string();
    let found = tokio::task::spawn_blocking(move || is_executable(&tool))
        .await
        .unwrap_or(false);
    (!found).then(|| {
        refused(
            SpawnRefusal::InvalidRequest,
            format!(
                "The bridge can't make {} projects: {shown} isn't installed there.",
                template.label()
            ),
        )
    })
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
    use std::os::unix::fs::PermissionsExt;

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

    /// Sets the times of everything [`last_worked`] looks at in `path` to
    /// `secs` after the epoch, innermost first.
    fn worked_at(path: &Path, secs: u64) {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let git = path.join(".git");
        let set = |p: &Path| {
            fs::File::open(p)
                .and_then(|f| f.set_modified(at))
                .expect("set time");
        };
        if git.is_dir() {
            fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
            set(&git.join("HEAD"));
        }
        set(&git);
        set(path);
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
            reap_after: None,
        }
    }

    fn listed(config: &SpawnConfig) -> Vec<String> {
        names(config).iter().map(ToString::to_string).collect()
    }

    #[test]
    fn lists_the_most_recently_worked_on_first() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("git");
        worked_at(&repo(&root, "zeta"), 100);
        worked_at(&repo(&root, "alpha"), 100);
        worked_at(&repo(&root, "fresh"), 900);
        let web = repo(&root, "web");
        worked_at(&web, 100);
        // A worktree's `.git` is a file.
        fs::create_dir_all(root.join("tree")).expect("dir");
        fs::write(root.join("tree/.git"), "gitdir: /elsewhere").expect("file");
        worked_at(&root.join("tree"), 500);
        let elsewhere = repo(tmp.path(), "outside");
        worked_at(&elsewhere, 700);
        let config = config(&root, &[("web", web.clone()), ("other", elsewhere)]);
        // Ties: configured first, then by name.
        assert_eq!(
            listed(&config),
            ["fresh", "other", "tree", "web", "alpha", "zeta"]
        );

        // A commit moves `.git/logs/HEAD`: web is newest now.
        fs::create_dir_all(web.join(".git/logs")).expect("logs");
        fs::write(web.join(".git/logs/HEAD"), "commit\n").expect("log");
        assert_eq!(listed(&config)[0], "web");
    }

    #[test]
    fn a_folder_lies_in_a_configured_project_or_a_repository_under_the_root() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("git");
        let garden = repo(&root, "garden");
        fs::create_dir_all(garden.join("src")).expect("src");
        fs::create_dir_all(root.join("plain/sub")).expect("plain folder");
        let outside = repo(tmp.path(), "outside");
        fs::create_dir_all(outside.join("deep")).expect("deep");
        let stray = repo(tmp.path(), "stray");
        let config = config(&root, &[("web", outside.clone())]);
        let real = |p: &Path| fs::canonicalize(p).expect("canonical");
        let found = |p: &Path| containing(&config, &real(p)).map(|p| p.name.to_string());

        assert_eq!(found(&outside).as_deref(), Some("web"));
        assert_eq!(found(&outside.join("deep")).as_deref(), Some("web"));
        assert_eq!(found(&garden).as_deref(), Some("garden"));
        assert_eq!(found(&garden.join("src")).as_deref(), Some("garden"));
        assert_eq!(found(&root.join("plain/sub")), None, "not a repository");
        assert_eq!(found(&root), None, "the root itself is no project");
        assert_eq!(found(&stray), None, "outside every project");

        // A repository under the root whose name a configured project has
        // is shadowed: neither listed nor reached through the other one.
        let shadowed = repo(&root, "web");
        fs::create_dir_all(shadowed.join("x")).expect("x");
        assert_eq!(found(&shadowed.join("x")), None, "shadowed repository");
        fs::create_dir_all(root.join("api/x")).expect("plain api");
        let config = self::config(&root, &[("api", outside.clone())]);
        assert_eq!(
            containing(&config, &real(&root.join("api/x"))),
            None,
            "a plain folder named like a configured project"
        );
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
        assert_eq!(listed(&config), ["ok"]);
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
    fn lists_at_most_max_found_keeping_the_most_recent() {
        let tmp = tempfile::tempdir().expect("tmp");
        for n in 0..=MAX_FOUND {
            worked_at(&repo(tmp.path(), &format!("r{n:04}")), 100);
        }
        worked_at(&tmp.path().join("r0200"), 900);
        let listed = names(&config(tmp.path(), &[]));
        assert_eq!(listed.len(), MAX_FOUND);
        assert_eq!(listed[0], name("r0200"), "the newest, though last by name");
        assert_eq!(listed[1], name("r0000"));
    }

    /// An executable script at `dir/file` that writes its arguments to
    /// `args` in its working folder, then runs `then`.
    fn fake_tool(dir: &Path, file: &str, then: &str) -> PathBuf {
        let path = dir.join(file);
        fs::write(&path, format!("#!/bin/sh\necho \"$@\" > args\n{then}\n")).expect("script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[tokio::test]
    async fn creates_an_empty_repository_once() {
        let tmp = tempfile::tempdir().expect("tmp");
        let empty = ProjectTemplate::Empty;
        let made = create(tmp.path(), &name("fresh"), empty, &Init::default())
            .await
            .expect("made");
        assert_eq!(made.path, tmp.path().join("fresh"));
        assert!(is_repo(&made.path), "git init ran");
        let again = create(tmp.path(), &name("fresh"), empty, &Init::default()).await;
        assert!(matches!(again, Err(CreateError::Exists)), "{again:?}");
    }

    #[tokio::test]
    async fn templates_run_their_tool_with_fixed_arguments() {
        let tmp = tempfile::tempdir().expect("tmp");
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).expect("bin");
        let init = Init {
            cargo: fake_tool(&bin, "cargo", "git init --quiet"),
            uv: fake_tool(&bin, "uv", "git init --quiet"),
            ..Init::default()
        };
        let rust = create(tmp.path(), &name("seeds"), ProjectTemplate::Rust, &init)
            .await
            .expect("rust");
        assert!(is_repo(&rust.path));
        assert_eq!(
            fs::read_to_string(rust.path.join("args")).expect("args"),
            "init --quiet --vcs git --name seeds\n"
        );
        assert_eq!(
            fs::read_to_string(rust.path.join("rust-toolchain.toml")).expect("toolchain"),
            RUST_TOOLCHAIN
        );
        let python = create(tmp.path(), &name("beans"), ProjectTemplate::Python, &init)
            .await
            .expect("python");
        assert_eq!(
            fs::read_to_string(python.path.join("args")).expect("args"),
            "init --quiet --vcs git --no-workspace --name beans\n"
        );
        assert!(!python.path.join("rust-toolchain.toml").exists());
    }

    #[tokio::test]
    async fn a_failed_setup_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().expect("tmp");
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).expect("bin");
        let init = Init {
            git: tmp.path().join("no-git-here"),
            // Succeeds without making a repository.
            cargo: fake_tool(&bin, "cargo", "true"),
            uv: fake_tool(&bin, "uv", "echo 'error: no python' >&2; exit 2"),
            ..Init::default()
        };
        for (template, why) in [
            (ProjectTemplate::Empty, "cannot run no-git-here"),
            (ProjectTemplate::Rust, "left no git repository"),
            (ProjectTemplate::Python, "error: no python"),
        ] {
            let failed = create(tmp.path(), &name("fresh"), template, &init).await;
            assert!(
                matches!(&failed, Err(CreateError::Init(m)) if m.contains(why)),
                "{template:?}: {failed:?}"
            );
            assert!(!tmp.path().join("fresh").exists(), "{template:?}");
        }
        let no_root = create(
            &tmp.path().join("missing"),
            &name("x"),
            ProjectTemplate::Empty,
            &Init::default(),
        )
        .await;
        assert!(
            matches!(no_root, Err(CreateError::Folder(_))),
            "{no_root:?}"
        );
    }

    #[test]
    fn offers_the_templates_whose_tool_runs() {
        let tmp = tempfile::tempdir().expect("tmp");
        let cargo = fake_tool(tmp.path(), "cargo", "true");
        let not_executable = tmp.path().join("uv");
        fs::write(&not_executable, "#!/bin/sh\n").expect("file");
        let init = Init {
            cargo: cargo.clone(),
            uv: not_executable,
            ..Init::default()
        };
        assert_eq!(init.templates(), [ProjectTemplate::Rust]);
        let both = Init { uv: cargo, ..init };
        assert_eq!(both.templates(), ProjectTemplate::SCAFFOLDED);
        let neither = Init {
            cargo: tmp.path().join("gone"),
            uv: PathBuf::from("passporter-no-such-tool"),
            ..Init::default()
        };
        assert_eq!(neither.templates(), []);
        assert!(is_executable(Path::new("sh")), "found on PATH");
    }
}
