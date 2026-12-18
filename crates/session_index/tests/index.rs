//! The history index over runtime-built Claude and Codex trees, read
//! through the real adapters.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use protocol::{AgentKind, ThreadContent, ThreadCursor};
use serde_json::{Value, json};
use session_index::{Budget, Index, SyncStats};
use tempfile::TempDir;
use transcripts::claude::ClaudeAdapter;
use transcripts::codex::CodexAdapter;
use transcripts::{
    Adapters, AgentAdapter, LiveLookup, LiveWant, PARSER_VERSION, PastSession, ResumableId,
    SessionFile, SessionId, Thread,
};

const CLAUDE_ID: &str = "bcb59b47-a307-4f07-9239-9e7513f93895";
const CLAUDE_OTHER: &str = "0d1c2b3a-4f5e-4a6b-8c7d-9e0f1a2b3c4d";
const CODEX_ID: &str = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a10";

/// A temporary home with a Claude projects tree, a Codex sessions tree and
/// an index file.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    fn projects(&self) -> PathBuf {
        self.dir.path().join("projects")
    }

    fn sessions(&self) -> PathBuf {
        self.dir.path().join("sessions")
    }

    fn index_path(&self) -> PathBuf {
        self.dir.path().join("history.sqlite")
    }

    fn claude(&self) -> ClaudeAdapter {
        ClaudeAdapter::new(self.projects())
    }

    fn codex(&self) -> CodexAdapter {
        CodexAdapter::new(self.sessions())
    }

    fn adapters(&self) -> Adapters {
        Adapters::default()
            .with(Arc::new(self.claude()))
            .with(Arc::new(self.codex()))
    }

    fn open(&self) -> Index {
        Index::open(&self.index_path()).expect("open")
    }

    fn claude_path(&self, id: &str) -> PathBuf {
        self.projects().join("-w").join(format!("{id}.jsonl"))
    }

    /// A Claude session in `/w` saying `user` then `assistant`, last
    /// written an hour ago.
    fn claude_session(&self, id: &str, user: &str, assistant: &str) -> PathBuf {
        let path = self.claude_path(id);
        write_old(&path, &claude_lines(user, assistant));
        path
    }

    fn codex_path(&self) -> PathBuf {
        self.sessions()
            .join("2026/11/08")
            .join(format!("rollout-2026-11-08T13-53-20-{CODEX_ID}.jsonl"))
    }

    /// A Codex rollout whose first line is not its `session_meta`: not a
    /// resumable session. Last written `ago`.
    fn codex_not_session(&self, ago: Duration) -> PathBuf {
        let path = self.codex_path();
        let line = codex_message("user", "input_text", "no meta here");
        write_old(&path, &format!("{line}\n"));
        age(&path, ago);
        path
    }

    /// A Codex session in `/w` saying `user` then `assistant`, last
    /// written an hour ago.
    fn codex_session(&self, user: &str, assistant: &str) -> PathBuf {
        let path = self.codex_path();
        let lines = [
            json!({"timestamp": "2026-11-08T13:53:20.000Z", "type": "session_meta",
                "payload": {"id": CODEX_ID, "timestamp": "2026-11-08T13:53:14.000Z", "cwd": "/w"}}),
            codex_message("user", "input_text", user),
            codex_message("assistant", "output_text", assistant),
        ];
        let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
        write_old(&path, &(lines.join("\n") + "\n"));
        path
    }
}

fn claude_lines(user: &str, assistant: &str) -> String {
    let user = json!({"type": "user", "cwd": "/w", "timestamp": "2026-11-08T13:45:33.000Z",
        "message": {"role": "user", "content": user}});
    let assistant = json!({"type": "assistant", "timestamp": "2026-11-08T13:45:40.000Z",
        "message": {"role": "assistant", "content": [{"type": "text", "text": assistant}]}});
    format!("{user}\n{assistant}\n")
}

fn codex_message(role: &str, part: &str, text: &str) -> Value {
    json!({"timestamp": "2026-11-08T13:53:30.000Z", "type": "response_item",
        "payload": {"type": "message", "role": role, "content": [{"type": part, "text": text}]}})
}

fn write_old(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, text).expect("write");
    age(path, Duration::from_hours(1));
}

/// Sets `path`'s mtime to `ago` before now.
fn age(path: &Path, ago: Duration) {
    let file = fs::File::options().write(true).open(path).expect("open");
    file.set_modified(SystemTime::now() - ago).expect("mtime");
}

fn budget() -> Budget {
    Budget {
        max_files: 100,
        max_bytes: u64::MAX,
        max_file_bytes: u64::MAX,
        deadline: Instant::now() + Duration::from_secs(60),
    }
}

fn sync(index: &mut Index, adapters: &Adapters) -> SyncStats {
    index.sync(adapters, budget()).expect("sync")
}

fn ids(index: &Index, text: &str, kind: Option<AgentKind>) -> Vec<(AgentKind, String)> {
    index
        .search(text, kind, 10)
        .expect("search")
        .into_iter()
        .map(|hit| (hit.kind, hit.id.to_string()))
        .collect()
}

fn count(index: &Index, text: &str, kind: Option<AgentKind>) -> usize {
    ids(index, text, kind).len()
}

fn session(id: &str) -> SessionId {
    SessionId::new(id).expect("id")
}

#[test]
fn syncs_skip_reindex_remove_and_defer() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    let path = fx.claude_session(CLAUDE_ID, "the flaky test again", "fixed the race");
    let recent = fx.claude_path(CLAUDE_OTHER);
    write_old(&recent, &claude_lines("still typing", "hmm"));
    age(&recent, Duration::from_secs(5));

    let mut index = fx.open();
    let first = sync(&mut index, &adapters);
    assert_eq!((first.indexed, first.deferred, first.more), (1, 1, false));
    assert_eq!(
        ids(&index, "flaky", None),
        [(AgentKind::Claude, CLAUDE_ID.into())]
    );
    assert_eq!(count(&index, "typing", None), 0, "deferred");
    let found = index
        .lookup(AgentKind::Claude, &session(CLAUDE_ID))
        .expect("lookup")
        .expect("indexed");
    assert_eq!(found.path, path);
    assert_eq!(found.cwd, Some(PathBuf::from("/w")));
    assert!(found.started.is_some());

    let again = sync(&mut index, &adapters);
    assert_eq!((again.indexed, again.skipped, again.deferred), (0, 1, 1));

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    file.write_all(claude_lines("now the zebra bug", "done").as_bytes())
        .expect("append");
    drop(file);
    age(&path, Duration::from_mins(30));
    let grown = sync(&mut index, &adapters);
    assert_eq!(grown.indexed, 1);
    assert_eq!(count(&index, "zebra", None), 1);
    let hit = &index.search("flaky", None, 10).expect("search")[0];
    assert_eq!(hit.more, 0, "reindexed, not duplicated");

    fs::remove_file(&path).expect("remove");
    let gone = sync(&mut index, &adapters);
    assert_eq!(gone.removed, 1);
    assert_eq!(count(&index, "zebra", None), 0);
    assert_eq!(
        index
            .lookup(AgentKind::Claude, &session(CLAUDE_ID))
            .expect("lookup"),
        None
    );
}

#[test]
fn the_budget_bounds_one_sync() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    fx.claude_session(CLAUDE_ID, "one", "a");
    fx.claude_session(CLAUDE_OTHER, "two", "b");
    let mut index = fx.open();
    let one = Budget {
        max_files: 1,
        ..budget()
    };
    let first = index.sync(&adapters, one).expect("sync");
    assert_eq!((first.indexed, first.more), (1, true));
    let second = index.sync(&adapters, one).expect("sync");
    assert_eq!((second.indexed, second.skipped, second.more), (1, 1, false));
    let late = Budget {
        deadline: Instant::now(),
        ..budget()
    };
    fx.claude_session(CLAUDE_ID, "one more", "a");
    age(&fx.claude_path(CLAUDE_ID), Duration::from_secs(100));
    let none = index.sync(&adapters, late).expect("sync");
    assert_eq!((none.indexed, none.more), (0, true));
}

#[test]
fn another_parser_version_rebuilds() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "flaky", "a");
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    drop(index);
    {
        let conn = rusqlite::Connection::open(fx.index_path()).expect("open");
        conn.pragma_update(None, "user_version", 3000 + PARSER_VERSION + 1)
            .expect("version");
    }
    let index = fx.open();
    assert_eq!(count(&index, "flaky", None), 0, "rebuilt empty");
    drop(index);
    let conn = rusqlite::Connection::open(fx.index_path()).expect("open");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("version");
    assert_eq!(version, 3000 + PARSER_VERSION);
}

/// The `application_id` in the header of the file at `path`, read
/// without SQLite.
fn application_id(path: &Path) -> i32 {
    let bytes = fs::read(path).expect("read");
    i32::from_be_bytes(bytes[68..72].try_into().expect("four bytes"))
}

#[test]
fn the_index_is_marked_in_the_file_itself() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "flaky", "a");
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    // Still open, its tables in the WAL: the mark is in the main file.
    assert_eq!(application_id(&fx.index_path()), 0x5050_6869);
    drop(index);
    assert_eq!(application_id(&fx.index_path()), 0x5050_6869);
}

#[test]
fn an_index_from_before_the_mark_is_rebuilt() {
    let fx = Fixture::new();
    {
        let conn = rusqlite::Connection::open(fx.index_path()).expect("open");
        conn.execute_batch("CREATE TABLE sessions (id TEXT); PRAGMA user_version = 2001;")
            .expect("old index");
    }
    fx.claude_session(CLAUDE_ID, "flaky", "a");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "flaky", None), 1);
}

/// Opening the index at a path that holds something else fails, and
/// leaves the file's content and mode as they were.
#[cfg(unix)]
fn left_alone(fx: &Fixture) {
    use std::os::unix::fs::PermissionsExt;

    let path = fx.index_path();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
    let before = fs::read(&path).expect("read");
    let err = Index::open(&path).expect_err("not an index");
    assert!(
        matches!(err, session_index::Error::NotAnIndex { .. }),
        "{err}"
    );
    assert_eq!(fs::read(&path).expect("read"), before);
    let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode, 0o644);
}

#[cfg(unix)]
#[test]
fn a_file_that_is_not_an_index_is_left_alone() {
    let fx = Fixture::new();
    fs::write(fx.index_path(), "{\"kind\":\"execute\"}\n").expect("write");
    left_alone(&fx);
    fs::write(fx.index_path(), "x").expect("write");
    left_alone(&fx);
}

#[cfg(unix)]
#[test]
fn another_applications_database_is_left_alone() {
    let fx = Fixture::new();
    for version in [0, 7, 3000 + PARSER_VERSION] {
        let _ = fs::remove_file(fx.index_path());
        {
            let conn = rusqlite::Connection::open(fx.index_path()).expect("open");
            conn.execute_batch(&format!(
                "CREATE TABLE notes (text TEXT); INSERT INTO notes VALUES ('mine');
                 PRAGMA user_version = {version};"
            ))
            .expect("foreign database");
        }
        left_alone(&fx);
    }
}

#[test]
fn a_corrupt_index_is_recreated() {
    let fx = Fixture::new();
    drop(fx.open());
    // A sound, marked header over damaged pages.
    let mut bytes = fs::read(fx.index_path()).expect("read");
    bytes.resize(8192, 0);
    bytes[100..].fill(0xa5);
    fs::write(fx.index_path(), bytes).expect("write");
    fx.claude_session(CLAUDE_ID, "flaky", "a");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "flaky", None), 1);
}

#[test]
fn query_syntax_is_literal() {
    let fx = Fixture::new();
    fx.claude_session(
        CLAUDE_ID,
        r#"say "hello" * NEAR(alpha beta) -gamma mod:x OR delta"#,
        "ok",
    );
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    for query in [
        "\"hello\"",
        "hel\"lo",
        "*",
        "\"",
        "NEAR(",
        "NEAR(alpha",
        "-gamma",
        "mod:x",
        "OR",
        "delta OR",
        "alpha -",
        "( ) ^ {",
        "text:alpha",
        "\u{E000}alpha",
    ] {
        index.search(query, None, 10).expect(query);
    }
    assert_eq!(count(&index, "\"hello\"", None), 1);
    assert_eq!(count(&index, "-gamma", None), 1, "not a NOT");
    assert_eq!(count(&index, "mod:x", None), 1, "not a column filter");
    assert_eq!(count(&index, "NEAR(alpha", None), 1);
    assert_eq!(
        count(&index, "zzz OR alpha", None),
        0,
        "OR is a word, all required"
    );
    assert_eq!(count(&index, "alpha NOT beta", None), 0, "NOT too");
    assert_eq!(count(&index, "hel", None), 1, "the last word is a prefix");
    assert_eq!(count(&index, "hel alpha", None), 0, "only the last");
}

#[test]
fn hits_rank_and_mark() {
    let fx = Fixture::new();
    let phrase = fx.claude_session(
        CLAUDE_ID,
        "the flaky test",
        "flaky flaky flaky: the flaky test is flaky",
    );
    let newer = fx.claude_session(
        CLAUDE_OTHER,
        "unrelated words",
        "one flaky mention, a test among many words here",
    );
    age(&phrase, Duration::from_hours(2));
    age(&newer, Duration::from_hours(1));
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    let hits = index.search("flaky tes", None, 10).expect("search");
    assert_eq!(hits.len(), 2, "one per session");
    assert_eq!(hits[0].id.as_str(), CLAUDE_ID);
    assert_eq!(hits[0].more, 1);
    assert_eq!(hits[1].more, 0);
    let hit = &hits[1];
    let marked: Vec<String> = hit
        .marks
        .iter()
        .map(|[start, end]| {
            hit.snippet
                .chars()
                .skip(*start as usize)
                .take((end - start) as usize)
                .collect()
        })
        .collect();
    assert_eq!(marked, ["flaky", "test"]);
    assert!(!hit.snippet.contains('\u{E000}'));
    assert_eq!(index.search("flaky", None, 1).expect("search").len(), 1);
}

#[test]
fn the_kind_filter_works() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "shared word", "a");
    fx.codex_session("shared word", "b");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 2);
    let mut both = ids(&index, "shared", None);
    both.sort_by_key(|(_, id)| id.clone());
    assert_eq!(
        both,
        [
            (AgentKind::Codex, CODEX_ID.into()),
            (AgentKind::Claude, CLAUDE_ID.into())
        ]
    );
    assert_eq!(
        ids(&index, "shared", Some(AgentKind::Codex)),
        [(AgentKind::Codex, CODEX_ID.into())]
    );
    assert_eq!(
        ids(&index, "shared", Some(AgentKind::Claude)),
        [(AgentKind::Claude, CLAUDE_ID.into())]
    );
    assert_eq!(count(&index, "shared", Some(AgentKind::Pi)), 0);
    assert_eq!(count(&index, "shared", Some(AgentKind::Unknown)), 0);
    assert!(
        index
            .lookup(AgentKind::Codex, &session(CODEX_ID))
            .expect("lookup")
            .is_some()
    );
    assert!(
        index
            .lookup(AgentKind::Claude, &session(CODEX_ID))
            .expect("lookup")
            .is_none()
    );
}

#[test]
fn a_hit_cursor_is_a_fresh_reader_cursor() {
    let fx = Fixture::new();
    let claude = fx.claude_session(CLAUDE_ID, "first words", "the answer is quokka");
    let codex = fx.codex_session("hello there", "the wombat reply");
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    for (adapter, path, word) in [
        (&fx.claude() as &dyn AgentAdapter, claude, "quokka"),
        (&fx.codex() as &dyn AgentAdapter, codex, "wombat"),
    ] {
        let hits = index.search(word, None, 10).expect("search");
        let hit = hits.first().expect(word);
        let mut reader = adapter.reader(path);
        reader.refresh().expect("read");
        let item = reader
            .thread()
            .items()
            .iter()
            .find(|item| {
                matches!(&item.content, ThreadContent::Assistant { text } if text.contains(word))
            })
            .expect("the item");
        assert_eq!(hit.cursor, item.cursor, "{word}");
        assert_eq!(hit.turn, item.turn, "{word}");
    }
}

#[test]
fn subagent_files_are_never_indexed() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "main words", "a");
    let lines = claude_lines("secret subagent words", "b");
    write_old(
        &fx.projects()
            .join("-w")
            .join(CLAUDE_ID)
            .join("subagents/agent-a68d166416019d2c0.jsonl"),
        &lines,
    );
    write_old(
        &fx.projects().join("-w/agent-a68d166416019d2c0.jsonl"),
        &lines,
    );
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "subagent", None), 0);
}

#[cfg(unix)]
#[test]
fn the_file_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new();
    let mut index = fx.open();
    fx.claude_session(CLAUDE_ID, "words", "a");
    sync(&mut index, &fx.adapters());
    let mode = |path: &Path| fs::metadata(path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode(&fx.index_path()), 0o600);
    let wal = fx.dir.path().join("history.sqlite-wal");
    if wal.exists() {
        assert_eq!(mode(&wal), 0o600);
    }
    drop(index);

    fs::set_permissions(fx.index_path(), fs::Permissions::from_mode(0o644)).expect("chmod");
    drop(fx.open());
    assert_eq!(mode(&fx.index_path()), 0o600, "tightened on open");
}

/// Sets the permission bits of `path`; `false` when they do not stop this
/// process (as root), so a test relying on them has nothing to check.
#[cfg(unix)]
fn lock_out(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).expect("chmod");
    let denied = if path.is_dir() {
        fs::read_dir(path).is_err()
    } else {
        fs::File::open(path).is_err()
    };
    if !denied {
        restore(path);
    }
    denied
}

#[cfg(unix)]
fn restore(path: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod");
}

#[test]
fn a_non_session_file_is_read_once() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    fx.claude_session(CLAUDE_ID, "the real one", "a");
    // Newer, so first in line.
    fx.codex_not_session(Duration::from_mins(10));
    let mut index = fx.open();
    let one = Budget {
        max_files: 1,
        ..budget()
    };
    let first = index.sync(&adapters, one).expect("sync");
    assert_eq!((first.indexed, first.skipped, first.more), (0, 1, true));
    let second = index.sync(&adapters, one).expect("sync");
    assert_eq!((second.indexed, second.skipped, second.more), (1, 1, false));
    let third = index.sync(&adapters, one).expect("sync");
    assert_eq!((third.indexed, third.skipped, third.more), (0, 2, false));
    assert_eq!(count(&index, "real", None), 1);
}

#[test]
fn a_file_that_is_no_longer_a_session_is_dropped() {
    let fx = Fixture::new();
    fx.codex_session("hello wombat", "b");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    fx.codex_not_session(Duration::from_mins(10));
    let again = sync(&mut index, &fx.adapters());
    assert_eq!((again.indexed, again.skipped), (0, 1));
    assert_eq!(count(&index, "wombat", None), 0);
    assert_eq!(
        index
            .lookup(AgentKind::Codex, &session(CODEX_ID))
            .expect("lookup"),
        None
    );
}

#[test]
fn of_two_copies_of_a_session_the_newer_wins() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    let original = fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let copy = fx.projects().join("-x").join(format!("{CLAUDE_ID}.jsonl"));
    write_old(&copy, &claude_lines("the flaky test", "a"));
    age(&copy, Duration::from_hours(2));
    let path = |index: &Index| {
        index
            .lookup(AgentKind::Claude, &session(CLAUDE_ID))
            .expect("lookup")
            .expect("indexed")
            .path
    };

    let mut index = fx.open();
    let first = sync(&mut index, &adapters);
    assert_eq!((first.indexed, first.skipped), (1, 1));
    assert_eq!(path(&index), original);
    assert_eq!(count(&index, "flaky", None), 1);
    for _ in 0..2 {
        let again = sync(&mut index, &adapters);
        assert_eq!((again.indexed, again.skipped), (0, 2), "stable");
        assert_eq!(path(&index), original);
    }

    age(&copy, Duration::from_mins(30));
    assert_eq!(sync(&mut index, &adapters).indexed, 1);
    assert_eq!(path(&index), copy);
    let again = sync(&mut index, &adapters);
    assert_eq!((again.indexed, again.skipped), (0, 2), "stable");
    assert_eq!(count(&index, "flaky", None), 1);

    // The winner gone, the other copy is indexed in the same sync.
    fs::remove_file(&copy).expect("remove");
    let gone = sync(&mut index, &adapters);
    assert_eq!((gone.removed, gone.indexed), (1, 1));
    assert_eq!(path(&index), original);
}

#[test]
fn copies_written_at_the_same_time_do_not_alternate() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    let original = fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let copy = fx.projects().join("-x").join(format!("{CLAUDE_ID}.jsonl"));
    write_old(&copy, &claude_lines("the flaky test", "a"));
    let at = SystemTime::now() - Duration::from_hours(1);
    for file in [&original, &copy] {
        let file = fs::File::options().write(true).open(file).expect("open");
        file.set_modified(at).expect("mtime");
    }
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &adapters).indexed, 1);
    let kept = index
        .lookup(AgentKind::Claude, &session(CLAUDE_ID))
        .expect("lookup")
        .expect("indexed")
        .path;
    for _ in 0..3 {
        let again = sync(&mut index, &adapters);
        assert_eq!((again.indexed, again.skipped), (0, 2));
        let now = index
            .lookup(AgentKind::Claude, &session(CLAUDE_ID))
            .expect("lookup")
            .expect("indexed")
            .path;
        assert_eq!(now, kept);
    }
}

#[test]
fn max_bytes_bounds_a_sync_after_its_first_file() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    fx.claude_session(CLAUDE_ID, "one", "a");
    fx.claude_session(CLAUDE_OTHER, "two", "b");
    let mut index = fx.open();
    let tiny = Budget {
        max_bytes: 1,
        ..budget()
    };
    let first = index.sync(&adapters, tiny).expect("sync");
    assert_eq!((first.indexed, first.more), (1, true), "larger, yet read");
    let second = index.sync(&adapters, tiny).expect("sync");
    assert_eq!((second.indexed, second.more), (1, false));
}

#[test]
fn only_the_head_of_a_file_past_the_cap_is_read() {
    let fx = Fixture::new();
    let adapters = fx.adapters();
    let path = fx.claude_path(CLAUDE_ID);
    let head = claude_lines("the flaky test", "fixed the race");
    let tail = claude_lines("the slow build", "cached the deps");
    write_old(&path, &format!("{head}{tail}"));
    let mut index = fx.open();
    let capped = Budget {
        max_file_bytes: u64::try_from(head.len()).expect("small"),
        ..budget()
    };
    let first = index.sync(&adapters, capped).expect("sync");
    assert_eq!((first.indexed, first.more), (1, false));
    assert_eq!(count(&index, "flaky", None), 1, "the head is indexed");
    assert_eq!(count(&index, "slow build", None), 0, "past the cap");
    let again = index.sync(&adapters, capped).expect("sync");
    assert_eq!(
        (again.indexed, again.skipped),
        (0, 1),
        "not reread unchanged"
    );
    // What is read counts against the batch, not the file's length.
    let other = fx.claude_session(CLAUDE_OTHER, "two", "b");
    let other_len = fs::metadata(&other).expect("stat").len();
    assert!(other_len < capped.max_file_bytes);
    let exact = Budget {
        max_bytes: capped.max_file_bytes + other_len,
        ..capped
    };
    age(&path, Duration::from_secs(120));
    let both = index.sync(&adapters, exact).expect("sync");
    assert_eq!((both.indexed, both.more), (2, false));
}

#[cfg(unix)]
#[test]
fn a_failed_listing_keeps_its_rows() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    if !lock_out(&fx.projects()) {
        return;
    }
    let stats = index.sync(&fx.adapters(), budget());
    restore(&fx.projects());
    assert_eq!(stats.expect("sync").removed, 0);
    assert_eq!(count(&index, "flaky", None), 1);
    assert!(
        index
            .lookup(AgentKind::Claude, &session(CLAUDE_ID))
            .expect("lookup")
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_keeps_its_rows_and_waits_for_a_change() {
    let fx = Fixture::new();
    let path = fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    file.write_all(claude_lines("now the zebra bug", "done").as_bytes())
        .expect("append");
    drop(file);
    age(&path, Duration::from_mins(30));
    if !lock_out(&path) {
        return;
    }
    let first = index.sync(&fx.adapters(), budget());
    let second = index.sync(&fx.adapters(), budget());
    restore(&path);
    let (first, second) = (first.expect("sync"), second.expect("sync"));
    assert_eq!((first.indexed, first.skipped), (0, 1));
    assert_eq!((second.indexed, second.skipped), (0, 1), "not reread");
    assert_eq!(count(&index, "flaky", None), 1, "kept");
    assert_eq!(count(&index, "zebra", None), 0);

    age(&path, Duration::from_mins(20));
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "zebra", None), 1);
}

#[test]
fn messages_are_cleaned_on_the_way_in() {
    let fx = Fixture::new();
    let long = format!("{}quokka", "filler ".repeat(1200));
    fx.claude_session(CLAUDE_ID, "\u{E000} \u{E001}", &long);
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "filler", None), 1);
    assert_eq!(count(&index, "quokka", None), 0, "past the cap");
    drop(index);
    let conn = rusqlite::Connection::open(fx.index_path()).expect("open");
    let texts: Vec<String> = conn
        .prepare("SELECT text FROM items")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(texts.len(), 1, "the empty message is not stored");
    assert!(texts[0].len() <= 8 * 1024);
}

#[test]
fn damaged_pages_are_recreated() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    drop(index);
    let mut bytes = fs::read(fx.index_path()).expect("read");
    assert!(bytes.len() > 4096, "more than one page");
    bytes[4096..].fill(0xa5);
    fs::write(fx.index_path(), bytes).expect("write");

    let mut index = fx.open();
    assert_eq!(count(&index, "flaky", None), 0, "rebuilt empty");
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    assert_eq!(count(&index, "flaky", None), 1);
}

/// A Claude adapter that describes every file it lists without reading
/// it, counting the calls: a file it cannot read fails only later, when
/// its messages are read.
#[derive(Debug)]
struct Undescribed {
    inner: ClaudeAdapter,
    describes: AtomicUsize,
}

impl AgentAdapter for Undescribed {
    fn kind(&self) -> AgentKind {
        self.inner.kind()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn thread(&self) -> Thread {
        self.inner.thread()
    }

    fn live(&self, want: LiveWant) -> Box<dyn LiveLookup> {
        self.inner.live(want)
    }

    fn session_files(&self) -> transcripts::Result<Vec<SessionFile>> {
        self.inner.session_files()
    }

    fn describe(&self, file: &SessionFile) -> transcripts::Result<Option<PastSession>> {
        self.describes.fetch_add(1, Ordering::Relaxed);
        let stem = file.path.file_stem().and_then(|s| s.to_str());
        let id = stem.and_then(|stem| ResumableId::new(session(stem)).ok());
        Ok(id.map(|id| PastSession {
            kind: AgentKind::Claude,
            id,
            file: file.clone(),
            cwd: None,
            started: None,
        }))
    }

    fn resume_args(&self, id: &ResumableId) -> Vec<String> {
        self.inner.resume_args(id)
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_never_indexed_waits_for_a_change() {
    let fx = Fixture::new();
    let path = fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let adapter = Arc::new(Undescribed {
        inner: fx.claude(),
        describes: AtomicUsize::new(0),
    });
    let adapters = Adapters::default().with(Arc::clone(&adapter) as Arc<dyn AgentAdapter>);
    let mut index = fx.open();
    if !lock_out(&path) {
        return;
    }
    let first = index.sync(&adapters, budget());
    let second = index.sync(&adapters, budget());
    restore(&path);
    let (first, second) = (first.expect("sync"), second.expect("sync"));
    assert_eq!((first.indexed, first.skipped), (0, 1));
    assert_eq!((second.indexed, second.skipped), (0, 1));
    assert_eq!(adapter.describes.load(Ordering::Relaxed), 1, "not reread");

    age(&path, Duration::from_mins(20));
    assert_eq!(sync(&mut index, &adapters).indexed, 1);
    assert_eq!(adapter.describes.load(Ordering::Relaxed), 2);
    assert_eq!(count(&index, "flaky", None), 1);
}

#[test]
fn a_sync_waits_out_another_connections_write() {
    let fx = Fixture::new();
    fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 1);
    fx.claude_session(CLAUDE_OTHER, "the zebra bug", "b");

    // Another bridge on the same file, mid-write.
    let other = rusqlite::Connection::open(fx.index_path()).expect("open");
    other
        .execute_batch("BEGIN IMMEDIATE; UPDATE sessions SET cwd = cwd;")
        .expect("write");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        other.execute_batch("COMMIT").expect("commit");
    });
    let stats = index.sync(&fx.adapters(), budget());
    writer.join().expect("writer");
    let stats = stats.expect("a sync waits rather than fails");
    assert_eq!((stats.indexed, stats.skipped), (1, 1));
    assert_eq!(count(&index, "zebra", None), 1);
}

/// The cursors of the messages in the Claude transcript at `path` that
/// contain `word`, in order.
fn cursors(fx: &Fixture, path: PathBuf, word: &str) -> Vec<ThreadCursor> {
    let mut reader = fx.claude().reader(path);
    reader.refresh().expect("read");
    reader
        .thread()
        .items()
        .iter()
        .filter(|item| match &item.content {
            ThreadContent::User { text } | ThreadContent::Assistant { text } => text.contains(word),
            _ => false,
        })
        .map(|item| item.cursor)
        .collect()
}

/// A Claude transcript in `/w` with a user then an assistant message, both
/// `text`, written at `user_at` and `assistant_at`.
fn twin_messages(fx: &Fixture, id: &str, text: &str, user_at: &str, assistant_at: &str) -> PathBuf {
    let user = json!({"type": "user", "cwd": "/w", "timestamp": user_at,
        "message": {"role": "user", "content": text}});
    let assistant = json!({"type": "assistant", "timestamp": assistant_at,
        "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
    let path = fx.claude_path(id);
    write_old(&path, &format!("{user}\n{assistant}\n"));
    path
}

#[test]
fn equal_matches_in_a_session_go_to_the_newest() {
    let fx = Fixture::new();
    // The earlier message written later: the time decides, not the place.
    let by_time = twin_messages(
        &fx,
        CLAUDE_ID,
        "the zebra bug",
        "2026-11-08T13:45:40.000Z",
        "2026-11-08T13:45:33.000Z",
    );
    // Written at the same time: the later message wins.
    let by_place = twin_messages(
        &fx,
        CLAUDE_OTHER,
        "the quokka bug",
        "2026-11-08T13:45:33.000Z",
        "2026-11-08T13:45:33.000Z",
    );
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 2);
    for (path, word, want) in [(by_time, "zebra", 0), (by_place, "quokka", 1)] {
        let cursors = cursors(&fx, path, word);
        assert_eq!(cursors.len(), 2, "{word}");
        let hits = index.search(word, None, 10).expect("search");
        assert_eq!(hits.len(), 1, "{word}");
        assert_eq!(hits[0].more, 1, "{word}");
        assert_eq!(hits[0].cursor, cursors[want], "{word}");
    }
}

#[test]
fn equal_matches_across_sessions_go_newest_first() {
    let fx = Fixture::new();
    let older = fx.claude_session(CLAUDE_ID, "the flaky test", "a");
    let newer = fx.claude_session(CLAUDE_OTHER, "the flaky test", "a");
    age(&older, Duration::from_hours(2));
    age(&newer, Duration::from_hours(1));
    let mut index = fx.open();
    // The newer is indexed first, so the row order alone would put it last.
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 2);
    assert_eq!(
        ids(&index, "flaky", None),
        [
            (AgentKind::Claude, CLAUDE_OTHER.into()),
            (AgentKind::Claude, CLAUDE_ID.into())
        ]
    );
}

#[test]
fn a_newer_session_ranks_above_an_older_one_that_matches_as_well() {
    let fx = Fixture::new();
    // The older one's match is a short message, which bm25 alone ranks
    // first.
    let older = fx.claude_session(CLAUDE_ID, "flaky", "a");
    let newer = fx.claude_session(
        CLAUDE_OTHER,
        "the build failed again because one test was flaky on the runner today",
        "a",
    );
    age(&older, Duration::from_hours(48));
    age(&newer, Duration::from_hours(1));
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 2);
    assert_eq!(
        ids(&index, "flaky", None),
        [
            (AgentKind::Claude, CLAUDE_OTHER.into()),
            (AgentKind::Claude, CLAUDE_ID.into())
        ]
    );
}

#[test]
fn the_words_in_order_rank_first_then_the_newest() {
    let fx = Fixture::new();
    let phrase = fx.claude_session(CLAUDE_ID, "a", "fix the flaky test in the runner");
    let scattered = fx.claude_session(CLAUDE_OTHER, "test is flaky", "a");
    let codex = fx.codex_session("flaky, then a test", "a");
    age(&phrase, Duration::from_hours(72));
    age(&scattered, Duration::from_hours(48));
    age(&codex, Duration::from_hours(1));
    let mut index = fx.open();
    assert_eq!(sync(&mut index, &fx.adapters()).indexed, 3);
    assert_eq!(
        ids(&index, "flaky te", None),
        [
            (AgentKind::Claude, CLAUDE_ID.into()),
            (AgentKind::Codex, CODEX_ID.into()),
            (AgentKind::Claude, CLAUDE_OTHER.into())
        ],
        "the words in order (the last a prefix) first, then the newest"
    );
}

#[test]
fn a_sessions_hit_is_a_message_with_the_words_in_order() {
    let fx = Fixture::new();
    // The user's message is shorter, so bm25 alone would pick it.
    let path = fx.claude_session(
        CLAUDE_ID,
        "test flaky",
        "so the flaky test fails only when the runner is under load",
    );
    let mut index = fx.open();
    sync(&mut index, &fx.adapters());
    let hits = index.search("flaky test", None, 10).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].more, 1);
    assert_eq!(hits[0].cursor, cursors(&fx, path, "runner")[0]);
}
