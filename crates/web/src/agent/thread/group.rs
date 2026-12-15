//! How a thread's items become the lines shown, pure so it is tested on
//! the host: consecutive tool calls grouped into one row ([`group`]), each
//! turn headed and, summary-first, its details hidden behind the turn's
//! toggle ([`lay_out`], [`with_summaries`]), and the window of items shown
//! ([`window_start`]).

use std::collections::BTreeMap;

use protocol::{ThreadContent, ThreadCursor, ThreadItem, TurnIndex};

use super::super::model::Headline;

/// Characters of body text per line at phone width (360px).
pub(super) const LINE_CHARS: usize = 40;
/// Lines a turn's prompt shows until the turn is opened (`.turn-prompt`
/// in `app.css` clips to the same).
const PROMPT_LINES: usize = 2;

/// A row of the thread as shown: a turn's head, the TL;DR card, one
/// item, or a run of tool calls folded into one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Row {
    /// A turn's head, above the turn's first shown row after its prompt
    /// (`before`: the turn's first shown cursor): its headline (untrusted:
    /// rendered as text; `so_far`: provisional, made from the turn in
    /// progress) or a placeholder, and, summary-first, the turn's "Show
    /// full turn" when it hides anything (`more`).
    Head {
        turn: TurnIndex,
        before: ThreadCursor,
        text: Option<String>,
        so_far: bool,
        note: Note,
        more: bool,
        /// The revision of the headlines it was made from.
        rev: u64,
    },
    /// The TL;DR card, under a turn's head: the latest finished turn's
    /// (`turn` `None`), or the one the user asked for (`so_far`: of the
    /// turn in progress, so provisional).
    Tldr {
        before: ThreadCursor,
        turn: Option<TurnIndex>,
        so_far: bool,
    },
    /// A message, diff, or lone tool call.
    One(ThreadItem),
    /// Two or more tool calls in a row.
    Tools(Vec<ThreadItem>),
}

impl Row {
    /// The first item of a row of items.
    pub(super) fn first(&self) -> Option<&ThreadItem> {
        match self {
            Self::Head { .. } | Self::Tldr { .. } => None,
            Self::One(item) => Some(item),
            Self::Tools(calls) => calls.first(),
        }
    }
}

/// What a turn's head says when it has no headline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Note {
    /// Nothing: the turn's last message shows under it instead.
    None,
    /// The turn is in progress.
    Live,
    /// The turn just finished: its headline is likely being made.
    Summarising,
}

impl Note {
    /// What the head says, if anything.
    pub(super) const fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Live => Some("Working…"),
            Self::Summarising => Some("Summarising…"),
        }
    }
}

/// How a row of items shows in the summary-first view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// Always (and every row of the full transcript).
    Shown,
    /// The turn's prompt: clamped until the turn is opened.
    Prompt,
    /// Behind the turn's "Show full turn".
    Detail,
}

/// A row and how it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Line {
    pub(super) row: Row,
    pub(super) role: Role,
}

impl Line {
    const fn shown(row: Row) -> Self {
        Self {
            row,
            role: Role::Shown,
        }
    }

    /// Identifies a line and its content for the keyed list: first and
    /// last cursor, the newest revision (a head: the headlines' revision)
    /// and a tag for its kind and role (a head: and what it says besides
    /// its headline), so a line is rebuilt only when it
    /// changes, and a head or card never collides with the row after it.
    pub(super) fn key(&self) -> (ThreadCursor, ThreadCursor, u64, u8) {
        let role = self.role as u8;
        match &self.row {
            Row::Head {
                before,
                rev,
                note,
                more,
                ..
            } => (
                *before,
                *before,
                *rev,
                3 + 4 * (*note as u8) + 16 * u8::from(*more),
            ),
            // Apart from every head's tag (odd, 3 and up by 4) and role.
            Row::Tldr {
                before,
                turn,
                so_far,
            } => (
                *before,
                *before,
                0,
                4 + u8::from(turn.is_some()) + u8::from(*so_far),
            ),
            Row::One(item) => (item.cursor, item.cursor, item.rev, role),
            Row::Tools(calls) => {
                let first = calls.first().map_or(ThreadCursor(0), |c| c.cursor);
                let last = calls.last().map_or(first, |c| c.cursor);
                let rev = calls.iter().map(|c| c.rev).max().unwrap_or(0);
                (first, last, rev, role)
            }
        }
    }
}

/// What lays a thread out, besides its items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Plan {
    /// Summary-first; otherwise the whole transcript with headlines.
    pub(super) summary: bool,
    /// The turn in progress, if the agent is working on one.
    pub(super) live: Option<TurnIndex>,
    /// The latest finished turn just finished: a missing headline reads
    /// "Summarising…".
    pub(super) summarising: bool,
}

/// `rows` as lines: summary-first ([`summarize_turn`] per turn), or each
/// turn's headline inserted above the first of its rows shown.
pub(super) fn lay_out(rows: Vec<Row>, headlines: Headlines<'_>, plan: Plan) -> Vec<Line> {
    if !plan.summary {
        return headed(rows, headlines);
    }
    let latest_finished = rows
        .iter()
        .filter_map(|row| row.first().map(|item| item.turn))
        .filter(|turn| Some(*turn) != plan.live)
        .max();
    let mut out = Vec::with_capacity(rows.len() + 8);
    let mut rows = rows.into_iter().peekable();
    while let Some(first) = rows.next() {
        let Some(turn) = first.first().map(|item| item.turn) else {
            continue;
        };
        let mut group = vec![first];
        while let Some(next) = rows.next_if(|r| r.first().is_some_and(|i| i.turn == turn)) {
            group.push(next);
        }
        let head = TurnHead {
            turn,
            headline: headlines.0.get(&turn),
            rev: headlines.1,
            live: plan.live == Some(turn),
            latest: latest_finished == Some(turn),
            summarising: plan.summarising,
        };
        summarize_turn(group, &head, &mut out);
    }
    out
}

/// A thread's headlines by turn, and their revision.
pub(super) type Headlines<'a> = (&'a BTreeMap<TurnIndex, Headline>, u64);

/// The full transcript's lines: each turn's headline above the first of
/// its rows shown.
fn headed(rows: Vec<Row>, (headlines, rev): Headlines<'_>) -> Vec<Line> {
    let mut out = Vec::with_capacity(rows.len());
    let mut turn = None;
    for row in rows {
        if let Some(first) = row.first()
            && turn != Some(first.turn)
        {
            turn = Some(first.turn);
            if let Some(headline) = headlines.get(&first.turn) {
                out.push(Line::shown(Row::Head {
                    turn: first.turn,
                    before: first.cursor,
                    text: Some(headline.text.clone()),
                    so_far: headline.provisional,
                    note: Note::None,
                    more: false,
                    rev,
                }));
            }
        }
        out.push(Line::shown(row));
    }
    out
}

/// What [`summarize_turn`] knows about a turn.
#[derive(Debug, Clone, Copy)]
struct TurnHead<'a> {
    turn: TurnIndex,
    headline: Option<&'a Headline>,
    /// The headlines' revision.
    rev: u64,
    /// In progress.
    live: bool,
    /// The latest finished turn: the TL;DR card goes under it.
    latest: bool,
    /// See [`Plan::summarising`].
    summarising: bool,
}

/// One turn's rows (`group`, all of `head.turn`), summary-first: the
/// prompt (clamped), the head, the TL;DR card for the latest finished
/// turn, then the rest behind the toggle. Without a final headline, or
/// while the turn is in progress, its last assistant message stays shown,
/// so a turn never reads empty. Rows of kinds this does not know are
/// details.
fn summarize_turn(group: Vec<Row>, head: &TurnHead<'_>, out: &mut Vec<Line>) {
    let before = group
        .first()
        .and_then(Row::first)
        .map_or(ThreadCursor(0), |item| item.cursor);
    let said = |row: &Row| matches!(row, Row::One(item) if matches!(item.content, ThreadContent::Assistant { .. }));
    let prompt = match group.first() {
        Some(Row::One(ThreadItem {
            content: ThreadContent::User { text },
            ..
        })) => Some(estimated_lines(text) > PROMPT_LINES),
        _ => None,
    };
    let keep_last = head.headline.is_none_or(|h| h.provisional) || head.live;
    let last_said = group.iter().rposition(said).filter(|_| keep_last);
    let role = |at: usize| match (at, prompt) {
        (0, Some(_)) => Role::Prompt,
        _ if Some(at) == last_said => Role::Shown,
        _ => Role::Detail,
    };
    let note = if head.live {
        Note::Live
    } else if head.headline.is_none() && head.latest && head.summarising {
        Note::Summarising
    } else {
        Note::None
    };
    // Rows other than the prompt and the kept message hide, and so may a
    // long prompt's end.
    let kept = usize::from(prompt.is_some()) + usize::from(last_said.is_some());
    let more = group.len() > kept || prompt == Some(true);
    let mut lines = group.into_iter().enumerate().map(|(at, row)| Line {
        row,
        role: role(at),
    });
    if prompt.is_some() {
        out.extend(lines.next());
    }
    out.push(Line::shown(Row::Head {
        turn: head.turn,
        before,
        text: head.headline.map(|h| h.text.clone()),
        so_far: head.headline.is_some_and(|h| h.provisional),
        note,
        more,
        rev: head.rev,
    }));
    if head.latest {
        out.push(Line::shown(Row::Tldr {
            before,
            turn: None,
            so_far: false,
        }));
    }
    out.extend(lines);
}

/// `lines` with the user's TL;DR choices (`asked`) applied: a card under
/// the head of each turn asked to summarise, none under one they hid,
/// either way in place of the latest finished turn's default card. The
/// card of the turn in progress (`live`) is provisional.
pub(super) fn with_summaries(
    lines: &[Line],
    asked: &[(TurnIndex, bool)],
    live: Option<TurnIndex>,
) -> Vec<Line> {
    let mut out = Vec::with_capacity(lines.len() + asked.len());
    // The choice for the turn whose head came last.
    let mut chosen = None;
    for line in lines {
        match &line.row {
            Row::Head { turn, before, .. } => {
                chosen = asked.iter().find(|(t, _)| t == turn).map(|(_, show)| *show);
                out.push(line.clone());
                if chosen == Some(true) {
                    out.push(Line::shown(Row::Tldr {
                        before: *before,
                        turn: Some(*turn),
                        so_far: live == Some(*turn),
                    }));
                }
            }
            Row::Tldr { turn: None, .. } if chosen.is_some() => {}
            _ => out.push(line.clone()),
        }
    }
    out
}

/// Where the shown window starts in `items` to show the last `limit`, and
/// the first item at or after `target` (a cursor the view opens at)
/// however far back: moved back so it never cuts a run of tool calls (a
/// group is known by its first call).
pub(super) fn window_start(
    items: &[&ThreadItem],
    limit: usize,
    target: Option<ThreadCursor>,
) -> usize {
    let is_tool = |at: usize| matches!(items[at].content, ThreadContent::Tool { .. });
    let mut start = items.len().saturating_sub(limit);
    if let Some(target) = target {
        start = start.min(anchor(items, target));
    }
    while start > 0 && is_tool(start) && is_tool(start - 1) {
        start -= 1;
    }
    start
}

/// The index of the first of `items` at or after `target` (`items.len()`
/// when none is): the item a view opened at `target` shows.
pub(super) fn anchor(items: &[&ThreadItem], target: ThreadCursor) -> usize {
    items.partition_point(|item| item.cursor < target)
}

/// Whether a view opened at `target` points before the history the bridge
/// still keeps (`truncated_before`), so what it points at is gone.
pub(super) fn before_kept(
    target: Option<ThreadCursor>,
    truncated_before: Option<ThreadCursor>,
) -> bool {
    matches!((target, truncated_before), (Some(target), Some(kept)) if target < kept)
}

/// `items` as rows: consecutive tool calls grouped.
pub(super) fn group(items: Vec<ThreadItem>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut run: Vec<ThreadItem> = Vec::new();
    let flush = |run: &mut Vec<ThreadItem>, rows: &mut Vec<Row>| match run.len() {
        0 => {}
        1 => rows.extend(run.drain(..).map(Row::One)),
        _ => rows.push(Row::Tools(core::mem::take(run))),
    };
    for item in items {
        if matches!(item.content, ThreadContent::Tool { .. }) {
            run.push(item);
        } else {
            flush(&mut run, &mut rows);
            rows.push(Row::One(item));
        }
    }
    flush(&mut run, &mut rows);
    rows
}

/// About how many lines `text` takes at phone width: prose wraps at
/// [`LINE_CHARS`], fenced code scrolls sideways (one line per line).
pub(super) fn estimated_lines(text: &str) -> usize {
    let mut fenced = false;
    text.trim()
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                fenced = !fenced;
                1
            } else if fenced {
                1
            } else {
                line.chars().count().div_ceil(LINE_CHARS).max(1)
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use protocol::{ThreadContent, ThreadCursor, ThreadItem, ToolStatus, TurnIndex};

    use super::{
        Headline, Line, Note, Plan, Role, Row, anchor, before_kept, group, headed, lay_out,
        window_start, with_summaries,
    };

    fn item(cursor: u64, turn: u32, content: ThreadContent) -> ThreadItem {
        ThreadItem {
            cursor: ThreadCursor(cursor),
            turn: TurnIndex(turn),
            rev: cursor,
            at: None,
            content,
        }
    }

    fn tool(cursor: u64, name: &str) -> ThreadItem {
        item(
            cursor,
            0,
            ThreadContent::Tool {
                name: name.into(),
                input: String::new(),
                output: None,
                status: ToolStatus::Ok,
            },
        )
    }

    /// A final headline.
    fn done(text: &str) -> Headline {
        Headline {
            text: text.into(),
            provisional: false,
        }
    }

    fn said(cursor: u64, text: &str) -> ThreadItem {
        item(cursor, 0, ThreadContent::Assistant { text: text.into() })
    }

    /// The rows' shapes: `1` for a single item, `n` for a group of `n`,
    /// `0` for a head and `9` for the TL;DR card.
    fn shape<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Vec<usize> {
        rows.into_iter()
            .map(|row| match row {
                Row::Head { .. } => 0,
                Row::Tldr { .. } => 9,
                Row::One(_) => 1,
                Row::Tools(calls) => calls.len(),
            })
            .collect()
    }

    fn rows_of(lines: &[Line]) -> impl Iterator<Item = &Row> {
        lines.iter().map(|line| &line.row)
    }

    fn in_turn(mut item: ThreadItem, turn: u32) -> ThreadItem {
        item.turn = TurnIndex(turn);
        item
    }

    fn asked(cursor: u64, turn: u32, text: &str) -> ThreadItem {
        item(cursor, turn, ThreadContent::User { text: text.into() })
    }

    /// Two finished turns and one in progress: prompt, tools, prose, a
    /// diff (an item kind summaries treat as detail) and the last word.
    fn three_turns() -> Vec<Row> {
        let diff = ThreadContent::Diff {
            path: "a.rs".into(),
            added: 1,
            removed: 0,
            patch: None,
        };
        group(vec![
            asked(1, 1, "Fix the parser"),
            in_turn(tool(2, "Read"), 1),
            in_turn(tool(3, "Edit"), 1),
            in_turn(said(4, "Looking at it."), 1),
            item(5, 1, diff),
            in_turn(said(6, "Fixed; shall I push?"), 1),
            asked(7, 2, "Yes"),
            in_turn(said(8, "Pushed."), 2),
            asked(9, 3, "Now the docs"),
            in_turn(said(10, "Reading the docs."), 3),
            in_turn(tool(11, "Read"), 3),
        ])
    }

    fn roles(lines: &[Line]) -> Vec<Role> {
        lines.iter().map(|line| line.role).collect()
    }

    #[test]
    fn consecutive_tool_calls_group() {
        let rows = group(vec![
            said(1, "hi"),
            tool(2, "Bash"),
            tool(3, "Edit"),
            tool(4, "Bash"),
            said(5, "ok"),
            tool(6, "Read"),
            said(7, "bye"),
            tool(8, "Bash"),
            tool(9, "Bash"),
        ]);
        assert_eq!(shape(&rows), [1, 3, 1, 1, 1, 2]);
        assert!(matches!(&rows[3], Row::One(t) if t.cursor == ThreadCursor(6)));
        assert!(matches!(&rows[1], Row::Tools(t) if t[0].cursor == ThreadCursor(2)));
    }

    #[test]
    fn a_headline_heads_the_first_shown_row_of_its_turn() {
        let rows = group(vec![
            in_turn(tool(1, "Bash"), 1),
            in_turn(tool(2, "Edit"), 1),
            in_turn(said(3, "done"), 1),
            in_turn(said(4, "next"), 2),
            in_turn(said(5, "running"), 3),
        ]);
        let headlines =
            BTreeMap::from([(TurnIndex(1), done("One.")), (TurnIndex(2), done("Two."))]);
        let rows = headed(rows, (&headlines, 0));
        // Turn 3 is still running: no headline yet.
        assert_eq!(shape(rows_of(&rows)), [0, 2, 1, 0, 1, 1]);
        assert!(
            matches!(&rows[0].row, Row::Head { turn, before, text: Some(text), more: false, .. }
            if *turn == TurnIndex(1) && *before == ThreadCursor(1) && text == "One.")
        );
        assert!(matches!(&rows[3].row, Row::Head { before, .. } if *before == ThreadCursor(4)));
        // The full transcript hides nothing.
        assert!(rows.iter().all(|line| line.role == Role::Shown));
        // Its key never collides with the row it heads.
        assert_ne!(rows[0].key(), rows[1].key());
        assert_eq!(headed(Vec::new(), (&headlines, 0)), []);
    }

    #[test]
    fn summarise_puts_a_card_under_the_asked_turns_head() {
        let headlines = BTreeMap::from([(TurnIndex(1), done("Fixed the parser; asks to push."))]);
        let layout = Plan {
            summary: true,
            live: Some(TurnIndex(3)),
            summarising: false,
        };
        let cards = |lines: &[Line]| -> Vec<(Option<TurnIndex>, bool)> {
            rows_of(lines)
                .filter_map(|row| match row {
                    Row::Tldr { turn, so_far, .. } => Some((*turn, *so_far)),
                    _ => None,
                })
                .collect()
        };
        let plain = lay_out(three_turns(), (&headlines, 1), layout);
        assert_eq!(with_summaries(&plain, &[], layout.live), plain);
        assert_eq!(cards(&plain), [(None, false)], "the latest finished turn's");
        // A finished turn, the latest finished one (its card replaced, not
        // doubled) and the one in progress (provisional).
        let asked = [
            (TurnIndex(1), true),
            (TurnIndex(2), true),
            (TurnIndex(3), true),
        ];
        let lines = with_summaries(&plain, &asked, layout.live);
        assert_eq!(
            cards(&lines),
            [
                (Some(TurnIndex(1)), false),
                (Some(TurnIndex(2)), false),
                (Some(TurnIndex(3)), true)
            ]
        );
        // Each card follows its turn's head, and keys apart from it.
        for (at, line) in lines.iter().enumerate() {
            if let Row::Tldr {
                turn: Some(turn), ..
            } = line.row
            {
                assert!(matches!(lines[at - 1].row, Row::Head { turn: t, .. } if t == turn));
                assert_ne!(line.key(), lines[at - 1].key());
            }
        }
        // Hidden: no card, the latest finished turn's default one included;
        // a turn never asked about keeps its default.
        let hidden = [(TurnIndex(1), false), (TurnIndex(2), false)];
        assert_eq!(cards(&with_summaries(&plain, &hidden, layout.live)), []);
        let other = [(TurnIndex(1), false)];
        assert_eq!(
            cards(&with_summaries(&plain, &other, layout.live)),
            [(None, false)]
        );
        // The full transcript: under the heads it has.
        let full = with_summaries(&headed(three_turns(), (&headlines, 1)), &asked, None);
        assert_eq!(cards(&full), [(Some(TurnIndex(1)), false)]);
    }

    #[test]
    fn summaries_show_prompts_and_headlines_and_hide_the_rest() {
        use Role::{Detail, Prompt, Shown};
        let headlines = BTreeMap::from([
            (TurnIndex(1), done("Fixed the parser; asks to push.")),
            (TurnIndex(2), done("Pushed.")),
        ]);
        let layout = Plan {
            summary: true,
            live: Some(TurnIndex(3)),
            summarising: false,
        };
        let lines = lay_out(three_turns(), (&headlines, 1), layout);
        // Per turn: prompt, head, then the rest; the TL;DR card under the
        // latest finished turn (2), not the one in progress.
        assert_eq!(
            shape(rows_of(&lines)),
            [1, 0, 2, 1, 1, 1, 1, 0, 9, 1, 1, 0, 1, 1]
        );
        assert_eq!(
            roles(&lines),
            [
                Prompt, Shown, Detail, Detail, Detail, Detail, // turn 1
                Prompt, Shown, Shown, Detail, // turn 2: head, card, prose
                Prompt, Shown, Shown, Detail, // turn 3: its latest message shows
            ]
        );
        assert!(
            matches!(&lines[1].row, Row::Head { text: Some(t), note: Note::None, more: true, .. }
            if t.starts_with("Fixed"))
        );
        assert!(matches!(
            &lines[11].row,
            Row::Head {
                text: None,
                note: Note::Live,
                more: true,
                ..
            }
        ));
        // Every key is distinct, so the keyed list never mixes rows up.
        let mut keys: Vec<_> = lines.iter().map(Line::key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), lines.len());
    }

    #[test]
    fn a_turn_without_a_headline_keeps_its_last_message() {
        use Role::{Detail, Prompt, Shown};
        let layout = Plan {
            summary: true,
            live: None,
            summarising: true,
        };
        let lines = lay_out(three_turns(), (&BTreeMap::new(), 0), layout);
        // Turn 1's last message stands in for its headline; the newest
        // turn just finished, so its head says it is being made.
        assert_eq!(
            roles(&lines)[..6],
            [Prompt, Shown, Detail, Detail, Detail, Shown]
        );
        assert!(matches!(
            &lines[1].row,
            Row::Head {
                note: Note::None,
                ..
            }
        ));
        let newest = lines
            .iter()
            .rposition(|l| matches!(l.row, Row::Head { .. }))
            .expect("a head");
        assert!(matches!(
            &lines[newest].row,
            Row::Head {
                note: Note::Summarising,
                ..
            }
        ));
        assert!(matches!(lines[newest + 1].row, Row::Tldr { .. }));
        assert_eq!(lines.last().map(|l| l.role), Some(Detail), "its tool call");
    }

    #[test]
    fn a_provisional_headline_replaces_the_placeholder_marked_so_far() {
        use Role::{Detail, Prompt, Shown};
        let so_far = Headline {
            text: "Merging the swarm's PRs.".into(),
            provisional: true,
        };
        let layout = Plan {
            summary: true,
            live: Some(TurnIndex(3)),
            summarising: false,
        };
        let headlines = BTreeMap::from([(TurnIndex(3), so_far.clone())]);
        let lines = lay_out(three_turns(), (&headlines, 1), layout);
        let head = lines
            .iter()
            .rposition(|l| matches!(l.row, Row::Head { .. }))
            .expect("a head");
        assert!(matches!(
            &lines[head].row,
            Row::Head { text: Some(t), so_far: true, .. } if t.starts_with("Merging")
        ));
        assert_eq!(
            roles(&lines)[head - 1..],
            [Prompt, Shown, Shown, Detail],
            "its latest message still shows"
        );
        // The agent stopped, the final headline not in yet: still marked,
        // and the last message still stands in.
        let stopped = Plan {
            live: None,
            ..layout
        };
        let lines = lay_out(three_turns(), (&headlines, 1), stopped);
        let head = lines
            .iter()
            .rposition(|l| matches!(l.row, Row::Head { .. }))
            .expect("a head");
        assert!(matches!(
            &lines[head].row,
            Row::Head {
                so_far: true,
                note: Note::None,
                ..
            }
        ));
        assert!(
            lines[head + 1..]
                .iter()
                .any(|l| l.role == Shown && matches!(l.row, Row::One(_)))
        );
        // The full transcript marks it too.
        let full = headed(three_turns(), (&headlines, 1));
        assert!(
            full.iter()
                .any(|l| matches!(l.row, Row::Head { so_far: true, .. }))
        );
    }

    #[test]
    fn asides_are_details_and_never_the_prompt() {
        use Role::{Detail, Prompt, Shown};
        let layout = Plan {
            summary: true,
            ..Plan::default()
        };
        let aside = |cursor, turn| {
            item(
                cursor,
                turn,
                ThreadContent::Aside {
                    label: "Report from an agent".into(),
                    text: "No changelog entry.".into(),
                },
            )
        };
        // A turn cut by the window, starting at an aside: no prompt.
        let rows = group(vec![
            aside(1, 1),
            in_turn(said(2, "Noted."), 1),
            asked(3, 2, "Ship it"),
            aside(4, 2),
            in_turn(said(5, "Shipped."), 2),
        ]);
        let headlines = BTreeMap::from([(TurnIndex(2), done("Shipped."))]);
        let lines = lay_out(rows, (&headlines, 1), layout);
        assert_eq!(
            roles(&lines),
            [
                Shown, Detail, Shown, // turn 1: head, aside, the last message for a headline
                Prompt, Shown, Shown, Detail,
                Detail, // turn 2: prompt, head, card, aside, reply
            ]
        );
        assert!(
            matches!(&lines[3].row, Row::One(i) if matches!(i.content, ThreadContent::User { .. }))
        );
    }

    #[test]
    fn a_short_turn_has_nothing_to_open_and_a_headline_change_rekeys_its_head() {
        let layout = Plan {
            summary: true,
            ..Plan::default()
        };
        let rows = || {
            group(vec![
                asked(1, 1, "Status?"),
                in_turn(said(2, "All green."), 1),
            ])
        };
        let lines = lay_out(rows(), (&BTreeMap::new(), 0), layout);
        assert!(
            matches!(lines[1].row, Row::Head { more: false, .. }),
            "{lines:?}"
        );
        let headline = |text: &str| BTreeMap::from([(TurnIndex(1), done(text))]);
        let first = lay_out(rows(), (&headline("All green."), 1), layout);
        let second = lay_out(rows(), (&headline("CI is green."), 2), layout);
        assert!(
            matches!(first[1].row, Row::Head { more: true, .. }),
            "the reply hides"
        );
        assert_ne!(first[1].key(), second[1].key());
        // A long prompt can be opened even when nothing else hides.
        let long = group(vec![asked(1, 1, &"word ".repeat(40))]);
        let lines = lay_out(long, (&BTreeMap::new(), 0), layout);
        assert!(matches!(lines[1].row, Row::Head { more: true, .. }));
    }

    #[test]
    fn diffs_and_messages_break_a_run() {
        let diff = item(
            3,
            0,
            ThreadContent::Diff {
                path: "a.rs".into(),
                added: 1,
                removed: 0,
                patch: None,
            },
        );
        let rows = group(vec![
            tool(1, "Edit"),
            tool(2, "Edit"),
            diff,
            tool(4, "Bash"),
        ]);
        assert_eq!(shape(&rows), [2, 1, 1]);
        assert_eq!(group(Vec::new()), []);
    }

    #[test]
    fn the_window_never_cuts_a_tool_run() {
        let items = [
            said(1, "a"),
            tool(2, "Bash"),
            tool(3, "Bash"),
            tool(4, "Edit"),
            said(5, "b"),
        ];
        let refs: Vec<&ThreadItem> = items.iter().collect();
        // The last 3 would start mid-run at cursor 3: back to its start.
        assert_eq!(window_start(&refs, 3, None), 1);
        assert_eq!(window_start(&refs, 2, None), 1);
        assert_eq!(window_start(&refs, 1, None), 4);
        assert_eq!(window_start(&refs, 4, None), 1);
        assert_eq!(window_start(&refs, 99, None), 0);
        assert_eq!(window_start(&[], 3, None), 0);
    }

    #[test]
    fn the_window_reaches_back_to_a_target() {
        let items = [
            said(1, "a"),
            tool(2, "Bash"),
            tool(3, "Bash"),
            said(5, "b"),
            said(6, "c"),
            said(7, "d"),
        ];
        let refs: Vec<&ThreadItem> = items.iter().collect();
        let at = |n| Some(ThreadCursor(n));
        assert_eq!(window_start(&refs, 2, None), 4);
        assert_eq!(window_start(&refs, 2, at(1)), 0, "before the window");
        assert_eq!(window_start(&refs, 2, at(6)), 4, "inside it");
        assert_eq!(window_start(&refs, 2, at(99)), 4, "past the end");
        // Not held (dropped, or an unknown kind): the next item, whose run
        // of tool calls is not cut.
        assert_eq!(window_start(&refs, 2, at(4)), 3);
        assert_eq!(window_start(&refs, 1, at(3)), 1);
        assert_eq!(anchor(&refs, ThreadCursor(4)), 3);
    }

    #[test]
    fn a_target_before_the_kept_history_is_noted() {
        let at = |n| Some(ThreadCursor(n));
        assert!(before_kept(at(3), at(10)));
        assert!(!before_kept(at(10), at(10)), "the first kept item");
        assert!(!before_kept(at(12), at(10)));
        assert!(!before_kept(at(3), None), "nothing dropped");
        assert!(!before_kept(None, at(10)), "the live view");
    }

    #[test]
    fn group_keys_change_with_their_content() {
        let key = |items: Vec<ThreadItem>| Line::shown(group(items).remove(0)).key();
        let two = key(vec![tool(2, "Bash"), tool(3, "Edit")]);
        let three = key(vec![tool(2, "Bash"), tool(3, "Edit"), tool(4, "Read")]);
        assert_eq!(two.0, three.0, "known by its first call");
        assert_ne!(two, three);
        let mut newer = tool(3, "Edit");
        newer.rev = 9;
        assert_ne!(key(vec![tool(2, "Bash"), newer]), two);
    }
}
