//! Resume: starting a past session again (`POST /v1/history/resume`).
//! The request names the session only (never a path or an argument); a
//! retry after no answer reuses the idempotency key, as the "New agent"
//! sheet's does ([`crate::spawn::sheet`]); and each bridge answer maps to
//! what the button does next. That much is free of the DOM, so it is
//! tested on the host.
//!
//! A session a running agent has already is not an error: Resume opens
//! that agent, as it opens one it started.
//!
//! [`run`] sends it, in the extras module only: the search's hits call it
//! there, and the read-only view through the module's `extras_resume`
//! export ([`run_named`]), so the request and the answer's parsing stay
//! out of the app's WASM.

use core::cell::RefCell;
use core::pin::Pin;

use protocol::{
    AgentId, IdempotencyKey, ResumeRequest, SessionId, SessionRef, SpawnRefusal, SpawnResult,
    Timestamp,
};
use wasm_bindgen::JsValue;

use crate::api::ApiError;
use crate::extras::Ask;
use crate::extras::mount;
use crate::idgen::random_key;
use crate::spawn::sheet::{self, Opened};
use crate::ui::format::now;

/// The request the last Resume sent, remembered so that tapping Resume
/// again on the same session before the bridge decided repeats it byte
/// for byte: the bridge then replays instead of starting a second agent.
#[derive(Debug, Clone, Default)]
pub struct Attempt {
    last: Option<ResumeRequest>,
}

impl Attempt {
    /// The request that resumes `session`: the last one again if it was
    /// for the same session and undecided, else a new one with `new_key`
    /// (called only then) at `now`. `None` when no key could be made.
    pub fn request(
        &mut self,
        session: &SessionRef,
        new_key: impl FnOnce() -> Option<IdempotencyKey>,
        now: Timestamp,
    ) -> Option<ResumeRequest> {
        if let Some(last) = self.last.as_ref().filter(|last| last.session == *session) {
            return Some(last.clone());
        }
        let request = ResumeRequest {
            idempotency_key: new_key()?,
            session: session.clone(),
            created_at: now,
        };
        self.last = Some(request.clone());
        Some(request)
    }

    /// The bridge decided: the next Resume is a new request.
    pub fn settle(&mut self) {
        self.last = None;
    }
}

/// What a Resume does with the bridge's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The session runs again: open its agent.
    Open(Opened),
    /// A running agent has the session already: open it, found in the
    /// live list by its session ([`live_agent`]), or show the message when
    /// no listed agent names the session (not listed yet, or matched to
    /// its transcript by folder, so its id has no session).
    Live(String),
    /// Nothing decided: show the message; Resume again repeats the request.
    Retry(String),
    /// Decided without an agent to open: show the message.
    Show(String),
}

impl Next {
    /// Whether the bridge decided the request (its key is spent).
    #[must_use]
    pub const fn is_final(&self) -> bool {
        !matches!(self, Self::Retry(_))
    }
}

/// Maps `POST /v1/history/resume`'s outcome to what the button does.
#[must_use]
pub fn next(outcome: Result<SpawnResult, ApiError>) -> Next {
    match outcome {
        Ok(SpawnResult::Refused { reason, message }) => refused(reason, message),
        Ok(SpawnResult::Failed { message }) => Next::Show(if message.is_empty() {
            "herdr couldn't resume the session.".to_owned()
        } else {
            message
        }),
        // An error that says nothing decided retries with the same key, as
        // for a new agent; the rest say what went wrong.
        Err(error) => match sheet::next(Err(error.clone()), None, &[]) {
            sheet::Next::Retry(message) => Next::Retry(message),
            _ => Next::Show(format!("Couldn't resume the session: {error}")),
        },
        // Spawned and an unreadable answer: as for a new agent, which a
        // resume has no first prompt for.
        other => match sheet::next(other, None, &[]) {
            sheet::Next::Open(opened) => Next::Open(opened),
            sheet::Next::Retry(message) => Next::Retry(message),
            sheet::Next::Show(message) => Next::Show(message),
        },
    }
}

/// Plain copy for a refusal; the bridge's own `message` only for a reason
/// this app has no words for.
fn refused(reason: SpawnRefusal, message: String) -> Next {
    let copy = match reason {
        SpawnRefusal::UnknownSession => "The bridge can't find this session's transcript any more.",
        SpawnRefusal::SessionLive => {
            return Next::Live(
                "An agent is running this session already, but the app can't tell which. \
                 Look for it among your agents."
                    .to_owned(),
            );
        }
        SpawnRefusal::OutsideProjects => {
            "This session ran outside your projects, and the bridge only resumes sessions in them."
        }
        SpawnRefusal::UnknownKind => "The bridge doesn't start this kind of agent.",
        SpawnRefusal::Disabled => "Resuming sessions is turned off on the bridge.",
        SpawnRefusal::RateLimited => {
            return Next::Retry(
                "Too many agents started just now. Wait a minute, then resume again.".to_owned(),
            );
        }
        SpawnRefusal::StepUpRequired
        | SpawnRefusal::UnknownProject
        | SpawnRefusal::IdempotencyConflict
        | SpawnRefusal::InvalidRequest
        | SpawnRefusal::ProjectExists
        | SpawnRefusal::UnknownAttachment
        | SpawnRefusal::Other => {
            let shown = if message.is_empty() {
                "The bridge refused to resume the session.".to_owned()
            } else {
                message
            };
            return if reason.is_transient() {
                Next::Retry(shown)
            } else {
                Next::Show(shown)
            };
        }
    };
    Next::Show(copy.to_owned())
}

/// The running agent that has session `session`, among `agents`: what an
/// "already open" refusal opens.
#[must_use]
pub fn live_agent<'a>(
    session: &SessionId,
    agents: impl IntoIterator<Item = &'a AgentId>,
) -> Option<AgentId> {
    agents
        .into_iter()
        .find(|id| id.session() == Some(session))
        .cloned()
}

/// What a Resume that opened no agent says: why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// The message.
    pub text: String,
}

impl Said {
    /// Says `text`.
    #[must_use]
    pub const fn new(text: String) -> Self {
        Self { text }
    }

    /// As it crosses the module boundary: the text.
    #[must_use]
    pub fn to_js(&self) -> JsValue {
        self.text.as_str().into()
    }

    /// What [`Self::to_js`] made; `None` for anything else (`undefined`:
    /// the agent opened).
    #[must_use]
    pub fn from_js(value: &JsValue) -> Option<Self> {
        value.as_string().map(Self::new)
    }
}

thread_local! {
    /// The last Resume's request, repeated by a retry.
    static ATTEMPT: RefCell<Attempt> = RefCell::new(Attempt::default());
}

/// Resumes `session` (in the extras module): sends the request (the same
/// one again after no answer) and, if an agent starts or has the session
/// already, has the page open it and returns once it has (`None`); else
/// what to say. Boxed, so the search and the export share one copy of it.
pub fn run(session: SessionRef) -> Pin<Box<dyn Future<Output = Option<Said>>>> {
    Box::pin(resume(session))
}

/// [`run`]'s body.
async fn resume(session: SessionRef) -> Option<Said> {
    let Some(request) = ATTEMPT.with_borrow_mut(|a| a.request(&session, random_key, now())) else {
        return Some(Said::new(
            "This browser can't make a request id.".to_owned(),
        ));
    };
    let next = next(mount::api().resume(&request).await);
    if next.is_final() {
        ATTEMPT.with_borrow_mut(Attempt::settle);
    }
    match next {
        Next::Open(opened) => {
            open(&opened).await;
            None
        }
        Next::Live(text) => {
            let id = session.id.to_string().into();
            let agent = mount::ask(Ask::LiveAgent, &id, &JsValue::UNDEFINED)
                .as_string()
                .and_then(|id| id.parse().ok());
            match agent {
                Some(agent) => {
                    open(&Opened {
                        agent,
                        note: None,
                        draft: None,
                        attachments: Vec::new(),
                    })
                    .await;
                    None
                }
                None => Some(Said::new(text)),
            }
        }
        Next::Retry(text) | Next::Show(text) => Some(Said::new(text)),
    }
}

/// Has the page open `opened`'s agent, returning once it has.
async fn open(opened: &Opened) {
    if let Ok(json) = serde_json::to_string(opened) {
        let _ = mount::ask_later(Ask::OpenAgent, &json.into(), &JsValue::UNDEFINED).await;
    }
}

/// [`run`] for session `id` of agent kind `kind` (its wire name), with
/// the answer as it crosses the module boundary: `undefined` once the
/// agent is open, else [`Said::to_js`].
pub async fn run_named(kind: &str, id: &str) -> JsValue {
    let said = match SessionRef::from_segments(kind, id) {
        Ok(session) => run(session).await,
        Err(_) => Some(Said::new("That isn't a session to resume.".to_owned())),
    };
    said.map_or(JsValue::UNDEFINED, |said| said.to_js())
}

#[cfg(test)]
mod tests {
    use protocol::{SessionId, SpawnKind};

    use super::*;

    const T0: Timestamp = Timestamp::from_unix_millis(1_000);
    const T1: Timestamp = Timestamp::from_unix_millis(2_000);

    fn key(n: u8) -> IdempotencyKey {
        IdempotencyKey::new(format!("00000000-0000-4000-8000-0000000000{n:02x}")).unwrap()
    }

    fn session(id: &str) -> SessionRef {
        SessionRef {
            kind: SpawnKind::Claude,
            id: SessionId::new(id).unwrap(),
        }
    }

    #[test]
    fn the_request_names_the_session_only() {
        let mut attempt = Attempt::default();
        let request = attempt
            .request(&session("s1"), || Some(key(1)), T0)
            .unwrap();
        assert_eq!(
            request,
            ResumeRequest {
                idempotency_key: key(1),
                session: session("s1"),
                created_at: T0,
            }
        );
        let wire: serde_json::Value = serde_json::to_value(&request).unwrap();
        let mut fields: Vec<&str> = wire
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(fields, ["createdAt", "idempotencyKey", "session"]);
        assert_eq!(
            wire["session"],
            serde_json::json!({"kind": "claude", "id": "s1"})
        );
    }

    #[test]
    fn a_retry_repeats_the_request_until_the_bridge_decides() {
        let mut attempt = Attempt::default();
        let first = attempt
            .request(&session("s1"), || Some(key(1)), T0)
            .unwrap();
        let retry = attempt
            .request(&session("s1"), || panic!("no new key for a retry"), T1)
            .unwrap();
        assert_eq!(retry, first);
        // Another session is another request.
        let other = attempt
            .request(&session("s2"), || Some(key(2)), T1)
            .unwrap();
        assert_eq!(other.idempotency_key, key(2));
        attempt.settle();
        let again = attempt
            .request(&session("s2"), || Some(key(3)), T1)
            .unwrap();
        assert_eq!(again.idempotency_key, key(3));
        assert_eq!(
            Attempt::default().request(&session("s1"), || None, T0),
            None
        );
    }

    fn refused(reason: SpawnRefusal, message: &str) -> Next {
        next(Ok(SpawnResult::Refused {
            reason,
            message: message.to_owned(),
        }))
    }

    fn shown(next: &Next) -> &str {
        match next {
            Next::Live(m) | Next::Retry(m) | Next::Show(m) => m,
            Next::Open(_) => panic!("opens"),
        }
    }

    #[test]
    fn spawned_opens_the_agent() {
        let agent: AgentId = "w2:p1".parse().unwrap();
        assert_eq!(
            next(Ok(SpawnResult::Spawned {
                agent_id: agent.clone(),
                replayed: true,
                prompt_error: None,
            })),
            Next::Open(Opened {
                agent,
                note: None,
                draft: None,
                attachments: Vec::new(),
            })
        );
    }

    #[test]
    fn refusals_get_plain_copy() {
        let cases = [
            (SpawnRefusal::UnknownSession, "can't find"),
            (SpawnRefusal::OutsideProjects, "outside your projects"),
            (SpawnRefusal::UnknownKind, "kind of agent"),
            (SpawnRefusal::Disabled, "turned off"),
        ];
        for (reason, says) in cases {
            let next = refused(reason, "bridge words");
            assert!(matches!(next, Next::Show(_)), "{reason:?}: {next:?}");
            assert!(shown(&next).contains(says), "{reason:?}: {next:?}");
        }
        let live = refused(SpawnRefusal::SessionLive, "");
        assert!(matches!(live, Next::Live(_)) && live.is_final());
        assert!(shown(&live).contains("running this session already"));
        let limited = refused(SpawnRefusal::RateLimited, "");
        assert!(matches!(limited, Next::Retry(_)) && !limited.is_final());
        assert!(shown(&limited).contains("Wait a minute"));
        // Reasons a resume should not meet: the bridge's words, or a
        // generic line.
        assert_eq!(
            refused(SpawnRefusal::Other, "new reason"),
            Next::Show("new reason".to_owned())
        );
        assert_eq!(
            refused(SpawnRefusal::InvalidRequest, ""),
            Next::Show("The bridge refused to resume the session.".to_owned())
        );
    }

    #[test]
    fn no_answer_retries_and_failures_say_resume() {
        assert!(matches!(
            next(Err(ApiError::Transport("offline".into()))),
            Next::Retry(_)
        ));
        let failed = next(Err(ApiError::Status { status: 404 }));
        assert!(failed.is_final());
        assert!(shown(&failed).contains("resume the session"), "{failed:?}");
        assert_eq!(
            next(Ok(SpawnResult::Failed {
                message: "herdr: timed out".into()
            })),
            Next::Show("herdr: timed out".to_owned())
        );
    }

    #[test]
    fn already_open_opens_the_agent_with_that_session() {
        let ids: Vec<AgentId> = ["w1:p1", "w1:p2~s2", "w2:p3~s1"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(live_agent(&session("s1").id, &ids), Some(ids[2].clone()));
        assert_eq!(live_agent(&session("s9").id, &ids), None);
    }
}
