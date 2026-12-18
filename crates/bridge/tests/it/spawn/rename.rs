//! `POST /v1/agents/{id}/rename`: the phone renames an agent it started
//! by relabelling its herdr tab, and no other tab, against `FakeHerdr`.

use std::sync::Arc;

use bridge::server::{AuthFuture, AuthRejection, AuthRequest, Authenticator, Principal};
use herdr::{AgentName, AgentStatus, ErrorCode, Fault, Herdr, Method, PaneId, StartAgent, Target};
use protocol::{AgentId, RenameRefusal, RenameResult, Scope, SpawnResult};
use serde_json::json;

use super::{Fixture, KEY1, body, fixture};
use crate::harness::{Bridge, CuttableHerdr};

fn rename_body(name: &str) -> String {
    json!({ "name": name }).to_string()
}

fn pane_of(id: &AgentId) -> PaneId {
    PaneId::new(id.pane().as_str())
}

fn refusal(result: &RenameResult) -> Option<RenameRefusal> {
    match result {
        RenameResult::Refused { reason, .. } => Some(*reason),
        _ => None,
    }
}

impl Fixture {
    /// Starts an agent in `web` with `key` and waits until the list offers
    /// to rename it.
    async fn renamable(&self, key: &str) -> AgentId {
        let (status, result) = self.post(&body(key, "web", "claude", None)).await;
        assert_eq!(status, 200, "{result:?}");
        let SpawnResult::Spawned { agent_id, .. } = result else {
            panic!("not spawned: {result:?}");
        };
        let id = agent_id.clone();
        self.bridge
            .wait_for_agents("the agent to be renamable", |agents| {
                agents.iter().any(|a| a.id == id && a.can.rename)
            })
            .await;
        agent_id
    }

    async fn rename_raw(&self, id: &AgentId, body: &str) -> (u16, String) {
        let response = self
            .bridge
            .post_authed(&format!("/v1/agents/{id}/rename"), body)
            .await;
        (response.status, response.body)
    }

    async fn rename(&self, id: &AgentId, name: &str) -> (u16, RenameResult) {
        let (status, body) = self.rename_raw(id, &rename_body(name)).await;
        let result = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
        (status, result)
    }

    /// The label of the tab the agent in `pane` is in, as herdr has it.
    async fn tab_label(&self, pane: &PaneId) -> String {
        let fake = self.bridge.fake();
        let agent = fake.agent(&Target::from(pane)).await.expect("agent");
        fake.tab(&agent.tab_id).await.expect("tab").label
    }

    fn rename_lines(&self) -> Vec<serde_json::Value> {
        self.audit_lines()
            .into_iter()
            .filter(|line| line["kind"] == "rename")
            .collect()
    }
}

#[tokio::test]
async fn renames_a_spawned_agent_by_relabelling_its_tab_and_audits_it() {
    let f = fixture().await;
    let id = f.renamable(KEY1).await;
    let pane = pane_of(&id);
    assert_eq!(f.tab_label(&pane).await, "web", "the project, at first");

    let (status, result) = f.rename(&id, "  Fix login bug ").await;
    assert_eq!((status, result), (200, RenameResult::Renamed));
    assert_eq!(f.tab_label(&pane).await, "Fix login bug", "trimmed");
    // At once: herdr sends no event for a rename and the agent's status
    // did not change (the harness resyncs hourly); the route has the
    // registry re-read it.
    let renamed = id.clone();
    f.bridge
        .wait_for_agents("the new title", |agents| {
            agents
                .iter()
                .any(|a| a.id == renamed && a.title == "Fix login bug")
        })
        .await;

    let lines = f.rename_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["phase"], "execute");
    assert_eq!(lines[0]["device"], "test-device");
    assert_eq!(lines[0]["agentId"], id.to_string());
    assert_eq!(lines[0]["name"], "Fix login bug");
    assert_eq!(lines[1]["phase"], "result");
    assert_eq!(lines[1]["outcome"], "renamed");

    // The same rename again is the same label: no key needed.
    let (status, result) = f.rename(&id, "Fix login bug").await;
    assert_eq!((status, result), (200, RenameResult::Renamed));
    assert_eq!(f.tab_label(&pane).await, "Fix login bug");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_users_agent_is_never_renamed() {
    let f = fixture().await;
    // A look-alike `pp-` name outside the spawn workspace: the user's.
    let pane = f.bridge.fake().add_agent(
        "pp-09978ef8946fd9a85118b84bee7b4",
        "claude",
        AgentStatus::Idle,
    );
    let listed = f
        .bridge
        .wait_for_agents("the user's agent", |agents| {
            agents.iter().any(|a| a.id.pane().as_str() == pane.as_str())
        })
        .await;
    let agent = listed
        .iter()
        .find(|a| a.id.pane().as_str() == pane.as_str())
        .expect("listed");
    assert!(!agent.can.rename, "never offered");
    let before = f.tab_label(&pane).await;
    let (status, result) = f.rename(&agent.id, "Mine now").await;
    assert_eq!(status, 403, "{result:?}");
    assert_eq!(refusal(&result), Some(RenameRefusal::NotSpawned));
    assert_eq!(f.tab_label(&pane).await, before, "its tab is untouched");
    assert_eq!(f.rename_lines().len(), 0, "refused before the audit line");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn bad_requests_gone_agents_and_a_bridge_without_spawn_are_refused() {
    let f = fixture().await;
    let id = f.renamable(KEY1).await;
    let pane = pane_of(&id);
    for bad in [
        rename_body("x\u{1b}[2J"),
        rename_body("two\nlines"),
        rename_body(" "),
        rename_body(&"n".repeat(41)),
        json!({ "name": "ok", "tabId": "w1:t1" }).to_string(),
        "{}".to_owned(),
    ] {
        let (status, body) = f.rename_raw(&id, &bad).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    let response = f
        .bridge
        .post_authed("/v1/agents/%20/rename", &rename_body("ok"))
        .await;
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(f.tab_label(&pane).await, "web", "nothing renamed");

    // Another session in the pane, or no agent at all: gone.
    let other: AgentId = format!("{}~other-session", id.pane()).parse().expect("id");
    let (status, result) = f.rename(&other, "Elsewhere").await;
    assert_eq!(status, 404, "{result:?}");
    assert_eq!(refusal(&result), Some(RenameRefusal::Gone));
    let (status, result) = f.rename(&"w99:p99".parse().expect("id"), "Nobody").await;
    assert_eq!(status, 404, "{result:?}");
    assert_eq!(refusal(&result), Some(RenameRefusal::Gone));
    assert_eq!(f.rename_lines().len(), 0);
    f.bridge.stop().await.expect("clean stop");

    let bridge = Bridge::start(CuttableHerdr::new()).await;
    let response = bridge
        .post_authed("/v1/agents/w1:p1/rename", &rename_body("ok"))
        .await;
    assert_eq!(response.status, 404, "{}", response.body);
    assert!(response.body.contains("disabled"), "{}", response.body);
    bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_failed_rename_may_be_retried() {
    let f = fixture().await;
    let id = f.renamable(KEY1).await;
    let pane = pane_of(&id);
    f.bridge
        .fake()
        .fail_next(Method::TabRename, Fault::Reject(ErrorCode::Timeout));
    let response = f
        .bridge
        .post_authed(&format!("/v1/agents/{id}/rename"), &rename_body("Retry me"))
        .await;
    assert_eq!(response.status, 503, "{}", response.body);
    assert!(response.header("retry-after").is_some());
    assert_eq!(f.tab_label(&pane).await, "web");

    let (status, result) = f.rename(&id, "Retry me").await;
    assert_eq!((status, result), (200, RenameResult::Renamed));
    assert_eq!(f.tab_label(&pane).await, "Retry me");
    let outcomes: Vec<_> = f
        .rename_lines()
        .into_iter()
        .filter(|line| line["phase"] == "result")
        .map(|line| line["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["unavailable", "renamed"]);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn nothing_is_renamed_when_the_audit_log_is_unwritable() {
    let f = fixture().await;
    // A directory where the log should be: every append fails. The bridge
    // keeps the log open once written, so the agent is started straight in
    // herdr, as a spawn would have, without writing to the log first.
    std::fs::create_dir_all(&f.audit).expect("block the log");
    let fake = f.bridge.fake();
    let created = fake
        .create_workspace("passporter", None)
        .await
        .expect("workspace");
    let spec = StartAgent {
        name: AgentName::new("pp-09978ef8946fd9a85118b84bee7b4").expect("name"),
        kind: "claude".to_owned(),
        pane: created.root_pane.pane_id,
        args: Vec::new(),
        timeout: None,
    };
    let pane = fake.start_agent(&spec).await.expect("start").pane_id;
    let listed = f
        .bridge
        .wait_for_agents("the agent to be renamable", |agents| {
            agents
                .iter()
                .any(|a| a.id.pane().as_str() == pane.as_str() && a.can.rename)
        })
        .await;
    let id = listed
        .iter()
        .find(|a| a.id.pane().as_str() == pane.as_str())
        .expect("listed")
        .id
        .clone();
    let before = f.tab_label(&pane).await;

    let response = f
        .bridge
        .post_authed(
            &format!("/v1/agents/{id}/rename"),
            &rename_body("Unaudited"),
        )
        .await;
    assert_eq!(response.status, 503, "{}", response.body);
    assert_eq!(f.tab_label(&pane).await, before, "nothing renamed");

    std::fs::remove_dir(&f.audit).expect("unblock");
    let (status, result) = f.rename(&id, "Audited").await;
    assert_eq!((status, result), (200, RenameResult::Renamed));
    assert_eq!(f.tab_label(&pane).await, "Audited");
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
async fn the_car_may_not_rename_agents() {
    let bridge = Bridge::start_full(CuttableHerdr::new(), Arc::new(CarAuth), |_| {}).await;
    let response = bridge
        .send_authed(
            "POST",
            "/v1/agents/w1:p1/rename",
            &[("content-type", "application/json")],
            &rename_body("From the car"),
        )
        .await;
    assert_eq!(response.status, 403, "{}", response.body);
    bridge.stop().await.expect("clean stop");
}
