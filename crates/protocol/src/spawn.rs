//! Starting a new agent from the phone: `GET /v1/projects` (what may be
//! started), `POST /v1/agents` (start one) and `POST /v1/projects` (make
//! a new, empty project to start in, when the bridge allows it).
//!
//! The phone never names a path, a command or a flag. It picks a project
//! by [`ProjectName`] from the bridge's allowlist (`[spawn] projects` in the
//! bridge config, plus every git repository directly under
//! `[spawn] projects_root`) and a [`SpawnKind`]; the bridge maps both to
//! fixed herdr arguments from its config. Wire shape of the request
//! (inbound, strict):
//!
//! ```json
//! {
//!   "idempotencyKey": "9ca09978-ef89-46fd-9a85-118b84bee7b4",
//!   "project": "passporter",
//!   "kind": "claude",
//!   "name": "Flaky stream test",
//!   "prompt": "Fix the flaky stream test",
//!   "createdAt": 1762500000000
//! }
//! ```
//!
//! # Outbox contract
//!
//! As for actions ([`crate::result`]): no response means retry the same
//! key (the bridge dedupes, so a retry never starts a second agent); any
//! 2xx is final for the key; a refusal that
//! [`is_transient`](SpawnRefusal::is_transient) may be retried with the
//! same key, any other is final.

use serde::{Deserialize, Serialize};

use crate::attachment::Attachments;
use crate::error::ValidationError;
use crate::ids::{AgentId, IdempotencyKey};
use crate::macros::validated_string;
use crate::text::{PromptText, is_blank_char, is_disallowed};
use crate::time::Timestamp;

/// Longest [`ProjectName`], in bytes. Short enough that the bridge can
/// build a herdr agent name (at most 32 characters) from it.
pub const MAX_PROJECT_NAME_LEN: usize = 20;

fn check_project_name(value: &str) -> Result<(), ValidationError> {
    const FIELD: &str = "project";
    if value.is_empty() {
        return Err(ValidationError::Empty { field: FIELD });
    }
    if value.len() > MAX_PROJECT_NAME_LEN {
        return Err(ValidationError::TooLong {
            field: FIELD,
            max: MAX_PROJECT_NAME_LEN,
            actual: value.len(),
        });
    }
    let mut bytes = value.bytes();
    let first_ok = bytes.next().is_some_and(|b| b.is_ascii_lowercase());
    let rest_ok = bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if first_ok && rest_ok {
        Ok(())
    } else {
        Err(ValidationError::InvalidCharacter { field: FIELD })
    }
}

validated_string!(
    /// The name of a project in the bridge's spawn allowlist, e.g.
    /// `passporter`: a lowercase ASCII letter, then lowercase letters,
    /// digits and `-`, at most [`MAX_PROJECT_NAME_LEN`] bytes. Only the name
    /// crosses the wire; its path stays in the bridge config.
    ProjectName,
    check_project_name
);

/// Longest [`SessionName`], in characters.
pub const MAX_SESSION_NAME_CHARS: usize = 40;

/// What the user calls a new agent's session, e.g. `Fix login bug`: the
/// label of its herdr tab, and so its title on the phone. Trimmed; then
/// 1 to [`MAX_SESSION_NAME_CHARS`] characters on one line, with no
/// control or hidden characters (the [`PromptText`] rules, see
/// [`crate::text`]). Untrusted text: herdr and the phone only display it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionName(String);

impl SessionName {
    /// Trims `value` and validates what is left; the rules are in the
    /// type's docs.
    ///
    /// # Errors
    /// [`ValidationError::Empty`] for blank text,
    /// [`ValidationError::TooLong`] (in characters) over the limit and
    /// [`ValidationError::ControlCharacter`] for a control or hidden
    /// character.
    pub fn new(value: &str) -> Result<Self, ValidationError> {
        const FIELD: &str = "name";
        let value = value.trim();
        if value.chars().all(is_blank_char) {
            return Err(ValidationError::Empty { field: FIELD });
        }
        let chars = value.chars().count();
        if chars > MAX_SESSION_NAME_CHARS {
            return Err(ValidationError::TooLong {
                field: FIELD,
                max: MAX_SESSION_NAME_CHARS,
                actual: chars,
            });
        }
        if value.chars().any(|c| is_disallowed(c, false)) {
            return Err(ValidationError::ControlCharacter { field: FIELD });
        }
        Ok(Self(value.to_owned()))
    }

    /// The validated, trimmed name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SessionName {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl From<SessionName> for String {
    fn from(value: SessionName) -> Self {
        value.0
    }
}

impl core::fmt::Display for SessionName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which agent to start (herdr `agent start --kind`). A closed set: the
/// bridge refuses anything else, and may allow fewer (`[spawn] kinds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnKind {
    /// Claude Code, in its normal permission mode.
    Claude,
    /// The Codex CLI.
    Codex,
}

impl SpawnKind {
    /// Every kind the protocol knows, in display order.
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    /// herdr's name for the kind (`agent start --kind <name>`), which is
    /// also its wire name. Always equal to
    /// [`AgentKind::from(kind).herdr_name()`](crate::agent::AgentKind::herdr_name).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The kind as people say it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
        }
    }
}

/// What a new project starts with ([`CreateProjectRequest::template`]).
/// A closed set with fixed scaffolding on the bridge: the phone picks one,
/// never a command. Every template leaves a git repository.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectTemplate {
    /// An empty repository (`git init`).
    #[default]
    Empty,
    /// A Rust binary crate (`cargo init`), its toolchain pinned to stable.
    Rust,
    /// A Python project managed by uv (`uv init`).
    Python,
}

impl ProjectTemplate {
    /// The templates that need a tool on the bridge, in display order
    /// ([`Self::Empty`] needs only git, so is always there).
    pub const SCAFFOLDED: [Self; 2] = [Self::Rust, Self::Python];

    /// The template's wire name, as serde writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Rust => "rust",
            Self::Python => "python",
        }
    }

    /// The template as people say it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Empty => "Empty",
            Self::Rust => "Rust",
            Self::Python => "Python",
        }
    }

    /// Whether this is [`Self::Empty`] (left off the wire).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

/// The body of `POST /v1/agents`. Inbound: strict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpawnRequest {
    /// Generated on the device when the user taps Start; a retry reuses it.
    pub idempotency_key: IdempotencyKey,
    /// The project to start in, from [`SpawnOptions::projects`].
    pub project: ProjectName,
    /// The agent to start.
    pub kind: SpawnKind,
    /// What to call the session: its tab's label, and its title on the
    /// phone. Without one, the tab is labelled with the project's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<SessionName>,
    /// The first prompt, sent once the agent is ready for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptText>,
    /// Images and files uploaded by the same device
    /// (`POST /v1/attachments`) to send with the first prompt, which they
    /// need: without one the request is [`SpawnRefusal::InvalidRequest`].
    #[serde(default, skip_serializing_if = "Attachments::is_empty")]
    pub attachments: Attachments,
    /// When the user tapped Start (device clock).
    pub created_at: Timestamp,
}

/// The response of `GET /v1/projects`: what this device may start.
/// Outbound: tolerant (names and kinds this app cannot parse are skipped).
///
/// Parsed through a flat list of strings rather than the generic
/// [`Lenient`](crate::Lenient) wrapper: the same tolerance, at a fraction
/// of the WASM size (the app's budget).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "SpawnOptionsWire")]
pub struct SpawnOptions {
    /// The allowlisted projects (the configured ones and the repositories
    /// found under the projects root): main projects, then the worktrees
    /// of listed ones, each part most recently worked on first (an app that
    /// predates [`Self::worktrees`] shows them flat, in this order).
    /// Empty when the bridge has no `[spawn]` table: starting agents is off.
    pub projects: Vec<ProjectName>,
    /// Which of [`Self::projects`] are linked git worktrees of another:
    /// one list per main project that has any, its own name and then its
    /// worktrees', most recently worked on first (`["web", "web-fix"]`).
    /// Empty from a bridge that predates it.
    ///
    /// Plain lists rather than a map or a struct each: they parse with
    /// next to no code of their own (the app's WASM size budget).
    #[serde(default)]
    pub worktrees: Vec<Vec<ProjectName>>,
    /// The kinds the bridge allows, in display order.
    pub kinds: Vec<SpawnKind>,
    /// Whether this device may make a new project (`POST /v1/projects`).
    /// False from a bridge that predates it.
    #[serde(default)]
    pub can_create: bool,
    /// The [`ProjectTemplate`]s a new project may start from besides
    /// [`ProjectTemplate::Empty`], in display order: those whose tool the
    /// bridge has. Empty when it may not make projects, or predates them.
    #[serde(default)]
    pub templates: Vec<ProjectTemplate>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpawnOptionsWire {
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    worktrees: Vec<Vec<String>>,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    can_create: bool,
    #[serde(default)]
    templates: Vec<String>,
}

/// The project names among `names`, skipping any this app cannot parse.
fn project_names(names: Vec<String>) -> Vec<ProjectName> {
    names
        .into_iter()
        .filter_map(|name| ProjectName::new(name).ok())
        .collect()
}

impl From<SpawnOptionsWire> for SpawnOptions {
    fn from(wire: SpawnOptionsWire) -> Self {
        Self {
            projects: project_names(wire.projects),
            worktrees: wire
                .worktrees
                .into_iter()
                // Without a readable main project, the rest belong to none.
                .filter(|group| {
                    group
                        .first()
                        .is_some_and(|main| ProjectName::new(main.as_str()).is_ok())
                })
                .map(project_names)
                .collect(),
            kinds: wire
                .kinds
                .iter()
                .filter_map(|kind| SpawnKind::ALL.into_iter().find(|k| k.as_str() == kind))
                .collect(),
            can_create: wire.can_create,
            templates: wire
                .templates
                .iter()
                .filter_map(|name| {
                    ProjectTemplate::SCAFFOLDED
                        .into_iter()
                        .find(|t| t.as_str() == name)
                })
                .collect(),
        }
    }
}

/// The body of `POST /v1/projects`: make a new project (a folder under the
/// bridge's projects root, a git repository, scaffolded from a
/// [`ProjectTemplate`]) that agents may then start in. Inbound: strict.
/// Only the name and the template cross the wire; the bridge picks the
/// folder and the commands.
///
/// ```json
/// { "name": "garden-planner", "template": "rust" }
/// ```
///
/// Not idempotent by key: a retry after a lost answer is refused as
/// [`SpawnRefusal::ProjectExists`], and the project is listed by then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateProjectRequest {
    /// The new project's name, which is also its folder's.
    pub name: ProjectName,
    /// What it starts with; [`ProjectTemplate::Empty`] when left out.
    #[serde(default, skip_serializing_if = "ProjectTemplate::is_empty")]
    pub template: ProjectTemplate,
}

/// What happened to a [`CreateProjectRequest`], tagged by `"status"`.
/// Outbound: tolerant, like [`SpawnResult`] (and parsed through the same
/// flat struct, for the WASM size budget).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    from = "SpawnResultWire"
)]
pub enum CreateProjectResult {
    /// The project exists now, and agents may start in it.
    Created {
        /// Its name, as [`SpawnOptions::projects`] will list it.
        project: ProjectName,
    },
    /// The bridge refused. Nothing was made.
    Refused {
        /// Machine-readable reason.
        reason: SpawnRefusal,
        /// Human-readable text. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// Making the folder or the repository failed.
    Failed {
        /// Human-readable error. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// A status this app predates; treat as failed.
    #[serde(other)]
    Unknown,
}

/// What happened to a [`SpawnRequest`], tagged by `"status"`. Outbound:
/// tolerant: a status this app predates, or a `spawned` whose agent id it
/// cannot parse, is [`SpawnResult::Unknown`]; a missing reason is
/// [`SpawnRefusal::Other`].
///
/// Parsed through a flat struct rather than serde's internally tagged
/// enum: the same wire shape, at a fraction of the WASM size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    from = "SpawnResultWire"
)]
pub enum SpawnResult {
    /// The agent is running; open it.
    Spawned {
        /// The new agent.
        agent_id: AgentId,
        /// True when this is the stored result of an earlier identical
        /// request: nothing was started this time.
        #[serde(default)]
        replayed: bool,
        /// Set when a first prompt was given but not sent (the agent asked
        /// something first, or was not ready in time): why, for the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_error: Option<String>,
    },
    /// The bridge refused. Nothing was started.
    Refused {
        /// Machine-readable reason.
        reason: SpawnRefusal,
        /// Human-readable text. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// herdr failed. Final for this key: whether a tab or agent was left
    /// behind is uncertain, so look in herdr before trying again.
    Failed {
        /// Human-readable error. Empty if a bridge omits it.
        #[serde(default)]
        message: String,
    },
    /// A status this app predates; treat as failed.
    #[serde(other)]
    Unknown,
}

/// The flat wire shape of [`SpawnResult`] and [`CreateProjectResult`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpawnResultWire {
    status: String,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    replayed: bool,
    #[serde(default)]
    prompt_error: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl From<SpawnResultWire> for SpawnResult {
    fn from(wire: SpawnResultWire) -> Self {
        let message = wire.message.unwrap_or_default();
        match wire.status.as_str() {
            "spawned" => match wire.agent_id.and_then(|id| id.parse().ok()) {
                Some(agent_id) => Self::Spawned {
                    agent_id,
                    replayed: wire.replayed,
                    prompt_error: wire.prompt_error,
                },
                None => Self::Unknown,
            },
            "refused" => Self::Refused {
                reason: wire
                    .reason
                    .as_deref()
                    .map_or(SpawnRefusal::Other, SpawnRefusal::from_wire),
                message,
            },
            "failed" => Self::Failed { message },
            _ => Self::Unknown,
        }
    }
}

impl From<SpawnResultWire> for CreateProjectResult {
    fn from(wire: SpawnResultWire) -> Self {
        let message = wire.message.unwrap_or_default();
        match wire.status.as_str() {
            "created" => match wire.project.and_then(|name| ProjectName::new(name).ok()) {
                Some(project) => Self::Created { project },
                None => Self::Unknown,
            },
            "refused" => Self::Refused {
                reason: wire
                    .reason
                    .as_deref()
                    .map_or(SpawnRefusal::Other, SpawnRefusal::from_wire),
                message,
            },
            "failed" => Self::Failed { message },
            _ => Self::Unknown,
        }
    }
}

/// Why a spawn or a resume ([`ResumeRequest`](crate::ResumeRequest)) was
/// [`SpawnResult::Refused`], or a new project
/// [`CreateProjectResult::Refused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnRefusal {
    /// The bridge has no `[spawn]` table (starting agents is off), or, for
    /// a new project, does not allow making them.
    Disabled,
    /// The project is not in the allowlist. Permanent.
    UnknownProject,
    /// The bridge does not allow this kind. Permanent.
    UnknownKind,
    /// The first prompt needs step-up (starts with `!`, `/` or `#`).
    /// Transient: retry the same key after step-up.
    StepUpRequired,
    /// Per-device rate limit hit. Transient: retry the same key later.
    RateLimited,
    /// The idempotency key was already used for a different request.
    IdempotencyConflict,
    /// The body failed validation. Permanent.
    InvalidRequest,
    /// A new project's name is taken: a project or folder by that name
    /// exists already. Permanent.
    ProjectExists,
    /// A resume named a session the bridge has not indexed, or whose
    /// transcript it may not read. Permanent.
    UnknownSession,
    /// A resume named a session a running agent already has. Permanent:
    /// open that agent instead.
    SessionLive,
    /// A resume named a session that ran outside the allowlisted projects,
    /// and the bridge does not resume those. Permanent.
    OutsideProjects,
    /// An attachment is not this device's, or no longer stored. Permanent:
    /// attach it again.
    UnknownAttachment,
    /// A reason this app predates. Treated as permanent.
    #[serde(other)]
    Other,
}

impl SpawnRefusal {
    /// Every known reason.
    pub const ALL: [Self; 12] = [
        Self::Disabled,
        Self::UnknownProject,
        Self::UnknownKind,
        Self::StepUpRequired,
        Self::RateLimited,
        Self::IdempotencyConflict,
        Self::InvalidRequest,
        Self::ProjectExists,
        Self::UnknownSession,
        Self::SessionLive,
        Self::OutsideProjects,
        Self::UnknownAttachment,
    ];

    /// The reason's wire name, as serde writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::UnknownProject => "unknown_project",
            Self::UnknownKind => "unknown_kind",
            Self::StepUpRequired => "step_up_required",
            Self::RateLimited => "rate_limited",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::InvalidRequest => "invalid_request",
            Self::ProjectExists => "project_exists",
            Self::UnknownSession => "unknown_session",
            Self::SessionLive => "session_live",
            Self::OutsideProjects => "outside_projects",
            Self::UnknownAttachment => "unknown_attachment",
            Self::Other => "other",
        }
    }

    /// A wire name back to its reason, [`Self::Other`] for one this app
    /// predates. [`SpawnResult`] parses reasons with this rather than
    /// serde's enum visitor (the WASM size budget).
    #[must_use]
    pub fn from_wire(name: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == name)
            .unwrap_or(Self::Other)
    }

    /// Whether the same idempotency key may be retried: the bridge does not
    /// record transient refusals against the key.
    #[must_use]
    pub const fn is_transient(self) -> bool {
        matches!(self, Self::StepUpRequired | Self::RateLimited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "9ca09978-ef89-46fd-9a85-118b84bee7b4";

    fn request(extra: &str) -> Result<SpawnRequest, serde_json::Error> {
        serde_json::from_str(&format!(
            r#"{{"idempotencyKey":"{KEY}","project":"passporter","kind":"claude",
                "createdAt":1762500000000{extra}}}"#
        ))
    }

    #[test]
    fn spawn_names_match_agent_kind_herdr_names() {
        use crate::agent::AgentKind;
        for kind in SpawnKind::ALL {
            assert_eq!(AgentKind::from(kind).herdr_name(), Some(kind.as_str()));
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
    }

    #[test]
    fn project_names_are_short_lowercase_slugs() {
        for ok in ["p", "passporter", "web-2", "a2345678901234567890"] {
            assert!(ProjectName::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "2fast",
            "-x",
            "Passporter",
            "../etc",
            "a b",
            "a_b",
            "a/b",
            "a23456789012345678901",
        ] {
            assert!(ProjectName::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn requests_are_strict() {
        let parsed = request(r#","prompt":"go""#).unwrap();
        assert_eq!(parsed.kind, SpawnKind::Claude);
        assert_eq!(parsed.prompt.map(String::from), Some("go".into()));
        assert!(request("").unwrap().prompt.is_none());
        // No paths, flags or other kinds from the client.
        assert!(request(r#","path":"/etc""#).is_err());
        assert!(request(r#","args":["--dangerously-skip-permissions"]"#).is_err());
        let pi = format!(
            r#"{{"idempotencyKey":"{KEY}","project":"passporter","kind":"pi","createdAt":0}}"#
        );
        assert!(serde_json::from_str::<SpawnRequest>(&pi).is_err());
        let path = format!(
            r#"{{"idempotencyKey":"{KEY}","project":"/home","kind":"claude","createdAt":0}}"#
        );
        assert!(serde_json::from_str::<SpawnRequest>(&path).is_err());
        // A blank prompt is no prompt, not an empty one.
        assert!(request(r#","prompt":"  ""#).is_err());
    }

    #[test]
    fn session_names_are_trimmed_short_single_lines() {
        let parsed = request(r#","name":"  Fix login bug ""#).unwrap();
        assert_eq!(
            parsed.name.as_ref().map(SessionName::as_str),
            Some("Fix login bug")
        );
        assert!(request("").unwrap().name.is_none(), "optional");
        let wire = serde_json::to_value(&parsed).unwrap();
        assert_eq!(wire["name"], "Fix login bug");
        let unnamed = serde_json::to_value(request("").unwrap()).unwrap();
        assert!(unnamed.get("name").is_none(), "left off the wire");
        let longest = "é".repeat(MAX_SESSION_NAME_CHARS);
        assert!(SessionName::new(&longest).is_ok(), "counted in characters");
        assert!(SessionName::new("Löse 🐛 #12").is_ok());
        for bad in [
            "",
            "   ",
            "\u{200B}",
            "two\nlines",
            "tab\there",
            "\u{1b}[31mred",
            "rtl\u{202E}gnp.exe",
            "bell\u{7}",
        ] {
            assert!(SessionName::new(bad).is_err(), "{bad:?}");
        }
        assert!(matches!(
            SessionName::new(&"n".repeat(MAX_SESSION_NAME_CHARS + 1)),
            Err(ValidationError::TooLong { actual: 41, .. })
        ));
        assert!(request(r#","name":"  ""#).is_err());
        assert!(request(r#","name":"a\u001b[2J""#).is_err());
        assert!(request(r#","name":42"#).is_err());
    }

    #[test]
    fn options_skip_what_this_app_cannot_parse() {
        let options: SpawnOptions =
            serde_json::from_str(r#"{"projects":["web","Bad Name"],"kinds":["codex","pi"]}"#)
                .unwrap();
        assert_eq!(options.projects, [ProjectName::new("web").unwrap()]);
        assert_eq!(options.kinds, [SpawnKind::Codex]);
        assert!(!options.can_create, "off unless the bridge says so");
        assert_eq!(options.templates, []);
        assert!(options.worktrees.is_empty(), "an older bridge");
        let grouped: SpawnOptions = serde_json::from_str(
            r#"{"projects":["web","web-fix"],
                "worktrees":[["web","Bad Name","web-fix"],["/srv","x"],[]]}"#,
        )
        .unwrap();
        let web = |name| ProjectName::new(name).unwrap();
        assert_eq!(grouped.worktrees, [vec![web("web"), web("web-fix")]],);
        let templated: SpawnOptions = serde_json::from_str(
            r#"{"projects":[],"kinds":[],"canCreate":true,"templates":["python","cobol","empty"]}"#,
        )
        .unwrap();
        assert_eq!(
            templated.templates,
            [ProjectTemplate::Python],
            "only the scaffolded ones"
        );
        let creating: SpawnOptions =
            serde_json::from_str(r#"{"projects":[],"kinds":["claude"],"canCreate":true}"#).unwrap();
        assert!(creating.can_create);
        assert_eq!(
            serde_json::to_value(&creating).unwrap()["canCreate"],
            true,
            "the bridge writes what the app reads"
        );
        assert_eq!(
            serde_json::from_str::<SpawnOptions>("{}").unwrap(),
            SpawnOptions::default()
        );
    }

    #[test]
    fn results_are_tolerant() {
        assert_eq!(
            serde_json::from_str::<SpawnResult>(r#"{"status":"queued"}"#).unwrap(),
            SpawnResult::Unknown
        );
        assert_eq!(
            serde_json::from_str::<SpawnResult>(r#"{"status":"refused","reason":"moon"}"#).unwrap(),
            SpawnResult::Refused {
                reason: SpawnRefusal::Other,
                message: String::new()
            }
        );
        let spawned: SpawnResult =
            serde_json::from_str(r#"{"status":"spawned","agentId":"w3:p4"}"#).unwrap();
        assert_eq!(
            spawned,
            SpawnResult::Spawned {
                agent_id: "w3:p4".parse().unwrap(),
                replayed: false,
                prompt_error: None
            }
        );
    }

    #[test]
    fn unparseable_agent_ids_and_missing_reasons_stay_readable() {
        assert_eq!(
            serde_json::from_str::<SpawnResult>(r#"{"status":"spawned","agentId":"w1/p1"}"#)
                .unwrap(),
            SpawnResult::Unknown
        );
        assert_eq!(
            serde_json::from_str::<SpawnResult>(r#"{"status":"refused"}"#).unwrap(),
            SpawnResult::Refused {
                reason: SpawnRefusal::Other,
                message: String::new()
            }
        );
        assert!(serde_json::from_str::<SpawnResult>(r#"{"agentId":"w1:p1"}"#).is_err());
    }

    #[test]
    fn create_requests_are_strict() {
        let parsed: CreateProjectRequest =
            serde_json::from_str(r#"{"name":"garden-planner"}"#).unwrap();
        assert_eq!(parsed.name.as_str(), "garden-planner");
        assert_eq!(parsed.template, ProjectTemplate::Empty, "an older phone");
        let rust: CreateProjectRequest =
            serde_json::from_str(r#"{"name":"g","template":"rust"}"#).unwrap();
        assert_eq!(rust.template, ProjectTemplate::Rust);
        for bad in [
            r#"{"name":"g","template":"cobol"}"#,
            r#"{"name":"g","template":"rust","command":"rm"}"#,
            r#"{"name":"../etc"}"#,
            r#"{"name":"/home/me"}"#,
            r#"{"name":"Garden"}"#,
            r#"{"name":"a","path":"/tmp"}"#,
            "{}",
        ] {
            assert!(
                serde_json::from_str::<CreateProjectRequest>(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn create_results_are_tolerant_and_round_trip() {
        let created = CreateProjectResult::Created {
            project: ProjectName::new("web").unwrap(),
        };
        let wire = serde_json::to_string(&created).unwrap();
        assert_eq!(wire, r#"{"status":"created","project":"web"}"#);
        assert_eq!(
            serde_json::from_str::<CreateProjectResult>(&wire).unwrap(),
            created
        );
        let refused = CreateProjectResult::Refused {
            reason: SpawnRefusal::ProjectExists,
            message: "taken".into(),
        };
        let wire = serde_json::to_string(&refused).unwrap();
        assert_eq!(
            serde_json::from_str::<CreateProjectResult>(&wire).unwrap(),
            refused
        );
        for unknown in [
            r#"{"status":"queued"}"#,
            r#"{"status":"created","project":"Bad Name"}"#,
            r#"{"status":"created"}"#,
        ] {
            assert_eq!(
                serde_json::from_str::<CreateProjectResult>(unknown).unwrap(),
                CreateProjectResult::Unknown,
                "{unknown}"
            );
        }
    }

    #[test]
    fn template_wire_names_match_serde() {
        for template in [ProjectTemplate::Empty]
            .into_iter()
            .chain(ProjectTemplate::SCAFFOLDED)
        {
            assert_eq!(serde_json::to_value(template).unwrap(), template.as_str());
        }
        let empty = CreateProjectRequest {
            name: ProjectName::new("g").unwrap(),
            template: ProjectTemplate::Empty,
        };
        assert_eq!(serde_json::to_string(&empty).unwrap(), r#"{"name":"g"}"#);
    }

    #[test]
    fn wire_names_match_serde() {
        for reason in SpawnRefusal::ALL.into_iter().chain([SpawnRefusal::Other]) {
            let serde = serde_json::to_value(reason).unwrap();
            assert_eq!(serde, reason.as_str(), "{reason:?}");
            assert_eq!(SpawnRefusal::from_wire(reason.as_str()), reason);
        }
        assert_eq!(SpawnRefusal::from_wire("moon"), SpawnRefusal::Other);
        for (name, reason) in [
            ("unknown_session", SpawnRefusal::UnknownSession),
            ("session_live", SpawnRefusal::SessionLive),
            ("outside_projects", SpawnRefusal::OutsideProjects),
        ] {
            assert_eq!(SpawnRefusal::from_wire(name), reason);
        }
    }

    #[test]
    fn transient_refusals() {
        assert!(SpawnRefusal::RateLimited.is_transient());
        assert!(SpawnRefusal::StepUpRequired.is_transient());
        for permanent in [
            SpawnRefusal::Disabled,
            SpawnRefusal::UnknownProject,
            SpawnRefusal::UnknownKind,
            SpawnRefusal::IdempotencyConflict,
            SpawnRefusal::InvalidRequest,
            SpawnRefusal::ProjectExists,
            SpawnRefusal::UnknownSession,
            SpawnRefusal::SessionLive,
            SpawnRefusal::OutsideProjects,
            SpawnRefusal::Other,
        ] {
            assert!(!permanent.is_transient(), "{permanent:?}");
        }
    }
}
