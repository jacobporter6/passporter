//! Finding a live agent's transcript through the [`AgentAdapter`] boundary,
//! over transcript trees built in a temp dir.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use protocol::{AgentKind, Timestamp};
use transcripts::claude::ClaudeAdapter;
use transcripts::claude::project_slug;
use transcripts::codex::CodexAdapter;
use transcripts::{Adapters, AgentAdapter, LiveLookup, LiveWant, Located, SessionId};

const A: &str = "01a1bb68-3fa5-78d3-9809-5887b47e4fcc";
const B: &str = "01a1bb6f-45a9-7332-adc0-fd8600af2b96";
const CWD: &str = "/work/repo";

fn want(session: Option<&str>, not_before: Option<Timestamp>) -> LiveWant {
    LiveWant {
        cwd: PathBuf::from(CWD),
        session: session.map(|id| SessionId::new(id).expect("id")),
        not_before,
        resumed: None,
        scan_every: Duration::ZERO,
    }
}

fn poll(lookup: &mut dyn LiveLookup) -> Option<Located> {
    lookup
        .poll(Instant::now(), SystemTime::now())
        .expect("poll")
}

fn millis(at: SystemTime) -> Timestamp {
    let since = at.duration_since(UNIX_EPOCH).expect("after the epoch");
    Timestamp::from_unix_millis(u64::try_from(since.as_millis()).expect("fits"))
}

/// Appends a line to Claude session `id` in [`CWD`]'s project directory.
fn claude_write(projects: &Path, id: &str) -> PathBuf {
    let dir = projects.join(project_slug(Path::new(CWD)));
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("{id}.jsonl"));
    let mut file = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .expect("open");
    writeln!(file, "{{}}").expect("write");
    path
}

/// A Codex rollout for session `id` in `cwd`, started at `time`
/// (`2026-11-08T13-45-33`, as in the file name).
fn rollout(sessions: &Path, day: &str, time: &str, id: &str, cwd: &str) -> PathBuf {
    let dir = sessions.join(day);
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("rollout-{time}-{id}.jsonl"));
    let (date, clock) = time.split_once('T').expect("time");
    let started = format!("{date}T{}Z", clock.replace('-', ":"));
    let meta = serde_json::json!({
        "timestamp": started,
        "type": "session_meta",
        "payload": {"id": id, "cwd": cwd, "timestamp": started},
    });
    fs::write(&path, format!("{meta}\n")).expect("write");
    path
}

#[test]
fn claude_by_id_finds_the_session_file() {
    let tmp = tempfile::tempdir().expect("tmp");
    let adapter = ClaudeAdapter::new(tmp.path());
    assert_eq!(adapter.kind(), AgentKind::Claude);
    assert_eq!(adapter.root(), tmp.path());
    let mut live = adapter.live(want(Some(A), None));
    assert_eq!(poll(live.as_mut()), None);
    let path = claude_write(tmp.path(), A);
    assert_eq!(
        poll(live.as_mut()),
        Some(Located {
            path,
            inferred: false,
            session: None,
        })
    );
}

#[test]
fn claude_by_folder_infers_the_session() {
    let tmp = tempfile::tempdir().expect("tmp");
    let adapter = ClaudeAdapter::new(tmp.path());
    let path = claude_write(tmp.path(), A);
    let mut live = adapter.live(want(None, None));
    assert_eq!(
        poll(live.as_mut()),
        Some(Located {
            path,
            inferred: true,
            session: Some(SessionId::new(A).expect("id")),
        })
    );
}

#[test]
fn codex_by_id_finds_the_rollout() {
    let tmp = tempfile::tempdir().expect("tmp");
    let adapter = CodexAdapter::new(tmp.path());
    assert_eq!(adapter.kind(), AgentKind::Codex);
    let path = rollout(
        tmp.path(),
        "2026/11/08",
        "2026-11-08T13-00-00",
        A,
        "/elsewhere",
    );
    rollout(tmp.path(), "2026/11/08", "2026-11-08T14-00-00", B, CWD);
    let mut live = adapter.live(want(Some(A), None));
    assert_eq!(
        poll(live.as_mut()),
        Some(Located {
            path,
            inferred: false,
            session: None,
        })
    );
}

#[test]
fn a_named_session_with_no_file_never_falls_back_to_the_folder() {
    // Another session's transcript sits in the same folder; the named one
    // has none, so the lookup must find nothing rather than guess.
    let tmp = tempfile::tempdir().expect("tmp");
    let claude = ClaudeAdapter::new(tmp.path().join("projects"));
    claude_write(claude.root(), B);
    let mut live = claude.live(want(Some(A), None));
    assert_eq!(poll(live.as_mut()), None);
    claude_write(claude.root(), B);
    assert_eq!(poll(live.as_mut()), None);

    let codex = CodexAdapter::new(tmp.path().join("sessions"));
    rollout(codex.root(), "2026/11/08", "2026-11-08T13-00-00", B, CWD);
    let mut live = codex.live(want(Some(A), None));
    assert_eq!(poll(live.as_mut()), None);
    assert_eq!(poll(live.as_mut()), None);
}

#[test]
fn codex_by_folder_takes_the_session_from_the_file_name() {
    let tmp = tempfile::tempdir().expect("tmp");
    let adapter = CodexAdapter::new(tmp.path());
    rollout(
        tmp.path(),
        "2026/11/08",
        "2026-11-08T13-00-00",
        A,
        "/elsewhere",
    );
    let path = rollout(tmp.path(), "2026/11/08", "2026-11-08T12-00-00", B, CWD);
    let mut live = adapter.live(want(None, None));
    assert_eq!(
        poll(live.as_mut()),
        Some(Located {
            path,
            inferred: true,
            session: Some(SessionId::new(B).expect("id")),
        })
    );
}

#[test]
fn codex_finds_a_resumed_session_at_any_age_where_the_folder_would_not() {
    // `codex resume` appends to the original rollout: months old, so past
    // a named search's 31 days and started long before the agent, while a
    // newer session of the same folder is there to be guessed.
    let tmp = tempfile::tempdir().expect("tmp");
    let codex = CodexAdapter::new(tmp.path());
    let resumed = rollout(tmp.path(), "2026/01/05", "2026-01-05T09-00-00", A, CWD);
    for day in 1..=31 {
        fs::create_dir_all(tmp.path().join(format!("2026/10/{day:02}"))).expect("mkdir");
    }
    let newer = rollout(tmp.path(), "2026/11/08", "2026-11-08T13-00-00", B, CWD);
    let arrived = Timestamp::from_unix_millis(1_794_140_000_000); // 2026-11-08T12:13Z

    assert_eq!(poll(codex.live(want(Some(A), None)).as_mut()), None);
    let guessed = poll(codex.live(want(None, Some(arrived))).as_mut()).expect("a guess");
    assert_eq!(guessed.path, newer);

    let mut resuming = want(None, Some(arrived));
    resuming.resumed = Some(SessionId::new(A).expect("id"));
    assert_eq!(
        poll(codex.live(resuming.clone()).as_mut()),
        Some(Located {
            path: resumed,
            inferred: false,
            session: Some(SessionId::new(A).expect("id")),
        })
    );
    // A session herdr names still wins.
    resuming.session = Some(SessionId::new(B).expect("id"));
    let named = poll(codex.live(resuming).as_mut()).expect("named");
    assert_eq!((named.path, named.session), (newer, None));
}

#[test]
fn claude_matches_a_resumed_session_by_folder() {
    let tmp = tempfile::tempdir().expect("tmp");
    let claude = ClaudeAdapter::new(tmp.path());
    let older = claude_write(tmp.path(), A);
    File::options()
        .write(true)
        .open(older)
        .and_then(|f| f.set_modified(SystemTime::now() - Duration::from_mins(10)))
        .expect("age");
    let latest = claude_write(tmp.path(), B);
    let mut resuming = want(None, None);
    resuming.resumed = Some(SessionId::new(A).expect("id"));
    let found = poll(claude.live(resuming).as_mut()).expect("a match");
    assert_eq!(found.path, latest);
    assert!(found.inferred);
}

#[test]
fn not_before_excludes_an_older_file() {
    // Claude: a file last written before the agent started.
    let tmp = tempfile::tempdir().expect("tmp");
    let claude = ClaudeAdapter::new(tmp.path().join("projects"));
    claude_write(claude.root(), A);
    let later = millis(SystemTime::now() + Duration::from_hours(1));
    assert_eq!(poll(claude.live(want(None, Some(later))).as_mut()), None);
    let earlier = millis(SystemTime::now() - Duration::from_hours(1));
    assert!(poll(claude.live(want(None, Some(earlier))).as_mut()).is_some());

    // Codex: a rollout started before the agent.
    let codex = CodexAdapter::new(tmp.path().join("sessions"));
    rollout(codex.root(), "2026/11/08", "2026-11-08T13-00-00", A, CWD);
    let after = Timestamp::from_unix_millis(1_794_150_000_000); // 2026-11-08T15:00Z
    assert_eq!(poll(codex.live(want(None, Some(after))).as_mut()), None);
    let before = Timestamp::from_unix_millis(1_794_140_000_000); // 2026-11-08T12:13Z
    assert!(poll(codex.live(want(None, Some(before))).as_mut()).is_some());
}

#[test]
fn a_folder_match_never_flips_between_two_sessions() {
    let tmp = tempfile::tempdir().expect("tmp");
    let adapter = ClaudeAdapter::new(tmp.path());
    // Another pane's session in the same folder, created first.
    claude_write(tmp.path(), B);
    std::thread::sleep(Duration::from_millis(5));
    claude_write(tmp.path(), A);
    let mut live = adapter.live(want(None, None));
    let session = |live: &mut dyn LiveLookup| poll(live).and_then(|found| found.session);
    let a = SessionId::new(A).expect("id");
    assert_eq!(session(live.as_mut()), Some(a.clone()));
    for _ in 0..3 {
        claude_write(tmp.path(), B);
        assert_eq!(session(live.as_mut()), Some(a.clone()), "B predates A");
        claude_write(tmp.path(), A);
        assert_eq!(session(live.as_mut()), Some(a.clone()));
    }
}

#[test]
fn builtin_uses_an_override_root() {
    let tmp = tempfile::tempdir().expect("tmp");
    let projects = tmp.path().join("projects");
    let sessions = tmp.path().join("sessions");
    let adapters = Adapters::builtin(&[
        (AgentKind::Claude, projects.clone()),
        (AgentKind::Codex, sessions.clone()),
    ]);
    let kinds: Vec<_> = adapters.kinds().collect();
    assert_eq!(kinds, [AgentKind::Claude, AgentKind::Codex]);
    let root = |kind| adapters.get(kind).expect("configured").root().to_path_buf();
    assert_eq!(root(AgentKind::Claude), projects);
    assert_eq!(root(AgentKind::Codex), sessions);
    assert!(adapters.get(AgentKind::Pi).is_none());
}

#[test]
fn with_replaces_an_adapter_of_the_same_kind() {
    let tmp = tempfile::tempdir().expect("tmp");
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    let adapters = Adapters::default()
        .with(Arc::new(ClaudeAdapter::new(&first)))
        .with(Arc::new(CodexAdapter::new(tmp.path())))
        .with(Arc::new(ClaudeAdapter::new(&second)));
    assert_eq!(adapters.iter().count(), 2);
    let claude = adapters.get(AgentKind::Claude).expect("claude");
    assert_eq!(claude.root(), second);
}
