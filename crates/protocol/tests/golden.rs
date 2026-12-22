//! Golden wire-format tests: the JSON in `tests/golden/*.json` is the stable
//! contract between bridge and app. Each test checks both directions:
//! the Rust values serialize to exactly the golden text, and the golden text
//! deserializes back to the same values.
//!
//! A deliberate wire change: rerun with `UPDATE_GOLDEN=1` and review the diff.

// Fixture builders are plain fns (not `#[test]`), which clippy's
// allow-unwrap-in-tests does not cover; a bad fixture should just panic.
#![allow(clippy::unwrap_used)]

use std::fmt::Debug;
use std::path::PathBuf;

use protocol::keys::Digit;
use protocol::{
    Action, ActionKind, ActionResult, Agent, AgentCaps, AgentEvent, AgentId, AgentKind,
    AgentStatus, AllowedKey, AttachmentId, Attachments, AudioId, CarRefusal, ChoosePayload,
    Confidence, CreateProjectRequest, CreateProjectResult, EndRefusal, EndRequest, EndResult,
    FeedbackText, FindQuery, HistoryHit, HistoryHits, HistoryQuery, IdempotencyKey,
    InterruptPayload, KeySequence, KeysPayload, OptionId, Origin, PendingId, PendingInput,
    PendingKind, PendingOption, PendingOptions, PendingSource, ProjectName, ProjectTemplate,
    PromptPayload, PromptText, RefusalReason, RenameRefusal, RenameRequest, RenameResult,
    ResumeRequest, Risk, ScreenTail, SearchText, Seq, SessionId, SessionName, SessionRef,
    SpawnKind, SpawnOptions, SpawnRefusal, SpawnRequest, SpawnResult, StatusLine, StepUpReason,
    ThreadContent, ThreadCursor, ThreadEpoch, ThreadItem, ThreadMatches, ThreadPage, Timestamp,
    Tldr, ToolStatus, Transcript, TurnHeadline, TurnIndex,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

const KEY: &str = "9ca09978-ef89-46fd-9a85-118b84bee7b4";
const T0: Timestamp = Timestamp::from_unix_millis(1_762_500_000_000);

fn check<T>(name: &str, golden: &str, values: &[T])
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let actual = serde_json::to_string_pretty(values).unwrap() + "\n";
    // When regenerating, write the new text and still check that it parses
    // back, so a broken round-trip can't hide behind an update run.
    let golden = if std::env::var_os("UPDATE_GOLDEN").is_some() {
        let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests", "golden", name]
            .iter()
            .collect();
        std::fs::write(path, &actual).unwrap();
        actual.as_str()
    } else {
        golden
    };
    assert_eq!(
        actual, golden,
        "{name}: serialized form drifted from golden"
    );
    let parsed: Vec<T> = serde_json::from_str(golden).unwrap();
    assert_eq!(
        parsed, values,
        "{name}: golden does not parse back to the same values"
    );
}

fn agent_id() -> AgentId {
    format!("w6:p1~{KEY}").parse().unwrap()
}

fn agent() -> Agent {
    Agent {
        id: agent_id(),
        title: "login-lead".into(),
        repo: "gadget".into(),
        worktree: Some("login".into()),
        status: AgentStatus::Blocked,
        seq: Seq(136),
        status_since: T0,
        unread: false,
        kind: AgentKind::Claude,
        headline: Some("Run `pnpm test`?".into()),
        status_line: None,
        ask: Some("Run `pnpm test`?".into()),
        quiet_done: false,
        can: AgentCaps::default(),
    }
}

fn agents() -> Vec<Agent> {
    // A pane with no agent session: the id is just the pane.
    let minimal = Agent {
        id: "w7:p2".parse().unwrap(),
        title: "docs".into(),
        repo: "passporter".into(),
        worktree: None,
        status: AgentStatus::Done,
        seq: Seq(4),
        status_since: Timestamp::from_unix_millis(1_762_499_000_000),
        unread: true,
        kind: AgentKind::Codex,
        headline: None,
        status_line: None,
        ask: None,
        quiet_done: false,
        can: AgentCaps::default(),
    };
    let working = Agent {
        id: format!("w7:p3~{KEY}").parse().unwrap(),
        title: "circus-master".into(),
        repo: "passporter".into(),
        worktree: None,
        status: AgentStatus::Working,
        seq: Seq(57),
        status_since: T0,
        unread: false,
        kind: AgentKind::Claude,
        headline: None,
        status_line: Some(status_line()),
        ask: None,
        quiet_done: false,
        can: AgentCaps::default(),
    };
    // The orchestrator's implementer, done: quiet, so the flag is sent.
    let quiet = Agent {
        id: format!("w8:p2~{KEY}").parse().unwrap(),
        title: "impl-t26f".into(),
        repo: "passporter".into(),
        worktree: None,
        status: AgentStatus::Done,
        seq: Seq(9),
        status_since: T0,
        unread: true,
        kind: AgentKind::Claude,
        headline: None,
        status_line: None,
        ask: None,
        quiet_done: true,
        can: AgentCaps::default(),
    };
    vec![agent(), minimal, working, quiet]
}

fn status_line() -> StatusLine {
    StatusLine {
        text: "Merging T26B; waiting on the release build".into(),
        at: Timestamp::from_unix_millis(1_762_500_120_000),
    }
}

fn option(id: &str, label: &str, risk: Risk) -> PendingOption {
    PendingOption {
        id: OptionId::new(id).unwrap(),
        label: label.into(),
        risk,
        accepts_feedback: id == "deny",
    }
}

fn permission() -> PendingInput {
    PendingInput {
        id: PendingId::new("toolu_01HkP").unwrap(),
        kind: PendingKind::Permission,
        prompt: "Run `pnpm test`?".into(),
        detail: Some("pnpm test --filter bridge".into()),
        options: PendingOptions::new(vec![
            option("allow_once", "Allow once", Risk::Low),
            option("always_allow", "Always allow", Risk::Elevated),
            option("deny", "Deny", Risk::Low),
        ])
        .unwrap(),
        suggestions: vec![],
        source: PendingSource::Hook,
    }
}

fn question() -> PendingInput {
    PendingInput {
        id: PendingId::new("screen-42").unwrap(),
        kind: PendingKind::Question,
        prompt: "Shall I open the PR?".into(),
        detail: None,
        options: PendingOptions::default(),
        suggestions: vec!["Yes, open it".into(), "Run the tests first".into()],
        source: PendingSource::Screen {
            confidence: Confidence::new(62).unwrap(),
            screen_tail: ScreenTail::new(vec![
                "All tests pass.".into(),
                "Shall I open the PR?".into(),
            ]),
        },
    }
}

fn tldr() -> Tldr {
    Tldr {
        outcome: "Thermostat schedule works; 2 tests still fail.".into(),
        changed: vec![
            "src/schedule.rs (+120 -8)".into(),
            "tests/schedule.rs (+64)".into(),
        ],
        decide: Some("Keep the 5-minute debounce?".into()),
        risks: vec!["DST transition untested".into()],
    }
}

fn action(kind: ActionKind, origin: Origin) -> Action {
    Action {
        idempotency_key: IdempotencyKey::new(KEY).unwrap(),
        agent_id: agent_id(),
        expected_seq: Seq(136),
        created_at: T0,
        kind,
        origin,
    }
}

fn item(cursor: u64, turn: u32, at: Option<Timestamp>, content: ThreadContent) -> ThreadItem {
    ThreadItem {
        cursor: ThreadCursor(cursor),
        turn: TurnIndex(turn),
        rev: cursor + 100,
        at,
        content,
    }
}

#[test]
fn golden_agent() {
    check("agent.json", include_str!("golden/agent.json"), &agents());
}

#[test]
fn agent_caps_absent_when_default_and_round_trip_when_set() {
    let json = serde_json::to_value(agent()).unwrap();
    assert!(json.get("can").is_none(), "default caps stay off the wire");

    let mut capable = agent();
    capable.can.thread = true;
    let json = serde_json::to_value(&capable).unwrap();
    assert_eq!(json["can"], serde_json::json!({ "thread": true }));
    let parsed: Agent = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, capable);

    capable.can.end = true;
    let json = serde_json::to_value(&capable).unwrap();
    assert_eq!(
        json["can"],
        serde_json::json!({ "thread": true, "end": true })
    );
    let parsed: Agent = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, capable);

    capable.can.rename = true;
    let json = serde_json::to_value(&capable).unwrap();
    assert_eq!(
        json["can"],
        serde_json::json!({ "thread": true, "end": true, "rename": true })
    );
    let parsed: Agent = serde_json::from_value(json).unwrap();
    assert_eq!(parsed, capable);

    let mut newer = serde_json::to_value(agent()).unwrap();
    newer["can"] = serde_json::json!({ "end": true, "teleport": true });
    let parsed: Agent = serde_json::from_value(newer).unwrap();
    assert_eq!(
        parsed.can,
        AgentCaps {
            thread: false,
            end: true,
            rename: false,
        },
        "unknown caps ignored"
    );
}

#[test]
fn golden_thread_item() {
    let items = vec![
        item(
            1,
            0,
            Some(T0),
            ThreadContent::User {
                text: "Add a login page".into(),
            },
        ),
        item(
            2,
            0,
            Some(Timestamp::from_unix_millis(T0.unix_millis() + 1_000)),
            ThreadContent::Assistant {
                text: "I'll start with the model.".into(),
            },
        ),
        item(
            3,
            0,
            None,
            ThreadContent::Tool {
                name: "Bash".into(),
                input: "cargo test".into(),
                output: Some("test result: ok. 12 passed".into()),
                status: ToolStatus::Ok,
            },
        ),
        item(
            4,
            1,
            None,
            ThreadContent::Tool {
                name: "Bash".into(),
                input: "cargo build".into(),
                output: None,
                status: ToolStatus::Running,
            },
        ),
        item(
            5,
            1,
            None,
            ThreadContent::Diff {
                path: "src/schedule.rs".into(),
                added: 120,
                removed: 8,
                patch: Some("@@ -1 +1 @@\n-old\n+new\n".into()),
            },
        ),
        item(
            6,
            1,
            None,
            ThreadContent::Aside {
                label: "Message from another session (gadget-helper)".into(),
                text: "The release notes are ready.".into(),
            },
        ),
        item(
            7,
            1,
            None,
            ThreadContent::Aside {
                label: "You ran `git status --short`".into(),
                text: " M src/schedule.rs".into(),
            },
        ),
    ];
    check(
        "thread_item.json",
        include_str!("golden/thread_item.json"),
        &items,
    );
}

#[test]
fn golden_thread_page() {
    let pages = vec![
        ThreadPage {
            epoch: ThreadEpoch("b7f3-1-0".into()),
            items: vec![
                item(
                    4,
                    1,
                    None,
                    ThreadContent::Tool {
                        name: "Bash".into(),
                        input: "cargo build".into(),
                        output: None,
                        status: ToolStatus::Running,
                    },
                ),
                item(
                    5,
                    1,
                    Some(T0),
                    ThreadContent::Assistant {
                        text: "Building.".into(),
                    },
                ),
            ],
            resume_cursor: ThreadCursor(3),
            truncated_before: None,
            has_more: true,
            headlines: vec![
                TurnHeadline {
                    turn: TurnIndex(0),
                    text: "Resumed the session; nothing to do yet.".into(),
                    provisional: false,
                },
                TurnHeadline {
                    turn: TurnIndex(1),
                    text: "Merging the swarm's PRs one by one.".into(),
                    provisional: true,
                },
            ],
            inferred: true,
        },
        ThreadPage {
            epoch: ThreadEpoch("b7f3-1-1".into()),
            items: vec![],
            resume_cursor: ThreadCursor(20_412),
            truncated_before: Some(ThreadCursor(10_000)),
            has_more: false,
            headlines: Vec::new(),
            inferred: false,
        },
    ];
    check(
        "thread_page.json",
        include_str!("golden/thread_page.json"),
        &pages,
    );
}

#[test]
fn golden_pending_input() {
    check(
        "pending_input.json",
        include_str!("golden/pending_input.json"),
        &[permission(), question()],
    );
}

#[test]
fn golden_tldr() {
    let minimal = Tldr {
        outcome: "Done.".into(),
        changed: vec![],
        decide: None,
        risks: vec![],
    };
    check(
        "tldr.json",
        include_str!("golden/tldr.json"),
        &[tldr(), minimal],
    );
}

#[test]
fn golden_action() {
    let actions = vec![
        action(
            ActionKind::Prompt(PromptPayload::text(
                PromptText::new("Run the tests\nthen push").unwrap(),
            )),
            Origin::App,
        ),
        action(
            ActionKind::Prompt(PromptPayload {
                text: PromptText::new("What is this error?").unwrap(),
                attachments: Attachments::new(vec![
                    AttachmentId::new("6f1e1a52-7c1b-4b8e-9a43-0c2d5e8f9a10").unwrap(),
                ])
                .unwrap(),
            }),
            Origin::App,
        ),
        action(
            ActionKind::Choose(ChoosePayload {
                pending_id: PendingId::new("toolu_01HkP").unwrap(),
                option_id: OptionId::new("allow_once").unwrap(),
                feedback_text: None,
            }),
            Origin::Notification,
        ),
        action(
            ActionKind::Choose(ChoosePayload {
                pending_id: PendingId::new("toolu_01HkP").unwrap(),
                option_id: OptionId::new("deny").unwrap(),
                feedback_text: Some(FeedbackText::new("Use nextest instead").unwrap()),
            }),
            Origin::Car,
        ),
        action(
            ActionKind::Keys(KeysPayload {
                pending_id: Some(PendingId::new("screen-42").unwrap()),
                keys: KeySequence::new(vec![
                    AllowedKey::Digit(Digit::new(2).unwrap()),
                    AllowedKey::Enter,
                    AllowedKey::CtrlC,
                ])
                .unwrap(),
            }),
            Origin::App,
        ),
        action(ActionKind::Interrupt(InterruptPayload {}), Origin::App),
    ];
    check("action.json", include_str!("golden/action.json"), &actions);
}

#[test]
fn golden_action_result() {
    let results = vec![
        ActionResult::Sent { replayed: false },
        ActionResult::Sent { replayed: true },
        ActionResult::Stale {
            current: Some(Box::new(agent())),
            pending: Some(permission()),
        },
        ActionResult::Stale {
            current: None,
            pending: None,
        },
        ActionResult::Refused {
            reason: RefusalReason::CarPolicy,
            message: CarRefusal::StepUp(StepUpReason::ElevatedOption).to_string(),
        },
        ActionResult::Refused {
            reason: RefusalReason::IdempotencyConflict,
            message: "This idempotency key was already used for a different action.".into(),
        },
        ActionResult::Refused {
            reason: RefusalReason::InvalidAction,
            message: "unknown field(s): shell".into(),
        },
        ActionResult::Failed {
            message: "herdr: timed out".into(),
        },
    ];
    check(
        "action_result.json",
        include_str!("golden/action_result.json"),
        &results,
    );
}

#[test]
fn golden_spawn_request() {
    let requests = vec![
        SpawnRequest {
            idempotency_key: IdempotencyKey::new(KEY).unwrap(),
            project: ProjectName::new("passporter").unwrap(),
            kind: SpawnKind::Claude,
            name: Some(SessionName::new("Flaky stream test").unwrap()),
            prompt: Some(PromptText::new("Fix the flaky stream test").unwrap()),
            attachments: Attachments::default(),
            created_at: T0,
        },
        SpawnRequest {
            idempotency_key: IdempotencyKey::new(KEY).unwrap(),
            project: ProjectName::new("web-2").unwrap(),
            kind: SpawnKind::Codex,
            name: None,
            prompt: None,
            attachments: Attachments::default(),
            created_at: T0,
        },
        SpawnRequest {
            idempotency_key: IdempotencyKey::new(KEY).unwrap(),
            project: ProjectName::new("web-2").unwrap(),
            kind: SpawnKind::Claude,
            name: None,
            prompt: Some(PromptText::new("Build this").unwrap()),
            attachments: Attachments::new(vec![AttachmentId::new(KEY).unwrap()]).unwrap(),
            created_at: T0,
        },
    ];
    check(
        "spawn_request.json",
        include_str!("golden/spawn_request.json"),
        &requests,
    );
}

#[test]
fn golden_spawn() {
    let options = vec![
        SpawnOptions {
            projects: ["passporter", "passporter-fix"]
                .map(|name| ProjectName::new(name).unwrap())
                .to_vec(),
            worktrees: vec![
                ["passporter", "passporter-fix"]
                    .map(|name| ProjectName::new(name).unwrap())
                    .to_vec(),
            ],
            kinds: SpawnKind::ALL.to_vec(),
            can_create: false,
            templates: Vec::new(),
        },
        SpawnOptions {
            projects: Vec::new(),
            worktrees: Vec::new(),
            kinds: vec![SpawnKind::Claude],
            can_create: true,
            templates: ProjectTemplate::SCAFFOLDED.to_vec(),
        },
    ];
    check(
        "spawn_options.json",
        include_str!("golden/spawn_options.json"),
        &options,
    );
    let results = vec![
        SpawnResult::Spawned {
            agent_id: agent_id(),
            replayed: false,
            prompt_error: None,
        },
        SpawnResult::Spawned {
            agent_id: "w9:p2".parse().unwrap(),
            replayed: true,
            prompt_error: Some("The agent asked something first.".into()),
        },
        SpawnResult::Refused {
            reason: SpawnRefusal::UnknownProject,
            message: "No project by that name.".into(),
        },
        SpawnResult::Failed {
            message: "herdr: timed out".into(),
        },
        SpawnResult::Refused {
            reason: SpawnRefusal::SessionLive,
            message: "That session is already running.".into(),
        },
    ];
    check(
        "spawn_result.json",
        include_str!("golden/spawn_result.json"),
        &results,
    );
    let create_requests = vec![
        CreateProjectRequest {
            name: ProjectName::new("garden-planner").unwrap(),
            template: ProjectTemplate::Empty,
        },
        CreateProjectRequest {
            name: ProjectName::new("seed-sorter").unwrap(),
            template: ProjectTemplate::Rust,
        },
    ];
    check(
        "project_create_request.json",
        include_str!("golden/project_create_request.json"),
        &create_requests,
    );
    let create_results = vec![
        CreateProjectResult::Created {
            project: ProjectName::new("garden-planner").unwrap(),
        },
        CreateProjectResult::Refused {
            reason: SpawnRefusal::ProjectExists,
            message: "There is already a project or folder called garden-planner.".into(),
        },
        CreateProjectResult::Failed {
            message: "git init failed.".into(),
        },
    ];
    check(
        "project_create_result.json",
        include_str!("golden/project_create_result.json"),
        &create_results,
    );
}

#[test]
fn golden_agent_event() {
    let events = vec![
        AgentEvent::Snapshot { agents: agents() },
        AgentEvent::AgentUpdated {
            agent: Some(agent()),
        },
        AgentEvent::AgentRemoved {
            agent_id: agent_id(),
        },
        AgentEvent::ThreadItems {
            agent_id: agent_id(),
            epoch: ThreadEpoch("b7f3-1-0".into()),
            resume_cursor: ThreadCursor(9),
            items: vec![item(
                9,
                3,
                Some(T0),
                ThreadContent::Assistant {
                    text: "Done.".into(),
                },
            )],
        },
        AgentEvent::PendingChanged {
            agent_id: agent_id(),
            pending: Some(question()),
        },
        AgentEvent::PendingChanged {
            agent_id: agent_id(),
            pending: None,
        },
        AgentEvent::TldrReady {
            agent_id: agent_id(),
            turn: TurnIndex(3),
            tldr: tldr(),
            provisional: false,
        },
        AgentEvent::TldrReady {
            agent_id: agent_id(),
            turn: TurnIndex(4),
            tldr: tldr(),
            provisional: true,
        },
        AgentEvent::HeadlineReady {
            agent_id: agent_id(),
            turn: TurnIndex(3),
            headline: "Fixed the flaky test; wants to know whether to push.".into(),
            provisional: false,
        },
        AgentEvent::HeadlineReady {
            agent_id: agent_id(),
            turn: TurnIndex(4),
            headline: "Merging the swarm's PRs one by one.".into(),
            provisional: true,
        },
        AgentEvent::StatusLineReady {
            agent_id: agent_id(),
            status_line: status_line(),
        },
    ];
    check(
        "agent_event.json",
        include_str!("golden/agent_event.json"),
        &events,
    );
}

#[test]
fn golden_transcript() {
    let transcript = Transcript {
        audio_id: AudioId::new("583dc90c-15e5-4f5c-aeea-2d4701cb9d28").unwrap(),
        text: "yes go ahead and run the tests".into(),
        duration_ms: 2_350,
    };
    check(
        "transcript.json",
        include_str!("golden/transcript.json"),
        &[transcript],
    );
}

fn session(kind: SpawnKind) -> SessionRef {
    SessionRef {
        kind,
        id: SessionId::new(KEY).unwrap(),
    }
}

#[test]
fn golden_history() {
    let queries = vec![
        HistoryQuery {
            q: SearchText::new("flaky stream test").unwrap(),
            kind: Some(SpawnKind::Claude),
            limit: Some(20),
        },
        HistoryQuery {
            q: SearchText::new("wasm budget").unwrap(),
            kind: None,
            limit: None,
        },
    ];
    check(
        "history_query.json",
        include_str!("golden/history_query.json"),
        &queries,
    );
    let hits = vec![
        HistoryHits {
            hits: vec![
                HistoryHit {
                    session: session(SpawnKind::Claude),
                    project: "passporter".into(),
                    started: Some(Timestamp::from_unix_millis(1_762_400_000_000)),
                    updated: T0,
                    snippet: "\u{2026}the flaky stream test fails on CI\u{2026}".into(),
                    marks: vec![[5, 10], [11, 22]],
                    cursor: ThreadCursor(812),
                    turn: TurnIndex(14),
                    more: 3,
                },
                HistoryHit {
                    session: session(SpawnKind::Codex),
                    project: "gadget".into(),
                    started: None,
                    updated: T0,
                    snippet: "stream test".into(),
                    marks: Vec::new(),
                    cursor: ThreadCursor(2),
                    turn: TurnIndex(1),
                    more: 0,
                },
            ],
            indexing: false,
        },
        HistoryHits {
            hits: Vec::new(),
            indexing: true,
        },
    ];
    check(
        "history_hits.json",
        include_str!("golden/history_hits.json"),
        &hits,
    );
    let resumes = vec![ResumeRequest {
        idempotency_key: IdempotencyKey::new(KEY).unwrap(),
        session: session(SpawnKind::Codex),
        created_at: T0,
    }];
    check(
        "resume_request.json",
        include_str!("golden/resume_request.json"),
        &resumes,
    );
}

#[test]
fn history_inbound_refuses_unknown_fields_and_outbound_tolerates_new_variants() {
    let query = serde_json::json!({ "q": "x", "sort": "newest" });
    assert!(serde_json::from_value::<HistoryQuery>(query).is_err());
    let mut resume = serde_json::to_value(ResumeRequest {
        idempotency_key: IdempotencyKey::new(KEY).unwrap(),
        session: session(SpawnKind::Claude),
        created_at: T0,
    })
    .unwrap();
    resume["args"] = serde_json::json!(["--yolo"]);
    assert!(serde_json::from_value::<ResumeRequest>(resume).is_err());

    let hits: HistoryHits = serde_json::from_value(serde_json::json!({
        "hits": [
            { "session": { "kind": "gemini", "id": "s" }, "project": "p", "updated": 1,
              "snippet": "", "cursor": 1, "turn": 0 },
            { "session": { "kind": "codex", "id": "s" }, "project": "p", "updated": 1,
              "snippet": "", "cursor": 1, "turn": 0, "rank": 1 }
        ],
        "facets": {}
    }))
    .unwrap();
    assert_eq!(
        hits.hits.len(),
        1,
        "a hit of a kind this app predates is skipped"
    );
    assert_eq!(hits.hits[0].session.kind, SpawnKind::Codex);
}

#[test]
fn golden_find() {
    let queries = vec![FindQuery {
        q: SearchText::new("flaky stream test").unwrap(),
    }];
    check(
        "find_query.json",
        include_str!("golden/find_query.json"),
        &queries,
    );
    let matches = vec![
        ThreadMatches {
            cursors: vec![ThreadCursor(12), ThreadCursor(140), ThreadCursor(812)],
            more: false,
        },
        ThreadMatches {
            cursors: vec![ThreadCursor(3)],
            more: true,
        },
        ThreadMatches::default(),
    ];
    check(
        "thread_matches.json",
        include_str!("golden/thread_matches.json"),
        &matches,
    );
}

#[test]
fn find_inbound_refuses_unknown_fields() {
    let query = serde_json::json!({ "q": "x", "since": 4 });
    assert!(serde_json::from_value::<FindQuery>(query).is_err());
}

#[test]
fn golden_end() {
    let requests = vec![
        EndRequest {
            idempotency_key: IdempotencyKey::new(KEY).unwrap(),
            expected_seq: Seq(136),
            confirm: false,
        },
        EndRequest {
            idempotency_key: IdempotencyKey::new(KEY).unwrap(),
            expected_seq: Seq(57),
            confirm: true,
        },
    ];
    check(
        "end_request.json",
        include_str!("golden/end_request.json"),
        &requests,
    );
    let results = vec![
        EndResult::Ended,
        EndResult::Refused {
            reason: EndRefusal::Busy,
            message: "The agent is working. End it anyway?".into(),
        },
        EndResult::Refused {
            reason: EndRefusal::NotSpawned,
            message: "Only agents started from the phone can be ended.".into(),
        },
    ];
    check(
        "end_result.json",
        include_str!("golden/end_result.json"),
        &results,
    );
}

#[test]
fn end_inbound_refuses_unknown_fields_and_outbound_tolerates_new_variants() {
    let mut request = serde_json::to_value(EndRequest {
        idempotency_key: IdempotencyKey::new(KEY).unwrap(),
        expected_seq: Seq(1),
        confirm: true,
    })
    .unwrap();
    request["closeWorkspace"] = serde_json::json!(true);
    assert!(serde_json::from_value::<EndRequest>(request).is_err());

    let parse = |json| serde_json::from_value::<EndResult>(json).unwrap();
    assert_eq!(
        parse(serde_json::json!({ "status": "detached" })),
        EndResult::Unknown
    );
    assert_eq!(
        parse(serde_json::json!({ "status": "refused", "reason": "solar_flare", "message": "m" })),
        EndResult::Refused {
            reason: EndRefusal::Other,
            message: "m".into()
        }
    );
}

#[test]
fn golden_rename() {
    let requests = vec![RenameRequest {
        name: SessionName::new("Fix login bug").unwrap(),
    }];
    check(
        "rename_request.json",
        include_str!("golden/rename_request.json"),
        &requests,
    );
    let results = vec![
        RenameResult::Renamed,
        RenameResult::Refused {
            reason: RenameRefusal::NotSpawned,
            message: "Only agents started from the phone can be renamed.".into(),
        },
    ];
    check(
        "rename_result.json",
        include_str!("golden/rename_result.json"),
        &results,
    );
}

#[test]
fn rename_inbound_refuses_unknown_fields_and_outbound_tolerates_new_variants() {
    let mut request = serde_json::to_value(RenameRequest {
        name: SessionName::new("Fix login bug").unwrap(),
    })
    .unwrap();
    request["tabId"] = serde_json::json!("w1:t1");
    assert!(serde_json::from_value::<RenameRequest>(request).is_err());

    let parse = |json| serde_json::from_value::<RenameResult>(json).unwrap();
    assert_eq!(
        parse(serde_json::json!({ "status": "queued" })),
        RenameResult::Unknown
    );
    assert_eq!(
        parse(serde_json::json!({ "status": "refused", "reason": "solar_flare", "message": "m" })),
        RenameResult::Refused {
            reason: RenameRefusal::Other,
            message: "m".into()
        }
    );
}
