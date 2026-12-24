//! Headless browser tests for Passporter (`just e2e`).
//!
//! The real `passporter-bridge` binary serves the real PWA build on
//! loopback, following a scripted fake herdr ([`herdr`]): a unix socket
//! that speaks herdr's protocol, so the bridge needs no test-only mode.
//! System Chromium runs headless at phone size and is driven over the
//! `DevTools` protocol by the small client in [`cdp`].
//!
//! - [`herdr`]: the fake herdr socket.
//! - [`bridge`]: the bridge process with a throwaway config.
//! - [`cdp`]: Chromium discovery, launch and a minimal CDP client.
//! - [`whisper`]: a fake `whisper-server` with a canned transcript.
//! - [`app`]: the rig (all of the above, started together) and the steps
//!   the scenarios share: tap, wait for the page, connect.
//! - [`World`]: the fixture agents and transcripts the scenarios expect.
//!
//! The fixtures follow reality, not convenience: the finished agent's
//! transcript is `crates/transcripts/tests/fixtures/realistic.jsonl`
//! (every record kind Claude Code writes, injected ones included), the
//! blocked agent's screen ticks, and [`World::reality`] adds agents the
//! way herdr reports them on a busy day (no session id, no name, the
//! swarm's quiet workspace, a Codex agent).
//!
//! The scenarios live in `tests/`; they are `#[ignore]`d so `just gate`
//! (offline, sandboxed) never runs them.

pub mod app;
pub mod bridge;
pub mod cdp;
pub mod herdr;
pub mod whisper;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::herdr::{FakeAgent, Kind, Status};

/// A blocked agent: its screen is Claude Code's bash permission prompt.
pub const BLOCKED: &str = "parser-fix";
/// A working agent.
pub const WORKING: &str = "docs-pass";
/// A finished agent with a realistic transcript.
pub const DONE: &str = "release-notes";
/// The finished agent's pane.
pub const DONE_PANE: &str = "w2:p1";
/// The blocked agent's pane.
pub const BLOCKED_PANE: &str = "w1:p1";
/// The working agent's pane.
pub const WORKING_PANE: &str = "w1:p2";
/// The last thing [`DONE`] said, as its thread should show it.
/// It ends on a question, so the bridge offers reply suggestions.
pub const DONE_REPLY: &str = "Release notes are drafted in CHANGELOG.md. Shall I open the PR?";
/// The reply the fake summarizer suggests to every question.
pub const SUGGESTED: &str = "Yes, open the PR.";
/// What the fake `whisper-server` hears in every clip, as the dictated
/// message should read.
pub const DICTATED: &str = "Run the release checklist next.";
/// [`DICTATED`] as whisper.cpp's server writes it: one line per segment,
/// each starting with a space only where it starts a word. The segments
/// here split a word and come before a full stop, as real ones do.
pub const WHISPER_TEXT: &str = " Run the re\nlease checklist\n next\n.\n";
/// The paragraph before [`DONE_REPLY`] in [`DONE`]'s reply: a `!` command
/// for its session ([`DONE_COMMAND`]) and a decoy for another terminal
/// ([`DONE_DECOY`]), so terminal mode offers both.
pub const DONE_COMMANDS: &str = "Before I open it, run `! git log --oneline -5` here so I can \
     check the history, or `git log --stat` in another terminal to read it yourself.";
/// The command [`DONE_COMMANDS`] asks for in the session.
pub const DONE_COMMAND: &str = "git log --oneline -5";
/// The decoy [`DONE_COMMANDS`] offers alongside.
pub const DONE_DECOY: &str = "git log --stat";
/// What the user asked [`DONE`] in its last turn.
pub const DONE_PROMPT: &str = "Draft the release notes for 0.3.";
/// What the user asked [`DONE`] in its first, long turn (before `/compact`).
pub const DONE_LONG_PROMPT: &str =
    "Refactor the parser's error type into an enum and update every caller.";
/// A prompt the user queued while [`DONE`] worked: theirs, in the last turn.
pub const DONE_QUEUED: &str = "Mention the parser fix too.";
/// A subagent's report in [`DONE`]'s transcript: Claude Code records it as
/// user input, but the thread must not show it as the user's.
pub const DONE_REPORT: &str = "The changelog has no entry for the parser fix.";
/// How the thread labels [`DONE_REPORT`].
pub const DONE_REPORT_LABEL: &str = "Report from an agent (changelog-check)";
/// How the thread labels a background task's notification.
pub const DONE_TASK_LABEL: &str =
    "Background command \"cargo test -p widget\" completed (exit code 0)";
/// How the thread labels the `!` command the user ran.
pub const DONE_SHELL_LABEL: &str = "You ran `git status --short`";
/// Text Claude Code injects as user input that must never show: the
/// compact summary, the slash-command caveat, a system reminder and a task
/// notification's raw tags.
pub const INJECTED: [&str; 4] = [
    "This session is being continued",
    "Caveat: The messages below",
    "The user ran a shell command",
    "<task-notification>",
];
/// The headline the fake summarizer gives every turn.
pub const HEADLINE: &str = "Drafted the 0.3 release notes.";
/// The TL;DR outcome the fake summarizer gives every turn.
pub const TLDR_OUTCOME: &str = "Release notes drafted; nothing left to decide.";
/// The status line the fake summarizer gives a working agent.
pub const STATUS_LINE: &str = "Working through the docs";
/// The project the phone may start new agents in.
pub const SPAWN_PROJECT: &str = "gizmo";

/// [`World::reality`]: a working Claude agent herdr reports with no
/// session id and no name (it is known by its terminal title), as after a
/// restart: the bridge matches its transcript by folder.
pub const NO_SESSION: &str = "Greenhouse controller brief";
/// What [`NO_SESSION`] said last: in the newest transcript in its folder.
pub const NO_SESSION_REPLY: &str = "Wiring the greenhouse fan controller now.";
/// [`World::reality`]: an orchestrator agent, finished, in the swarm's
/// quiet workspace: its finished turn is not news for the user.
pub const SWARM: &str = "impl-t41b";
/// The swarm's herdr workspace label (quiet when done: the bridge's
/// `[push]` lists it).
pub const SWARM_WORKSPACE: &str = "agent-swarm";
/// [`World::reality`]: one of the user's agents, finished, unnamed.
pub const USER_DONE: &str = "Soil sensor integration";
/// [`World::reality`]: a Codex agent at its command approval dialog.
pub const CODEX: &str = "codex-hello";
/// [`CODEX`]'s pane.
pub const CODEX_PANE: &str = "w6:p9";

/// [`World::restarted`]: an agent herdr could not restore, its folder gone.
pub const UNRESTORED: &str = "old-checkout";
/// [`World::restarted`]: a resumed agent, still booting.
pub const RESUMED: &str = "greenhouse-notes";
/// [`RESUMED`]'s pane.
pub const RESUMED_PANE: &str = "w1:p21";

/// [`World::long_threads`]: a finished agent whose thread is long enough
/// to scroll through many screens (and more than one page of items).
pub const LONG: &str = "sweep-errors";
/// [`LONG`]'s pane.
pub const LONG_PANE: &str = "w2:p5";
/// Turns in each long transcript.
pub const LONG_TURNS: u32 = 60;
/// What [`LONG`] said last.
pub const LONG_LAST: &str = "The sweep is finished: every module reports typed errors now.";
/// A word only [`LONG`]'s prompts of turns [`LONG_WORD_TURNS`] use: the
/// newest is in the window the thread shows at first, the oldest far
/// above it.
pub const LONG_WORD: &str = "gondola";
/// The turns of [`LONG`] that say [`LONG_WORD`].
pub const LONG_WORD_TURNS: [u32; 2] = [3, 45];
/// [`World::long_threads`]: a long past session no agent runs, in the
/// spawn project, so it can be searched for and resumed.
pub const PAST_SESSION: &str = "0e2e0000-0000-4000-8000-0000000000c1";
/// A word only [`PAST_SESSION`]'s third turn uses: a search for it hits
/// that turn, far above the session's end.
pub const PAST_WORD: &str = "zeppelin";
/// What [`PAST_SESSION`] said last.
pub const PAST_LAST: &str = "The audit is finished: every handler logs its failures now.";

/// A stand-in for `claude -p` (the bridge's `[tldr] claude`): answers each
/// structured request by its schema, so the bridge's TL;DRs, headlines and
/// status lines run end to end without a model, and never the real CLI.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
cat >/dev/null
case "$*" in
  *'"status_line"'*) out='{"status_line":"STATUS_LINE"}' ;;
  *'"headline"'*) out='{"headline":"HEADLINE"}' ;;
  *'"outcome"'*) out='{"outcome":"TLDR_OUTCOME","changed":[],"decide":null,"risks":[]}' ;;
  *) out='{"suggestions":["SUGGESTED"]}' ;;
esac
printf '{"type":"result","subtype":"success","is_error":false,"structured_output":%s}\n' "$out"
"#;

/// A synthetic Claude Code permission prompt, as herdr's `agent.read`
/// returns it; above the dialog, a timer that moves on every read.
const PERMISSION_SCREEN: &str = "\
⏺ I'll run the bridge tests to check the change.

⏺ Bash(cargo nextest run -p bridge)
  ⎿  Running… ({tick}s)

────────────────────────────────────────────────────────────────────────────────
 Bash command

   cargo nextest run -p bridge
   Run the bridge tests

 Do you want to proceed?
 ❯ 1. Yes
   2. Yes, and don't ask again for cargo nextest run commands in
      /home/dev/git/passporter
   3. No, and tell Claude what to do differently (esc)
";

/// The finished agent's transcript: every record kind Claude Code writes.
const REALISTIC: &str = include_str!("../../crates/transcripts/tests/fixtures/realistic.jsonl");
/// The folder and session `REALISTIC` was written for.
const REALISTIC_CWD: &str = "/home/dev/git/widget";
const REALISTIC_SESSION: &str = "0e2e0000-0000-4000-8000-000000000003";

/// A real Codex 0.166 rollout (declined approval) and its dialog screen.
const CODEX_ROLLOUT: &str = include_str!(
    "../../crates/transcripts/tests/fixtures/codex/interactive_declined_approval.jsonl"
);
const CODEX_SESSION: &str = "01a1bb6f-45a9-7332-adc0-fd8600af2b96";
const CODEX_CWD: &str = "/work/codex-probe";
const CODEX_SCREEN: &str =
    include_str!("../../crates/bridge/src/pending/fixtures/codex_0_166_command_approval.txt");

/// The projects without worktrees in [`World::worktrees`], oldest first.
pub const SINGLES: [&str; 5] = ["anvil", "bellows", "crucible", "forge", "loom"];
/// The project with many worktrees in [`World::worktrees`]: `orchard-01`
/// and so on, [`ORCHARD_TREES`] of them.
pub const ORCHARD: &str = "orchard";
/// How many worktrees [`ORCHARD`] has: more than fit on the phone at once.
pub const ORCHARD_TREES: usize = 30;
/// The worktree of [`ORCHARD`] last worked in.
pub const ORCHARD_LATEST: &str = "orchard-07";
/// The project with one worktree in [`World::worktrees`].
pub const KILN: &str = "kiln";
/// The worktree of [`KILN`].
pub const KILN_TREE: &str = "kiln-glaze";

/// An empty commit, by nobody in particular.
const COMMIT: [&str; 10] = [
    "-c",
    "user.name=e2e",
    "-c",
    "user.email=e2e@example.com",
    "-c",
    "commit.gpgsign=false",
    "commit",
    "--quiet",
    "--allow-empty",
    "--message=work",
];

/// Runs `git args` in `folder`, whatever repository the tests run in.
fn git(folder: &Path, args: &[&str]) -> std::io::Result<()> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(folder)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// The fixture world under one scratch directory: repos (agent cwds), a
/// Claude projects dir and a Codex sessions dir with their transcripts.
#[derive(Debug)]
pub struct World {
    /// The fake agents, in herdr's order.
    pub agents: Vec<FakeAgent>,
    /// herdr's workspaces: id and label.
    pub workspaces: Vec<(String, String)>,
    /// The Claude projects dir to give the bridge.
    pub projects_dir: PathBuf,
    /// The Codex sessions dir to give the bridge.
    pub codex_dir: PathBuf,
    /// The projects the phone may start new agents in: name and folder.
    /// The rig's runbook runs in the first.
    pub spawn_projects: Vec<(String, PathBuf)>,
    /// The folder whose git repositories it may start them in too
    /// (`[spawn] projects_root`).
    pub spawn_root: Option<PathBuf>,
    /// The fake `claude` executable to give the bridge.
    pub claude: PathBuf,
    /// What the fake `whisper-server` hears in every clip, in its wire
    /// shape (see [`WHISPER_TEXT`]).
    pub heard: String,
}

impl World {
    /// The everyday world: one agent blocked ([`BLOCKED`]), one working
    /// ([`WORKING`]) and one finished ([`DONE`]), all named. The working
    /// one runs with hooks off, so herdr names no session for it: the
    /// bridge matches its transcript by folder.
    pub fn create(root: &Path) -> std::io::Result<Self> {
        let repos = root.join("repos");
        let mut world = Self {
            agents: Vec::new(),
            workspaces: vec![
                ("w1".to_owned(), "widget".to_owned()),
                ("w2".to_owned(), "releases".to_owned()),
            ],
            projects_dir: root.join("claude-projects"),
            codex_dir: root.join("codex-sessions"),
            spawn_projects: vec![(SPAWN_PROJECT.to_owned(), repos.join(SPAWN_PROJECT))],
            spawn_root: None,
            claude: root.join("fake-claude"),
            heard: WHISPER_TEXT.to_owned(),
        };
        let mut blocked = FakeAgent::claude(
            BLOCKED_PANE,
            BLOCKED,
            Status::Blocked,
            "0e2e0000-0000-4000-8000-000000000001",
            repos.join("widget"),
        );
        PERMISSION_SCREEN.clone_into(&mut blocked.screen);
        let working_file = FakeAgent::claude(
            WORKING_PANE,
            WORKING,
            Status::Working,
            "0e2e0000-0000-4000-8000-000000000002",
            repos.join("gadget"),
        );
        let working = FakeAgent {
            session: None,
            ..working_file.clone()
        };
        let done = FakeAgent::claude(
            DONE_PANE,
            DONE,
            Status::Done,
            REALISTIC_SESSION,
            repos.join("widget"),
        );
        world.claude_transcript(
            &blocked,
            &simple_transcript(&blocked, "Carry on.", "On it."),
        )?;
        world.claude_transcript(
            &working_file,
            &simple_transcript(&working_file, "Carry on.", "On it."),
        )?;
        world.claude_transcript(&done, &realistic_transcript(&done))?;
        world.agents = vec![blocked, working, done];
        for (_, folder) in &world.spawn_projects {
            std::fs::create_dir_all(folder)?;
        }
        std::fs::create_dir_all(&world.codex_dir)?;
        std::fs::write(
            &world.claude,
            FAKE_CLAUDE
                .replace("STATUS_LINE", STATUS_LINE)
                .replace("HEADLINE", HEADLINE)
                .replace("TLDR_OUTCOME", TLDR_OUTCOME)
                .replace("SUGGESTED", SUGGESTED),
        )?;
        std::fs::set_permissions(&world.claude, std::fs::Permissions::from_mode(0o755))?;
        Ok(world)
    }

    /// The everyday world plus agents as herdr reports them on a busy
    /// day: [`NO_SESSION`] (working, no session id, no name),
    /// [`SWARM`] (finished, in [`SWARM_WORKSPACE`], no session id),
    /// [`USER_DONE`] (finished, unnamed) and [`CODEX`] (a Codex agent at
    /// its approval dialog, with its rollout).
    pub fn reality(root: &Path) -> std::io::Result<Self> {
        let mut world = Self::create(root)?;
        let repos = root.join("repos");
        world.workspaces.extend([
            ("w6".to_owned(), "greenhouse".to_owned()),
            ("wD".to_owned(), SWARM_WORKSPACE.to_owned()),
        ]);

        let no_session = FakeAgent {
            pane: "w6:p4".to_owned(),
            name: None,
            title: NO_SESSION.to_owned(),
            kind: Kind::Claude,
            status: Status::Working,
            session: None,
            cwd: repos.join("greenhouse-lead"),
            screen: "✻ Wiring… ({tick}s · esc to interrupt)\n".to_owned(),
        };
        // Its transcript exists (Claude writes one whatever herdr knows);
        // only the session id is missing.
        let file = FakeAgent {
            session: Some("0e2e0000-0000-4000-8000-0000000000b1".to_owned()),
            ..no_session.clone()
        };
        world.claude_transcript(
            &file,
            &simple_transcript(&file, "Wire the fan controller.", NO_SESSION_REPLY),
        )?;

        let swarm = FakeAgent {
            pane: "wD:p7".to_owned(),
            name: Some(SWARM.to_owned()),
            title: "T41B: Load-robust integration tests".to_owned(),
            kind: Kind::Claude,
            status: Status::Done,
            session: None,
            cwd: repos.join("agent-swarm"),
            screen: "> \n".to_owned(),
        };
        let user_done = FakeAgent {
            pane: "w6:p8".to_owned(),
            name: None,
            title: USER_DONE.to_owned(),
            kind: Kind::Claude,
            status: Status::Done,
            session: Some("0e2e0000-0000-4000-8000-0000000000b2".to_owned()),
            cwd: repos.join("greenhouse"),
            screen: "> \n".to_owned(),
        };
        world.claude_transcript(
            &user_done,
            &simple_transcript(
                &user_done,
                "Add the soil sensor.",
                "The soil sensor reports.",
            ),
        )?;

        let codex = FakeAgent {
            pane: CODEX_PANE.to_owned(),
            name: Some(CODEX.to_owned()),
            title: CODEX.to_owned(),
            kind: Kind::Codex,
            status: Status::Blocked,
            session: Some(CODEX_SESSION.to_owned()),
            cwd: repos.join("codex-probe"),
            screen: CODEX_SCREEN.to_owned(),
        };
        let day = world.codex_dir.join("2026/11/08");
        std::fs::create_dir_all(&day)?;
        std::fs::create_dir_all(&codex.cwd)?;
        std::fs::write(
            day.join(format!("rollout-2026-11-08T13-53-14-{CODEX_SESSION}.jsonl")),
            CODEX_ROLLOUT.replace(CODEX_CWD, &codex.cwd.to_string_lossy()),
        )?;
        std::fs::create_dir_all(&swarm.cwd)?;
        world.agents.extend([no_session, swarm, user_done, codex]);
        Ok(world)
    }

    /// The everyday world as herdr reports it just after a restart, plus
    /// [`UNRESTORED`] (listed, but not running) and [`RESUMED`] (its turn
    /// finished before the restart; `unknown` until Claude has booted).
    pub fn restarted(root: &Path) -> std::io::Result<Self> {
        let mut world = Self::create(root)?;
        let repos = root.join("repos");
        let unrestored = FakeAgent::claude(
            "w1:p20",
            UNRESTORED,
            Status::Unrestored,
            "0e2e0000-0000-4000-8000-0000000000d0",
            repos.join("old-checkout"),
        );
        let resumed = FakeAgent::claude(
            RESUMED_PANE,
            RESUMED,
            Status::Unknown,
            "0e2e0000-0000-4000-8000-0000000000d1",
            repos.join("greenhouse"),
        );
        world.claude_transcript(
            &resumed,
            &simple_transcript(&resumed, "Add the soil sensor.", "The soil sensor reports."),
        )?;
        world.agents.extend([unrestored, resumed]);
        Ok(world)
    }

    /// The everyday world plus long threads: [`LONG`] (finished, its
    /// transcript [`LONG_TURNS`] turns of prose and tool calls, ending
    /// with [`LONG_LAST`]) and [`PAST_SESSION`], a past session as long,
    /// in the spawn project, that no agent runs (ending with
    /// [`PAST_LAST`], with [`PAST_WORD`] in its third turn).
    pub fn long_threads(root: &Path) -> std::io::Result<Self> {
        let mut world = Self::create(root)?;
        let repos = root.join("repos");
        let long = FakeAgent::claude(
            LONG_PANE,
            LONG,
            Status::Done,
            "0e2e0000-0000-4000-8000-0000000000c0",
            repos.join("sweep"),
        );
        world.claude_transcript(
            &long,
            &long_transcript(&long, LONG_LAST, Some((LONG_WORD, &LONG_WORD_TURNS))),
        )?;
        // Only its transcript: no agent runs it.
        let past = FakeAgent::claude(
            "w9:p9",
            "past",
            Status::Done,
            PAST_SESSION,
            repos.join(SPAWN_PROJECT),
        );
        world.claude_transcript(
            &past,
            &long_transcript(&past, PAST_LAST, Some((PAST_WORD, &[3]))),
        )?;
        // Written a day ago: the index leaves files still being written.
        std::fs::File::options()
            .write(true)
            .open(world.transcript_file(&past))?
            .set_modified(SystemTime::now() - Duration::from_hours(24))?;
        world.agents.push(long);
        Ok(world)
    }

    /// The everyday world plus a projects root of real git repositories:
    /// [`SINGLES`], older than [`ORCHARD`] with its [`ORCHARD_TREES`] linked
    /// worktrees and [`KILN`] with one, [`KILN_TREE`]. The latest work is a
    /// commit in [`ORCHARD_LATEST`], so its project comes first. `kiln` and
    /// `orchard` are the only projects with worktrees.
    pub fn worktrees(root: &Path) -> std::io::Result<Self> {
        let mut world = Self::create(root)?;
        let git_root = root.join("git");
        for name in SINGLES.into_iter().chain([KILN, ORCHARD]) {
            let repo = git_root.join(name);
            std::fs::create_dir_all(&repo)?;
            git(&repo, &["init", "--quiet"])?;
            git(&repo, &COMMIT)?;
        }
        git(
            &git_root.join(KILN),
            &["worktree", "add", "--quiet", &format!("../{KILN_TREE}")],
        )?;
        for n in 1..=ORCHARD_TREES {
            let path = format!("../{ORCHARD}-{n:02}");
            git(
                &git_root.join(ORCHARD),
                &["worktree", "add", "--quiet", &path],
            )?;
        }
        git(&git_root.join(ORCHARD_LATEST), &COMMIT)?;
        world.spawn_root = Some(git_root);
        Ok(world)
    }

    /// The workspaces as [`herdr::FakeHerdr::serve`] takes them.
    #[must_use]
    pub fn workspace_labels(&self) -> Vec<(&str, &str)> {
        self.workspaces
            .iter()
            .map(|(id, label)| (id.as_str(), label.as_str()))
            .collect()
    }

    /// Where Claude Code keeps `agent`'s transcript:
    /// `<projects>/<cwd slug>/<session>.jsonl`.
    #[must_use]
    pub fn transcript_file(&self, agent: &FakeAgent) -> PathBuf {
        let slug: String = agent
            .cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let session = agent.session.as_deref().unwrap_or("unknown-session");
        self.projects_dir
            .join(slug)
            .join(format!("{session}.jsonl"))
    }

    /// Writes `jsonl` as `agent`'s transcript ([`Self::transcript_file`]),
    /// creating its folder too.
    fn claude_transcript(&self, agent: &FakeAgent, jsonl: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(&agent.cwd)?;
        let file = self.transcript_file(agent);
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(file, jsonl)
    }

    /// Writes a past Claude session that no agent runs: `session` in
    /// `cwd`, saying `prompt` then `reply`, its transcript last written
    /// `ago` (the history index leaves files written in the last minute
    /// for a later sync).
    ///
    /// # Errors
    /// If a folder or the file can't be written.
    pub fn past_session(
        &self,
        cwd: PathBuf,
        session: &str,
        prompt: &str,
        reply: &str,
        ago: Duration,
    ) -> std::io::Result<()> {
        let agent = FakeAgent::claude("", "", Status::Done, session, cwd);
        self.claude_transcript(&agent, &simple_transcript(&agent, prompt, reply))?;
        std::fs::File::options()
            .write(true)
            .open(self.transcript_file(&agent))?
            .set_modified(SystemTime::now() - ago)
    }

    /// Appends one message to `agent`'s transcript as Claude Code writes
    /// it while the agent runs: `text` typed by the user if `typed`, else
    /// the agent's reply (a finished one).
    ///
    /// # Errors
    /// If the transcript can't be read or appended to.
    pub fn append_message(
        &self,
        agent: &FakeAgent,
        typed: bool,
        text: &str,
    ) -> std::io::Result<()> {
        use std::io::Write as _;

        let file = self.transcript_file(agent);
        // Numbered after what the transcript holds, so every record's id is
        // its own.
        let n = std::fs::read_to_string(&file)?.lines().count();
        let mut line = json!({
            "parentUuid": null,
            "isSidechain": false,
            "userType": "external",
            "cwd": agent.cwd,
            "sessionId": agent.session,
            "version": "2.1.317",
            "gitBranch": "main",
            "type": if typed { "user" } else { "assistant" },
            "uuid": format!("00000000-0000-4000-8000-{:012x}", 0xe000 + n),
            "timestamp": format!("2026-11-07T10:{:02}:{:02}.000Z", (n / 60) % 60, n % 60),
        });
        if typed {
            line["message"] = json!({"role": "user", "content": text});
            line["origin"] = json!({"kind": "human"});
        } else {
            line["requestId"] = json!(format!("req_e2e_{n}"));
            line["message"] = json!({
                "id": format!("msg_e2e_{n}"),
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn",
                "stop_sequence": null,
            });
        }
        let mut out = std::fs::OpenOptions::new().append(true).open(file)?;
        writeln!(out, "{line}")
    }
}

/// [`REALISTIC`], moved to `agent`'s folder and session.
fn realistic_transcript(agent: &FakeAgent) -> String {
    REALISTIC
        .replace(REALISTIC_CWD, &agent.cwd.to_string_lossy())
        .replace(
            REALISTIC_SESSION,
            agent.session.as_deref().unwrap_or(REALISTIC_SESSION),
        )
}

/// [`LONG_TURNS`] turns in Claude Code's transcript shape, each a prompt,
/// a remark, a `Bash` call and its result, and a reply of a few
/// paragraphs; the last reply is `last`. `word`, if any, is in the prompts
/// of the turns it names only.
fn long_transcript(agent: &FakeAgent, last: &str, word: Option<(&str, &[u32])>) -> String {
    let mut lines = Vec::new();
    let mut parent: Option<String> = None;
    let mut n = 0_u32;
    let mut record = |kind: &str, (key, body): (&str, Value), extra: Option<(&str, Value)>| {
        n += 1;
        let uuid = format!("00000000-0000-4000-8000-{n:012x}");
        let (minute, second) = (n / 60, n % 60);
        let mut line = json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "entrypoint": "cli",
            "cwd": agent.cwd,
            "sessionId": agent.session,
            "version": "2.1.317",
            "gitBranch": "main",
            "type": kind,
            "uuid": uuid,
            "timestamp": format!(
                "2026-11-07T{:02}:{:02}:{second:02}.000Z",
                9 + minute / 60,
                minute % 60
            ),
        });
        line[key] = body;
        if let Some((key, value)) = extra {
            line[key] = value;
        }
        lines.push(line.to_string());
        parent = Some(uuid);
    };
    let said = |id: String, content: Value, stop: &str| {
        json!({
            "model": "claude-opus-5-5", "id": id, "type": "message", "role": "assistant",
            "content": content, "stop_reason": stop, "stop_sequence": null,
        })
    };
    for turn in 1..=LONG_TURNS {
        let topic = match word {
            Some((word, turns)) if turns.contains(&turn) => format!(" (the {word} module)"),
            _ => String::new(),
        };
        let prompt = format!(
            "Step {turn}: go through module {turn}{topic} and replace stringly errors with typed ones."
        );
        record(
            "user",
            ("message", json!({"role": "user", "content": prompt})),
            Some(("origin", json!({"kind": "human"}))),
        );
        let remark = json!([{"type": "text", "text": format!("Looking at module {turn} first.")}]);
        record(
            "assistant",
            ("message", said(format!("msg_{turn}a"), remark, "tool_use")),
            Some(("requestId", json!(format!("req_{turn}a")))),
        );
        let tool = format!("toolu_{turn:04}");
        let call = json!([{
            "type": "tool_use", "id": tool, "name": "Bash",
            "input": {"command": format!("rg -n 'Error' src/m{turn}"), "description": "Find error uses"},
            "caller": {"type": "direct"},
        }]);
        record(
            "assistant",
            ("message", said(format!("msg_{turn}b"), call, "tool_use")),
            Some(("requestId", json!(format!("req_{turn}b")))),
        );
        let result = json!([{
            "tool_use_id": tool, "type": "tool_result",
            "content": format!("src/m{turn}/mod.rs:12:pub struct M{turn}Error(String);"),
        }]);
        record(
            "user",
            ("message", json!({"role": "user", "content": result})),
            None,
        );
        let reply = if turn == LONG_TURNS {
            last.to_owned()
        } else {
            format!(
                "Module {turn} now returns `M{turn}Error`, an enum with a variant per failure.\n\n\
                 Each caller matches on the variants instead of parsing the message, and the \
                 tests cover every variant.\n\n\
                 Next I'll move on to module {} unless you want changes here first.",
                turn + 1
            )
        };
        let reply = json!([{"type": "text", "text": reply}]);
        record(
            "assistant",
            ("message", said(format!("msg_{turn}c"), reply, "end_turn")),
            Some(("requestId", json!(format!("req_{turn}c")))),
        );
    }
    lines.join("\n") + "\n"
}

/// One user turn and one assistant reply, in Claude Code's transcript shape.
fn simple_transcript(agent: &FakeAgent, prompt: &str, reply: &str) -> String {
    let common = |uuid: &str, parent: Option<&str>, kind: &str, at: &str| {
        json!({
            "parentUuid": parent,
            "isSidechain": false,
            "userType": "external",
            "cwd": agent.cwd,
            "sessionId": agent.session,
            "version": "2.1.317",
            "gitBranch": "main",
            "type": kind,
            "uuid": uuid,
            "timestamp": at,
        })
    };
    let mut user = common(
        "00000000-0000-4000-8000-0000000000a1",
        None,
        "user",
        "2026-11-07T09:00:01.000Z",
    );
    user["message"] = json!({"role": "user", "content": prompt});
    user["origin"] = json!({"kind": "human"});
    let mut assistant = common(
        "00000000-0000-4000-8000-0000000000a2",
        Some("00000000-0000-4000-8000-0000000000a1"),
        "assistant",
        "2026-11-07T09:00:05.000Z",
    );
    assistant["requestId"] = json!("req_e2e");
    assistant["message"] = json!({
        "id": "msg_e2e",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-5-5",
        "content": [{"type": "text", "text": reply}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
    });
    format!("{user}\n{assistant}\n")
}
