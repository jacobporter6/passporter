//! The audit lines of a spawn (and of a new project, [`ProjectEntry`]),
//! in the action audit log (design §8): an
//! `execute` line written and synced **before** herdr is asked for
//! anything, and a `result` line once the request is decided. The first
//! prompt is truncated like an action's, and the session name (short, like
//! the prompt user text) is logged as given; project paths and herdr arguments
//! come from the config and are not repeated. A resume's line names the
//! session it starts again.

use protocol::{
    CreateProjectResult, ProjectName, ProjectTemplate, ResumeRequest, SpawnRequest, SpawnResult,
    Timestamp,
};
use serde::Serialize;

use crate::actions::audit::{AuditAttachment, Phase, excerpt};
use crate::attachments::Attached;

/// One audit line for a spawn.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpawnEntry<'a> {
    at: Timestamp,
    phase: Phase,
    device: &'a str,
    /// Always `"spawn"`: tells these lines from actions'.
    kind: &'static str,
    idempotency_key: &'a str,
    project: &'a str,
    agent_kind: &'static str,
    created_at: Timestamp,
    /// The session's name (its tab's label), if one was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    /// Excerpt of the first prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    /// The attachments the first prompt carries, for `execute` lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<AuditAttachment>,
    /// The past session started again, for a resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume: Option<&'a str>,
    /// The new agent, for `result` lines of a spawn that started one.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    /// The result's status (and refusal reason), for `result` lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
}

impl<'a> SpawnEntry<'a> {
    /// A line for `request` by `device`; `result` only for [`Phase::Result`].
    pub(crate) fn new(
        phase: Phase,
        device: &'a str,
        request: &'a SpawnRequest,
        result: Option<&SpawnResult>,
    ) -> Self {
        Self {
            at: crate::registry::now(),
            phase,
            device,
            kind: "spawn",
            idempotency_key: request.idempotency_key.as_str(),
            project: request.project.as_str(),
            agent_kind: request.kind.as_str(),
            created_at: request.created_at,
            name: request.name.as_ref().map(protocol::SessionName::as_str),
            prompt: request.prompt.as_ref().map(|p| excerpt(p.as_str())),
            attachments: Vec::new(),
            resume: None,
            agent_id: spawned(result),
            outcome: result.map(outcome),
        }
    }

    /// A line for resuming `request`'s session in `project` (its display
    /// name, never a path) by `device`; `result` only for
    /// [`Phase::Result`].
    pub(crate) fn resumed(
        phase: Phase,
        device: &'a str,
        request: &'a ResumeRequest,
        project: &'a str,
        result: Option<&SpawnResult>,
    ) -> Self {
        Self {
            at: crate::registry::now(),
            phase,
            device,
            kind: "spawn",
            idempotency_key: request.idempotency_key.as_str(),
            project,
            agent_kind: request.session.kind.as_str(),
            created_at: request.created_at,
            name: None,
            prompt: None,
            attachments: Vec::new(),
            resume: Some(request.session.id.as_str()),
            agent_id: spawned(result),
            outcome: result.map(outcome),
        }
    }

    /// The line, listing the attachments the first prompt carries.
    pub(crate) fn attached(mut self, attached: &[Attached]) -> Self {
        self.attachments = attached.iter().map(AuditAttachment::from).collect();
        self
    }
}

/// The agent a result started, if any.
fn spawned(result: Option<&SpawnResult>) -> Option<String> {
    match result {
        Some(SpawnResult::Spawned { agent_id, .. }) => Some(agent_id.to_string()),
        _ => None,
    }
}

/// One audit line for a new project (`POST /v1/projects`): an `execute`
/// line before the folder is made, and a `result` line once it is (or is
/// not). The folder is the projects root plus the name, so the line names
/// only the project.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectEntry<'a> {
    at: Timestamp,
    phase: Phase,
    device: &'a str,
    /// Always `"project_create"`: tells these lines from spawns'.
    kind: &'static str,
    project: &'a str,
    /// What it was made from ([`ProjectTemplate::as_str`]).
    template: &'static str,
    /// The result's status (and refusal reason), for `result` lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
}

impl<'a> ProjectEntry<'a> {
    /// A line for making `project` from `template`, by `device`; `result`
    /// only for [`Phase::Result`].
    pub(crate) fn new(
        phase: Phase,
        device: &'a str,
        project: &'a ProjectName,
        template: ProjectTemplate,
        result: Option<&CreateProjectResult>,
    ) -> Self {
        Self {
            at: crate::registry::now(),
            phase,
            device,
            kind: "project_create",
            project: project.as_str(),
            template: template.as_str(),
            outcome: result.map(|result| match result {
                CreateProjectResult::Created { .. } => "created".to_owned(),
                CreateProjectResult::Refused { reason, .. } => {
                    format!("refused: {}", reason.as_str())
                }
                CreateProjectResult::Failed { .. } => "failed".to_owned(),
                CreateProjectResult::Unknown => "unknown".to_owned(),
            }),
        }
    }
}

fn outcome(result: &SpawnResult) -> String {
    match result {
        SpawnResult::Spawned {
            replayed,
            prompt_error,
            ..
        } => match (replayed, prompt_error) {
            (true, _) => "spawned (replayed)".to_owned(),
            (false, None) => "spawned".to_owned(),
            (false, Some(_)) => "spawned (prompt not sent)".to_owned(),
        },
        SpawnResult::Refused { reason, .. } => format!("refused: {}", reason.as_str()),
        SpawnResult::Failed { .. } => "failed".to_owned(),
        SpawnResult::Unknown => "unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use protocol::SpawnRefusal;

    use super::*;

    fn request() -> SpawnRequest {
        serde_json::from_value(serde_json::json!({
            "idempotencyKey": "00000000-0000-4000-8000-000000000001",
            "project": "web",
            "kind": "codex",
            "name": "Login bug",
            "prompt": "y".repeat(300),
            "createdAt": 5,
        }))
        .expect("valid request")
    }

    #[test]
    fn lines_name_the_project_and_kind_and_cut_the_prompt() {
        let request = request();
        let line = serde_json::to_value(SpawnEntry::new(Phase::Execute, "dev", &request, None))
            .expect("json");
        assert_eq!(line["phase"], "execute");
        assert_eq!(line["kind"], "spawn");
        assert_eq!(line["project"], "web");
        assert_eq!(line["agentKind"], "codex");
        assert_eq!(line["createdAt"], 5);
        assert_eq!(line["name"], "Login bug");
        let prompt = line["prompt"].as_str().expect("prompt");
        assert!(prompt.chars().count() < 300 && prompt.ends_with('…'));
        assert!(line.get("outcome").is_none());

        let spawned = SpawnResult::Spawned {
            agent_id: "w2:p3".parse().expect("id"),
            replayed: false,
            prompt_error: Some("busy".into()),
        };
        let line = serde_json::to_value(SpawnEntry::new(
            Phase::Result,
            "dev",
            &request,
            Some(&spawned),
        ))
        .expect("json");
        assert_eq!(line["agentId"], "w2:p3");
        assert_eq!(line["outcome"], "spawned (prompt not sent)");

        let refused = SpawnResult::Refused {
            reason: SpawnRefusal::UnknownProject,
            message: String::new(),
        };
        let line = serde_json::to_value(SpawnEntry::new(
            Phase::Result,
            "dev",
            &request,
            Some(&refused),
        ))
        .expect("json");
        assert_eq!(line["outcome"], "refused: unknown_project");
        assert!(
            line.get("resume").is_none(),
            "a plain spawn resumes nothing"
        );
    }

    #[test]
    fn resume_lines_name_the_session_and_the_project() {
        let request: ResumeRequest = serde_json::from_value(serde_json::json!({
            "idempotencyKey": "00000000-0000-4000-8000-000000000001",
            "session": {"kind": "claude", "id": "bcb59b47-a307-4f07-9239-9e7513f93895"},
            "createdAt": 5,
        }))
        .expect("valid request");
        let line = serde_json::to_value(SpawnEntry::resumed(
            Phase::Execute,
            "dev",
            &request,
            "web",
            None,
        ))
        .expect("json");
        assert_eq!(line["kind"], "spawn");
        assert_eq!(line["resume"], "bcb59b47-a307-4f07-9239-9e7513f93895");
        assert_eq!(line["project"], "web");
        assert_eq!(line["agentKind"], "claude");
        assert!(line.get("prompt").is_none());
        assert!(line.get("name").is_none());
    }

    #[test]
    fn project_lines_name_the_project_and_never_a_path() {
        let name = ProjectName::new("garden").expect("name");
        let line = serde_json::to_value(ProjectEntry::new(
            Phase::Execute,
            "dev",
            &name,
            ProjectTemplate::Rust,
            None,
        ))
        .expect("json");
        assert_eq!(line["phase"], "execute");
        assert_eq!(line["kind"], "project_create");
        assert_eq!(line["project"], "garden");
        assert_eq!(line["device"], "dev");
        assert_eq!(line["template"], "rust");
        assert!(line.get("outcome").is_none());
        let created = CreateProjectResult::Created {
            project: name.clone(),
        };
        let line = serde_json::to_value(ProjectEntry::new(
            Phase::Result,
            "dev",
            &name,
            ProjectTemplate::Empty,
            Some(&created),
        ))
        .expect("json");
        assert_eq!(line["outcome"], "created");
        let exists = CreateProjectResult::Refused {
            reason: SpawnRefusal::ProjectExists,
            message: String::new(),
        };
        let line = serde_json::to_value(ProjectEntry::new(
            Phase::Result,
            "dev",
            &name,
            ProjectTemplate::Empty,
            Some(&exists),
        ))
        .expect("json");
        assert_eq!(line["outcome"], "refused: project_exists");
    }
}
