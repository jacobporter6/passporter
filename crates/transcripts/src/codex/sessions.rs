//! Every past Codex session under `~/.codex/sessions`.
//!
//! Unlike the live lookup, which searches only the last 31 day directories,
//! every `YYYY/MM/DD` directory is listed. A rollout describes itself in its
//! first line, a `session_meta` record (see `locate.rs`).
//!
//! - Subagent rollouts are not told apart: no subagent marker in
//!   `session_meta` has been seen in real rollouts yet (the transcript
//!   corpus holds none), so every rollout counts as a main session.
//! - `~/.codex/archived_sessions` (sessions the user archived) is out of
//!   scope: only the sessions directory is read.

use std::path::PathBuf;

use protocol::AgentKind;

use super::locate::{CodexLocator, Peek, read_meta, rollout_session};
use crate::adapter::{PastSession, SessionFile};
use crate::error::Result;
use crate::fs::check_cwd;
use crate::session::SessionId;

/// Every regular `rollout-*.jsonl` file in every day directory, newest
/// first.
pub(super) fn session_files(locator: &CodexLocator) -> Result<Vec<SessionFile>> {
    Ok(locator
        .all_rollouts()?
        .into_iter()
        .filter_map(SessionFile::stat)
        .collect())
}

/// The session `file` holds: its id from the file name, its cwd and start
/// from its `session_meta` record. `None` when the name carries no session,
/// the first line is not (yet) a `session_meta`, or the id it records
/// differs from the name's. The name's id must be a UUID: it ends up on
/// a command line ([`resume_args`](crate::AgentAdapter::resume_args)),
/// where one starting with `-` would read as a flag.
pub(super) fn describe(file: &SessionFile) -> Option<PastSession> {
    let id = rollout_session(&file.path)
        .filter(|id| is_uuid(id))
        .and_then(|id| SessionId::new(id).ok())?;
    let Peek::Meta(meta) = read_meta(&file.path) else {
        return None;
    };
    if meta
        .id
        .as_deref()
        .is_some_and(|recorded| recorded != id.as_str())
    {
        return None;
    }
    let cwd = PathBuf::from(meta.cwd);
    Some(PastSession {
        kind: AgentKind::Codex,
        id,
        file: file.clone(),
        cwd: check_cwd(&cwd).is_ok().then_some(cwd),
        // Never the file-name time: that is local time.
        started: meta.started,
    })
}

/// Whether `id` is a hyphenated UUID (`8-4-4-4-12` hex digits).
fn is_uuid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::AgentAdapter;
    use crate::codex::CodexAdapter;
    use crate::time::parse_rfc3339;

    const ID: &str = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a10";

    fn rollout(root: &Path, day: &str, id: &str, first: &str) -> PathBuf {
        let path = root
            .join(day)
            .join(format!("rollout-2020-01-02T03-04-05-{id}.jsonl"));
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, format!("{first}\n")).expect("write");
        path
    }

    fn meta(id: &str, cwd: &str) -> String {
        format!(
            "{{\"timestamp\":\"2020-01-02T03:04:06.000Z\",\"type\":\"session_meta\",\
             \"payload\":{{\"id\":\"{id}\",\"timestamp\":\"2020-01-02T09:00:00.000Z\",\
             \"cwd\":\"{cwd}\"}}}}"
        )
    }

    #[test]
    fn lists_every_day_however_old() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        // More day directories than the live lookup searches.
        for day in 1..=40 {
            rollout(root, &format!("2020/01/{day:02}"), ID, &meta(ID, "/w"));
        }
        rollout(root, "2019/12/31", ID, &meta(ID, "/w"));
        fs::write(root.join("2020/01/01/notes.jsonl"), "").expect("write");
        fs::create_dir_all(root.join("misc")).expect("mkdir");
        fs::write(root.join("misc/rollout-x.jsonl"), "").expect("write");

        let files = CodexAdapter::new(root).session_files().expect("list");
        assert_eq!(files.len(), 41);
        let oldest = files.last().expect("some");
        assert!(oldest.path.starts_with(root.join("2019/12/31")));
    }

    #[test]
    fn describes_a_rollout_from_its_session_meta() {
        let dir = tempfile::tempdir().expect("temp dir");
        let adapter = CodexAdapter::new(dir.path());
        let path = rollout(dir.path(), "2020/01/02", ID, &meta(ID, "/w"));
        let file = SessionFile::stat(path).expect("file");
        let session = adapter.describe(&file).expect("read").expect("a session");
        assert_eq!(session.kind, AgentKind::Codex);
        assert_eq!(session.id.as_str(), ID);
        assert_eq!(session.cwd, Some(PathBuf::from("/w")));
        // The payload's time, not the file name's (03:04:05, local).
        assert_eq!(session.started, parse_rfc3339("2020-01-02T09:00:00.000Z"));
    }

    #[test]
    fn a_mismatched_or_missing_meta_is_none() {
        let dir = tempfile::tempdir().expect("temp dir");
        let adapter = CodexAdapter::new(dir.path());
        let describe = |first: &str| {
            let path = rollout(dir.path(), "2020/01/02", ID, first);
            adapter
                .describe(&SessionFile::stat(path).expect("file"))
                .expect("read")
        };
        let other = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a11";
        assert_eq!(describe(&meta(other, "/w")), None, "another id");
        assert_eq!(describe("{\"type\":\"event_msg\",\"payload\":{}}"), None);
        let relative = describe(&meta(ID, "w")).expect("a session");
        assert_eq!(relative.cwd, None, "a relative cwd");
    }

    #[test]
    fn a_name_without_a_uuid_is_none() {
        let dir = tempfile::tempdir().expect("temp dir");
        let adapter = CodexAdapter::new(dir.path());
        let describe = |id: &str| {
            let path = rollout(dir.path(), "2020/01/02", id, &meta(id, "/w"));
            adapter
                .describe(&SessionFile::stat(path).expect("file"))
                .expect("read")
        };
        let dashed = "-19a6338-0bb3-7d52-a4d4-7e2c6f5e8a10";
        assert_eq!(describe(dashed), None, "a dash-led id");
        assert_eq!(describe("------------------------------------"), None);
        assert_eq!(describe("019a6338-0bb3-7d52-a4d4-7e2c6f5e8a1z"), None);
        assert!(describe(ID).is_some());
    }

    #[test]
    fn an_unreadable_day_is_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        rollout(root, "2020/01/01", ID, &meta(ID, "/w"));
        rollout(root, "2020/01/02", ID, &meta(ID, "/w"));
        let locked = root.join("2020/01/02");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        // Root reads it anyway: nothing to test then.
        let readable = fs::read_dir(&locked).is_ok();
        let files = CodexAdapter::new(root).session_files();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod");
        if readable {
            return;
        }
        let files = files.expect("list");
        assert_eq!(files.len(), 1);
        assert!(
            files
                .iter()
                .all(|f| f.path.starts_with(root.join("2020/01/01")))
        );
    }

    #[test]
    fn resume_args_name_the_session() {
        let adapter = CodexAdapter::new("/s");
        let id = SessionId::new(ID).expect("id");
        assert_eq!(adapter.resume_args(&id), ["resume", ID]);
    }
}
