//! The "New agent" sheet's logic, free of the DOM so it is tested on the
//! host: what is picked, the request it makes, when a retry reuses the
//! idempotency key, and what each bridge answer means for the sheet.

use core::fmt;

use protocol::{
    AgentId, AttachmentId, Attachments, CreateProjectResult, IdempotencyKey, ProjectName,
    ProjectTemplate, PromptText, SessionName, SpawnKind, SpawnOptions, SpawnRefusal, SpawnRequest,
    SpawnResult, Timestamp, ValidationError,
};

use crate::api::ApiError;
use crate::attach::state::{self as attach, Attachment, Gate, Kept};

/// What the user has picked so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Form {
    /// The project, from the bridge's allowlist.
    pub project: Option<ProjectName>,
    /// The agent kind.
    pub kind: Option<SpawnKind>,
    /// The session's name, as typed; blank means none (the bridge then
    /// labels its tab with the project's name).
    pub name: String,
    /// The first prompt, as typed or dictated; blank means none.
    pub prompt: String,
    /// The photos and files to send with the first prompt.
    pub attached: Vec<Attachment>,
    /// What a project made with "New project…" starts with. Not part of
    /// the spawn request.
    pub template: ProjectTemplate,
}

impl Form {
    /// A fresh form for `options`: a lone project is picked already (one
    /// tap fewer), and so is the first kind the bridge allows.
    #[must_use]
    pub fn for_options(options: &SpawnOptions) -> Self {
        Self {
            project: match options.projects.as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            },
            kind: options.kinds.first().copied(),
            ..Self::default()
        }
    }

    /// The session's name, `None` when blank.
    fn name(&self) -> Result<Option<SessionName>, FormError> {
        match SessionName::new(&self.name) {
            Ok(name) => Ok(Some(name)),
            Err(ValidationError::Empty { .. }) => Ok(None),
            Err(_) => Err(FormError::Name),
        }
    }

    /// The first prompt, `None` when blank; blank with attachments, it
    /// says to look at them.
    fn prompt(&self) -> Result<Option<PromptText>, FormError> {
        let text = self.prompt.trim();
        if text.is_empty() && self.attached.is_empty() {
            return Ok(None);
        }
        attach::prompt_text(text, &self.attached)
            .map(Some)
            .map_err(|e| match e {
                ValidationError::TooLong { .. } => FormError::TooLong,
                other => FormError::Prompt(other.to_string()),
            })
    }

    /// Whether Start may go: a project and a kind are picked, and the
    /// attachments, if any, are on the bridge.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.project.is_some() && self.kind.is_some() && self.attachments().is_ok()
    }

    /// The attachments the first prompt carries.
    fn attachments(&self) -> Result<Attachments, FormError> {
        if matches!(
            attach::gate(&self.prompt, &self.attached),
            Gate::Waiting | Gate::Blocked
        ) {
            return Err(FormError::Attachment);
        }
        let ids = self.attached.iter().map(|a| a.id.clone()).collect();
        Attachments::new(ids).map_err(|_| FormError::Attachment)
    }
}

/// Why the form cannot be sent yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormError {
    /// No project picked.
    NoProject,
    /// No kind picked (the bridge allows none).
    NoKind,
    /// The session name failed validation (too long, or a control or
    /// hidden character).
    Name,
    /// The prompt failed validation.
    Prompt(String),
    /// The prompt is over 16 KiB (`protocol::text::MAX_PROMPT_BYTES`, UTF-8 bytes, so fewer
    /// characters when they are accented, non-Latin or emoji).
    TooLong,
    /// An attachment is still uploading, or could not be.
    Attachment,
    /// The browser could not make a random idempotency key.
    NoRandom,
}

impl fmt::Display for FormError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProject => f.write_str("Pick a project."),
            Self::NoKind => f.write_str("The bridge allows no agent kinds."),
            Self::Name => f.write_str("Names are one line of at most 40 characters."),
            Self::Prompt(why) => write!(f, "Can't send this prompt: {why}"),
            Self::TooLong => f.write_str(
                "The prompt is over 16 KiB (accents and emoji take more room); shorten it.",
            ),
            Self::Attachment => f.write_str("Wait for the attachments to upload, or remove them."),
            Self::NoRandom => f.write_str("This browser can't make a request id."),
        }
    }
}

/// The request the sheet sends, remembered so that sending the same form
/// again after no answer (or a transient refusal) repeats it byte for
/// byte, idempotency key and all: the bridge then replays instead of
/// starting a second agent.
#[derive(Debug, Clone, Default)]
pub struct Attempt {
    last: Option<SpawnRequest>,
    /// What `last` carries, for the reopened sheet's previews.
    attached: Vec<Attachment>,
}

impl Attempt {
    /// The request for `form`: the last one again if the form is
    /// unchanged, else a new one with `new_key` (called only then) at `now`.
    pub fn request(
        &mut self,
        form: &Form,
        new_key: impl FnOnce() -> Option<IdempotencyKey>,
        now: Timestamp,
    ) -> Result<SpawnRequest, FormError> {
        let project = form.project.clone().ok_or(FormError::NoProject)?;
        let kind = form.kind.ok_or(FormError::NoKind)?;
        let name = form.name()?;
        let attachments = form.attachments()?;
        let prompt = form.prompt()?;
        if let Some(last) = &self.last
            && last.project == project
            && last.kind == kind
            && last.name == name
            && last.prompt == prompt
            && last.attachments == attachments
        {
            return Ok(last.clone());
        }
        let idempotency_key = new_key().ok_or(FormError::NoRandom)?;
        let request = SpawnRequest {
            idempotency_key,
            project,
            kind,
            name,
            prompt,
            attachments,
            created_at: now,
        };
        self.last = Some(request.clone());
        self.attached.clone_from(&form.attached);
        Ok(request)
    }

    /// The user removed attachment `id`: a reopened sheet is without it.
    pub fn removed(&mut self, id: &AttachmentId) {
        self.attached.retain(|a| &a.id != id);
    }

    /// The bridge decided: the next send is a new request.
    pub fn settle(&mut self) {
        *self = Self::default();
    }

    /// The form of a request the bridge has not decided yet, if any: what
    /// a reopened sheet shows, so sending it again repeats that request
    /// (same key) instead of making a new one.
    #[must_use]
    pub fn pending_form(&self) -> Option<Form> {
        self.last.as_ref().map(|last| Form {
            project: Some(last.project.clone()),
            kind: Some(last.kind),
            name: last
                .name
                .as_ref()
                .map(|n| n.as_str().to_owned())
                .unwrap_or_default(),
            prompt: last
                .prompt
                .as_ref()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_default(),
            attached: self.attached.clone(),
            template: ProjectTemplate::Empty,
        })
    }
}

/// The new agent to open, including a first prompt the bridge could not send.
/// Crosses the extras module boundary as JSON before navigation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Opened {
    /// The new agent.
    pub agent: AgentId,
    /// What to tell the user about delivery.
    pub note: Option<String>,
    /// Text to keep in the composer for explicit sending after the dialog.
    pub draft: Option<PromptText>,
    /// The attachments that go with `draft`, kept the same way.
    pub attachments: Vec<Kept>,
}

/// What the sheet does with a bridge answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The agent is running: open it, with `note` as a toast if set (the
    /// first prompt was not sent, or this was a replay).
    Open(Opened),
    /// Nothing decided: show `message`; sending again repeats the request.
    Retry(String),
    /// Decided without an agent to open: show `message`; the next send is
    /// a new request.
    Show(String),
}

impl Next {
    /// Whether the bridge decided the request (its key is spent).
    #[must_use]
    pub const fn is_final(&self) -> bool {
        !matches!(self, Self::Retry(_))
    }
}

/// Maps `POST /v1/agents`'s outcome to what the sheet does, for a request
/// with first prompt `prompt` carrying `attached`.
#[must_use]
pub fn next(
    outcome: Result<SpawnResult, ApiError>,
    prompt: Option<PromptText>,
    attached: &[Attachment],
) -> Next {
    match outcome {
        Ok(SpawnResult::Spawned {
            agent_id,
            prompt_error,
            ..
        }) => Next::Open(Opened {
            agent: agent_id,
            draft: prompt_error.as_ref().and(prompt),
            attachments: if prompt_error.is_some() {
                attached.iter().filter_map(Kept::of).collect()
            } else {
                Vec::new()
            },
            note: prompt_error
                .map(|why| "Agent started. Prompt kept in the composer: ".to_owned() + &why),
        }),
        Ok(SpawnResult::Refused { reason, message }) => {
            // The bridge always explains; a blank one gets a generic line.
            let shown = if message.is_empty() {
                "The bridge refused to start the agent.".to_owned()
            } else {
                message
            };
            if reason.is_transient() {
                Next::Retry(shown)
            } else {
                Next::Show(shown)
            }
        }
        Ok(SpawnResult::Failed { message }) => Next::Show(if message.is_empty() {
            "herdr couldn't start the agent.".to_owned()
        } else {
            message
        }),
        Ok(SpawnResult::Unknown) => Next::Show(
            "Unreadable answer from the bridge; the agent may be running. Reload to see."
                .to_owned(),
        ),
        // No answer, or a timeout in front of the handler (408, 504) that
        // says nothing about the spawn: it may be under way, so only the
        // same key is safe.
        Err(error)
            if error.is_retryable()
                || matches!(
                    error,
                    ApiError::Status {
                        status: REQUEST_TIMEOUT | GATEWAY_TIMEOUT
                    }
                ) =>
        {
            Next::Retry(
                "No answer from the bridge. Try again: it won't start a second agent.".to_owned(),
            )
        }
        // Unauthorized says to pair again, in its own words.
        Err(error) => Next::Show(format!("Couldn't start the agent: {error}")),
    }
}

/// A project the sheet lists, with its worktrees nested under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// The main repository's name (or a worktree's whose repository the
    /// bridge does not list).
    pub name: ProjectName,
    /// Its worktrees, most recently worked on first.
    pub worktrees: Vec<ProjectName>,
}

impl Project {
    /// A project without worktrees.
    #[must_use]
    pub const fn new(name: ProjectName) -> Self {
        Self {
            name,
            worktrees: Vec::new(),
        }
    }

    /// Whether `name` is this project or one of its worktrees.
    #[must_use]
    pub fn has(&self, name: &ProjectName) -> bool {
        &self.name == name || self.worktrees.contains(name)
    }

    /// The worktrees to show under it: all when `open`, else only the
    /// picked one, if any (what Start would send must stay in sight).
    #[must_use]
    pub fn shown_worktrees(&self, picked: Option<&ProjectName>, open: bool) -> Vec<ProjectName> {
        self.worktrees
            .iter()
            .filter(|name| open || picked == Some(name))
            .cloned()
            .collect()
    }
}

/// The bridge's projects, in its order (main projects first), each
/// worktree under its main project. A name no listed project claims is a
/// project of its own, so everything the bridge offers can be picked.
#[must_use]
pub fn grouped(options: &SpawnOptions) -> Vec<Project> {
    let mut listed: Vec<Project> = Vec::new();
    for name in &options.projects {
        if listed.iter().any(|project| project.has(name)) {
            continue;
        }
        let group = options.worktrees.iter().find(|g| g.first() == Some(name));
        listed.push(Project {
            name: name.clone(),
            worktrees: group.map(|g| g[1..].to_vec()).unwrap_or_default(),
        });
    }
    listed
}

/// How many projects the sheet lists before "More": the bridge sends them
/// most recently worked on first, so these are the likely picks.
pub const SHORT_LIST: usize = 5;

/// The projects to list as chips, and how many "More" would add. Folded,
/// the first [`SHORT_LIST`], plus the picked one (or the one whose worktree
/// is picked) if it is further down: a reopened sheet's pending request
/// must still show what it sends.
#[must_use]
pub fn shown_projects(
    all: &[Project],
    picked: Option<&ProjectName>,
    expanded: bool,
) -> (Vec<Project>, usize) {
    if expanded || all.len() <= SHORT_LIST {
        return (all.to_vec(), 0);
    }
    let (first, rest) = all.split_at(SHORT_LIST);
    let mut shown = first.to_vec();
    shown.extend(
        rest.iter()
            .find(|project| picked.is_some_and(|name| project.has(name)))
            .cloned(),
    );
    let hidden = all.len() - shown.len();
    (shown, hidden)
}

/// The name typed for a new project, as the bridge will take it:
/// trimmed and lowercased (phone keyboards capitalize), else why not.
pub fn project_name(typed: &str) -> Result<ProjectName, &'static str> {
    ProjectName::new(typed.trim().to_ascii_lowercase()).map_err(|e| match e {
        ValidationError::Empty { .. } => "Name the project.",
        ValidationError::TooLong { .. } => "Project names are at most 20 characters.",
        _ => "Use lowercase letters, digits and -, starting with a letter.",
    })
}

/// What the sheet does with the answer to "New project".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Made {
    /// The project exists now: list it and pick it.
    Created(ProjectName),
    /// The name is taken: pick it if the bridge lists it (an earlier try
    /// whose answer was lost made it, or it was there already), else show
    /// the message.
    Exists(String),
    /// Nothing made: show the message.
    Show(String),
}

/// Maps `POST /v1/projects`'s outcome to what the sheet does.
#[must_use]
pub fn made(outcome: Result<CreateProjectResult, ApiError>) -> Made {
    match outcome {
        Ok(CreateProjectResult::Created { project }) => Made::Created(project),
        Ok(CreateProjectResult::Refused {
            reason: SpawnRefusal::ProjectExists,
            message,
        }) => Made::Exists(message),
        Ok(
            CreateProjectResult::Refused { message, .. } | CreateProjectResult::Failed { message },
        ) if !message.is_empty() => Made::Show(message),
        Ok(_) => Made::Show("The bridge couldn't make the project.".to_owned()),
        Err(error) => Made::Show(format!("Couldn't make the project: {error}")),
    }
}

/// HTTP 408: a timeout in front of the handler.
const REQUEST_TIMEOUT: u16 = 408;
/// HTTP 504: the edge gave up waiting for the bridge.
const GATEWAY_TIMEOUT: u16 = 504;

#[cfg(test)]
mod tests {
    use protocol::AttachmentId;

    use super::*;
    use crate::attach::state::{Kind, Phase};

    fn next(outcome: Result<SpawnResult, ApiError>) -> Next {
        super::next(outcome, None, &[])
    }

    #[test]
    fn a_trust_dialog_keeps_the_first_prompt_across_the_module_boundary() {
        for replayed in [false, true] {
            for prompt_error in [None, Some("Answer the folder trust dialog first.")] {
                let prompt =
                    PromptText::new("Fix the scrolling controls.\nCover it with tests.").unwrap();
                let Next::Open(opened) = super::next(
                    Ok(SpawnResult::Spawned {
                        agent_id: "w2:p1".parse().unwrap(),
                        replayed,
                        prompt_error: prompt_error.map(str::to_owned),
                    }),
                    Some(prompt.clone()),
                    &[photo(), notes()],
                ) else {
                    panic!("opens");
                };
                assert_eq!(opened.draft, prompt_error.map(|_| prompt));
                assert_eq!(
                    opened.attachments,
                    prompt_error.map_or_else(Vec::new, |_| {
                        [photo(), notes()].iter().filter_map(Kept::of).collect()
                    })
                );
                let encoded = serde_json::to_string(&opened).unwrap();
                assert_eq!(serde_json::from_str::<Opened>(&encoded).unwrap(), opened);
            }
        }
    }

    fn name(s: &str) -> ProjectName {
        ProjectName::new(s).unwrap()
    }

    fn key(n: u8) -> IdempotencyKey {
        IdempotencyKey::new(format!("00000000-0000-4000-8000-0000000000{n:02x}")).unwrap()
    }

    fn options(projects: &[&str], kinds: &[SpawnKind]) -> SpawnOptions {
        SpawnOptions {
            projects: projects.iter().map(|p| name(p)).collect(),
            worktrees: Vec::new(),
            kinds: kinds.to_vec(),
            can_create: false,
            templates: Vec::new(),
        }
    }

    #[test]
    fn the_short_list_is_the_first_five_plus_whatever_is_picked() {
        let project = |s| Project::new(name(s));
        let few = ["a", "b", "c"].map(project).to_vec();
        assert_eq!(shown_projects(&few, None, false), (few.clone(), 0));
        let mut many = ["a", "b", "c", "d", "e", "f", "g", "h"]
            .map(project)
            .to_vec();
        let (shown, hidden) = shown_projects(&many, None, false);
        assert_eq!(shown, many[..SHORT_LIST]);
        assert_eq!(hidden, 3);
        // Picked further down: listed too, one fewer behind "More".
        let (shown, hidden) = shown_projects(&many, Some(&name("g")), false);
        assert_eq!(shown.last(), Some(&project("g")));
        assert_eq!((shown.len(), hidden), (SHORT_LIST + 1, 2));
        // Picked among the five, or not listed at all: nothing extra.
        assert_eq!(shown_projects(&many, Some(&name("b")), false).1, 3);
        assert_eq!(shown_projects(&many, Some(&name("zz")), false).1, 3);
        assert_eq!(shown_projects(&many, None, true), (many.clone(), 0));
        // A picked worktree brings its project along.
        many[6].worktrees = vec![name("g-fix")];
        let (shown, hidden) = shown_projects(&many, Some(&name("g-fix")), false);
        assert_eq!(shown.last(), Some(&many[6]));
        assert_eq!(hidden, 2);
    }

    #[test]
    fn worktrees_are_nested_under_their_project_in_the_bridges_order() {
        let mut listed = options(&["web", "api", "web-new", "tree", "web-old"], &[]);
        let flat = grouped(&listed);
        assert_eq!(flat.len(), 5, "an older bridge groups nothing");
        assert!(flat.iter().all(|p| p.worktrees.is_empty()));
        let group = |names: &[&str]| names.iter().map(|n| name(n)).collect::<Vec<_>>();
        listed.worktrees = vec![
            group(&["web", "web-new", "web-old"]),
            group(&["not-listed", "tree"]),
        ];
        let web = Project {
            name: name("web"),
            worktrees: vec![name("web-new"), name("web-old")],
        };
        let all = grouped(&listed);
        assert_eq!(
            all,
            [
                web.clone(),
                Project::new(name("api")),
                Project::new(name("tree")),
            ]
        );
        assert!(web.has(&name("web")) && web.has(&name("web-old")) && !web.has(&name("api")));
        // Nothing the bridge offers gets lost, whatever it says.
        listed.worktrees = vec![group(&["web", "api"]), group(&["api", "web"]), Vec::new()];
        let all = grouped(&listed);
        assert!(listed.projects.iter().all(|n| all.iter().any(|p| p.has(n))));
    }

    #[test]
    fn a_closed_project_still_shows_its_picked_worktree() {
        let web = Project {
            name: name("web"),
            worktrees: vec![name("web-new"), name("web-old")],
        };
        assert_eq!(web.shown_worktrees(None, false), []);
        assert_eq!(web.shown_worktrees(Some(&name("web")), false), []);
        let old = name("web-old");
        assert_eq!(
            web.shown_worktrees(Some(&old), false),
            core::slice::from_ref(&old)
        );
        assert_eq!(web.shown_worktrees(Some(&old), true), web.worktrees);
    }

    #[test]
    fn a_new_project_name_is_trimmed_and_lowercased_or_explained() {
        assert_eq!(
            project_name("  Garden-Planner "),
            Ok(name("garden-planner"))
        );
        assert_eq!(project_name(" "), Err("Name the project."));
        assert!(project_name("a".repeat(21).as_str()).is_err_and(|why| why.contains("20")));
        for bad in ["../etc", "my project", "2fast", "a_b"] {
            assert!(
                project_name(bad).is_err_and(|why| why.contains("lowercase")),
                "{bad}"
            );
        }
    }

    #[test]
    fn made_picks_a_new_project_and_explains_the_rest() {
        assert_eq!(
            made(Ok(CreateProjectResult::Created {
                project: name("web")
            })),
            Made::Created(name("web"))
        );
        assert_eq!(
            made(Ok(CreateProjectResult::Refused {
                reason: SpawnRefusal::ProjectExists,
                message: "taken".into(),
            })),
            Made::Exists("taken".into())
        );
        assert_eq!(
            made(Ok(CreateProjectResult::Refused {
                reason: SpawnRefusal::Disabled,
                message: "off".into(),
            })),
            Made::Show("off".into())
        );
        assert!(matches!(
            made(Ok(CreateProjectResult::Failed {
                message: String::new()
            })),
            Made::Show(why) if !why.is_empty()
        ));
        assert!(matches!(
            made(Ok(CreateProjectResult::Unknown)),
            Made::Show(_)
        ));
        assert!(matches!(
            made(Err(ApiError::Transport("offline".into()))),
            Made::Show(why) if why.contains("offline")
        ));
    }

    fn form(project: &str, prompt: &str) -> Form {
        Form {
            project: Some(name(project)),
            kind: Some(SpawnKind::Claude),
            name: String::new(),
            prompt: prompt.to_owned(),
            attached: Vec::new(),
            template: ProjectTemplate::Empty,
        }
    }

    /// A photo on the bridge.
    fn photo() -> Attachment {
        let mut photo = uploading();
        photo.phase = Phase::Ready;
        photo
    }

    /// A file on the bridge.
    fn notes() -> Attachment {
        Attachment {
            id: AttachmentId::new("00000000-0000-4000-8000-0000000000b2").unwrap(),
            kind: Kind::File {
                name: "notes.txt".to_owned(),
            },
            phase: Phase::Ready,
            said: None,
        }
    }

    fn uploading() -> Attachment {
        let id = "00000000-0000-4000-8000-0000000000a1";
        Attachment::new(AttachmentId::new(id).unwrap(), Kind::Photo)
    }

    fn with(prompt: &str, attached: Vec<Attachment>) -> Form {
        Form {
            attached,
            ..form("web", prompt)
        }
    }

    #[test]
    fn an_attachment_goes_with_the_prompt_once_it_is_uploaded() {
        let mut attempt = Attempt::default();
        let mut failed = uploading();
        failed.phase = Phase::Failed("Too big.".into());
        for unsent in [uploading(), failed] {
            let form = with("build this", vec![photo(), unsent]);
            assert!(!form.is_ready());
            assert_eq!(
                attempt.request(&form, || panic!("no key"), T0),
                Err(FormError::Attachment)
            );
        }
        let form = with("build this", vec![notes(), photo()]);
        assert!(form.is_ready());
        let sent = attempt.request(&form, || Some(key(1)), T0).unwrap();
        assert_eq!(sent.attachments.as_slice(), [notes().id, photo().id]);
        // Undecided: a reopened sheet shows them, and resends them as they were.
        let shown = attempt.pending_form().expect("undecided");
        assert_eq!(shown.attached, [notes(), photo()]);
        let again = attempt.request(&shown, || panic!("no new key"), T1);
        assert_eq!(again.unwrap(), sent);
        // Without one, it is another request.
        let bare = Form {
            attached: vec![photo()],
            ..shown
        };
        let other = attempt.request(&bare, || Some(key(2)), T1).unwrap();
        assert_ne!(other.idempotency_key, sent.idempotency_key);
        assert_eq!(attempt.pending_form().unwrap().attached, [photo()]);
    }

    #[test]
    fn an_attachment_removed_after_no_answer_stays_removed() {
        let mut attempt = Attempt::default();
        let form = with("look", vec![photo(), notes()]);
        let key = || IdempotencyKey::new("9ca09978-ef89-46fd-9a85-118b84bee7b4").ok();
        attempt
            .request(&form, key, Timestamp::from_unix_millis(1))
            .unwrap();
        attempt.removed(&photo().id);
        assert_eq!(attempt.pending_form().unwrap().attached, [notes()]);
    }

    #[test]
    fn an_attachment_alone_still_makes_a_first_prompt() {
        let mut attempt = Attempt::default();
        let sent = attempt
            .request(&with(" ", vec![photo()]), || Some(key(1)), T0)
            .unwrap();
        assert_eq!(
            sent.prompt.as_ref().map(PromptText::as_str),
            Some(attach::PHOTO_ONLY_TEXT)
        );
        let shown = attempt.pending_form().expect("undecided");
        let again = attempt.request(&shown, || panic!("no new key"), T1);
        assert_eq!(again.unwrap(), sent);
    }

    fn named(name: &str) -> Form {
        Form {
            name: name.to_owned(),
            ..form("web", "go")
        }
    }

    #[test]
    fn a_session_name_is_trimmed_optional_and_part_of_the_request() {
        let mut attempt = Attempt::default();
        let blank = attempt.request(&named("  "), || Some(key(1)), T0).unwrap();
        assert_eq!(blank.name, None);
        attempt.settle();
        let typed = attempt
            .request(&named(" Fix login bug "), || Some(key(2)), T0)
            .unwrap();
        assert_eq!(
            typed.name.as_ref().map(SessionName::as_str),
            Some("Fix login bug")
        );
        // Undecided: a reopened sheet shows it, and resends it as it was.
        let shown = attempt.pending_form().expect("undecided");
        assert_eq!(shown.name, "Fix login bug");
        let again = attempt
            .request(&shown, || panic!("no new key"), T1)
            .unwrap();
        assert_eq!(again, typed);
        // A renamed session is a new request.
        let renamed = attempt
            .request(&named("Fix logout bug"), || Some(key(3)), T1)
            .unwrap();
        assert_ne!(renamed.idempotency_key, typed.idempotency_key);
        let long = "n".repeat(protocol::MAX_SESSION_NAME_CHARS + 1);
        let err = attempt
            .request(&named(&long), || Some(key(4)), T1)
            .unwrap_err();
        assert_eq!(err, FormError::Name);
        assert!(err.to_string().contains("40"), "{err}");
        assert_eq!(
            attempt.request(&named("bad\u{202E}name"), || Some(key(5)), T1),
            Err(FormError::Name)
        );
    }

    const T0: Timestamp = Timestamp::from_unix_millis(1_000);
    const T1: Timestamp = Timestamp::from_unix_millis(2_000);

    #[test]
    fn a_lone_project_and_the_first_kind_are_picked_for_you() {
        let lone = Form::for_options(&options(&["web"], &SpawnKind::ALL));
        assert_eq!(lone.project, Some(name("web")));
        assert_eq!(lone.kind, Some(SpawnKind::Claude));
        let many = Form::for_options(&options(&["web", "api"], &[SpawnKind::Codex]));
        assert_eq!(many.project, None, "the user picks among several");
        assert_eq!(many.kind, Some(SpawnKind::Codex));
        assert_eq!(Form::for_options(&SpawnOptions::default()).kind, None);
    }

    #[test]
    fn the_form_needs_a_project_and_a_kind() {
        let mut attempt = Attempt::default();
        let none = Form::default();
        assert_eq!(
            attempt.request(&none, || Some(key(1)), T0),
            Err(FormError::NoProject)
        );
        let no_kind = Form {
            kind: None,
            ..form("web", "")
        };
        assert_eq!(
            attempt.request(&no_kind, || Some(key(1)), T0),
            Err(FormError::NoKind)
        );
        let bad = form("web", "hi\u{202E}there");
        assert!(matches!(
            attempt.request(&bad, || Some(key(1)), T0),
            Err(FormError::Prompt(_))
        ));
    }

    #[test]
    fn a_blank_prompt_is_no_prompt_and_text_is_trimmed() {
        let mut attempt = Attempt::default();
        let blank = attempt
            .request(&form("web", "  \n"), || Some(key(1)), T0)
            .unwrap();
        assert_eq!(blank.prompt, None);
        attempt.settle();
        let typed = attempt
            .request(&form("web", "  fix it \n"), || Some(key(2)), T0)
            .unwrap();
        assert_eq!(typed.prompt.map(String::from), Some("fix it".to_owned()));
    }

    #[test]
    fn sending_the_same_form_again_repeats_the_request() {
        let mut attempt = Attempt::default();
        let first = attempt
            .request(&form("web", "go"), || Some(key(1)), T0)
            .unwrap();
        // No answer: the retry is byte for byte the same, key and time.
        let retry = attempt
            .request(&form("web", "go"), || panic!("no new key for a retry"), T1)
            .unwrap();
        assert_eq!(retry, first);
        // An edit is a new request.
        let edited = attempt
            .request(&form("web", "go now"), || Some(key(2)), T1)
            .unwrap();
        assert_ne!(edited.idempotency_key, first.idempotency_key);
        assert_eq!(edited.created_at, T1);
        // Once the bridge decided, the same form is a new request too.
        attempt.settle();
        let again = attempt
            .request(&form("web", "go now"), || Some(key(3)), T1)
            .unwrap();
        assert_ne!(again.idempotency_key, edited.idempotency_key);
    }

    #[test]
    fn spawned_opens_the_agent_with_any_prompt_problem_as_a_note() {
        let spawned = |prompt_error: Option<&str>| {
            Ok(SpawnResult::Spawned {
                agent_id: "w2:p1".parse().unwrap(),
                replayed: false,
                prompt_error: prompt_error.map(str::to_owned),
            })
        };
        assert_eq!(
            next(spawned(None)),
            Next::Open(Opened {
                agent: "w2:p1".parse().unwrap(),
                note: None,
                draft: None,
                attachments: Vec::new(),
            })
        );
        let Next::Open(Opened {
            note: Some(note), ..
        }) = next(spawned(Some("it asked first")))
        else {
            panic!("opens");
        };
        assert!(note.contains("it asked first"), "{note}");
    }

    #[test]
    fn refusals_retry_only_when_transient() {
        let refused = |reason, message: &str| {
            next(Ok(SpawnResult::Refused {
                reason,
                message: message.to_owned(),
            }))
        };
        assert_eq!(
            refused(SpawnRefusal::RateLimited, "slow down"),
            Next::Retry("slow down".to_owned())
        );
        let unknown = refused(SpawnRefusal::UnknownProject, "");
        assert!(unknown.is_final());
        assert_eq!(
            unknown,
            Next::Show("The bridge refused to start the agent.".to_owned())
        );
    }

    #[test]
    fn timeouts_in_front_of_the_bridge_keep_the_key() {
        for status in [408, 504] {
            let next = next(Err(ApiError::Status { status }));
            assert!(matches!(next, Next::Retry(_)), "{status}: {next:?}");
        }
        assert!(next(Err(ApiError::Status { status: 404 })).is_final());
    }

    #[test]
    fn a_reopened_sheet_shows_the_undecided_request() {
        let mut attempt = Attempt::default();
        assert_eq!(attempt.pending_form(), None);
        let sent = attempt
            .request(&form("web", " go "), || Some(key(1)), T0)
            .unwrap();
        let shown = attempt.pending_form().expect("undecided");
        assert_eq!(shown, form("web", "go"));
        // Sending what it shows repeats the request, key and all.
        let again = attempt
            .request(&shown, || panic!("no new key"), T1)
            .unwrap();
        assert_eq!(again, sent);
        attempt.settle();
        assert_eq!(attempt.pending_form(), None);
    }

    #[test]
    fn an_overlong_prompt_says_the_limit_is_in_bytes() {
        let mut attempt = Attempt::default();
        // Under 16,000 characters, over 16 KiB of UTF-8.
        let long = "é".repeat(9_000);
        let err = attempt
            .request(&form("web", &long), || Some(key(1)), T0)
            .unwrap_err();
        assert_eq!(err, FormError::TooLong);
        assert!(err.to_string().contains("16 KiB"), "{err}");
    }

    #[test]
    fn no_answer_retries_and_other_errors_are_final() {
        let offline = next(Err(ApiError::Transport("offline".into())));
        assert!(matches!(offline, Next::Retry(_)));
        assert!(!offline.is_final());
        assert!(matches!(
            next(Err(ApiError::Status { status: 503 })),
            Next::Retry(_)
        ));
        assert!(next(Err(ApiError::Unauthorized)).is_final());
        assert!(next(Ok(SpawnResult::Unknown)).is_final());
        let failed = next(Ok(SpawnResult::Failed {
            message: "herdr: timed out".into(),
        }));
        assert_eq!(failed, Next::Show("herdr: timed out".to_owned()));
    }
}
