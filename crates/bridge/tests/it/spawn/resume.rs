//! `POST /v1/history/resume`: an indexed past session started again in a
//! spawn tab, with the adapter's arguments over the id the index knows and
//! nothing from the client, against `FakeHerdr` and transcript trees made
//! at runtime.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bridge::auth::RateLimit;
use bridge::server::{AuthFuture, AuthRejection, AuthRequest, Authenticator, Principal};
use herdr::{AgentName, AgentSession, Call, Herdr, StartAgent};
use protocol::{
    HistoryHits, Scope, SpawnKind, SpawnRefusal, SpawnResult, ThreadContent, ThreadPage,
};
use serde_json::{Value, json};
use transcripts::claude::ClaudeAdapter;
use transcripts::codex::CodexAdapter;

use super::{Fixture, KEY1, KEY2, KEY3, NO_CALLS, NO_LINES, body, fixture_full, refusal};
use crate::harness::{Bridge, CuttableHerdr, PATIENCE, enable_history};

/// A Claude session that ran in the `web` project.
const CLAUDE_ID: &str = "bcb59b47-a307-4f07-9239-9e7513f93895";
/// A Codex session that ran in the `api` project.
const CODEX_ID: &str = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a10";
/// A Codex session that ran in a folder outside every project.
const STRAY_ID: &str = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a11";
/// A UUID the index does not know.
const UNKNOWN_ID: &str = "00000000-0000-4000-8000-00000000000f";

/// How the history of a [`resumable`] fixture is set up.
#[derive(Clone, Copy)]
struct Opts {
    history: bool,
    resume: bool,
    outside: bool,
    /// Spawns (and resumes) each device may ask for per minute; the
    /// default budget when `None`.
    rate: Option<u32>,
    /// Results each ledger remembers; the default when `None`.
    remembered: Option<usize>,
    /// Whether herdr reports the session a started agent resumes.
    sessions: Sessions,
}

/// Whether herdr reports a started agent's session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sessions {
    Reported,
    /// Never (hooks off, or not yet).
    Unreported,
}

const ON: Opts = Opts {
    history: true,
    resume: true,
    outside: false,
    rate: None,
    remembered: None,
    sessions: Sessions::Reported,
};

/// The spawn [`Fixture`] (both kinds allowed), plus a Claude session in
/// `web`, a Codex one in `api` and a Codex one in `elsewhere` (a real
/// folder outside the projects), indexed before it returns when history
/// is on. Started agents carry the session their args resume, as Claude's
/// and Codex's herdr integrations would report it, unless
/// `sessions` says otherwise.
async fn resumable(opts: Opts) -> Fixture {
    let tmp = tempfile::tempdir().expect("tmp");
    let base = tmp.path().to_owned();
    let elsewhere = base.join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("elsewhere");
    let (projects, sessions) = (base.join("claude"), base.join("codex"));
    let web = base.join("repos/web");
    write_old(
        &projects
            .join(transcripts::claude::project_slug(&web))
            .join(format!("{CLAUDE_ID}.jsonl")),
        &[
            json!({"type": "user", "cwd": web, "timestamp": "2026-11-08T13:45:33.000Z",
            "message": {"role": "user", "content": "please fix the flaky zebra test"}}),
        ],
    );
    for (id, cwd, word) in [
        (CODEX_ID, base.join("repos/api"), "okapi"),
        (STRAY_ID, elsewhere, "narwhal"),
    ] {
        write_old(
            &sessions
                .join("2026/11/08")
                .join(format!("rollout-2026-11-08T13-53-20-{id}.jsonl")),
            &[
                json!({"timestamp": "2026-11-08T13:53:20.000Z", "type": "session_meta",
                    "payload": {"id": id, "timestamp": "2026-11-08T13:53:14.000Z", "cwd": cwd}}),
                json!({"timestamp": "2026-11-08T13:53:30.000Z", "type": "response_item",
                    "payload": {"type": "message", "role": "user",
                                "content": [{"type": "input_text", "text": word}]}}),
            ],
        );
    }
    let index = base.join("state/history.sqlite");
    let f = fixture_full(
        tmp,
        |fake| {
            if opts.sessions == Sessions::Reported {
                fake.on_start(resumed_session);
            }
        },
        move |settings| {
            if let Some(requests) = opts.rate {
                settings.spawn.rate = RateLimit::per_minute(requests);
            }
            if let Some(remembered) = opts.remembered {
                settings.spawn.idempotency_capacity = remembered;
            }
            if let Some(spawn) = settings.spawn.config.as_mut() {
                spawn.kinds = vec![SpawnKind::Claude, SpawnKind::Codex];
            }
            settings.threads.adapters = settings
                .threads
                .adapters
                .clone()
                .with(Arc::new(ClaudeAdapter::new(projects)))
                .with(Arc::new(CodexAdapter::new(sessions)));
            if opts.history {
                enable_history(settings, &index);
                settings.history.config.resume = opts.resume;
                settings.history.config.resume_outside_projects = opts.outside;
            }
        },
    )
    .await;
    if opts.history {
        indexed(&f.bridge).await;
    }
    f
}

/// The session a started agent reports: the one its args resume.
fn resumed_session(spec: &StartAgent) -> Option<AgentSession> {
    let id = match spec.args.as_slice() {
        [flag, id] if flag == "--resume" || flag == "resume" => id.clone(),
        _ => return None,
    };
    Some(AgentSession {
        source: format!("herdr:{}", spec.kind),
        agent: spec.kind.clone(),
        kind: "id".to_owned(),
        value: id,
    })
}

/// Writes `lines` as JSONL at `path`, last modified an hour ago, so the
/// index takes it at once.
fn write_old(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let text: String = lines.iter().map(|line| line.to_string() + "\n").collect();
    fs::write(path, text).expect("write");
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_hours(1)))
        .expect("mtime");
}

/// Waits until the first sync is through.
async fn indexed(bridge: &Bridge) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let response = bridge.get_authed("/v1/history?q=zebra").await;
        assert_eq!(response.status, 200, "{}", response.body);
        let hits: HistoryHits = serde_json::from_str(&response.body).expect("hits");
        if !hits.indexing {
            assert_eq!(hits.hits.len(), 1, "{hits:?}");
            return;
        }
        assert!(Instant::now() < deadline, "the index never caught up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn resume_body(key: &str, kind: &str, id: &str) -> String {
    json!({
        "idempotencyKey": key,
        "session": {"kind": kind, "id": id},
        "createdAt": 1_762_500_000_000_u64,
    })
    .to_string()
}

impl Fixture {
    async fn resume(&self, body: &str) -> (u16, SpawnResult) {
        let response = self.bridge.post_authed("/v1/history/resume", body).await;
        let result = serde_json::from_str(&response.body)
            .unwrap_or_else(|e| panic!("{e}: {}", response.body));
        (response.status, result)
    }

    /// The args and kind of every agent started so far.
    fn started(&self) -> Vec<(String, Vec<String>)> {
        self.starts()
            .into_iter()
            .filter_map(|call| match call {
                Call::Start { kind, args, .. } => Some((kind, args)),
                _ => None,
            })
            .collect()
    }

    /// The folder the agent in the newest tab started in.
    async fn started_in(&self) -> PathBuf {
        let Some(Call::Start { pane, .. }) = self.starts().pop() else {
            panic!("nothing started");
        };
        let agent = Herdr::agent(self.bridge.fake(), &herdr::Target::from(&pane))
            .await
            .expect("agent");
        agent.cwd.expect("cwd")
    }
}

#[tokio::test]
async fn resumes_with_the_adapters_args_in_the_project_folder() {
    let f = resumable(ON).await;
    for (key, kind, id, args, folder) in [
        (
            KEY1,
            "claude",
            CLAUDE_ID,
            ["--resume", CLAUDE_ID],
            "repos/web",
        ),
        (KEY2, "codex", CODEX_ID, ["resume", CODEX_ID], "repos/api"),
    ] {
        let (status, result) = f.resume(&resume_body(key, kind, id)).await;
        assert_eq!(status, 200, "{kind}: {result:?}");
        let SpawnResult::Spawned {
            agent_id,
            replayed: false,
            prompt_error: None,
        } = result
        else {
            panic!("{kind}: not resumed: {result:?}");
        };
        let (started_kind, started_args) = f.started().pop().expect("started");
        assert_eq!(started_kind, kind);
        assert_eq!(started_args, args, "{kind}");
        assert!(f.started_in().await.ends_with(folder), "{kind}");
        assert_eq!(
            agent_id.session().map(protocol::SessionId::as_str),
            Some(id),
            "{kind}"
        );
    }
    assert!(f.prompts().is_empty(), "no first prompt");

    // The audit names the session, before and after.
    let lines = f.audit_lines();
    let claude: Vec<&Value> = lines
        .iter()
        .filter(|l| l["idempotencyKey"] == KEY1)
        .collect();
    assert_eq!(claude.len(), 2, "{lines:?}");
    assert_eq!(claude[0]["phase"], "execute");
    assert_eq!(claude[1]["phase"], "result");
    for line in &claude {
        assert_eq!(line["resume"], CLAUDE_ID);
        assert_eq!(line["project"], "web");
        assert_eq!(line["agentKind"], "claude");
    }
    assert_eq!(claude[1]["outcome"], "spawned");
    let text = fs::read_to_string(&f.audit).expect("audit");
    assert!(
        !text.contains(&*f.tmp.path().to_string_lossy()),
        "never a path: {text}"
    );
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_plain_spawn_still_starts_without_arguments() {
    let f = resumable(ON).await;
    let (status, result) = f.post(&body(KEY1, "web", "claude", None)).await;
    assert_eq!(status, 200, "{result:?}");
    assert_eq!(f.started(), [("claude".to_owned(), Vec::new())]);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_replay_starts_nothing_more() {
    let f = resumable(ON).await;
    let request = resume_body(KEY1, "claude", CLAUDE_ID);
    let (_, first) = f.resume(&request).await;
    let SpawnResult::Spawned { agent_id, .. } = first else {
        panic!("not resumed: {first:?}");
    };
    let (status, again) = f.resume(&request).await;
    assert_eq!(status, 200, "{again:?}");
    assert!(
        matches!(&again, SpawnResult::Spawned { agent_id: id, replayed: true, .. } if *id == agent_id),
        "{again:?}"
    );
    assert_eq!(f.started().len(), 1);

    // The same key for another session is a conflict.
    let (status, other) = f.resume(&resume_body(KEY1, "codex", CODEX_ID)).await;
    assert_eq!(status, 422, "{other:?}");
    assert_eq!(refusal(&other), Some(SpawnRefusal::IdempotencyConflict));
    assert_eq!(f.started().len(), 1);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn unknown_sessions_are_refused_before_herdr_or_the_audit() {
    let f = resumable(ON).await;
    for (key, id) in [
        ("00000000-0000-4000-8000-0000000000a1", UNKNOWN_ID),
        // Not UUIDs: never an argument, whatever the index holds.
        (
            "00000000-0000-4000-8000-0000000000a2",
            "--dangerously-skip-permissions",
        ),
        ("00000000-0000-4000-8000-0000000000a3", "-rf"),
        (
            "00000000-0000-4000-8000-0000000000a4",
            "agent-a68d166416019d2c0",
        ),
        (
            "00000000-0000-4000-8000-0000000000a5",
            "BCB59B47-A307-4F07-9239-9E7513F93895",
        ),
    ] {
        let (status, result) = f.resume(&resume_body(key, "claude", id)).await;
        assert_eq!(status, 404, "{id}: {result:?}");
        assert_eq!(refusal(&result), Some(SpawnRefusal::UnknownSession), "{id}");
    }
    // The Codex session, asked for as Claude's.
    let (status, result) = f
        .resume(&resume_body(
            "00000000-0000-4000-8000-0000000000a6",
            "claude",
            CODEX_ID,
        ))
        .await;
    assert_eq!(status, 404, "{result:?}");
    assert_eq!(f.bridge.fake().calls(), NO_CALLS, "herdr is never asked");
    assert_eq!(f.audit_lines(), NO_LINES);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_session_a_live_agent_has_is_refused() {
    let f = resumable(ON).await;
    // Someone resumed it at the desk: herdr reports its session.
    let fake = f.bridge.fake();
    let desk = fake
        .create_workspace("desk", Some(&f.tmp.path().join("repos/web")))
        .await
        .expect("workspace");
    fake.start_agent(&StartAgent {
        name: AgentName::new("desk").expect("name"),
        kind: "claude".to_owned(),
        pane: desk.root_pane.pane_id,
        args: vec!["--resume".to_owned(), CLAUDE_ID.to_owned()],
        timeout: None,
    })
    .await
    .expect("start");
    f.bridge
        .wait_for_agents("the live session", |agents| {
            agents
                .iter()
                .any(|a| a.id.session().is_some_and(|s| s.as_str() == CLAUDE_ID))
        })
        .await;
    let (status, result) = f.resume(&resume_body(KEY1, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(SpawnRefusal::SessionLive));
    assert_eq!(f.started().len(), 1, "only the desk's");
    assert_eq!(f.audit_lines(), NO_LINES);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn two_resumes_of_one_session_start_one_agent() {
    let f = resumable(ON).await;
    // Under different keys (two devices, or a retry under a fresh key),
    // at once: the hub lists neither agent yet when both are checked.
    let (first, second) = (
        resume_body(KEY1, "claude", CLAUDE_ID),
        resume_body(KEY2, "claude", CLAUDE_ID),
    );
    let (a, b) = tokio::join!(f.resume(&first), f.resume(&second));
    let mut statuses = [a.0, b.0];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409], "{a:?} {b:?}");
    let live = if a.0 == 409 { &a.1 } else { &b.1 };
    assert_eq!(refusal(live), Some(SpawnRefusal::SessionLive));
    assert_eq!(f.started().len(), 1, "one agent on the session");

    // Once that resume is through, the session is the live agent's.
    let (status, result) = f.resume(&resume_body(KEY3, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(f.started().len(), 1);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_retry_the_ledger_forgot_gets_its_own_agent_back() {
    // Remembering one result: the second resume evicts the first, as a
    // bridge restart would.
    let f = resumable(Opts {
        remembered: Some(1),
        ..ON
    })
    .await;
    let request = resume_body(KEY1, "claude", CLAUDE_ID);
    let (_, first) = f.resume(&request).await;
    let SpawnResult::Spawned { agent_id, .. } = first else {
        panic!("not resumed: {first:?}");
    };
    let (status, other) = f.resume(&resume_body(KEY2, "codex", CODEX_ID)).await;
    assert_eq!(status, 200, "{other:?}");
    let listed = agent_id.clone();
    f.bridge
        .wait_for_agents("the resumed agent", |agents| {
            agents.iter().any(|a| a.id == listed)
        })
        .await;

    let (status, again) = f.resume(&request).await;
    assert_eq!(status, 200, "{again:?}");
    assert!(
        matches!(&again, SpawnResult::Spawned { agent_id: id, replayed: true, prompt_error: None } if *id == agent_id),
        "{again:?}"
    );
    assert_eq!(f.started().len(), 2, "nothing new started");
    let lines: Vec<Value> = f
        .audit_lines()
        .into_iter()
        .filter(|l| l["idempotencyKey"] == KEY1)
        .collect();
    let phases: Vec<&Value> = lines.iter().map(|l| &l["phase"]).collect();
    assert_eq!(phases, ["execute", "result", "result"], "no second execute");

    // Another key still finds the session live.
    let (status, live) = f.resume(&resume_body(KEY3, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 409, "{live:?}");
    assert_eq!(refusal(&live), Some(SpawnRefusal::SessionLive));
    assert_eq!(f.started().len(), 2);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_resumed_agent_without_a_session_keeps_it_live_until_it_is_gone() {
    // herdr never reports the session (hooks off, or not yet).
    let f = resumable(Opts {
        sessions: Sessions::Unreported,
        ..ON
    })
    .await;
    let (status, first) = f.resume(&resume_body(KEY1, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 200, "{first:?}");
    let SpawnResult::Spawned { agent_id, .. } = first else {
        panic!("not resumed: {first:?}");
    };
    assert_eq!(agent_id.session(), None, "listed without a session");

    // After that resume answered, under a new key.
    let (status, again) = f.resume(&resume_body(KEY2, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 409, "{again:?}");
    assert_eq!(refusal(&again), Some(SpawnRefusal::SessionLive));
    assert_eq!(f.started().len(), 1, "one agent on the session");

    // Once its tab is closed, the session may start again.
    let fake = f.bridge.fake();
    let pane = herdr::PaneId::new(agent_id.pane().as_str());
    let tab = Herdr::agent(fake, &herdr::Target::from(&pane))
        .await
        .expect("agent")
        .tab_id;
    fake.close_tab(&tab).await.expect("close");
    f.bridge
        .wait_for_agents("the agent to leave", |agents| {
            agents.iter().all(|a| a.id != agent_id)
        })
        .await;
    let (status, later) = f.resume(&resume_body(KEY3, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 200, "{later:?}");
    assert_eq!(f.started().len(), 2);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_resumed_codex_agent_without_a_session_reads_the_session_it_resumed() {
    let f = resumable(Opts {
        sessions: Sessions::Unreported,
        ..ON
    })
    .await;
    // A later session of the same folder: what a folder match would take
    // when the agent's start is unknown (and the resumed one started long
    // before the agent, so a match from its start would take nothing).
    let api = f.tmp.path().join("repos/api");
    let later = "019a6338-0bb3-7d52-a4d4-7e2c6f5e8a12";
    write_old(
        &f.tmp
            .path()
            .join("codex/2026/11/09")
            .join(format!("rollout-2026-11-09T10-00-00-{later}.jsonl")),
        &[
            json!({"timestamp": "2026-11-09T10:00:00.000Z", "type": "session_meta",
                "payload": {"id": later, "timestamp": "2026-11-09T10:00:00.000Z", "cwd": api}}),
            json!({"timestamp": "2026-11-09T10:00:05.000Z", "type": "response_item",
                "payload": {"type": "message", "role": "user",
                            "content": [{"type": "input_text", "text": "giraffe"}]}}),
        ],
    );
    let (status, result) = f.resume(&resume_body(KEY1, "codex", CODEX_ID)).await;
    assert_eq!(status, 200, "{result:?}");
    let SpawnResult::Spawned { agent_id, .. } = result else {
        panic!("not resumed: {result:?}");
    };
    assert_eq!(agent_id.session(), None, "listed without a session");

    let response = f
        .bridge
        .get_authed(&format!("/v1/agents/{agent_id}/thread"))
        .await;
    assert_eq!(response.status, 200, "{}", response.body);
    let page: ThreadPage = serde_json::from_str(&response.body).expect("thread page");
    let said: Vec<&str> = page
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ThreadContent::User { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(said, ["okapi"], "the resumed session's rollout");
    assert!(
        !page.inferred,
        "found by the session it resumed, not guessed"
    );
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_session_matched_to_a_listed_agent_by_folder_is_live() {
    let f = resumable(ON).await;
    // A Claude agent at the desk with hooks off: herdr reports no
    // session, and the bridge matches its transcript by folder.
    let fake = f.bridge.fake();
    let web = f.tmp.path().join("repos/web");
    let desk = fake
        .create_workspace("desk", Some(&web))
        .await
        .expect("workspace");
    fake.start_agent(&StartAgent {
        name: AgentName::new("desk").expect("name"),
        kind: "claude".to_owned(),
        pane: desk.root_pane.pane_id.clone(),
        args: Vec::new(),
        timeout: None,
    })
    .await
    .expect("start");
    // Its transcript is the one it writes now.
    let transcript = f
        .tmp
        .path()
        .join("claude")
        .join(transcripts::claude::project_slug(&web))
        .join(format!("{CLAUDE_ID}.jsonl"));
    fs::File::options()
        .append(true)
        .open(&transcript)
        .and_then(|file| file.set_modified(SystemTime::now()))
        .expect("touch");
    let pane = desk.root_pane.pane_id.as_str().to_owned();
    let listed = f
        .bridge
        .wait_for_agents("the desk agent", |agents| {
            agents.iter().any(|a| a.id.pane().as_str() == pane)
        })
        .await;
    let id = listed
        .iter()
        .find(|a| a.id.pane().as_str() == pane)
        .expect("listed")
        .id
        .clone();
    assert_eq!(id.session(), None, "no session from herdr");
    let response = f
        .bridge
        .get_authed(&format!("/v1/agents/{id}/thread"))
        .await;
    assert_eq!(response.status, 200, "{}", response.body);
    let thread: ThreadPage = serde_json::from_str(&response.body).expect("page");
    assert!(thread.inferred, "matched by folder: {thread:?}");

    let (status, result) = f.resume(&resume_body(KEY1, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(SpawnRefusal::SessionLive));
    assert_eq!(f.started().len(), 1, "only the desk's");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_key_used_for_a_spawn_never_resumes_as_that_agent() {
    let f = resumable(ON).await;
    let (status, spawned) = f.post(&body(KEY1, "web", "claude", None)).await;
    assert_eq!(status, 200, "{spawned:?}");
    let SpawnResult::Spawned {
        agent_id: spawned, ..
    } = spawned
    else {
        panic!("not spawned: {spawned:?}");
    };
    let (status, resumed) = f.resume(&resume_body(KEY1, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 200, "{resumed:?}");
    let SpawnResult::Spawned {
        agent_id,
        replayed: false,
        ..
    } = resumed
    else {
        panic!("not a fresh resume: {resumed:?}");
    };
    assert_ne!(agent_id, spawned, "never the spawned agent");
    assert_eq!(
        f.started(),
        [
            ("claude".to_owned(), Vec::new()),
            (
                "claude".to_owned(),
                vec!["--resume".to_owned(), CLAUDE_ID.to_owned()]
            ),
        ]
    );
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn refused_resumes_never_spend_the_rate_budget() {
    let f = resumable(Opts {
        rate: Some(1),
        ..ON
    })
    .await;
    for (key, kind, id) in [
        ("00000000-0000-4000-8000-0000000000b1", "claude", UNKNOWN_ID),
        ("00000000-0000-4000-8000-0000000000b2", "codex", STRAY_ID),
        ("00000000-0000-4000-8000-0000000000b3", "codex", STRAY_ID),
    ] {
        let (status, result) = f.resume(&resume_body(key, kind, id)).await;
        assert!(matches!(status, 404 | 422), "{id}: {result:?}");
    }
    let (status, result) = f.resume(&resume_body(KEY1, "claude", CLAUDE_ID)).await;
    assert_eq!(status, 200, "{result:?}");
    assert!(matches!(result, SpawnResult::Spawned { .. }), "{result:?}");
    // That one spent it.
    let (status, result) = f.resume(&resume_body(KEY2, "codex", CODEX_ID)).await;
    assert_eq!(status, 429, "{result:?}");
    assert_eq!(refusal(&result), Some(SpawnRefusal::RateLimited));
    assert_eq!(f.started().len(), 1);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_session_outside_the_projects_is_refused_unless_opted_in() {
    let f = resumable(ON).await;
    let (status, result) = f.resume(&resume_body(KEY1, "codex", STRAY_ID)).await;
    assert_eq!(status, 422, "{result:?}");
    assert_eq!(refusal(&result), Some(SpawnRefusal::OutsideProjects));
    assert_eq!(f.started(), []);
    f.bridge.stop().await.expect("clean stop");

    let f = resumable(Opts {
        outside: true,
        ..ON
    })
    .await;
    let (status, result) = f.resume(&resume_body(KEY1, "codex", STRAY_ID)).await;
    assert_eq!(status, 200, "{result:?}");
    assert!(matches!(result, SpawnResult::Spawned { .. }), "{result:?}");
    assert_eq!(
        f.started(),
        [(
            "codex".to_owned(),
            vec!["resume".to_owned(), STRAY_ID.to_owned()]
        )]
    );
    assert!(f.started_in().await.ends_with("elsewhere"));
    assert_eq!(f.audit_lines()[0]["project"], "elsewhere");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_body_with_arguments_or_a_folder_is_rejected() {
    let f = resumable(ON).await;
    let ok: Value = serde_json::from_str(&resume_body(KEY1, "claude", CLAUDE_ID)).expect("json");
    for (field, value) in [
        ("args", json!(["--dangerously-skip-permissions"])),
        ("cwd", json!("/")),
        ("prompt", json!("hi")),
    ] {
        let mut bad = ok.clone();
        bad[field] = value;
        let (status, result) = f.resume(&bad.to_string()).await;
        assert_eq!(status, 400, "{field}: {result:?}");
        assert_eq!(refusal(&result), Some(SpawnRefusal::InvalidRequest));
    }
    assert_eq!(f.bridge.fake().calls(), NO_CALLS);
    assert_eq!(f.audit_lines(), NO_LINES);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn resuming_is_off_without_history_or_its_resume_switch() {
    for opts in [
        Opts {
            history: false,
            ..ON
        },
        Opts {
            resume: false,
            ..ON
        },
    ] {
        let f = resumable(opts).await;
        let response = f
            .bridge
            .post_authed(
                "/v1/history/resume",
                &resume_body(KEY1, "claude", CLAUDE_ID),
            )
            .await;
        assert_eq!(response.status, 404, "{}", response.body);
        assert!(response.body.contains("disabled"), "{}", response.body);
        assert_eq!(f.started(), []);
        f.bridge.stop().await.expect("clean stop");
    }
    // Nor without [spawn], history or not.
    let bridge = Bridge::start(CuttableHerdr::new()).await;
    let response = bridge
        .post_authed(
            "/v1/history/resume",
            &resume_body(KEY1, "claude", CLAUDE_ID),
        )
        .await;
    assert_eq!(response.status, 404, "{}", response.body);
    assert!(response.body.contains("disabled"), "{}", response.body);
    bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_kind_spawn_does_not_allow_is_refused() {
    // The plain fixture starts Claude only.
    let tmp = tempfile::tempdir().expect("tmp");
    let index = tmp.path().join("history.sqlite");
    let f = fixture_full(
        tmp,
        |_| {},
        move |settings| {
            enable_history(settings, &index);
        },
    )
    .await;
    let (status, result) = f.resume(&resume_body(KEY1, "codex", CODEX_ID)).await;
    assert_eq!(status, 422, "{result:?}");
    assert_eq!(refusal(&result), Some(SpawnRefusal::UnknownKind));
    assert_eq!(f.bridge.fake().calls(), NO_CALLS);
    f.bridge.stop().await.expect("clean stop");
}

/// Accepts any request as a car-scoped session.
#[derive(Debug)]
struct CarAuth;

impl Authenticator for CarAuth {
    fn authenticate<'a>(&'a self, _: AuthRequest<'a>) -> AuthFuture<'a> {
        Box::pin(async {
            Ok::<_, AuthRejection>(Principal {
                scope: Scope::Car,
                ..Principal::new("car-device")
            })
        })
    }
}

#[tokio::test]
async fn the_car_may_not_resume() {
    let bridge = Bridge::start_full(CuttableHerdr::new(), Arc::new(CarAuth), |_| {}).await;
    let response = bridge
        .send_authed(
            "POST",
            "/v1/history/resume",
            &[("content-type", "application/json")],
            &resume_body(KEY1, "claude", CLAUDE_ID),
        )
        .await;
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(bridge.fake().calls(), NO_CALLS);
    bridge.stop().await.expect("clean stop");
}
