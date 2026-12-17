//! `POST /v1/agents/{id}/end`: the phone ends an agent it started by
//! closing its tab, and nothing else, against `FakeHerdr`; and the idle
//! reaper (`[spawn] reap_after`), which ends them through the same guard.

use std::sync::Arc;
use std::time::Duration;

use bridge::server::{AuthFuture, AuthRejection, AuthRequest, Authenticator, Principal};
use herdr::{
    AgentName, AgentStatus, Closed, ErrorCode, Fault, Herdr, Method, PaneId, SplitDirection,
    StartAgent, Target,
};
use protocol::{AgentId, EndRefusal, EndResult, Scope, SpawnResult};
use serde_json::json;

use super::{Fixture, KEY1, KEY2, KEY3, body, fixture, fixture_with};
use crate::harness::{Bridge, CuttableHerdr, PATIENCE};

const END1: &str = "00000000-0000-4000-8000-0000000000e1";
const END2: &str = "00000000-0000-4000-8000-0000000000e2";

fn end_body(key: &str, seq: u64, confirm: bool) -> String {
    json!({ "idempotencyKey": key, "expectedSeq": seq, "confirm": confirm }).to_string()
}

fn pane_of(id: &AgentId) -> PaneId {
    PaneId::new(id.pane().as_str())
}

fn refusal(result: &EndResult) -> Option<EndRefusal> {
    match result {
        EndResult::Refused { reason, .. } => Some(*reason),
        _ => None,
    }
}

impl Fixture {
    /// Starts an agent in `web` with `key` and waits until the list offers
    /// to end it.
    async fn spawned(&self, key: &str) -> AgentId {
        let (status, result) = self.post(&body(key, "web", "claude", None)).await;
        assert_eq!(status, 200, "{result:?}");
        let SpawnResult::Spawned { agent_id, .. } = result else {
            panic!("not spawned: {result:?}");
        };
        let id = agent_id.clone();
        self.bridge
            .wait_for_agents("the agent to be endable", |agents| {
                agents.iter().any(|a| a.id == id && a.can.end)
            })
            .await;
        agent_id
    }

    /// The agent's `seq` as herdr has it now.
    async fn seq(&self, id: &AgentId) -> u64 {
        self.bridge
            .fake()
            .agent(&Target::from(&pane_of(id)))
            .await
            .expect("agent")
            .state_change_seq
    }

    async fn end_raw(&self, id: &AgentId, body: &str) -> (u16, String) {
        let response = self
            .bridge
            .post_authed(&format!("/v1/agents/{id}/end"), body)
            .await;
        (response.status, response.body)
    }

    async fn end(&self, id: &AgentId, key: &str, seq: u64, confirm: bool) -> (u16, EndResult) {
        let (status, body) = self.end_raw(id, &end_body(key, seq, confirm)).await;
        let result = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
        (status, result)
    }

    fn closed(&self) -> Vec<Closed> {
        self.bridge.fake().closed()
    }

    fn end_lines(&self) -> Vec<serde_json::Value> {
        self.audit_lines()
            .into_iter()
            .filter(|line| line["kind"] == "end")
            .collect()
    }
}

#[tokio::test]
async fn ends_a_spawned_agent_by_closing_its_tab_and_audits_it() {
    let f = fixture().await;
    let id = f.spawned(KEY1).await;
    let fake = f.bridge.fake();
    let tab = fake
        .agent(&Target::from(&pane_of(&id)))
        .await
        .expect("agent")
        .tab_id;
    let seq = f.seq(&id).await;
    let (status, result) = f.end(&id, END1, seq, false).await;
    assert_eq!(status, 200, "{result:?}");
    assert_eq!(result, EndResult::Ended);
    assert_eq!(f.closed(), [Closed::Tab(tab)]);

    let lines = f.end_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["phase"], "execute");
    assert_eq!(lines[0]["device"], "test-device");
    assert_eq!(lines[0]["idempotencyKey"], END1);
    assert_eq!(lines[0]["agentId"], id.to_string());
    assert_eq!(lines[0]["seq"], seq);
    assert_eq!(lines[1]["phase"], "result");
    assert_eq!(lines[1]["outcome"], "ended");

    // The list drops it through herdr's own events.
    let gone = id.clone();
    f.bridge
        .wait_for_agents("the agent to leave", |agents| {
            agents.iter().all(|a| a.id != gone)
        })
        .await;

    // A retry of the same key replays; a new key finds it gone.
    let (status, replayed) = f.end(&id, END1, seq, false).await;
    assert_eq!((status, replayed), (200, EndResult::Ended));
    let (status, again) = f.end(&id, END2, seq, false).await;
    assert_eq!(status, 404, "{again:?}");
    assert_eq!(refusal(&again), Some(EndRefusal::Gone));
    assert_eq!(f.closed().len(), 1, "closed once");
    assert_eq!(
        f.end_lines().len(),
        2,
        "refusals before the guard's checks pass close nothing"
    );

    // Closing the last tab took the workspace with it: the next spawn
    // makes it again.
    let workspaces = fake.workspaces().await.expect("workspaces");
    assert!(
        workspaces.iter().all(|w| w.label != "passporter"),
        "{workspaces:?}"
    );
    f.spawned(KEY2).await;
    let workspaces = fake.workspaces().await.expect("workspaces");
    assert!(workspaces.iter().any(|w| w.label == "passporter"));
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_busy_agent_is_ended_only_when_confirmed() {
    let f = fixture().await;
    let id = f.spawned(KEY1).await;
    f.bridge
        .fake()
        .set_status(&pane_of(&id), AgentStatus::Working);
    let seq = f.seq(&id).await;
    let (status, result) = f.end(&id, END1, seq, false).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::Busy));
    assert_eq!(f.closed(), []);
    assert_eq!(f.end_lines().len(), 0, "nothing audited, nothing closed");
    // Final for its key, even confirmed.
    let (status, _) = f.end(&id, END1, seq, true).await;
    assert_eq!(status, 422, "a different body under the same key");

    let (status, result) = f.end(&id, END2, seq, true).await;
    assert_eq!((status, result), (200, EndResult::Ended));
    assert_eq!(f.closed().len(), 1);
    let lines = f.end_lines();
    assert_eq!(lines[0]["confirm"], true, "{lines:?}");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_lookalike_name_outside_the_spawn_workspace_is_refused() {
    let f = fixture().await;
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
    assert!(!agent.can.end, "never offered");
    let (status, result) = f.end(&agent.id, END1, agent.seq.0, true).await;
    assert_eq!(status, 403, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::NotSpawned));
    assert_eq!(f.closed(), []);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_tab_the_user_split_is_never_closed() {
    let f = fixture().await;
    let id = f.spawned(KEY1).await;
    f.bridge
        .fake()
        .split_pane(&pane_of(&id), SplitDirection::Right, None)
        .await
        .expect("split");
    let seq = f.seq(&id).await;
    let (status, result) = f.end(&id, END1, seq, true).await;
    assert_eq!(status, 403, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::NotSpawned));
    assert_eq!(f.closed(), []);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_change_while_the_audit_line_is_written_closes_nothing() {
    let f = fixture().await;
    let fake = f.bridge.fake();
    // Right after the guard first reads the tab: the user splits it, or
    // the agent starts a turn (its seq moves).
    let split = f.spawned(KEY1).await;
    let beside = pane_of(&split);
    fake.after_next(Method::TabGet, move |fake| {
        fake.split_beside(&beside);
    });
    let seq = f.seq(&split).await;
    let (status, result) = f.end(&split, END1, seq, false).await;
    assert_eq!(status, 403, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::NotSpawned));
    assert_eq!(f.closed(), []);

    let turned = f.spawned(KEY2).await;
    let working = pane_of(&turned);
    fake.after_next(Method::TabGet, move |fake| {
        fake.set_status(&working, AgentStatus::Working);
    });
    let seq = f.seq(&turned).await;
    let (status, result) = f.end(&turned, END2, seq, false).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::Stale));
    assert_eq!(f.closed(), []);

    // Both passed the first check, so both were audited, with the refusal.
    let lines = f.end_lines();
    let phases: Vec<_> = lines
        .iter()
        .map(|l| (l["phase"].clone(), l["outcome"].clone()))
        .collect();
    assert_eq!(
        phases,
        [
            (json!("execute"), json!(null)),
            (json!("result"), json!("refused: not_spawned")),
            (json!("execute"), json!(null)),
            (json!("result"), json!("refused: stale")),
        ],
        "{lines:?}"
    );
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_stale_seq_or_another_session_is_refused() {
    let f = fixture().await;
    let id = f.spawned(KEY1).await;
    let seq = f.seq(&id).await;
    let (status, result) = f.end(&id, END1, seq + 1, true).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::Stale));

    let other: AgentId = format!("{}~other-session", id.pane()).parse().expect("id");
    let (status, result) = f.end(&other, END2, seq, true).await;
    assert_eq!(status, 409, "{result:?}");
    assert_eq!(refusal(&result), Some(EndRefusal::Stale));
    assert_eq!(f.closed(), []);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn an_undecided_close_keeps_the_key_for_a_retry() {
    let f = fixture().await;
    let id = f.spawned(KEY1).await;
    let seq = f.seq(&id).await;
    // herdr times out without closing: the agent is still there.
    f.bridge
        .fake()
        .fail_next(Method::TabClose, Fault::Reject(ErrorCode::Timeout));
    let (status, body) = f.end_raw(&id, &end_body(END1, seq, false)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(f.closed(), []);
    // The same key again; this time the reply is lost after the close.
    f.bridge
        .fake()
        .fail_next(Method::TabClose, Fault::ClosedAfterEffect);
    let (status, result) = f.end(&id, END1, seq, false).await;
    assert_eq!((status, result), (200, EndResult::Ended));
    assert_eq!(f.closed().len(), 1);
    let outcomes: Vec<_> = f
        .end_lines()
        .into_iter()
        .filter(|line| line["phase"] == "result")
        .map(|line| line["outcome"].clone())
        .collect();
    assert_eq!(outcomes, ["unavailable", "ended"]);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn nothing_is_closed_when_the_audit_log_is_unwritable() {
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
    let started = fake.start_agent(&spec).await.expect("start");
    let pane = started.pane_id.clone();
    let listed = f
        .bridge
        .wait_for_agents("the agent to be endable", |agents| {
            agents
                .iter()
                .any(|a| a.id.pane().as_str() == pane.as_str() && a.can.end)
        })
        .await;
    let id = listed
        .iter()
        .find(|a| a.id.pane().as_str() == pane.as_str())
        .expect("listed")
        .id
        .clone();
    let seq = f.seq(&id).await;

    let response = f
        .bridge
        .post_authed(&format!("/v1/agents/{id}/end"), &end_body(END1, seq, false))
        .await;
    assert_eq!(response.status, 503, "{}", response.body);
    assert!(response.header("retry-after").is_some());
    assert_eq!(f.closed(), []);
    assert!(
        fake.agent(&Target::from(&pane)).await.is_ok(),
        "the agent is still there"
    );

    // Undecided: the same key may be retried once the log is back.
    std::fs::remove_dir(&f.audit).expect("unblock");
    let (status, result) = f.end(&id, END1, seq, false).await;
    assert_eq!((status, result), (200, EndResult::Ended));
    assert_eq!(f.closed().len(), 1);
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn bad_requests_and_a_bridge_without_spawn_are_refused() {
    let f = fixture().await;
    let id = f.spawned(KEY3).await;
    let (status, body) = f
        .end_raw(&id, r#"{"idempotencyKey":"nope","expectedSeq":1}"#)
        .await;
    assert_eq!(status, 400, "{body}");
    let response = f
        .bridge
        .post_authed("/v1/agents/%20/end", &end_body(END1, 1, false))
        .await;
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(f.closed(), []);
    f.bridge.stop().await.expect("clean stop");

    let bridge = Bridge::start(CuttableHerdr::new()).await;
    let response = bridge
        .post_authed("/v1/agents/w1:p1/end", &end_body(END1, 1, false))
        .await;
    assert_eq!(response.status, 404, "{}", response.body);
    assert!(response.body.contains("disabled"), "{}", response.body);
    bridge.stop().await.expect("clean stop");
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
async fn the_car_may_not_end_agents() {
    let bridge = Bridge::start_full(CuttableHerdr::new(), Arc::new(CarAuth), |_| {}).await;
    let response = bridge
        .send_authed(
            "POST",
            "/v1/agents/w1:p1/end",
            &[("content-type", "application/json")],
            &end_body(END1, 1, true),
        )
        .await;
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(bridge.fake().closed(), []);
    bridge.stop().await.expect("clean stop");
}

/// How long an agent must sit idle before the reaper ends it, in the
/// reaper tests: long enough that a test sets up what the reaper must
/// skip before anything is due.
const REAP_AFTER: Duration = Duration::from_secs(1);

/// [`fixture`] with the reaper on, ending agents idle for `after`.
async fn reaping(after: Duration) -> Fixture {
    fixture_with(
        |_| {},
        move |spawn| spawn.config.as_mut().expect("spawn config").reap_after = Some(after),
    )
    .await
}

/// Polls until `done` holds.
async fn until(what: &str, done: impl Fn() -> bool) {
    let poll = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(PATIENCE, poll)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

impl Fixture {
    /// The tab herdr has the agent in.
    async fn tab_of(&self, id: &AgentId) -> herdr::TabId {
        self.bridge
            .fake()
            .agent(&Target::from(&pane_of(id)))
            .await
            .expect("agent")
            .tab_id
    }

    /// Waits until herdr has closed `tab`.
    async fn wait_closed(&self, tab: &herdr::TabId) {
        let closed = Closed::Tab(tab.clone());
        until("the tab to close", || self.closed().contains(&closed)).await;
    }

    /// The agent `id` as the list has it.
    async fn listed(&self, id: &AgentId) -> protocol::Agent {
        self.bridge
            .agents()
            .await
            .into_iter()
            .find(|a| &a.id == id)
            .expect("listed")
    }

    fn reap_lines(&self) -> Vec<serde_json::Value> {
        self.audit_lines()
            .into_iter()
            .filter(|line| line["kind"] == "reap")
            .collect()
    }

    /// Lists a user's agent (not started by the phone) named `name`, in a
    /// workspace of its own.
    async fn users_agent(&self, name: &str) -> PaneId {
        let pane = self
            .bridge
            .fake()
            .add_agent(name, "claude", AgentStatus::Idle);
        let listed = self
            .bridge
            .wait_for_agents("the user's agent", |agents| {
                agents.iter().any(|a| a.id.pane().as_str() == pane.as_str())
            })
            .await;
        let agent = listed
            .iter()
            .find(|a| a.id.pane().as_str() == pane.as_str())
            .expect("listed");
        assert!(!agent.can.end, "never offered");
        pane
    }
}

#[tokio::test]
async fn the_reaper_closes_only_old_idle_spawned_tabs() {
    let f = reaping(REAP_AFTER).await;
    f.users_agent("helper").await;
    let id = f.spawned(KEY1).await;
    let since = f.listed(&id).await.status_since;
    let tab = f.tab_of(&id).await;
    f.wait_closed(&tab).await;
    assert_eq!(
        f.closed(),
        [Closed::Tab(tab)],
        "only the spawned agent's tab"
    );
    let lines = f.reap_lines();
    let at = lines[0]["at"].as_u64().expect("at");
    let after = u64::try_from(REAP_AFTER.as_millis()).expect("ms");
    assert!(
        at - since.unix_millis() > after,
        "ended {}ms after it went idle",
        at - since.unix_millis()
    );
    let gone = id.clone();
    f.bridge
        .wait_for_agents("the agent to leave", |agents| {
            agents.iter().all(|a| a.id != gone)
        })
        .await;
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn the_reaper_skips_a_users_pp_agent_in_another_workspace() {
    let f = reaping(REAP_AFTER).await;
    // Older than the spawned agent below, so due first, but not the
    // reaper's to close.
    let pane = f.users_agent("pp-09978ef8946fd9a85118b84bee7b4").await;
    let witness = f.spawned(KEY1).await;
    let tab = f.tab_of(&witness).await;
    f.wait_closed(&tab).await;
    assert_eq!(f.closed(), [Closed::Tab(tab)]);
    assert!(f.bridge.fake().agent(&Target::from(&pane)).await.is_ok());
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn the_reaper_skips_an_agent_that_turned_working() {
    // Working as far as the bridge knows: never picked.
    let f = reaping(REAP_AFTER).await;
    let busy = f.spawned(KEY1).await;
    f.bridge
        .fake()
        .set_status(&pane_of(&busy), AgentStatus::Working);
    let watched = busy.clone();
    f.bridge
        .wait_for_agents("the agent to work", |agents| {
            agents
                .iter()
                .any(|a| a.id == watched && a.status == protocol::AgentStatus::Working)
        })
        .await;
    let witness = f.spawned(KEY2).await;
    let tab = f.tab_of(&witness).await;
    f.wait_closed(&tab).await;
    assert_eq!(f.closed(), [Closed::Tab(tab)], "the working agent stays");
    f.bridge.stop().await.expect("clean stop");

    // A turn the bridge has not heard of yet: herdr's seq moved on, so
    // the guard refuses the close the reaper picked from the old state.
    let f = reaping(REAP_AFTER).await;
    let id = f.spawned(KEY1).await;
    f.bridge.herdr.hold_events();
    let fake = f.bridge.fake();
    fake.set_status(&pane_of(&id), AgentStatus::Working);
    fake.set_status(&pane_of(&id), AgentStatus::Idle);
    let lookups = f.bridge.herdr.tab_lookups();
    until("the reaper to look twice", || {
        f.bridge.herdr.tab_lookups() >= lookups + 2
    })
    .await;
    assert_eq!(f.closed(), []);
    assert_eq!(f.reap_lines().len(), 0, "refused before the audit line");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn the_reaper_skips_a_split_tab() {
    let f = reaping(REAP_AFTER).await;
    let split = f.spawned(KEY1).await;
    f.bridge
        .fake()
        .split_pane(&pane_of(&split), SplitDirection::Right, None)
        .await
        .expect("split");
    let witness = f.spawned(KEY2).await;
    let tab = f.tab_of(&witness).await;
    f.wait_closed(&tab).await;
    assert_eq!(f.closed(), [Closed::Tab(tab)], "the split tab stays");
    f.bridge.stop().await.expect("clean stop");
}

#[tokio::test]
async fn the_reaper_writes_reap_audit_lines() {
    let f = reaping(REAP_AFTER).await;
    let id = f.spawned(KEY1).await;
    let seq = f.seq(&id).await;
    let tab = f.tab_of(&id).await;
    f.wait_closed(&tab).await;
    let lines = f.reap_lines();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["phase"], "execute");
    assert_eq!(lines[0]["agentId"], id.to_string());
    assert_eq!(lines[0]["seq"], seq);
    assert_eq!(lines[0]["confirm"], false);
    assert!(lines[0].get("device").is_none(), "{lines:?}");
    assert!(lines[0].get("idempotencyKey").is_none(), "{lines:?}");
    assert_eq!(lines[1]["phase"], "result");
    assert_eq!(lines[1]["outcome"], "ended");
    assert_eq!(f.end_lines().len(), 0, "not the phone's End");
    f.bridge.stop().await.expect("clean stop");
}
