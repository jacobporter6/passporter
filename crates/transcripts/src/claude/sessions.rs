//! Every past Claude Code session under `~/.claude/projects`.
//!
//! A main session is `<projects>/<slug>/<session>.jsonl`. Subagent
//! transcripts live below `<projects>/<slug>/<session>/` (never entered
//! here) or, in older releases, as `agent-*.jsonl` next to the sessions
//! (skipped). Slugs longer than Claude Code keeps verbatim are hashed, so
//! a session's cwd is read from its records, never from the directory name.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use protocol::{AgentKind, Timestamp};
use serde::Deserialize;

use crate::adapter::{PastSession, SessionFile};
use crate::error::{Error, Result};
use crate::fs::check_cwd;
use crate::session::{ResumableId, SessionId};
use crate::time::parse_rfc3339;

/// Most lines read looking for a session's cwd.
const MAX_LINES: usize = 200;

/// Most bytes read looking for a session's cwd.
const MAX_BYTES: u64 = 1024 * 1024;

/// The main-session transcripts under `projects`: regular `*.jsonl` files
/// directly inside real (not symlinked) project directories, named by a
/// UUID (what Claude Code names a session; subagents' `agent-…` and
/// anything else are not resumable). A project
/// directory that cannot be listed is skipped.
pub(super) fn session_files(projects: &Path) -> Result<Vec<SessionFile>> {
    let mut found = Vec::new();
    for (dir, kind) in listing(projects)? {
        if !kind.is_dir() {
            continue;
        }
        // An unreadable project costs only its own sessions.
        let Ok(entries) = listing(&dir) else {
            continue;
        };
        for (path, kind) in entries {
            if kind.is_file()
                && session_of(&path).is_some()
                && let Some(file) = SessionFile::stat(path)
            {
                found.push(file);
            }
        }
    }
    Ok(found)
}

/// The session `file` holds: its id (the file name), the cwd of its first
/// record that names one and the timestamp of its first record that has
/// one, from at most [`MAX_LINES`] lines and [`MAX_BYTES`]. `None` when the
/// file is not named as a main session, or is gone (Claude Code prunes old
/// transcripts).
pub(super) fn describe(file: &SessionFile) -> Result<Option<PastSession>> {
    let Some(id) = session_of(&file.path) else {
        return Ok(None);
    };
    let opened = match File::open(&file.path) {
        Ok(opened) => opened,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::io("opening", &file.path, err)),
    };
    let (cwd, started) = head(BufReader::new(opened.take(MAX_BYTES)))
        .map_err(|e| Error::io("reading", &file.path, e))?;
    Ok(Some(PastSession {
        kind: AgentKind::Claude,
        id,
        file: file.clone(),
        cwd,
        started,
    }))
}

/// The cwd and start found in the first lines of `reader`. A line cut off
/// by the byte cap ends the search: it is not parsed.
fn head(mut reader: impl BufRead) -> io::Result<(Option<PathBuf>, Option<Timestamp>)> {
    #[derive(Deserialize)]
    struct Record {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        timestamp: Option<String>,
    }
    let mut started = None;
    let mut line = Vec::new();
    for _ in 0..MAX_LINES {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
            break;
        }
        let Ok(record) = serde_json::from_slice::<Record>(&line) else {
            continue;
        };
        if started.is_none() {
            started = record.timestamp.as_deref().and_then(parse_rfc3339);
        }
        if let Some(cwd) = record.cwd {
            let cwd = PathBuf::from(cwd);
            return Ok((check_cwd(&cwd).is_ok().then_some(cwd), started));
        }
    }
    Ok((None, started))
}

/// The session a main transcript's file name carries: its stem, if that
/// is a UUID. The id ends up on a command line
/// ([`resume_args`](crate::AgentAdapter::resume_args)), so nothing else
/// counts.
fn session_of(path: &Path) -> Option<ResumableId> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    ResumableId::new(SessionId::new(stem).ok()?).ok()
}

/// The entries of `dir` with their type (symlinks not followed). A missing
/// `dir` is empty; an entry that cannot be read is skipped.
fn listing(dir: &Path) -> Result<Vec<(PathBuf, fs::FileType)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::io("listing", dir, err)),
    };
    Ok(entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::AgentAdapter;
    use crate::claude::{ClaudeAdapter, project_slug};

    const ID: &str = "bcb59b47-a307-4f07-9239-9e7513f93895";

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn names(files: &[SessionFile], root: &Path) -> Vec<String> {
        let mut names: Vec<String> = files
            .iter()
            .map(|f| {
                f.path
                    .strip_prefix(root)
                    .expect("under root")
                    .display()
                    .to_string()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn lists_main_sessions_only() {
        let dir = tempfile::tempdir().expect("temp dir");
        let projects = dir.path().join("projects");
        write(&projects.join(format!("-w/{ID}.jsonl")), "{}\n");
        write(&projects.join("-w/a.jsonl"), "{}\n");
        write(&projects.join("-w/agent-a68d166416019d2c0.jsonl"), "{}\n");
        write(&projects.join("-w/a/subagents/agent-x.jsonl"), "{}\n");
        write(&projects.join("-w/a/nested.jsonl"), "{}\n");
        write(&projects.join("-w/notes.txt"), "");
        write(&projects.join("-w/bad.name.jsonl"), "");
        write(
            &projects.join("-w/--dangerously-skip-permissions.jsonl"),
            "{}\n",
        );
        write(&projects.join("stray.jsonl"), "");
        let other = "bcb59b47-a307-4f07-9239-9e7513f93896";
        write(
            &dir.path().join(format!("elsewhere/-v/{other}.jsonl")),
            "{}\n",
        );
        symlink(dir.path().join("elsewhere/-v"), projects.join("-v")).expect("symlink");
        symlink(
            projects.join(format!("-w/{ID}.jsonl")),
            projects.join(format!("-w/{other}.jsonl")),
        )
        .expect("symlink");

        let adapter = ClaudeAdapter::new(&projects);
        let files = adapter.session_files().expect("list");
        assert_eq!(names(&files, &projects), [format!("-w/{ID}.jsonl")]);
        let file = files.first().expect("one");
        assert_eq!(file.len, 3);

        let missing = ClaudeAdapter::new(dir.path().join("none"));
        assert_eq!(missing.session_files().expect("missing root"), []);
    }

    #[test]
    fn a_name_without_a_uuid_is_no_session() {
        for stem in [
            "--x",
            "-",
            "--dangerously-skip-permissions",
            "-cb59b47-a307-4f07-9239-9e7513f93895",
            "BCB59B47-A307-4F07-9239-9E7513F93895",
            "bcb59b47-a307-4f07-9239-9e7513f9389z",
            "bcb59b47a3074f0792399e7513f93895",
            "agent-a68d166416019d2c0",
            "session",
        ] {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join(format!("-w/{stem}.jsonl"));
            write(&path, "{\"cwd\":\"/w\"}\n");
            let file = SessionFile::stat(path).expect("file");
            let adapter = ClaudeAdapter::new(dir.path());
            assert_eq!(adapter.session_files().expect("list"), [], "{stem}");
            assert_eq!(adapter.describe(&file).expect("read"), None, "{stem}");
        }
    }

    #[test]
    fn an_unreadable_project_is_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        write(&dir.path().join(format!("-a/{ID}.jsonl")), "{}\n");
        write(&dir.path().join(format!("-b/{ID}.jsonl")), "{}\n");
        let locked = dir.path().join("-b");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        // Root reads it anyway: nothing to test then.
        let readable = fs::read_dir(&locked).is_ok();
        let files = ClaudeAdapter::new(dir.path()).session_files();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");
        if readable {
            return;
        }
        let files = files.expect("list");
        assert_eq!(names(&files, dir.path()), [format!("-a/{ID}.jsonl")]);
    }

    #[test]
    fn describes_a_session_from_its_records() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A hashed slug: the cwd comes from the content, not the name.
        let cwd = format!("/{}", "d".repeat(300));
        let slug = project_slug(Path::new(&cwd));
        let path = dir
            .path()
            .join(format!("{}-1a2b3c", &slug[..200]))
            .join(format!("{ID}.jsonl"));
        write(
            &path,
            &format!(
                "{{\"type\":\"summary\",\"summary\":\"s\"}}\n\
                 not json\n\
                 {{\"type\":\"user\",\"timestamp\":\"2026-11-08T13:45:33.000Z\"}}\n\
                 {{\"type\":\"user\",\"cwd\":\"{cwd}\",\"timestamp\":\"2026-11-08T13:46:00.000Z\"}}\n"
            ),
        );
        let adapter = ClaudeAdapter::new(dir.path());
        let files = adapter.session_files().expect("list");
        let file = files.first().expect("listed");
        let session = adapter.describe(file).expect("read").expect("a session");
        assert_eq!(session.kind, AgentKind::Claude);
        assert_eq!(session.id.as_str(), ID);
        assert_eq!(session.cwd, Some(PathBuf::from(&cwd)));
        assert_eq!(session.started, parse_rfc3339("2026-11-08T13:45:33.000Z"));
        assert_eq!(&session.file, file);
    }

    #[test]
    fn an_unusable_cwd_is_none() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("-w").join(format!("{ID}.jsonl"));
        let adapter = ClaudeAdapter::new(dir.path());
        let cwd_of = |text: &str| {
            write(&path, text);
            let file = SessionFile::stat(path.clone()).expect("file");
            adapter
                .describe(&file)
                .expect("read")
                .expect("a session")
                .cwd
        };
        let oversized = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(2 * 1024 * 1024));
        assert_eq!(cwd_of(&format!("{oversized}{{\"cwd\":\"/w\"}}\n")), None);
        assert_eq!(cwd_of("{\"cwd\":\"w\"}\n"), None, "relative");
        assert_eq!(cwd_of("{\"cwd\":\"/w/../x\"}\n"), None, "`..`");
        assert_eq!(cwd_of("{\"cwd\":\"/w\"}"), None, "unterminated");
        let late = format!("{}{{\"cwd\":\"/w\"}}\n", "{}\n".repeat(MAX_LINES));
        assert_eq!(cwd_of(&late), None, "past the line cap");
        assert_eq!(cwd_of("{\"cwd\":\"/w\"}\n"), Some(PathBuf::from("/w")));
    }

    #[test]
    fn a_vanished_file_describes_as_none() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("-w").join(format!("{ID}.jsonl"));
        write(&path, "{\"cwd\":\"/w\"}\n");
        let file = SessionFile::stat(path.clone()).expect("file");
        fs::remove_file(&path).expect("remove");
        let adapter = ClaudeAdapter::new(dir.path());
        assert_eq!(adapter.describe(&file).expect("not an error"), None);
    }

    #[test]
    fn resume_args_name_the_session() {
        let adapter = ClaudeAdapter::new("/p");
        let id: ResumableId = ID.parse().expect("id");
        assert_eq!(
            adapter.resume_args(&id),
            vec!["--resume".to_owned(), ID.to_owned()]
        );
    }
}
