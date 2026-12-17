//! Every past Claude Code session under `~/.claude/projects`.
//!
//! A main session is `<projects>/<slug>/<session>.jsonl`. Subagent
//! transcripts live below `<projects>/<slug>/<session>/` (never entered
//! here) or, in older releases, as `agent-*.jsonl` next to the sessions
//! (skipped). Slugs longer than Claude Code keeps verbatim are hashed, so
//! a session's cwd is read from its records, never from the directory name.

use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use protocol::{AgentKind, Timestamp};
use serde::Deserialize;

use crate::adapter::{PastSession, SessionFile};
use crate::error::{Error, Result};
use crate::fs::{check_cwd, list_dir, open_regular};
use crate::session::{ResumableId, SessionId};
use crate::time::parse_rfc3339;

/// Most lines read looking for a session's cwd.
const MAX_LINES: usize = 200;

/// Longest line parsed looking for a session's cwd. A longer one (a
/// prompt with a pasted image) is skipped without being buffered, and the
/// search goes on with the next line.
const MAX_LINE_BYTES: u64 = 1024 * 1024;

/// Most bytes read looking for a session's cwd, skipped lines included.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The main-session transcripts under `projects`: regular `*.jsonl` files
/// directly inside real (not symlinked) project directories, named as a
/// main session ([`main_session_of`]). A project directory that cannot be
/// listed is skipped.
pub(super) fn session_files(projects: &Path) -> Result<Vec<SessionFile>> {
    let mut found = Vec::new();
    for (dir, kind) in list_dir(projects)? {
        if !kind.is_dir() {
            continue;
        }
        // An unreadable project costs only its own sessions.
        let Ok(entries) = list_dir(&dir) else {
            continue;
        };
        for (path, kind) in entries {
            if kind.is_file()
                && main_session_of(&path).is_some()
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
/// file is not named as a main session, or no longer names a regular file
/// (Claude Code prunes old transcripts; a symlink or FIFO put in its place
/// is never followed or waited on).
pub(super) fn describe(file: &SessionFile) -> Result<Option<PastSession>> {
    let Some(id) = main_session_of(&file.path) else {
        return Ok(None);
    };
    let opened = match open_regular(&file.path) {
        Ok((opened, _)) => opened,
        Err(err) if err.is_no_regular_file() => return Ok(None),
        Err(err) => return Err(err),
    };
    let (cwd, started) =
        head(BufReader::new(opened)).map_err(|e| Error::io("reading", &file.path, e))?;
    Ok(Some(PastSession {
        kind: AgentKind::Claude,
        id,
        file: file.clone(),
        cwd,
        started,
    }))
}

/// The cwd and start found in the first lines of `reader`. A line longer
/// than [`MAX_LINE_BYTES`] is skipped unread; an unterminated last line
/// (still being written, or cut off by [`MAX_BYTES`]) ends the search.
fn head(reader: impl BufRead) -> io::Result<(Option<PathBuf>, Option<Timestamp>)> {
    #[derive(Deserialize)]
    struct Record {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        timestamp: Option<String>,
    }
    let mut reader = reader.take(MAX_BYTES);
    let mut started = None;
    let mut line = Vec::new();
    for _ in 0..MAX_LINES {
        line.clear();
        let read = reader
            .by_ref()
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            if read as u64 == MAX_LINE_BYTES {
                // Too long to parse: drop the rest of it unbuffered.
                reader.skip_until(b'\n')?;
                continue;
            }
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
/// is a UUID and the name ends in `.jsonl`. Every listing of Claude
/// sessions, past ([`session_files`]) or live (the folder match), goes by
/// this. The id ends up on a command line
/// ([`resume_args`](crate::AgentAdapter::resume_args)), so nothing else
/// counts: older releases' `agent-*.jsonl` subagent transcripts do not.
pub(super) fn main_session_of(path: &Path) -> Option<ResumableId> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    ResumableId::new(SessionId::new(stem).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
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
        assert_eq!(cwd_of("{\"cwd\":\"w\"}\n"), None, "relative");
        assert_eq!(cwd_of("{\"cwd\":\"/w/../x\"}\n"), None, "`..`");
        assert_eq!(cwd_of("{\"cwd\":\"/w\"}"), None, "unterminated");
        let oversized = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(2 * 1024 * 1024));
        assert_eq!(
            cwd_of(&format!("{oversized}{{\"cwd\":\"/w\"}}\n")),
            Some(PathBuf::from("/w")),
            "past an oversized line"
        );
        let late = format!("{}{{\"cwd\":\"/w\"}}\n", "{}\n".repeat(MAX_LINES));
        assert_eq!(cwd_of(&late), None, "past the line cap");
        assert_eq!(cwd_of("{\"cwd\":\"/w\"}\n"), Some(PathBuf::from("/w")));
    }

    #[test]
    fn an_oversized_line_is_skipped_not_the_end() {
        let pad = "x".repeat(usize::try_from(MAX_LINE_BYTES).expect("small") + 10);
        let text = format!(
            "{{\"cwd\":\"/big\",\"timestamp\":\"2026-11-08T13:00:00.000Z\",\"image\":\"{pad}\"}}\n\
             {{\"cwd\":\"/w\",\"timestamp\":\"2026-11-08T13:01:00.000Z\"}}\n"
        );
        let (cwd, started) = head(Cursor::new(text)).expect("read");
        assert_eq!(cwd, Some(PathBuf::from("/w")));
        assert_eq!(started, parse_rfc3339("2026-11-08T13:01:00.000Z"));

        // A line just within the cap is parsed.
        let fits = "x".repeat(usize::try_from(MAX_LINE_BYTES).expect("small") - 40);
        let text = format!("{{\"cwd\":\"/fits\",\"p\":\"{fits}\"}}\n{{\"cwd\":\"/w\"}}\n");
        assert_eq!(
            head(Cursor::new(text)).expect("read").0,
            Some(PathBuf::from("/fits"))
        );
    }

    #[test]
    fn the_search_stops_at_the_byte_cap() {
        let pad = "x".repeat(usize::try_from(MAX_LINE_BYTES).expect("small"));
        let lines = usize::try_from(MAX_BYTES / MAX_LINE_BYTES).expect("small");
        let mut text = format!("{{\"pad\":\"{pad}\"}}\n").repeat(lines);
        text.push_str("{\"cwd\":\"/w\"}\n");
        assert_eq!(head(Cursor::new(text)).expect("read").0, None);
    }

    #[test]
    fn a_fifo_or_symlink_in_place_of_a_listed_file_is_no_session() {
        use crate::fs::tests::{mkfifo, promptly};

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("-w").join(format!("{ID}.jsonl"));
        write(&path, "{\"cwd\":\"/w\"}\n");
        let adapter = ClaudeAdapter::new(dir.path());
        let files = adapter.session_files().expect("list");
        let file = files.first().expect("listed").clone();

        let outside = dir.path().join("outside.jsonl");
        write(&outside, "{\"cwd\":\"/secret\"}\n");
        fs::remove_file(&path).expect("rm");
        symlink(&outside, &path).expect("symlink");
        assert_eq!(adapter.describe(&file).expect("not an error"), None);

        fs::remove_file(&path).expect("rm");
        mkfifo(&path);
        let described = promptly(move || adapter.describe(&file).expect("not an error"));
        assert_eq!(described, None);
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
