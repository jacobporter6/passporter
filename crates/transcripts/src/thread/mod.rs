//! Normalizing transcript records into protocol [`ThreadItem`]s.
//!
//! [`Thread`] is the kind-neutral core: the bounded item store, turns,
//! running tool calls and cursors. Each agent kind's parser (`claude/parse.rs`,
//! `codex/parse.rs`) reads its own lines and builds items through the
//! [`Builder`] API; its per-kind state lives in [`Parser`].

mod store;

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

use protocol::{
    ThreadContent, ThreadCursor, ThreadEpoch, ThreadItem, ThreadPage, Timestamp, ToolStatus,
    TurnIndex,
};

use crate::diagnostics::Diagnostics;
use crate::diff::Planned;
use crate::render::Limits;
use crate::{claude, codex};

use store::Store;
pub use store::Window;

/// Bumped whenever normalization changes what items a transcript produces.
/// Part of the [`ThreadEpoch`] a bridge hands out, so clients drop caches
/// built by an older parser.
pub const PARSER_VERSION: u32 = 3;

/// Which agent wrote the transcript a [`Thread`] reads.
///
/// Kept for compatibility until the bridge builds threads from its
/// adapters; prefer [`claude::thread`] and [`codex::thread`]. Removed in C10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// A Claude Code session transcript (`~/.claude/projects/…`).
    #[default]
    Claude,
    /// A Codex CLI rollout (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`,
    /// codex-cli 0.166): `session_meta`, `response_item` and `event_msg`
    /// records. Only `response_item`s are rendered; see `codex/parse.rs`.
    Codex,
}

/// Which conversation a [`Thread`] shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// A session's own transcript: sidechain (subagent) records are skipped.
    #[default]
    Main,
    /// A subagent transcript (`<session>/subagents/**/agent-*.jsonl`), where
    /// every record is a sidechain record.
    Subagent,
}

/// An agent's thread, built incrementally from transcript lines.
///
/// # Cursors
///
/// Each item gets the next [`ThreadCursor`] when it is first seen, and keeps
/// it: a cursor identifies an item (within a [`generation`](Self::generation)).
/// Items are append-only with two exceptions: a [`ThreadContent::Tool`] item
/// is created `running` and later updated in place with its output and final
/// status, and the [`ThreadContent::Aside`] for a user's shell command gets
/// its output when the next record brings it. Every addition and update is reported once by
/// [`TranscriptReader::refresh`](crate::TranscriptReader::refresh), so a
/// bridge pushes exactly what changed. Clients upsert by cursor and fetch
/// from [`resume_cursor`](Self::resume_cursor), which never moves past a
/// tool call that is still running (see `protocol::thread`).
///
/// A running tool call is settled as [`ToolStatus::Unknown`] when its
/// result can no longer be expected: a new user turn starts, the same
/// `tool_use` id is reused, it falls more than [`Window::max_pending_age`]
/// items behind, more than [`Window::max_pending`] calls are running, or the
/// caller ends the session ([`settle_pending`](Self::settle_pending)).
///
/// # Memory
///
/// At most [`Window::max_items`] items and about [`Window::max_bytes`] of
/// text are kept; older items are dropped and
/// [`truncated_before`](Self::truncated_before) says from where history is
/// complete.
///
/// # Turns
///
/// Turn `n ≥ 1` starts at the user's `n`-th typed message and runs until the
/// next one; items before the first typed message belong to turn 0. Claude
/// Code records much else as user input (see `claude/said.rs`); none of it starts a
/// turn. Subagent reports, other sessions' messages, task notifications and
/// the user's `!` shell commands become [`ThreadContent::Aside`] items in the
/// current turn; tool results,
/// injected context, slash-command records, command and hook output and
/// interruption notices are not shown. Injected blocks are filtered block
/// by block, so typed text sent together with an injected
/// `<system-reminder>` still counts. A prompt queued while the agent was
/// busy (an `attachment` record) is shown in the current turn without
/// starting a new one, since the agent takes it mid-turn.
///
/// Running file-editing calls keep only their planned diff (capped at
/// [`Limits::patch`]), so at most [`Window::max_pending`] times that is held
/// outside the window's byte budget.
#[derive(Debug)]
pub struct Thread {
    /// How lines are read, with the parse state of that agent kind.
    parser: Parser,
    /// Everything that does not depend on the agent kind.
    builder: Builder,
}

/// Which agent kind's lines a [`Thread`] reads, with that parser's state.
#[derive(Debug)]
pub(crate) enum Parser {
    /// A Claude Code session transcript.
    Claude(claude::parse::State),
    /// A Codex CLI rollout.
    Codex(codex::parse::State),
}

/// The kind-neutral part of a [`Thread`], which parsers build items
/// through: it numbers items, segments turns, tracks running tool calls
/// and applies the memory window.
#[derive(Debug)]
pub(crate) struct Builder {
    limits: Limits,
    window: Window,
    store: Store,
    turn: Option<TurnIndex>,
    /// Running tool calls by tool call id.
    pending: HashMap<String, PendingTool>,
    /// The user's shell command just pushed, until the next item: its
    /// output arrives in the following record.
    shell: Option<ThreadCursor>,
    /// Bumped on every reset.
    generation: u64,
    /// Random per instance: tells this numbering apart from any other
    /// reader's, e.g. after the agent's session changed.
    identity: u64,
    diagnostics: Diagnostics,
}

/// A running tool call.
#[derive(Debug)]
pub(crate) struct PendingTool {
    cursor: ThreadCursor,
    /// What the call adds to the thread once it succeeds.
    pub(crate) on_success: OnSuccess,
}

/// What a running tool call adds to the thread once it succeeds.
///
/// It is held with the call rather than in a parser's state, so the
/// neutral window logic that settles and drops calls drops it too.
#[derive(Debug, Default)]
pub(crate) enum OnSuccess {
    /// Nothing.
    #[default]
    Nothing,
    /// A Claude Code file edit: the diff is rendered from this and the
    /// structured result (bounded by [`Limits::patch`], the raw input
    /// already dropped), with paths relative to `cwd`.
    Planned {
        planned: Planned,
        cwd: Option<String>,
    },
    /// Diffs already rendered (a Codex `apply_patch`, each bounded by
    /// [`Limits::patch`]), shown as they are.
    Diffs(Vec<ThreadContent>),
}

impl Default for Thread {
    fn default() -> Self {
        claude::thread(Scope::Main)
    }
}

impl Thread {
    /// An empty Claude Code thread with default [`Limits`] and [`Window`].
    ///
    /// Kept for compatibility; prefer [`claude::thread`]. Removed in C10.
    #[must_use]
    pub fn new(scope: Scope) -> Self {
        claude::thread(scope)
    }

    /// An empty thread that reads lines with `parser`, with default
    /// [`Limits`] and [`Window`].
    pub(crate) fn with_parser(parser: Parser) -> Self {
        Self {
            parser,
            builder: Builder {
                limits: Limits::default(),
                window: Window::default(),
                store: Store::default(),
                turn: None,
                pending: HashMap::new(),
                shell: None,
                generation: 0,
                identity: RandomState::new().hash_one(std::time::SystemTime::now()),
                diagnostics: Diagnostics::default(),
            },
        }
    }

    /// Overrides the size caps for rendered text.
    #[must_use]
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.builder.limits = limits;
        self
    }

    /// Reads lines as `format`. Switching to Claude from Codex reads the
    /// main conversation; otherwise the [`Scope`] is kept.
    ///
    /// Kept for compatibility; prefer [`claude::thread`] and
    /// [`codex::thread`]. Removed in C10.
    #[must_use]
    pub fn with_format(mut self, format: Format) -> Self {
        self.parser = match (format, self.parser) {
            (Format::Claude, Parser::Claude(state)) => Parser::Claude(state),
            (Format::Claude, Parser::Codex(_)) => {
                Parser::Claude(claude::parse::State::new(Scope::Main))
            }
            (Format::Codex, Parser::Codex(state)) => Parser::Codex(state),
            (Format::Codex, Parser::Claude(_)) => Parser::Codex(codex::parse::State::default()),
        };
        self
    }

    /// Overrides the memory bounds.
    #[must_use]
    pub fn with_window(mut self, window: Window) -> Self {
        self.builder.window = window;
        self
    }

    /// Every item held, in cursor order.
    #[must_use]
    pub fn items(&self) -> &[ThreadItem] {
        self.builder.store.items()
    }

    /// The item with this cursor, if still held.
    #[must_use]
    pub fn get(&self, cursor: ThreadCursor) -> Option<&ThreadItem> {
        self.builder.store.get(cursor)
    }

    /// Items with a cursor greater than `since`. `ThreadCursor(0)` returns
    /// everything held.
    #[must_use]
    pub fn since(&self, since: ThreadCursor) -> &[ThreadItem] {
        self.builder.store.since(since)
    }

    /// The response to `GET /v1/agents/:id/thread?since=`: at most `limit`
    /// items. When more remain, `hasMore` is set and `resumeCursor` points
    /// at the last item returned (or earlier, if a tool call before it is
    /// still running).
    #[must_use]
    pub fn page(&self, epoch: ThreadEpoch, since: ThreadCursor, limit: usize) -> ThreadPage {
        let all = self.since(since);
        let items = all.get(..limit).unwrap_or(all);
        let has_more = items.len() < all.len();
        let resume_cursor = match items.last() {
            Some(last) if has_more => self.resume_cursor().min(last.cursor),
            _ => self.resume_cursor(),
        };
        ThreadPage {
            epoch,
            items: items.to_vec(),
            resume_cursor,
            truncated_before: self.truncated_before(),
            has_more,
            // The bridge adds headlines; a transcript has none.
            headlines: Vec::new(),
            inferred: false,
        }
    }

    /// The epoch for this thread's current numbering. It differs between
    /// [`Thread`] instances ([`identity`](Self::identity)), across resets
    /// ([`generation`](Self::generation)) and parser versions; `boot` is the
    /// bridge's own per-process id, so a restart changes it too.
    #[must_use]
    pub fn epoch(&self, boot: &str) -> ThreadEpoch {
        ThreadEpoch(format!(
            "{boot}-{PARSER_VERSION}-{:016x}-{}",
            self.builder.identity, self.builder.generation
        ))
    }

    /// A random id for this thread instance, so a new reader (or a new
    /// transcript for the same agent) never reuses an old epoch.
    #[must_use]
    pub fn identity(&self) -> u64 {
        self.builder.identity
    }

    /// The `since` a client should pass next: the last cursor, or just
    /// before the oldest item that may still change (a running tool call, a
    /// shell command awaiting its output), whichever is lower.
    #[must_use]
    pub fn resume_cursor(&self) -> ThreadCursor {
        self.builder
            .pending
            .values()
            .map(|p| p.cursor)
            .chain(self.builder.shell)
            .min()
            .map_or_else(|| self.last_cursor(), |c| ThreadCursor(c.0 - 1))
    }

    /// The cursor of the newest item (or of the last item before a reset;
    /// `ThreadCursor(0)` for a thread that never had one).
    #[must_use]
    pub fn last_cursor(&self) -> ThreadCursor {
        self.builder.store.last_cursor()
    }

    /// The lowest cursor the held items can have. Cursors below it belong to
    /// items discarded by a reset or by the memory window.
    #[must_use]
    pub fn first_cursor(&self) -> ThreadCursor {
        self.builder.store.first_cursor()
    }

    /// `Some(first_cursor)` when the memory window dropped older items since
    /// the last reset: history before it cannot be served.
    #[must_use]
    pub fn truncated_before(&self) -> Option<ThreadCursor> {
        self.builder.store.truncated().then(|| self.first_cursor())
    }

    /// Counts resets (truncation or replacement of the transcript). Feed it
    /// into the epoch.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.builder.generation
    }

    /// The turn in progress, if the user has said anything yet.
    #[must_use]
    pub fn current_turn(&self) -> Option<TurnIndex> {
        self.builder.turn
    }

    /// The held items of one turn (the transcript slice a TL;DR summarizes).
    #[must_use]
    pub fn turn(&self, turn: TurnIndex) -> &[ThreadItem] {
        let items = self.builder.store.items();
        let start = items.partition_point(|item| item.turn < turn);
        let end = items.partition_point(|item| item.turn <= turn);
        items.get(start..end).unwrap_or_default()
    }

    /// What was skipped so far.
    #[must_use]
    pub fn diagnostics(&self) -> &Diagnostics {
        &self.builder.diagnostics
    }

    /// Normalizes one transcript line. Never fails: anything unusable is
    /// counted in [`diagnostics`](Self::diagnostics) and skipped.
    pub fn ingest(&mut self, line: &[u8]) {
        self.builder.diagnostics.lines += 1;
        match &mut self.parser {
            Parser::Claude(state) => state.ingest(&mut self.builder, line),
            Parser::Codex(state) => state.ingest(&mut self.builder, line),
        }
    }

    /// Settles every running tool call as [`ToolStatus::Unknown`], e.g.
    /// when the agent's session ended. The updates are reported by the next
    /// [`take_changed`](Self::take_changed).
    pub fn settle_pending(&mut self) {
        self.builder.settle_pending();
    }

    /// Cursors of items added or updated since the last call, ascending.
    pub fn take_changed(&mut self) -> Vec<ThreadCursor> {
        self.builder.store.take_changed()
    }

    /// Drops every item after the source was truncated or replaced. Cursors
    /// continue from where they were, so a stale client cursor never aliases
    /// a new item, and the generation changes.
    pub(crate) fn reset(&mut self) {
        self.builder.reset();
        match &mut self.parser {
            // A Claude transcript keeps no state between lines.
            Parser::Claude(_) => {}
            Parser::Codex(state) => *state = codex::parse::State::default(),
        }
    }

    pub(crate) fn note_oversized(&mut self, lines: usize) {
        self.builder.diagnostics.oversized_lines += lines as u64;
    }
}

impl Builder {
    /// The size caps for rendered text.
    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The counters parsers record what they skipped in.
    pub(crate) fn diagnostics_mut(&mut self) -> &mut Diagnostics {
        &mut self.diagnostics
    }

    /// Appends an item to the current turn, then applies the memory window
    /// and the limits on running tool calls.
    pub(crate) fn push(&mut self, at: Option<Timestamp>, content: ThreadContent) -> ThreadCursor {
        // A shell command's output comes in the very next record, if at all.
        self.shell = None;
        let cursor = self.store.push(self.turn.unwrap_or_default(), at, content);
        self.store.enforce(&self.window);
        let first = self.store.first_cursor();
        self.pending.retain(|_, p| p.cursor >= first);
        self.settle_stale();
        cursor
    }

    /// Starts the next turn, settling every call still running.
    pub(crate) fn start_turn(&mut self) {
        self.settle_pending();
        self.turn = Some(TurnIndex(self.turn.map_or(1, |t| t.0.saturating_add(1))));
    }

    /// Appends a running [`ThreadContent::Tool`] item for call `id`. A
    /// running call with the same id is settled as unknown: the two can no
    /// longer be told apart.
    pub(crate) fn tool_use(
        &mut self,
        at: Option<Timestamp>,
        id: String,
        name: String,
        input: String,
        on_success: OnSuccess,
    ) {
        let cursor = self.push(
            at,
            ThreadContent::Tool {
                name,
                input,
                output: None,
                status: ToolStatus::Running,
            },
        );
        let pending = PendingTool { cursor, on_success };
        if let Some(older) = self.pending.insert(id, pending) {
            mark_unknown(&mut self.store, older.cursor);
        }
        self.settle_stale();
    }

    /// Finishes running call `id` with `output` and `status`, returning it
    /// for what it adds on success. A result for no running call is counted
    /// as an orphan and yields `None`.
    pub(crate) fn tool_result(
        &mut self,
        id: &str,
        status: ToolStatus,
        output: Option<String>,
    ) -> Option<PendingTool> {
        let Some(pending) = self.pending.remove(id) else {
            self.diagnostics.orphan_results += 1;
            return None;
        };
        self.store.update(pending.cursor, |content| {
            if let ThreadContent::Tool {
                output: item_output,
                status: item_status,
                ..
            } = content
            {
                *item_output = output;
                *item_status = status;
            }
        });
        Some(pending)
    }

    /// Appends an [`ThreadContent::Aside`] for a shell command the user
    /// ran; [`shell_output`](Self::shell_output) fills it in.
    pub(crate) fn shell_aside(&mut self, at: Option<Timestamp>, label: String) {
        let cursor = self.push(
            at,
            ThreadContent::Aside {
                label,
                text: String::new(),
            },
        );
        self.shell = Some(cursor);
    }

    /// Sets the output of the shell command pushed just before, returning
    /// whether there was one.
    pub(crate) fn shell_output(&mut self, output: String) -> bool {
        let Some(cursor) = self.shell.take() else {
            return false;
        };
        self.store.update(cursor, |content| {
            if let ThreadContent::Aside { text, .. } = content {
                *text = output;
            }
        });
        true
    }

    /// Settles every running tool call as [`ToolStatus::Unknown`].
    fn settle_pending(&mut self) {
        let ids: Vec<String> = self.pending.keys().cloned().collect();
        for id in ids {
            self.settle(&id);
        }
    }

    /// Drops every item and the turn, keeping the cursor count.
    fn reset(&mut self) {
        self.store.reset();
        self.turn = None;
        self.pending.clear();
        self.shell = None;
        self.generation += 1;
        self.diagnostics.resets += 1;
    }

    /// Settles running calls that are too old or too many.
    fn settle_stale(&mut self) {
        let newest = self.store.last_cursor().0;
        let max_age = self.window.max_pending_age;
        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.cursor.0.saturating_add(max_age) < newest)
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.settle(&id);
        }
        while self.pending.len() > self.window.max_pending {
            let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, p)| p.cursor)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.settle(&oldest);
        }
    }

    /// Stops tracking a running call and marks it [`ToolStatus::Unknown`].
    fn settle(&mut self, id: &str) {
        if let Some(pending) = self.pending.remove(id) {
            mark_unknown(&mut self.store, pending.cursor);
        }
    }
}

fn mark_unknown(store: &mut Store, cursor: ThreadCursor) {
    store.update(cursor, |content| {
        if let ThreadContent::Tool { status, .. } = content
            && *status == ToolStatus::Running
        {
            *status = ToolStatus::Unknown;
        }
    });
}
