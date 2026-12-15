//! Turning Claude Code transcript records into thread items.

use protocol::{ThreadContent, Timestamp, ToolStatus};
use serde_json::Value;

use super::record::{Block, Content, Kind, Origin, Record, ToolUseResult};
use super::said::{self, Basis, Said};
use crate::diagnostics::{INVALID_JSON, NO_TYPE};
use crate::diff::Planned;
use crate::render::{content_text, tool_input, truncate};
use crate::thread::{Builder, OnSuccess, Scope};
use crate::time::parse_rfc3339;

/// Tags Claude Code wraps around user-role text it writes on the user's
/// behalf. Text in them is not rendered and does not start a turn.
const NOTICE_TAGS: &[&str] = &[
    "local-command-stdout",
    "local-command-stderr",
    "local-command-caveat",
    "bash-stdout",
    "bash-stderr",
    "command-name",
    "command-message",
    "command-args",
    "task-notification",
    "system-reminder",
];

/// The interruption marker Claude Code writes as user text.
const INTERRUPTED: &str = "[Request interrupted by user";

/// What remains of user-role text once leading injected blocks are cut:
/// known notice tags, hook output (`<…-hook>` tags) and the interruption
/// marker. An unterminated injected block swallows the rest.
fn strip_injected(text: &str) -> &str {
    let mut rest = text.trim_start();
    loop {
        if rest.starts_with(INTERRUPTED) {
            return "";
        }
        let Some(tag) = injected_tag(rest) else {
            return rest;
        };
        let close = format!("</{tag}>");
        match rest.find(&close) {
            Some(end) => {
                rest = rest
                    .get(end + close.len()..)
                    .unwrap_or_default()
                    .trim_start();
            }
            None => return "",
        }
    }
}

/// The name of the injected tag `text` opens with, if any.
fn injected_tag(text: &str) -> Option<&str> {
    let (tag, _) = text.strip_prefix('<')?.split_once('>')?;
    let well_formed = !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (well_formed && (NOTICE_TAGS.contains(&tag) || tag.ends_with("-hook"))).then_some(tag)
}

/// The text the user typed in a message: each text block with injected
/// blocks cut, images as `[image]`, joined by blank lines. Empty when the
/// message was entirely injected.
fn typed_text(content: &Content) -> String {
    match content {
        Content::Empty => String::new(),
        Content::Text(text) => strip_injected(text).to_owned(),
        Content::Blocks(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Text { text } => Some(strip_injected(text)),
                    Block::Image => Some("[image]"),
                    _ => None,
                })
                .filter(|part| !part.trim().is_empty())
                .collect();
            parts.join("\n\n")
        }
    }
}

/// What a Claude Code parser keeps between lines: only which conversation
/// it shows.
#[derive(Debug, Clone, Copy)]
pub(crate) struct State {
    scope: Scope,
}

impl State {
    /// A parser for the conversation `scope`.
    pub(crate) fn new(scope: Scope) -> Self {
        Self { scope }
    }

    /// Normalizes one transcript line into `t`.
    pub(crate) fn ingest(self, t: &mut Builder, line: &[u8]) {
        let Ok(record) = serde_json::from_slice::<Record>(line) else {
            return unparsed(t, line);
        };
        match record.kind.as_deref() {
            Some("user") => self.user(t, record),
            Some("assistant") => self.assistant(t, record),
            Some("attachment") => self.attachment(t, record),
            Some(kind) => t.diagnostics_mut().skip_type(kind),
            None => t.diagnostics_mut().malformed(NO_TYPE),
        }
    }

    fn user(self, t: &mut Builder, record: Record) {
        if let Some(why) = self.skip_reason(&record) {
            return t.diagnostics_mut().skip(why);
        }
        let at = record.timestamp.as_deref().and_then(parse_rfc3339);
        let content = record.message.map(|m| m.content).unwrap_or_default();

        if let Content::Blocks(blocks) = &content {
            let results = blocks
                .iter()
                .filter(|b| matches!(b, Block::ToolResult { .. }))
                .count();
            // `toolUseResult` describes the record's tool result; with several
            // results in one record it is ambiguous, so it is ignored.
            let structured = (results == 1).then_some(&record.tool_use_result);
            for block in blocks {
                match block {
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => tool_result(t, tool_use_id, content, *is_error, structured, at),
                    Block::Unknown => t.diagnostics_mut().unknown_blocks += 1,
                    _ => {}
                }
            }
        }

        let raw = content_text(&content);
        if raw.trim().is_empty() {
            return;
        }
        let said = classify(t, record.origin.0.as_ref(), record.is_meta, &raw);
        if said == Said::Prompt {
            let text = typed_text(&content);
            if text.trim().is_empty() {
                return t.diagnostics_mut().skip("user:notice");
            }
            t.start_turn();
            let text = truncate(text, t.limits().text);
            t.push(at, ThreadContent::User { text });
        } else {
            not_typed(t, at, said);
        }
    }

    fn assistant(self, t: &mut Builder, record: Record) {
        if let Some(why) = self.skip_reason(&record) {
            return t.diagnostics_mut().skip(why);
        }
        let at = record.timestamp.as_deref().and_then(parse_rfc3339);
        let content = record.message.map(|m| m.content).unwrap_or_default();
        match content {
            Content::Empty => {}
            Content::Text(text) => assistant_text(t, at, text),
            Content::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        Block::Text { text } => assistant_text(t, at, text),
                        Block::ToolUse { id, name, input } => {
                            tool_use(t, at, id, name, &input, record.cwd.clone());
                        }
                        Block::Unknown => t.diagnostics_mut().unknown_blocks += 1,
                        Block::ToolResult { .. }
                        | Block::Image
                        | Block::Thinking
                        | Block::RedactedThinking => {}
                    }
                }
            }
        }
    }

    /// A queued prompt (typed, or relayed, while the agent was busy) is
    /// shown in the current turn; other attachments are skipped.
    fn attachment(self, t: &mut Builder, record: Record) {
        let skip = self.skip_reason(&record);
        let at = record.timestamp.as_deref().and_then(parse_rfc3339);
        let queued = record
            .attachment
            .filter(|a| a.kind.as_ref().and_then(Value::as_str) == Some("queued_command"))
            .and_then(|a| match a.prompt {
                Some(Value::String(prompt)) if !prompt.trim().is_empty() => {
                    Some((prompt, a.origin))
                }
                _ => None,
            });
        let (Some((prompt, origin)), None) = (queued, skip) else {
            return t.diagnostics_mut().skip_type("attachment");
        };
        match classify(t, origin.0.as_ref(), false, &prompt) {
            Said::Prompt => {
                let text = truncate(prompt, t.limits().text);
                t.push(at, ThreadContent::User { text });
            }
            Said::Meta => t.diagnostics_mut().skip_type("attachment"),
            said => not_typed(t, at, said),
        }
    }

    /// Why a `user`/`assistant` record is not rendered, as a diagnostics key.
    fn skip_reason(self, record: &Record) -> Option<&'static str> {
        if record.is_sidechain && self.scope == Scope::Main {
            Some("sidechain")
        } else if record.is_compact_summary {
            Some("user:compact-summary")
        } else {
            None
        }
    }
}

/// A line that is not a [`Record`]: classify it for diagnostics only.
fn unparsed(t: &mut Builder, line: &[u8]) {
    let kind = serde_json::from_slice::<Kind>(line).map(|k| k.kind);
    let diagnostics = t.diagnostics_mut();
    match kind {
        Err(_) => diagnostics.malformed(INVALID_JSON),
        Ok(Some(Value::String(kind))) if kind == "user" || kind == "assistant" => {
            diagnostics.malformed(&kind);
        }
        Ok(Some(Value::String(kind))) => diagnostics.skip_type(&kind),
        Ok(_) => diagnostics.malformed(NO_TYPE),
    }
}

/// Classifies user-role text, counting the outcome in diagnostics.
fn classify(t: &mut Builder, origin: Option<&Origin>, is_meta: bool, text: &str) -> Said {
    let (said, basis) = said::classify(origin, is_meta, text);
    let key = match basis {
        Basis::UnknownOrigin => format!(
            "{} (unknown origin {})",
            said.name(),
            origin.and_then(|o| o.kind.as_deref()).unwrap_or_default()
        ),
        basis => format!("{} ({basis})", said.name()),
    };
    t.diagnostics_mut().said(&key);
    said
}

/// Shows what the user did not type in the current turn: a shell
/// command, its output, or a relayed message. Injected context is
/// skipped.
fn not_typed(t: &mut Builder, at: Option<Timestamp>, said: Said) {
    match said {
        Said::Prompt | Said::Meta => t.diagnostics_mut().skip("user:meta"),
        Said::ShellCommand(command) => t.shell_aside(at, said::shell_label(&command)),
        Said::ShellOutput(output) => {
            let output = truncate(output, t.limits().tool_output);
            if !t.shell_output(output) {
                t.diagnostics_mut().skip("user:shell-output");
            }
        }
        Said::Relayed(relay) => {
            let label = relay.label();
            let text = truncate(relay.text, t.limits().text);
            t.push(at, ThreadContent::Aside { label, text });
        }
    }
}

fn assistant_text(t: &mut Builder, at: Option<Timestamp>, text: String) {
    if !text.trim().is_empty() {
        let text = truncate(text, t.limits().text);
        t.push(at, ThreadContent::Assistant { text });
    }
}

fn tool_use(
    t: &mut Builder,
    at: Option<Timestamp>,
    id: String,
    name: String,
    input: &Value,
    cwd: Option<String>,
) {
    let limits = *t.limits();
    let rendered = truncate(tool_input(&name, input), limits.tool_input);
    let on_success =
        Planned::new(&name, input, limits.patch).map_or(OnSuccess::Nothing, |planned| {
            OnSuccess::Planned { planned, cwd }
        });
    t.tool_use(at, id, name, rendered, on_success);
}

fn tool_result(
    t: &mut Builder,
    tool_use_id: &str,
    content: &Content,
    is_error: Option<bool>,
    structured: Option<&ToolUseResult>,
    at: Option<Timestamp>,
) {
    let status = if is_error == Some(true) {
        ToolStatus::Error
    } else {
        ToolStatus::Ok
    };
    let limits = *t.limits();
    let text = truncate(content_text(content), limits.tool_output);
    let output = (!text.is_empty()).then_some(text);
    let Some(pending) = t.tool_result(tool_use_id, status, output) else {
        return;
    };
    if status == ToolStatus::Ok
        && let OnSuccess::Planned { planned, cwd } = pending.on_success
    {
        let fallback = ToolUseResult::default();
        let diff = planned.finish(
            structured.unwrap_or(&fallback),
            cwd.as_deref(),
            limits.patch,
        );
        if let Some(diff) = diff {
            t.push(at, diff);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_blocks_are_cut_and_typed_text_kept() {
        for text in [
            "\n<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>",
            "  <task-notification><task-id>a1</task-id></task-notification>",
            "<system-reminder>be brief</system-reminder>",
            "<user-prompt-submit-hook>ok</user-prompt-submit-hook>",
            "<session-start-hook>context",
            "[Request interrupted by user for tool use]",
        ] {
            assert_eq!(strip_injected(text), "", "{text:?}");
        }
        assert_eq!(
            strip_injected("<system-reminder>todo changed</system-reminder>\nFix the parser"),
            "Fix the parser"
        );
        for text in [
            "Fix the hook in <x-hook>?",
            "<b>bold</b> request",
            "please run the pre-commit-hook",
        ] {
            assert_eq!(strip_injected(text), text, "{text:?}");
        }
    }
}
