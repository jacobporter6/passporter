//! One thread row as rendered: messages as safe Markdown
//! ([`crate::ui::markdown`]), long assistant messages folded to their
//! first lines, tool calls and diffs collapsed to one line with plain-text
//! bodies, and runs of tool calls folded into one row ([`ToolGroup`]).

use std::collections::HashMap;

use leptos::html;
use leptos::prelude::*;
use protocol::{ThreadContent, ThreadCursor, ThreadEpoch, ThreadItem, ToolStatus, TurnIndex};

use super::group::estimated_lines;
use crate::ui::markdown::{LinkPrompt, Markdown, visible_code};

/// Longest diff body rendered, in lines.
const MAX_DIFF_LINES: usize = 400;
/// Lines a folded message shows (`.msg-folded` in `app.css` clips to the
/// same).
const FOLD_LINES: usize = 6;
/// A message folds only when that hides at least this many more lines: a
/// "Show more" that reveals one line is noise.
const FOLD_SLACK: usize = 2;
/// The class that folds a message.
const FOLDED: &str = "msg-folded";

/// The user's fold choices by cursor, for one numbering of the thread.
#[derive(Debug, Default)]
pub(super) struct FoldMemory {
    epoch: Option<ThreadEpoch>,
    open: HashMap<ThreadCursor, bool>,
    /// Turns the user opened with "Show full turn". Turn numbers come from
    /// the transcript, so they outlive a new numbering of cursors.
    pub(super) opened: Vec<TurnIndex>,
}

impl FoldMemory {
    /// Forgets every fold choice when the thread's numbering changes: cursors
    /// are reused after `/clear` or a bridge restart.
    pub(super) fn follow_epoch(&mut self, epoch: Option<&ThreadEpoch>) {
        if let Some(epoch) = epoch
            && self.epoch.as_ref() != Some(epoch)
        {
            self.epoch = Some(epoch.clone());
            self.open.clear();
        }
    }
}

/// Where a foldable row finds whether it is open.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fold {
    /// The row's first cursor.
    pub(super) cursor: ThreadCursor,
    /// The row's turn.
    pub(super) turn: TurnIndex,
    /// The user's choices.
    pub(super) folds: StoredValue<FoldMemory>,
    /// Rows of this turn and later start open.
    pub(super) open_turn: Memo<Option<TurnIndex>>,
    /// The item the view is at (opened at, or found): it starts open too.
    pub(super) target: Memo<Option<ThreadCursor>>,
}

/// A foldable row's open state: the user's choice once made (kept for the
/// agent screen's life), else open from the open turn on, or while the
/// view is at it.
#[derive(Debug, Clone, Copy)]
struct FoldState {
    fold: Fold,
    choice: RwSignal<Option<bool>>,
}

impl FoldState {
    fn new(fold: Fold) -> Self {
        let choice = fold.folds.with_value(|f| f.open.get(&fold.cursor).copied());
        Self {
            fold,
            choice: RwSignal::new(choice),
        }
    }

    /// Whether the row is open (tracked).
    fn is_open(self) -> bool {
        self.choice.get().unwrap_or_else(|| {
            self.fold.target.get() == Some(self.fold.cursor)
                || self
                    .fold
                    .open_turn
                    .get()
                    .is_some_and(|from| self.fold.turn >= from)
        })
    }

    /// Opens or folds the row as the user asked; restating the current
    /// state (a `toggle` event for a state set here) is not a choice.
    fn set(self, open: bool) {
        if open != untrack(|| self.is_open()) {
            self.choice.set(Some(open));
            self.fold
                .folds
                .update_value(|f| _ = f.open.insert(self.fold.cursor, open));
        }
    }
}

/// What a tool group's row says it holds: `Bash ×3, Edit ×2`, most used
/// first (ties in order of first use).
fn tally<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    // (name, count, first use), kept in order as it fills: an entry moves
    // left past neighbours it now outranks (no sort, which costs WASM size).
    let mut counts: Vec<(&str, usize, usize)> = Vec::new();
    for name in names {
        let mut at = counts
            .iter()
            .position(|&(n, ..)| n == name)
            .unwrap_or_else(|| {
                counts.push((name, 0, counts.len()));
                counts.len() - 1
            });
        counts[at].1 += 1;
        let outranks = |a: (&str, usize, usize), b: (&str, usize, usize)| {
            a.1 > b.1 || (a.1 == b.1 && a.2 < b.2)
        };
        while at > 0 && outranks(counts[at], counts[at - 1]) {
            counts.swap(at - 1, at);
            at -= 1;
        }
    }
    counts
        .into_iter()
        .map(|(name, count, _)| {
            if count == 1 {
                name.to_owned()
            } else {
                format!("{name} ×{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The status a tool group shows: running while any call runs, else failed
/// if any failed, else succeeded if all did.
fn group_status(statuses: impl IntoIterator<Item = ToolStatus>) -> ToolStatus {
    let statuses: Vec<ToolStatus> = statuses.into_iter().collect();
    if statuses.contains(&ToolStatus::Running) {
        ToolStatus::Running
    } else if statuses.contains(&ToolStatus::Error) {
        ToolStatus::Error
    } else if statuses.iter().all(|s| *s == ToolStatus::Ok) {
        ToolStatus::Ok
    } else {
        ToolStatus::Unknown
    }
}

/// Whether an assistant message is long enough to fold.
fn is_long(text: &str) -> bool {
    estimated_lines(text) > FOLD_LINES + FOLD_SLACK
}

/// One thread entry.
/// One thread entry as a view.
pub(super) fn item(item: ThreadItem, links: LinkPrompt, fold: Fold) -> AnyView {
    view! { <Item item=item links=links fold=fold /> }.into_any()
}

/// A run of tool calls as a view (see [`ToolGroup`]).
pub(super) fn tool_group(calls: Vec<ThreadItem>, links: LinkPrompt, fold: Fold) -> AnyView {
    view! { <ToolGroup calls=calls links=links fold=fold /> }.into_any()
}

#[component]
fn Item(item: ThreadItem, links: LinkPrompt, fold: Fold) -> impl IntoView {
    match shown(item.content) {
        ThreadContent::User { text } => view! {
            <div class="msg msg-user"><div class="msg-text"><Markdown source=text links=links /></div></div>
        }
        .into_any(),
        ThreadContent::Assistant { text } if is_long(&text) => {
            view! { <LongMessage text=text links=links fold=fold /> }.into_any()
        }
        ThreadContent::Assistant { text } => view! {
            <div class="msg msg-assistant"><div class="msg-text"><Markdown source=text links=links /></div></div>
        }
        .into_any(),
        ThreadContent::Tool {
            name,
            input,
            output,
            status,
        } => view! { <ToolCall name=name input=input output=output status=status /> }.into_any(),
        ThreadContent::Diff {
            path,
            added,
            removed,
            patch,
        } => view! { <Diff path=path added=added removed=removed patch=patch /> }.into_any(),
        ThreadContent::Aside { label, text } => aside(label, text),
        ThreadContent::Unknown => ().into_any(),
    }
}

/// What the user did not type, though Claude Code recorded it as theirs (a
/// relayed message, their own shell command): one muted line, never a
/// message bubble, that opens to `body` (plain text) when there is one.
fn aside(head: String, body: String) -> AnyView {
    let (head, body) = aside_text(head, body);
    let body = body.map(|b| view! { <pre class="aside-text">{b}</pre> });
    view! {
        <details class="aside">
            <summary class="aside-summary"><span class="aside-head">"↳ "{head}</span></summary>
            {body}
        </details>
    }
    .into_any()
}

/// An aside's line and body as shown: plain text with hidden characters
/// replaced (design §8), and no body when it would be blank.
fn aside_text(head: String, body: String) -> (String, Option<String>) {
    let body = (!body.trim().is_empty()).then(|| visible_code(body));
    (visible_code(head), body)
}

/// A long assistant message, folded to its first lines with a fade and
/// "Show more". It is measured once, folded, after mount: one that fits
/// anyway (a wide screen) shows whole, with no button.
#[component]
fn LongMessage(text: String, links: LinkPrompt, fold: Fold) -> impl IntoView {
    let state = FoldState::new(fold);
    let fits = RwSignal::new(false);
    let body = NodeRef::<html::Div>::new();
    // Tracks nothing: runs once, after mount. The frame may come after the
    // message is gone (the user left the agent): then it does nothing.
    Effect::new(move |_| {
        request_animation_frame(move || {
            let Some(el) = body.try_get_untracked().flatten() else {
                return;
            };
            // Hidden behind its turn's toggle: nothing to measure, so it
            // keeps its "Show more".
            if el.client_height() == 0 {
                return;
            }
            let classes = el.class_list();
            let folded = classes.contains(FOLDED);
            let _ = classes.add_1(FOLDED);
            let whole = el.scroll_height() <= el.client_height() + 1;
            if !folded {
                let _ = classes.remove_1(FOLDED);
            }
            if whole {
                let _ = fits.try_set(true);
            }
        });
    });
    let open = move || state.is_open();
    let toggle = move |_| state.set(!untrack(open));
    view! {
        <div class="msg msg-assistant">
            <div class="msg-text" class:msg-folded=move || !open() && !fits.get() node_ref=body>
                <Markdown source=text links=links />
            </div>
            <button type="button" class="msg-more" hidden=move || fits.get() aria-expanded=move || open().to_string() on:click=toggle>
                {move || if open() { "Show less" } else { "Show more" }}
            </button>
        </div>
    }
}

/// Two or more consecutive tool calls as one row (`5 tool calls`, `Bash
/// ×3, Edit ×2`) that opens to their one-line summaries.
#[component]
fn ToolGroup(calls: Vec<ThreadItem>, links: LinkPrompt, fold: Fold) -> impl IntoView {
    let mut names = Vec::with_capacity(calls.len());
    let mut statuses = Vec::with_capacity(calls.len());
    for call in &calls {
        if let ThreadContent::Tool { name, status, .. } = &call.content {
            names.push(visible_code(name.clone()));
            statuses.push(*status);
        }
    }
    let (mark, class, label) = status_mark(group_status(statuses));
    let count = format!("{} tool calls", calls.len());
    let tools = tally(names.iter().map(String::as_str));
    let state = FoldState::new(fold);
    let inner = calls
        .into_iter()
        .map(|call| view! { <li><Item item=call links=links fold=fold /></li> })
        .collect_view();
    view! {
        <details
            class=format!("tool tool-group {class}")
            prop:open=move || state.is_open()
            on:toggle=move |ev| state.set(event_target::<web_sys::Element>(&ev).has_attribute("open"))
        >
            <summary class="tool-summary">
                <span class="tool-name">{count}</span>
                <span class="tool-line">{tools}</span>
                <span class="tool-mark" role="img" aria-label=label>{mark}</span>
            </summary>
            <ol class="tool-group-items" role="list">{inner}</ol>
        </details>
    }
}

/// A tool status as its mark, CSS class and spoken label.
const fn status_mark(status: ToolStatus) -> (&'static str, &'static str, &'static str) {
    match status {
        ToolStatus::Ok => ("✓", "tool-ok", "succeeded"),
        ToolStatus::Error => ("✗", "tool-error", "failed"),
        ToolStatus::Running => ("", "tool-running", "running"),
        ToolStatus::Unknown => ("?", "tool-unknown", "status unknown"),
    }
}

#[component]
fn ToolCall(
    name: String,
    input: String,
    output: Option<String>,
    status: ToolStatus,
) -> impl IntoView {
    let (mark, class, label) = status_mark(status);
    let summary = tool_summary(&name, &input);
    view! {
        <details class=format!("tool {class}")>
            <summary class="tool-summary">
                <span class="tool-name">{name}</span>
                <span class="tool-line">{summary}</span>
                <span class="tool-mark" role="img" aria-label=label>{mark}</span>
            </summary>
            <pre class="code">{input}</pre>
            {output.filter(|o| !o.is_empty()).map(|o| view! { <pre class="code code-output">{o}</pre> })}
        </details>
    }
}

#[component]
fn Diff(path: String, added: u32, removed: u32, patch: Option<String>) -> impl IntoView {
    let lines: Vec<(&'static str, String)> = patch
        .as_deref()
        .unwrap_or_default()
        .lines()
        .take(MAX_DIFF_LINES)
        .map(|line| (diff_line_class(line), line.to_owned()))
        .collect();
    let has_patch = !lines.is_empty();
    view! {
        <details class="diff">
            <summary class="tool-summary">
                <span class="tool-line">{short_path(&path)}</span>
                <span class="diff-stat mono">
                    <span class="diff-added">{format!("+{added}")}</span>
                    " "
                    <span class="diff-removed">{format!("−{removed}")}</span>
                </span>
            </summary>
            // The summary keeps only the end of the path; the full one is here.
            <p class="diff-path">{path}</p>
            {if has_patch {
                view! {
                    <pre class="code diff-body">
                        {lines.into_iter().map(|(class, line)| view! { <span class=class>{line}"\n"</span> }).collect_view()}
                    </pre>
                }.into_any()
            } else {
                view! { <p class="thread-note">"Diff too large to show."</p> }.into_any()
            }}
        </details>
    }
}

/// `content` as the thread shows it: tool calls and diffs are plain text,
/// not Markdown, so their hidden characters are replaced here (an injected
/// U+202E could otherwise reorder a command or a file name; design §8).
/// Messages are cleaned by the Markdown parser; relayed messages and shell
/// commands by [`aside`].
fn shown(content: ThreadContent) -> ThreadContent {
    match content {
        ThreadContent::Tool {
            name,
            input,
            output,
            status,
        } => ThreadContent::Tool {
            name: visible_code(name),
            input: visible_code(input),
            output: output.map(visible_code),
            status,
        },
        ThreadContent::Diff {
            path,
            added,
            removed,
            patch,
        } => ThreadContent::Diff {
            path: visible_code(path),
            added,
            removed,
            patch: patch.map(visible_code),
        },
        other => other,
    }
}

/// The one line a collapsed tool call shows: what tool `name` ran or
/// touched, not the whole input (that is in the expanded body). The bridge
/// already reduces `input` to the command, path or pattern.
///
/// - File tools (`Edit`, `Read`, …) show the file: its name and parent
///   folder, so the line fits a phone;
/// - everything else, shell commands included, shows its input's first
///   line, with `…` when it goes on.
#[must_use]
fn tool_summary(name: &str, input: &str) -> String {
    let file_tool = matches!(
        name,
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit"
    );
    let input = input.trim();
    if file_tool && looks_like_path(input) {
        short_path(input)
    } else {
        first_line(input)
    }
}

/// Whether `text` (trimmed) can be a lone file path, not the bridge's JSON
/// fallback for an input it could not reduce: one line that does not open
/// a JSON object (`{"…` or `{}`). Template paths (`{{slug}}/x`) pass.
fn looks_like_path(text: &str) -> bool {
    let json_object = text
        .strip_prefix('{')
        .is_some_and(|rest| rest.trim_start().starts_with(['"', '}']));
    !text.is_empty() && !text.contains('\n') && !json_object
}

/// The first non-blank line of `text`, trimmed, with `…` if more follows.
fn first_line(text: &str) -> String {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first.to_owned()
    }
}

/// The last two components of `path` (`…/src/main.rs`), or the whole path
/// when it is that short already.
fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [.., parent, file] if parts.len() > 2 => format!("…/{parent}/{file}"),
        _ => path.to_owned(),
    }
}

/// The CSS class for one unified-diff line.
#[must_use]
fn diff_line_class(line: &str) -> &'static str {
    if line.starts_with("+++") || line.starts_with("---") {
        "diff-file"
    } else if line.starts_with('+') {
        "diff-add"
    } else if line.starts_with('-') {
        "diff-del"
    } else if line.starts_with("@@") {
        "diff-hunk"
    } else {
        "diff-ctx"
    }
}

#[cfg(test)]
mod tests {
    use protocol::{ThreadContent, ThreadCursor, ThreadEpoch, ToolStatus};

    use super::super::group::LINE_CHARS;
    use super::{
        FOLD_LINES, FOLD_SLACK, FoldMemory, aside_text, diff_line_class, estimated_lines,
        group_status, is_long, shown, tally, tool_summary as detail,
    };

    #[test]
    fn asides_are_plain_text_without_hidden_characters() {
        let (head, body) = aside_text(
            "Message from another session (ops\u{202e})".into(),
            "see [this](https://x.test)\u{200b}\nok".into(),
        );
        assert!(!head.contains('\u{202e}'), "{head:?}");
        assert_eq!(
            body.as_deref(),
            Some("see [this](https://x.test)\u{fffd}\nok"),
            "kept as text, never a link"
        );
        assert_eq!(
            aside_text("x".into(), " \n".into()).1,
            None,
            "nothing to open"
        );
    }

    #[test]
    fn short_messages_stay_whole() {
        let limit = FOLD_LINES + FOLD_SLACK;
        assert!(!is_long(""));
        assert!(!is_long("Done."));
        assert!(!is_long(&vec!["line"; limit].join("\n")));
        assert!(is_long(&vec!["line"; limit + 1].join("\n")));
        // Blank edges are not lines.
        assert!(!is_long(&format!(
            "\n\n{}\n\n\n",
            vec!["l"; limit].join("\n")
        )));
    }

    #[test]
    fn long_lines_count_as_wrapped() {
        let full = "x".repeat(LINE_CHARS);
        assert_eq!(estimated_lines(&full), 1);
        assert_eq!(estimated_lines(&format!("{full}x")), 2);
        let paragraph = "word ".repeat(LINE_CHARS * 2); // 10 lines' worth
        assert!(is_long(&paragraph));
    }

    #[test]
    fn fenced_code_lines_do_not_wrap() {
        let wide = "y".repeat(LINE_CHARS * 5);
        let code = format!("```\n{wide}\n{wide}\n```");
        assert_eq!(estimated_lines(&code), 4);
        assert!(!is_long(&code));
        assert_eq!(estimated_lines(&format!("{code}\n{wide}")), 9);
    }

    #[test]
    fn tally_counts_most_used_first() {
        assert_eq!(
            tally(["Edit", "Bash", "Bash", "Edit", "Bash"]),
            "Bash ×3, Edit ×2"
        );
        assert_eq!(tally(["Read", "Grep", "Read"]), "Read ×2, Grep");
        assert_eq!(tally(["Grep", "Read"]), "Grep, Read");
    }

    #[test]
    fn group_status_surfaces_running_then_failures() {
        use ToolStatus::{Error, Ok, Running, Unknown};
        assert_eq!(group_status([Ok, Ok]), Ok);
        assert_eq!(group_status([Ok, Error, Ok]), Error);
        assert_eq!(group_status([Error, Running]), Running);
        assert_eq!(group_status([Ok, Unknown]), Unknown);
    }

    #[test]
    fn tally_ties_keep_first_use_order() {
        assert_eq!(tally(["Read", "Grep", "Grep", "Read"]), "Read ×2, Grep ×2");
        assert_eq!(
            tally(["Grep", "Read", "Read", "Bash", "Grep", "Bash", "Bash"]),
            "Bash ×3, Grep ×2, Read ×2"
        );
    }

    #[test]
    fn fold_choices_are_forgotten_with_the_numbering() {
        let (a, b) = (ThreadEpoch("a".into()), ThreadEpoch("b".into()));
        let mut memory = FoldMemory::default();
        memory.follow_epoch(Some(&a));
        memory.open.insert(ThreadCursor(3), true);
        memory.follow_epoch(None);
        memory.follow_epoch(Some(&a));
        assert_eq!(
            memory.open.get(&ThreadCursor(3)),
            Some(&true),
            "same numbering"
        );
        memory.follow_epoch(Some(&b));
        assert!(memory.open.is_empty(), "cursors were reused");
    }

    #[test]
    fn tool_calls_and_diffs_never_show_hidden_characters() {
        let hidden = |text: &str| text.chars().any(protocol::text::is_hidden_char);
        let tool = shown(ThreadContent::Tool {
            name: "Ba\u{200B}sh".into(),
            input: "rm -rf /tmp/x \u{202E}fdp.exe\tok".into(),
            output: Some("done\u{2066}\n".into()),
            status: ToolStatus::Ok,
        });
        let ThreadContent::Tool {
            name,
            input,
            output,
            ..
        } = tool
        else {
            panic!("still a tool call");
        };
        assert!(!hidden(&name) && !hidden(&input), "{name:?} {input:?}");
        assert_eq!(input, "rm -rf /tmp/x \u{FFFD}fdp.exe\tok");
        assert_eq!(output.as_deref(), Some("done\u{FFFD}\n"));

        let diff = shown(ThreadContent::Diff {
            path: "src/\u{202E}sr.bil".into(),
            added: 1,
            removed: 0,
            patch: Some("+let a = 1; // \u{2067}x\n".into()),
        });
        let ThreadContent::Diff { path, patch, .. } = diff else {
            panic!("still a diff");
        };
        assert!(!hidden(&path), "{path:?}");
        assert!(!hidden(patch.as_deref().unwrap_or_default()), "{patch:?}");
    }

    #[test]
    fn bash_shows_the_command() {
        assert_eq!(detail("Bash", "cargo nextest run"), "cargo nextest run");
        assert_eq!(
            detail("Bash", "\n  cd crates/web\n  just verify\n"),
            "cd crates/web …"
        );
    }

    #[test]
    fn edit_shows_the_file() {
        assert_eq!(
            detail(
                "Edit",
                "/home/dev/passporter/crates/web/src/agent/thread.rs"
            ),
            "…/agent/thread.rs"
        );
        assert_eq!(detail("Read", "src/lib.rs"), "src/lib.rs");
        assert_eq!(detail("Write", "Cargo.toml"), "Cargo.toml");
        assert_eq!(
            detail("MultiEdit", "C:\\repo\\src\\main.rs"),
            "…/src/main.rs"
        );
        assert_eq!(detail("Edit", "  a/b/c.rs\n"), "…/b/c.rs");
    }

    #[test]
    fn file_tools_without_a_path_fall_back_to_the_input() {
        let json = r#"{"old_string":"a/b","new_string":"c/d/e"}"#;
        assert_eq!(detail("Edit", json), json);
        assert_eq!(detail("Read", ""), "");
        assert_eq!(detail("Edit", "{ \"path\": 1 }"), "{ \"path\": 1 }");
        assert_eq!(detail("Edit", "{}"), "{}");
    }

    #[test]
    fn template_paths_are_still_paths() {
        assert_eq!(
            detail("Write", "tmpl/{{cookiecutter.slug}}/src/main.rs"),
            "…/src/main.rs"
        );
        assert_eq!(
            detail("Edit", "{{cookiecutter.slug}}/x"),
            "{{cookiecutter.slug}}/x"
        );
    }

    #[test]
    fn other_tools_show_their_first_line() {
        assert_eq!(detail("Grep", "fn main in crates"), "fn main in crates");
        assert_eq!(
            detail("Task", "Explore: find the router\nmore"),
            "Explore: find the router …"
        );
        assert_eq!(detail("Mystery", ""), "");
    }

    #[test]
    fn diff_lines_are_classified() {
        assert_eq!(diff_line_class("+++ b/x"), "diff-file");
        assert_eq!(diff_line_class("--- a/x"), "diff-file");
        assert_eq!(diff_line_class("+added"), "diff-add");
        assert_eq!(diff_line_class("-gone"), "diff-del");
        assert_eq!(diff_line_class("@@ -1 +1 @@"), "diff-hunk");
        assert_eq!(diff_line_class(" same"), "diff-ctx");
    }
}
