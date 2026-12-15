//! Every message of a whole transcript, streamed once: what a search index
//! is built from.

use std::path::Path;

use protocol::{ThreadContent, ThreadCursor, Timestamp, TurnIndex};

use crate::adapter::AgentAdapter;
use crate::diagnostics::Diagnostics;
use crate::error::Result;
use crate::tail::{LineSink, Tailer};
use crate::thread::Thread;

/// Who said a [`Harvested`] message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// The user typed it ([`ThreadContent::User`]).
    User,
    /// The agent wrote it ([`ThreadContent::Assistant`]).
    Assistant,
}

/// One message of a transcript, as [`each_item`] emits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harvested {
    /// Its cursor: the same as a fresh [`AgentAdapter::reader`] gives the
    /// item reading the same bytes.
    pub cursor: ThreadCursor,
    /// The turn it belongs to.
    pub turn: TurnIndex,
    /// When it was recorded, if known.
    pub at: Option<Timestamp>,
    /// Who said it.
    pub role: Role,
    /// Its final text (untrusted).
    pub text: String,
}

/// Reads the transcript at `path` from its start with `adapter`'s parser,
/// and passes every user and assistant message to `sink` exactly once, in
/// cursor order, as soon as the line that makes it has been read.
///
/// Lines are read up to byte `max_bytes`: a line running past it is not
/// read. Memory stays bounded by the thread's [`Window`](crate::Window), as
/// for a live reader; the changes each line makes are drained before the
/// next line is read, so the window drops only messages already passed on,
/// unless a single line alone outgrows it (counted in the result's
/// `skipped` under [`LOST_TO_WINDOW`]).
///
/// Returns what was skipped, as a reader would count it.
pub fn each_item(
    adapter: &dyn AgentAdapter,
    path: &Path,
    max_bytes: u64,
    sink: impl FnMut(Harvested),
) -> Result<Diagnostics> {
    let mut tailer = Tailer::new(path).with_end(max_bytes);
    let mut harvest = Harvest {
        thread: adapter.thread(),
        sink,
        lost: 0,
    };
    let poll = tailer.poll(&mut harvest)?;
    harvest.thread.note_oversized(poll.oversized);
    let mut diagnostics = harvest.thread.diagnostics().clone();
    for _ in 0..harvest.lost {
        diagnostics.skip(LOST_TO_WINDOW);
    }
    Ok(diagnostics)
}

/// The [`Diagnostics::skipped`] key counting items the memory window
/// dropped before [`each_item`] could pass them on.
pub const LOST_TO_WINDOW: &str = "lost to window";

/// Feeds lines into a thread and passes on each new message.
struct Harvest<F> {
    thread: Thread,
    sink: F,
    /// Items dropped before they were seen.
    lost: u64,
}

impl<F: FnMut(Harvested)> LineSink for Harvest<F> {
    fn line(&mut self, line: &[u8]) {
        let before = self.thread.last_cursor();
        self.thread.ingest(line);
        self.lost += self
            .thread
            .first_cursor()
            .0
            .saturating_sub(before.0.saturating_add(1));
        // Messages are complete when pushed and never updated: only new
        // cursors can be messages not yet passed on.
        for cursor in self.thread.take_changed() {
            if cursor <= before {
                continue;
            }
            let Some(item) = self.thread.get(cursor) else {
                continue;
            };
            let (role, text) = match &item.content {
                ThreadContent::User { text } => (Role::User, text),
                ThreadContent::Assistant { text } => (Role::Assistant, text),
                _ => continue,
            };
            (self.sink)(Harvested {
                cursor,
                turn: item.turn,
                at: item.at,
                role,
                text: text.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::claude::ClaudeAdapter;
    use crate::codex::CodexAdapter;

    /// What a fresh reader holds after one full read: every message, by
    /// cursor.
    fn read_whole(adapter: &dyn AgentAdapter, path: &Path) -> Vec<Harvested> {
        let mut reader = adapter.reader(path.to_path_buf());
        reader.refresh().expect("read");
        reader
            .thread()
            .items()
            .iter()
            .filter_map(|item| {
                let (role, text) = match &item.content {
                    ThreadContent::User { text } => (Role::User, text),
                    ThreadContent::Assistant { text } => (Role::Assistant, text),
                    _ => return None,
                };
                Some(Harvested {
                    cursor: item.cursor,
                    turn: item.turn,
                    at: item.at,
                    role,
                    text: text.clone(),
                })
            })
            .collect()
    }

    fn harvest(adapter: &dyn AgentAdapter, path: &Path, max_bytes: u64) -> Vec<Harvested> {
        let mut found = Vec::new();
        let diagnostics = each_item(adapter, path, max_bytes, |h| found.push(h)).expect("read");
        assert!(!diagnostics.skipped.contains_key(LOST_TO_WINDOW));
        found
    }

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn claude_cursors_match_a_full_read() {
        let adapter = ClaudeAdapter::new("/p");
        for name in ["realistic.jsonl", "session.jsonl"] {
            let path = fixture(name);
            let whole = read_whole(&adapter, &path);
            assert!(whole.iter().any(|h| h.role == Role::User), "{name}");
            assert!(whole.iter().any(|h| h.role == Role::Assistant), "{name}");
            assert_eq!(harvest(&adapter, &path, u64::MAX), whole, "{name}");
        }
    }

    #[test]
    fn codex_cursors_match_a_full_read() {
        let adapter = CodexAdapter::new("/s");
        for name in [
            "codex/exec_tool_call.jsonl",
            "codex/interactive_declined_approval.jsonl",
        ] {
            let path = fixture(name);
            let whole = read_whole(&adapter, &path);
            assert!(!whole.is_empty(), "{name}");
            assert_eq!(harvest(&adapter, &path, u64::MAX), whole, "{name}");
        }
    }

    #[test]
    fn stops_at_max_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("t.jsonl");
        let first = "{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n";
        let second = "{\"type\":\"user\",\"message\":{\"content\":\"two\"}}\n";
        fs::write(&path, format!("{first}{second}")).expect("write");
        let adapter = ClaudeAdapter::new(dir.path());
        let texts = |max| -> Vec<String> {
            harvest(&adapter, &path, max)
                .into_iter()
                .map(|h| h.text)
                .collect()
        };
        let cut = first.len() as u64 + 5;
        assert_eq!(texts(cut), ["one"]);
        assert_eq!(texts(u64::MAX), ["one", "two"]);
        assert_eq!(texts(0), Vec::<String>::new());
    }
}
