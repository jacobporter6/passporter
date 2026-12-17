//! Agent session transcripts as Passporter threads (design §4).
//!
//! # One module per agent kind
//!
//! Each agent kind that writes transcripts has one public module here
//! ([`claude`], [`codex`]) with a type implementing [`AgentAdapter`]: where
//! the kind's files live, how to find a live agent's transcript
//! ([`LiveLookup`]) and how to parse its lines ([`AgentAdapter::thread`]).
//! [`Adapters`] is the one list of the kinds that have transcripts; callers
//! dispatch through it and never match on the kind themselves. How to add
//! a kind is on [`AgentAdapter`].
//!
//! - Claude Code appends every session to
//!   `~/.claude/projects/<cwd-slug>/<session>.jsonl`.
//! - Codex CLI appends to
//!   `~/.codex/sessions/YYYY/MM/DD/rollout-<start>-<session>.jsonl`.
//!
//! # The neutral core
//!
//! Everything else is the same for every kind:
//!
//! 1. [`Tailer`] follows a file as it grows, one complete line at a time,
//!    surviving truncation and replacement with bounded memory;
//! 2. [`Thread`] normalizes records into protocol
//!    [`ThreadItem`](protocol::ThreadItem)s (user and assistant messages,
//!    tool calls with their results, and diffs from file edits), segmented
//!    into turns and held in a bounded [`Window`];
//! 3. it serves them by cursor for `GET /v1/agents/:id/thread?since=`
//!    ([`Thread::since`], [`Thread::resume_cursor`]).
//!
//! [`TranscriptReader`] ties these together for one file, with a thread
//! from [`AgentAdapter::thread`] (or [`claude::thread`], [`codex::thread`]).
//!
//! # Past sessions
//!
//! [`AgentAdapter::session_files`] lists every main session a kind has
//! written, [`AgentAdapter::describe`] reads its id, cwd and start, and
//! [`each_item`] streams its messages once, for a search index.
//! [`AgentAdapter::owns`] checks a path from elsewhere before it is opened,
//! and [`AgentAdapter::resume_args`] starts the agent on a past session.
//!
//! # Robustness
//!
//! Transcripts are untrusted (design §8) and their format is undocumented
//! and changes between agent releases. Reading never fails on content:
//! unknown record types, unknown fields, odd shapes and invalid JSON are
//! skipped and counted in [`Diagnostics`]. Only I/O and caller mistakes are
//! [`Error`]s. Rendered strings are size-capped ([`Limits`]) and remain
//! untrusted text for the UI to escape.

mod adapter;
pub mod claude;
pub mod codex;
mod diagnostics;
mod diff;
mod error;
mod fs;
mod items;
mod reader;
mod render;
mod session;
mod tail;
mod thread;
mod throttle;
mod time;

pub use adapter::{
    Adapters, AgentAdapter, LiveLookup, LiveWant, Located, PastSession, SessionFile,
};
// Kept at the root: bridge test fixtures build Claude project paths with it.
pub use claude::project_slug;
pub use diagnostics::{Diagnostics, INVALID_JSON, NO_TYPE, OTHER};
pub use error::{Error, Result};
pub use items::{Harvested, LOST_TO_WINDOW, Role, each_item};
pub use reader::{Refresh, TranscriptReader};
pub use render::Limits;
pub use session::{InvalidSessionId, ResumableId, SessionId};
pub use tail::{DEFAULT_MAX_LINE, LineSink, Poll, Tailer};
pub use thread::{PARSER_VERSION, Scope, Thread, Window};
// Kept: the bridge's default `LiveWant::scan_every`.
pub use throttle::DEFAULT_SCAN_INTERVAL;
