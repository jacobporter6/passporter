//! Past sessions end to end: the index built in the background from
//! Claude and Codex trees made at runtime, `GET /v1/history`, the
//! read-only `GET /v1/history/{kind}/{id}/thread` and the find in it,
//! `GET /v1/history/{kind}/{id}/find`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bridge::history::HistorySettings;
use bridge::server::{AuthFuture, AuthRejection, AuthRequest, Authenticator, Principal};
use protocol::{HistoryHits, Scope, SpawnKind, ThreadContent, ThreadMatches, ThreadPage};
use serde_json::{Value, json};
use tempfile::TempDir;
use transcripts::claude::ClaudeAdapter;
use transcripts::codex::CodexAdapter;

use crate::harness::{Bridge, CuttableHerdr, PATIENCE, StubAuth, TOKEN, enable_history};

const CLAUDE_ID: &str = "bcb59b47-a307-4f07-9239-9e7513f93895";
const CODEX_ID: &str = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a10";

/// Transcript trees for both kinds and an index path, all in one temp dir.
struct Trees {
    dir: TempDir,
}

impl Trees {
    /// A Claude session and a Codex session, each with a user message, a
    /// tool call whose output says `toolonly`, and an assistant reply.
    fn new() -> Self {
        let trees = Self {
            dir: tempfile::tempdir().expect("tmp"),
        };
        let claude = [
            json!({"type": "user", "cwd": "/home/me/git/alpha",
                "timestamp": "2026-11-08T13:45:33.000Z",
                "message": {"role": "user", "content": "please fix the flaky zebra test"}}),
            json!({"type": "assistant", "timestamp": "2026-11-08T13:45:35.000Z",
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                     "input": {"command": "cargo test"}}]}}),
            json!({"type": "user", "timestamp": "2026-11-08T13:45:36.000Z",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1",
                     "content": "toolonly output from cargo"}]}}),
            json!({"type": "assistant", "timestamp": "2026-11-08T13:45:40.000Z",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "the giraffe fixture was racing"}]}}),
        ];
        write_old(&trees.claude_path(), &claude);
        let codex = [
            json!({"timestamp": "2026-11-08T13:53:20.000Z", "type": "session_meta",
                "payload": {"id": CODEX_ID, "timestamp": "2026-11-08T13:53:14.000Z",
                            "cwd": "/home/me/git/beta"}}),
            codex_message("user", "input_text", "why is the okapi build slow"),
            json!({"timestamp": "2026-11-08T13:53:31.000Z", "type": "response_item",
                "payload": {"type": "function_call", "name": "shell", "call_id": "call_1",
                            "arguments": "{\"command\":[\"ls\"]}"}}),
            json!({"timestamp": "2026-11-08T13:53:32.000Z", "type": "response_item",
                "payload": {"type": "function_call_output", "call_id": "call_1",
                            "output": "toolonly listing"}}),
            codex_message("assistant", "output_text", "the narwhal cache was cold"),
        ];
        write_old(&trees.codex_path(), &codex);
        trees
    }

    fn projects(&self) -> PathBuf {
        self.dir.path().join("projects")
    }

    fn sessions(&self) -> PathBuf {
        self.dir.path().join("sessions")
    }

    fn index(&self) -> PathBuf {
        self.dir.path().join("state").join("history.sqlite")
    }

    fn claude_path(&self) -> PathBuf {
        self.projects()
            .join("-home-me-git-alpha")
            .join(format!("{CLAUDE_ID}.jsonl"))
    }

    fn codex_path(&self) -> PathBuf {
        self.sessions()
            .join("2026/11/08")
            .join(format!("rollout-2026-11-08T13-53-20-{CODEX_ID}.jsonl"))
    }

    /// A bridge over these trees, history on.
    async fn bridge(&self) -> Bridge {
        self.bridge_with(Arc::new(StubAuth), true).await
    }

    async fn bridge_with(&self, auth: Arc<dyn Authenticator>, history: bool) -> Bridge {
        self.bridge_tuned(auth, history, |_| {}).await
    }

    /// A bridge over these trees, history as `history` says, its history
    /// settings changed by `tune`.
    async fn bridge_tuned(
        &self,
        auth: Arc<dyn Authenticator>,
        history: bool,
        tune: impl FnOnce(&mut HistorySettings),
    ) -> Bridge {
        let (projects, sessions, index) = (self.projects(), self.sessions(), self.index());
        Bridge::start_full(CuttableHerdr::new(), auth, move |settings| {
            settings.threads.adapters = settings
                .threads
                .adapters
                .clone()
                .with(Arc::new(ClaudeAdapter::new(projects)))
                .with(Arc::new(CodexAdapter::new(sessions)));
            if history {
                enable_history(settings, &index);
            }
            tune(&mut settings.history);
        })
        .await
    }
}

fn codex_message(role: &str, part: &str, text: &str) -> Value {
    json!({"timestamp": "2026-11-08T13:53:30.000Z", "type": "response_item",
        "payload": {"type": "message", "role": role, "content": [{"type": part, "text": text}]}})
}

/// Writes `lines` as JSONL at `path`, last modified an hour ago: settled,
/// so the index takes it at once.
fn write_old(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let text: String = lines.iter().map(|line| line.to_string() + "\n").collect();
    fs::write(path, text).expect("write");
    let file = fs::File::options().write(true).open(path).expect("open");
    file.set_modified(SystemTime::now() - Duration::from_hours(1))
        .expect("mtime");
}

/// `GET path` with the app token: status and body.
async fn get(bridge: &Bridge, path: &str) -> (u16, String) {
    let response = bridge.get_authed(path).await;
    (response.status, response.body)
}

/// Searches for `q` until the first sync is through, then returns the hits.
async fn search(bridge: &Bridge, q: &str) -> HistoryHits {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let (status, body) = get(bridge, &format!("/v1/history?q={q}")).await;
        assert_eq!(status, 200, "{body}");
        let hits: HistoryHits = serde_json::from_str(&body).expect("hits");
        if !hits.indexing {
            return hits;
        }
        assert!(Instant::now() < deadline, "the index never caught up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn search_finds_user_and_assistant_text_of_both_kinds_but_not_tool_output() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;

    for (word, kind, id) in [
        ("zebra", SpawnKind::Claude, CLAUDE_ID),
        ("giraffe", SpawnKind::Claude, CLAUDE_ID),
        ("okapi", SpawnKind::Codex, CODEX_ID),
        ("narwhal", SpawnKind::Codex, CODEX_ID),
    ] {
        let hits = search(&bridge, word).await;
        assert_eq!(hits.hits.len(), 1, "{word}: {hits:?}");
        let hit = &hits.hits[0];
        assert_eq!(hit.session.kind, kind, "{word}");
        assert_eq!(hit.session.id.as_str(), id, "{word}");
        assert!(hit.snippet.contains(word), "{word}: {}", hit.snippet);
        assert!(!hit.project.contains('/'), "a name, never a path");
    }
    let alpha = search(&bridge, "zebra").await;
    assert_eq!(alpha.hits[0].project, "alpha");
    assert_eq!(search(&bridge, "okapi").await.hits[0].project, "beta");

    assert_eq!(search(&bridge, "toolonly").await.hits, []);
    let codex_only = get(&bridge, "/v1/history?q=the&kind=codex&limit=5").await;
    assert_eq!(codex_only.0, 200, "{}", codex_only.1);
    let codex_only: HistoryHits = serde_json::from_str(&codex_only.1).expect("hits");
    assert!(
        codex_only
            .hits
            .iter()
            .all(|hit| hit.session.kind == SpawnKind::Codex),
        "{codex_only:?}"
    );
    assert_ne!(codex_only.hits, []);

    // Raw FTS syntax is matched literally, never run: `OR` is one more
    // word every hit must have, and bare operators are no error.
    assert_eq!(search(&bridge, "zebra%20OR%20okapi").await.hits, []);
    for raw in ["%22", "NEAR(", "zebra%20AND%20NOT", "*", "%5E"] {
        let (status, body) = get(&bridge, &format!("/v1/history?q={raw}")).await;
        assert_eq!(status, 200, "{raw}: {body}");
    }
    for bad in [
        "",
        "?kind=claude",
        "?q=x&path=/etc",
        "?q=x&limit=0",
        "?q=x&kind=pi",
    ] {
        let (status, body) = get(&bridge, &format!("/v1/history{bad}")).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn the_hit_cursor_is_on_the_page_opened_from_it() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    for (word, kind) in [("giraffe", "claude"), ("narwhal", "codex")] {
        let hit = search(&bridge, word).await.hits.remove(0);
        let path = format!("/v1/history/{}/thread", hit.session.path_segment());
        assert!(path.starts_with(&format!("/v1/history/{kind}/")));
        let (status, body) = get(&bridge, &path).await;
        assert_eq!(status, 200, "{body}");
        let page: ThreadPage = serde_json::from_str(&body).expect("page");
        assert!(page.epoch.0.contains("-archive"), "{}", page.epoch.0);
        assert!(!page.inferred);
        let item = page
            .items
            .iter()
            .find(|item| item.cursor == hit.cursor)
            .unwrap_or_else(|| panic!("{word}: cursor {:?} not on {body}", hit.cursor));
        assert_eq!(item.turn, hit.turn, "{word}");
        let ThreadContent::Assistant { text, .. } = &item.content else {
            panic!("{word}: {item:?}");
        };
        assert!(text.contains(word), "{text}");

        // Paging after the hit leaves it out.
        let after = format!("{path}?since={}&limit=10", hit.cursor.0);
        let (status, body) = get(&bridge, &after).await;
        assert_eq!(status, 200, "{body}");
        let later: ThreadPage = serde_json::from_str(&body).expect("page");
        assert!(later.items.iter().all(|item| item.cursor > hit.cursor));
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn find_in_a_session_lists_its_matching_messages_as_its_pages_number_them() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    for (word, kind) in [("giraffe", "claude"), ("narwhal", "codex")] {
        let hit = search(&bridge, word).await.hits.remove(0);
        let path = format!("/v1/history/{}/find", hit.session.path_segment());
        assert!(path.starts_with(&format!("/v1/history/{kind}/")));
        let (status, body) = get(&bridge, &format!("{path}?q={word}")).await;
        assert_eq!(status, 200, "{body}");
        let found: ThreadMatches = serde_json::from_str(&body).expect("matches");
        assert_eq!(found.cursors, [hit.cursor], "{word}");
        assert!(!found.more);
        // Tool output is not searched, as in the search of sessions.
        let (status, body) = get(&bridge, &format!("{path}?q=toolonly")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            serde_json::from_str::<ThreadMatches>(&body).expect("matches"),
            ThreadMatches::default()
        );
        for bad in ["", "?q=", "?q=x&limit=3", "?q=%FF"] {
            let (status, body) = get(&bridge, &format!("{path}{bad}")).await;
            assert_eq!(status, 400, "{bad}: {body}");
        }
    }
    let unknown = "00000000-0000-4000-8000-000000000000";
    for (path, want) in [
        (format!("/v1/history/claude/{unknown}/find?q=x"), 404),
        (format!("/v1/history/codex/{CLAUDE_ID}/find?q=x"), 404),
        (format!("/v1/history/pi/{CLAUDE_ID}/find?q=x"), 400),
        ("/v1/history/claude/..%2Fetc/find?q=x".to_owned(), 400),
    ] {
        let (status, body) = get(&bridge, &path).await;
        assert_eq!(status, want, "{path}: {body}");
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn a_sync_out_of_budget_goes_on_at_once_and_is_indexing_until_done() {
    let trees = Trees::new();
    let third = trees
        .projects()
        .join("-home-me-git-gamma")
        .join("00000000-0000-4000-8000-00000000000c.jsonl");
    write_old(
        &third,
        &[json!({"type": "user", "cwd": "/home/me/git/gamma",
            "timestamp": "2026-11-09T09:00:00.000Z",
            "message": {"role": "user", "content": "the quokka session"}})],
    );
    // One file per batch; the next periodic sync is an hour off.
    let bridge = trees
        .bridge_tuned(Arc::new(StubAuth), true, |settings| {
            settings.batch.max_files = 1;
        })
        .await;

    let deadline = Instant::now() + PATIENCE;
    loop {
        let (status, body) = get(&bridge, "/v1/history?q=the").await;
        assert_eq!(status, 200, "{body}");
        let hits: HistoryHits = serde_json::from_str(&body).expect("hits");
        if !hits.indexing {
            assert_eq!(hits.hits.len(), 3, "done only with every file: {hits:?}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "batches out of budget waited for the next sync: {hits:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn a_search_never_syncs_but_a_thread_page_reads_the_file_again() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    let _ = search(&bridge, "zebra").await;

    // The next sync is an hour off: a new session stays unfound.
    let late = trees
        .projects()
        .join("-home-me-git-gamma")
        .join("00000000-0000-4000-8000-00000000000c.jsonl");
    write_old(
        &late,
        &[json!({"type": "user", "cwd": "/home/me/git/gamma",
            "timestamp": "2026-11-09T09:00:00.000Z",
            "message": {"role": "user", "content": "the quokka session"}})],
    );
    for _ in 0..3 {
        assert_eq!(search(&bridge, "quokka").await.hits, []);
    }

    // A held reader picks up what was appended since its last page.
    let path = format!("/v1/history/claude/{CLAUDE_ID}/thread");
    let (status, body) = get(&bridge, &path).await;
    assert_eq!(status, 200, "{body}");
    let first: ThreadPage = serde_json::from_str(&body).expect("page");
    let mut file = fs::File::options()
        .append(true)
        .open(trees.claude_path())
        .expect("open");
    let line = json!({"type": "assistant", "timestamp": "2026-11-08T13:46:00.000Z",
        "message": {"role": "assistant", "content": [
            {"type": "text", "text": "the axolotl line came later"}]}});
    writeln!(file, "{line}").expect("append");
    drop(file);
    let (status, body) = get(&bridge, &path).await;
    assert_eq!(status, 200, "{body}");
    let second: ThreadPage = serde_json::from_str(&body).expect("page");
    assert_eq!(second.epoch, first.epoch, "the same reader");
    assert!(
        second.items.iter().any(|item| matches!(
            &item.content,
            ThreadContent::Assistant { text, .. } if text.contains("axolotl")
        )),
        "{body}"
    );
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn unknown_forged_and_traversing_sessions_are_refused() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    let _ = search(&bridge, "zebra").await;
    let unknown = "00000000-0000-4000-8000-000000000000";
    for (path, want) in [
        (format!("/v1/history/claude/{unknown}/thread"), 404),
        // Indexed under the other kind.
        (format!("/v1/history/codex/{CLAUDE_ID}/thread"), 404),
        // A kind the protocol does not know.
        (format!("/v1/history/pi/{CLAUDE_ID}/thread"), 400),
        (format!("/v1/history/Claude/{CLAUDE_ID}/thread"), 400),
        // Ids that try to leave the tree never become a SessionId.
        ("/v1/history/claude/../thread".to_owned(), 400),
        ("/v1/history/claude/%2E%2E/thread".to_owned(), 400),
        ("/v1/history/claude/..%2Fetc/thread".to_owned(), 400),
        ("/v1/history/claude/a%00b/thread".to_owned(), 400),
        (
            format!("/v1/history/claude/{CLAUDE_ID}/thread?cursor=1"),
            400,
        ),
    ] {
        let (status, body) = get(&bridge, &path).await;
        assert_eq!(status, want, "{path}: {body}");
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn an_indexed_path_its_adapter_does_not_own_is_not_read() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    let _ = search(&bridge, "zebra").await;
    // The indexed file becomes a symlink to a file outside the tree.
    let outside = trees.dir.path().join("outside.jsonl");
    fs::rename(trees.claude_path(), &outside).expect("move");
    std::os::unix::fs::symlink(&outside, trees.claude_path()).expect("link");
    let (status, body) = get(&bridge, &format!("/v1/history/claude/{CLAUDE_ID}/thread")).await;
    assert_eq!(status, 404, "{body}");
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn history_off_answers_404() {
    let trees = Trees::new();
    let bridge = trees.bridge_with(Arc::new(StubAuth), false).await;
    for path in [
        "/v1/history?q=zebra".to_owned(),
        format!("/v1/history/claude/{CLAUDE_ID}/thread"),
        format!("/v1/history/claude/{CLAUDE_ID}/find?q=zebra"),
    ] {
        let (status, _) = get(&bridge, &path).await;
        assert_eq!(status, 404, "{path}");
    }
    assert!(!trees.index().exists(), "no index is made");
    bridge.stop().await.expect("stops");
}

/// Accepts the app token as an app session and `car-token` as a car one.
#[derive(Debug)]
struct CarAuth;

const CAR_TOKEN: &str = "car-token";

impl Authenticator for CarAuth {
    fn authenticate<'a>(&'a self, request: AuthRequest<'a>) -> AuthFuture<'a> {
        let header = request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Box::pin(async move {
            match header.as_deref() {
                Some(h) if h == format!("Bearer {TOKEN}") => Ok(Principal::new("phone")),
                Some(h) if h == format!("Bearer {CAR_TOKEN}") => Ok(Principal {
                    scope: Scope::Car,
                    ..Principal::new("phone")
                }),
                _ => Err(AuthRejection::Unauthenticated),
            }
        })
    }
}

#[tokio::test]
async fn a_car_session_is_refused() {
    let trees = Trees::new();
    let bridge = trees.bridge_with(Arc::new(CarAuth), true).await;
    let _ = search(&bridge, "zebra").await;
    for path in [
        "/v1/history?q=zebra".to_owned(),
        format!("/v1/history/claude/{CLAUDE_ID}/thread"),
        format!("/v1/history/claude/{CLAUDE_ID}/find?q=zebra"),
    ] {
        let car = bridge
            .http(
                "GET",
                &path,
                &[("authorization", &format!("Bearer {CAR_TOKEN}"))],
            )
            .await;
        assert_eq!(car.status, 403, "{path}");
        let app = bridge.get_authed(&path).await;
        assert_eq!(app.status, 200, "{path}: {}", app.body);
    }
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn a_deleted_index_is_rebuilt_on_restart() {
    let trees = Trees::new();
    let bridge = trees.bridge().await;
    assert_eq!(search(&bridge, "zebra").await.hits.len(), 1);
    bridge.stop().await.expect("stops");

    for suffix in ["", "-wal", "-shm"] {
        let mut name = trees.index().into_os_string();
        name.push(suffix);
        let _ = fs::remove_file(name);
    }
    assert!(!trees.index().exists());

    let bridge = trees.bridge().await;
    assert_eq!(search(&bridge, "narwhal").await.hits.len(), 1);
    assert!(trees.index().exists(), "rebuilt");
    bridge.stop().await.expect("stops");
}

#[tokio::test]
async fn an_unusable_index_leaves_history_off_and_the_bridge_up() {
    let trees = Trees::new();
    // The index's directory is a file: it cannot be created.
    fs::write(trees.dir.path().join("state"), "not a dir").expect("write");
    let bridge = trees.bridge().await;
    let (status, _) = get(&bridge, "/v1/history?q=zebra").await;
    assert_eq!(status, 404);
    assert_eq!(bridge.agents().await.len(), 0, "the rest still serves");
    bridge.stop().await.expect("stops");
}
