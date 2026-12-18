//! A thread's rows from its [`ThreadModel`], whatever holds the model: the
//! live agent screen or a read-only view of a past session. It groups,
//! folds, heads and windows the items ([`super::group`]) and renders the
//! rows ([`super::rows`]); it knows no agent, fetches nothing and follows
//! no stream.

use leptos::prelude::*;
use protocol::{ThreadCursor, ThreadItem, TurnIndex};

use super::group::{
    Line, Plan, Role, Row, before_kept, group, lay_out, window_start, with_summaries,
};
use super::rows::{Fold, FoldMemory, item, tool_group};
use crate::agent::model::ThreadModel;
use crate::find::Finder;
use crate::ui::markdown::{LinkConfirm, LinkPrompt};
use crate::ui::use_app;

/// Items rendered at first; "Show earlier" adds this many more.
const WINDOW: usize = 120;

/// What lays the thread out, besides its items and the device's "Show full
/// transcripts by default".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Layout {
    /// The agent works on the thread's newest turn: that turn is in
    /// progress.
    pub(crate) busy: bool,
    /// The latest turn just finished, so a missing headline is likely
    /// still being made ("Summarising…").
    pub(crate) summarising: bool,
}

/// The TL;DR card for a turn (`None`: the latest finished one) and whether
/// it is provisional (of the turn in progress). A host without TL;DRs
/// passes none, and its turns have no "Summarise".
pub(crate) type TldrSlot = Callback<(Option<TurnIndex>, bool), AnyView>;

/// The thread's fold and TL;DR choices, kept by the host so they outlast
/// the body (switching to Screen and back).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BodyUi {
    folds: StoredValue<FoldMemory>,
    /// Fires when the user opens or closes a turn (see
    /// [`FoldMemory::opened`]).
    turns: Trigger,
    /// The user's TL;DR choices per turn: shown (asked to summarise,
    /// `true`) or hidden (`false`) under its head; other turns show their
    /// default (only the latest finished one has a card). Turn numbers
    /// come from the transcript, so they outlive a new numbering of
    /// cursors.
    asked: RwSignal<Vec<(TurnIndex, bool)>>,
}

impl Default for BodyUi {
    fn default() -> Self {
        Self::new()
    }
}

impl BodyUi {
    /// Nothing chosen.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            folds: StoredValue::new(FoldMemory::default()),
            turns: Trigger::new(),
            asked: RwSignal::new(Vec::new()),
        }
    }
}

/// The rows of the thread in `model`, laid out by `layout` (with the
/// device's "Show full transcripts by default"): "Show earlier" for items
/// beyond the window, then each turn's prompt, head and the rest. The
/// newest turn starts unfolded in the full transcript, held there while
/// the user reads above (`at_end`, read when the newest turn changes, says
/// they do not). `tldr` renders the TL;DR cards.
///
/// Opened at `start_at` (a cursor, say a search hit), every item held is
/// shown, so pages the host loads before it show too (a host that opens at
/// a cursor pages by itself), its turn opens and its row scrolls into view
/// once. The host
/// still owns following the end: it should follow only once the user has
/// reached it ([`FollowBottom::from_above`](crate::ui::follow::FollowBottom::from_above)).
/// Until the view settles (the target revealed and `loading` done) the
/// newest turn stays the open one, as pages load. With no item at or
/// after `start_at` once loading is done (a cursor past the end, a
/// renumbered thread), the nearest item, the last held, stands in for it.
/// A search `hit` older than the history the bridge keeps gets a notice
/// instead.
///
/// The item a `finder` steps to is shown the same way, each step: the
/// window widened to it, its turn and message opened and its row scrolled
/// into view (see [`reveal_found`]).
#[component]
#[expect(
    unreachable_pub,
    reason = "#[component] makes the props builder `pub`, whatever the component's visibility"
)]
pub(crate) fn ThreadBody(
    model: Signal<ThreadModel>,
    layout: Signal<Layout>,
    ui: BodyUi,
    at_end: Signal<bool>,
    #[prop(optional)] tldr: Option<TldrSlot>,
    /// Where the view opens, if not at its end.
    #[prop(optional_no_strip)]
    start_at: Option<ThreadCursor>,
    /// The search hit the view is open at, if it is open at one.
    #[prop(optional_no_strip)]
    hit: Option<ThreadCursor>,
    /// The host is not done fetching pages of the thread (with
    /// `start_at`): a fetch is out, or one failed and waits for a retry.
    #[prop(optional, into)]
    loading: Signal<bool>,
    /// The find in the thread, if the host has one.
    #[prop(optional)]
    finder: Option<Finder>,
) -> impl IntoView {
    let full = use_app().full_transcripts;
    // Whether the target was revealed (or there is none to reveal).
    let revealed = RwSignal::new(start_at.is_none());
    // Whether the view has settled: revealed with the loading done. Once
    // settled it stays so, as pages load on scrolling.
    let settled = Memo::new(move |was: Option<&bool>| {
        settles(was.copied().unwrap_or(false), revealed.get(), loading.get())
    });
    let shown = RwSignal::new(WINDOW);
    let links: LinkPrompt = RwSignal::new(None);

    let total = Memo::new(move |_| model.with(ThreadModel::len));
    let items = Memo::new(move |_| {
        let limit = window_limit(start_at.is_some(), shown.get());
        model.with(|model| {
            // Before any row reads a choice made for another numbering.
            ui.folds.update_value(|f| f.follow_epoch(model.epoch()));
            let all: Vec<&ThreadItem> = model.items().collect();
            all[window_start(&all, limit)..]
                .iter()
                .map(|item| (*item).clone())
                .collect::<Vec<_>>()
        })
    });
    let plan = move || {
        let layout = layout.get();
        Plan {
            summary: !full.get(),
            // Filled in with the items: their newest turn.
            live: layout.busy.then_some(TurnIndex(0)),
            summarising: layout.summarising,
        }
    };
    let rows = headed_rows(model, items, plan, ui.asked);
    let truncated = Memo::new(move |_| model.with(ThreadModel::truncated));
    let open_turn = Memo::new(move |previous: Option<&Option<TurnIndex>>| {
        // Summary-first, everything starts folded: a turn's last message
        // shows its first lines.
        if !full.get() {
            return None;
        }
        let newest = items.with(|i| i.iter().map(|item| item.turn).max());
        hold_open_turn(
            previous.copied().flatten(),
            newest,
            at_end.get(),
            settled.get(),
        )
    });
    // The item the find stepped to, while it is shown; else the item shown
    // for `start_at`: the first at or after it, else the nearest once
    // loading is done.
    let target = Memo::new(move |_| {
        if let Some(found) = finder.and_then(Finder::at) {
            return items.with(|items| {
                items
                    .iter()
                    .find(|item| item.cursor == found)
                    .map(|item| (item.cursor, item.turn))
            });
        }
        let at = start_at?;
        let done = !loading.get();
        items.with(|items| nearest(items, at, done))
    });
    let ctx = RowCtx {
        links,
        folds: ui.folds,
        open_turn,
        turns: ui.turns,
        asked: ui.asked,
        tldr,
        target: Memo::new(move |_| target.get().map(|(cursor, _)| cursor)),
    };
    if start_at.is_some() {
        reveal_once(ctx, target, revealed, loading);
    }
    if let Some(finder) = finder {
        reveal_found(finder, model, shown, ctx);
    }
    let gone = move || before_kept(hit, model.with(ThreadModel::truncated_before));
    let row = move |line: Line| thread_row(line, ctx);

    let earlier_hidden = move || items.with(Vec::len) < total.get();
    let history_dropped = move || truncated.get() && !earlier_hidden();
    view! {
        <Show when=earlier_hidden>
            <button type="button" class="button button-secondary button-small show-earlier" on:click=move |_| shown.update(|n| *n += WINDOW)>
                "Show earlier"
            </button>
        </Show>
        <Show when=gone>
            <p class="thread-note">"This match is earlier than the kept history"</p>
        </Show>
        <Show when=history_dropped>
            <p class="thread-note">"Older history is no longer kept by the bridge."</p>
        </Show>
        <ol class="thread-items" role="list">
            <For each=rows key=Line::key children=row />
        </ol>
        <LinkConfirm prompt=links />
    }
}

/// How many of the newest items the window shows: all of them for a
/// `whole` thread (one opened at a cursor), else the `shown` the user has
/// reached.
const fn window_limit(whole: bool, shown: usize) -> usize {
    if whole { usize::MAX } else { shown }
}

/// The item a view opened at `at` shows for it, as its cursor and turn:
/// the first at or after `at`, else, once the host's loading is `done`,
/// the nearest held (the last: no later one came). `None` while one may
/// still come, or with nothing held.
fn nearest(
    items: &[ThreadItem],
    at: ThreadCursor,
    done: bool,
) -> Option<(ThreadCursor, TurnIndex)> {
    items
        .iter()
        .find(|item| item.cursor >= at)
        .or_else(|| items.last().filter(|_| done))
        .map(|item| (item.cursor, item.turn))
}

/// Whether a view has settled, given whether it `was`: once its target is
/// `revealed` and the host is no longer `loading`, and from then on.
const fn settles(was: bool, revealed: bool, loading: bool) -> bool {
    was || (revealed && !loading)
}

/// Once `target` (the row's cursor and turn) is shown: opens its turn,
/// scrolls its row into view and sets `revealed`. With nothing held once
/// `loading` is done, there is nothing to reveal: it sets `revealed` all
/// the same.
fn reveal_once(
    ctx: RowCtx,
    target: Memo<Option<(ThreadCursor, TurnIndex)>>,
    revealed: RwSignal<bool>,
    loading: Signal<bool>,
) {
    Effect::new(move |done: Option<bool>| {
        if done == Some(true) {
            return true;
        }
        let Some((_, turn)) = target.get() else {
            let empty = !loading.get();
            if empty {
                revealed.set(true);
            }
            return empty;
        };
        if !ctx.folds.with_value(|f| f.opened.contains(&turn)) {
            ctx.toggle(turn);
        }
        // After the rows are rendered and the turn opened.
        request_animation_frame(|| {
            if let Ok(Some(row)) = document().query_selector("[data-target]") {
                row.scroll_into_view();
            }
        });
        revealed.set(true);
        true
    });
}

/// Reveals each item `finder` steps to, once the host holds it: widens
/// the window (`shown`) to it, opens its turn, then scrolls its row into
/// view and answers the step. A step to an item the host does not hold
/// once it is [`complete`](Finder::complete) is answered false.
fn reveal_found(finder: Finder, model: Signal<ThreadModel>, shown: RwSignal<usize>, ctx: RowCtx) {
    Effect::new(move |_| {
        let Some(at) = finder.at() else {
            return;
        };
        if !finder.waiting() {
            return;
        }
        let held = model.with(|model| {
            let turn = model.items().find(|item| item.cursor == at)?.turn;
            Some((turn, model.items().filter(|item| item.cursor >= at).count()))
        });
        let Some((turn, from_end)) = held else {
            if finder.complete.get() {
                finder.settle(false);
            }
            return;
        };
        if shown.get_untracked() < from_end {
            shown.set(from_end);
        }
        if !ctx.folds.with_value(|f| f.opened.contains(&turn)) {
            ctx.toggle(turn);
        }
        // After the rows are rendered and the turn opened.
        request_animation_frame(move || {
            if let Ok(Some(row)) = document().query_selector("[data-target]") {
                row.scroll_into_view();
            }
            finder.settle(true);
        });
    });
}

/// The lines to show: `items` grouped and laid out by `plan`. Tracks the
/// model's headline revision, not the model itself.
fn headed_rows(
    model: Signal<ThreadModel>,
    items: Memo<Vec<ThreadItem>>,
    plan: impl Fn() -> Plan + Send + Sync + 'static,
    asked: RwSignal<Vec<(TurnIndex, bool)>>,
) -> impl Fn() -> Vec<Line> {
    let headlines_rev = Memo::new(move |_| model.with(ThreadModel::headlines_rev));
    // Laid out apart from the TL;DR choices: a Summarise tap only adds or
    // drops a card.
    let laid = Memo::new(move |_| {
        let rev = headlines_rev.get();
        let items = items.get();
        let mut plan = plan();
        plan.live = plan.live.and(items.last().map(|item| item.turn));
        let rows = group(items);
        let lines = model.with_untracked(|m| lay_out(rows, (m.headlines(), rev), plan));
        (lines, plan.live)
    });
    move || laid.with(|(lines, live)| asked.with(|asked| with_summaries(lines, asked, *live)))
}

/// The turn from which rows start open: the newest one, but held while
/// the user reads above, so a new turn does not fold what they are reading
/// (unless the thread restarted below it). Nothing is held before the
/// view has `settled` (a view opened at a cursor revealed it), so pages
/// loading oldest first move it along.
fn hold_open_turn(
    previous: Option<TurnIndex>,
    newest: Option<TurnIndex>,
    at_end: bool,
    settled: bool,
) -> Option<TurnIndex> {
    match previous {
        Some(held) if settled && !at_end && newest.is_some_and(|n| n >= held) => Some(held),
        _ => newest,
    }
}

/// What every row of one thread shares.
#[derive(Debug, Clone, Copy)]
struct RowCtx {
    links: LinkPrompt,
    folds: StoredValue<FoldMemory>,
    open_turn: Memo<Option<TurnIndex>>,
    turns: Trigger,
    asked: RwSignal<Vec<(TurnIndex, bool)>>,
    tldr: Option<TldrSlot>,
    /// The cursor of the item the view opened at, if any.
    target: Memo<Option<ThreadCursor>>,
}

impl RowCtx {
    /// Whether `cursor` is the item the view opened at (tracked).
    fn is_target(self, cursor: ThreadCursor) -> bool {
        self.target.get() == Some(cursor)
    }

    /// Whether the user opened `turn` (tracked).
    #[expect(
        clippy::disallowed_methods,
        reason = "a Trigger has no value to read: tracking it is all it offers"
    )]
    fn is_opened(self, turn: TurnIndex) -> bool {
        self.turns.track();
        self.folds.with_value(|f| f.opened.contains(&turn))
    }

    /// Opens or closes `turn`.
    fn toggle(self, turn: TurnIndex) {
        self.folds
            .update_value(|f| match f.opened.iter().position(|t| *t == turn) {
                Some(at) => _ = f.opened.swap_remove(at),
                None => f.opened.push(turn),
            });
        self.turns.notify();
    }

    /// Whether the user asked to summarise `turn` (tracked).
    fn is_asked(self, turn: TurnIndex) -> bool {
        self.asked.with(|asked| asked.contains(&(turn, true)))
    }

    /// Shows `turn`'s TL;DR card on request, or hides it (the latest
    /// finished turn's default card too).
    fn toggle_asked(self, turn: TurnIndex) {
        let show = !self.is_asked(turn);
        self.asked.update(|asked| {
            asked.retain(|(t, _)| *t != turn);
            asked.push((turn, show));
        });
    }
}

/// One line of the list, with where its folds find their state.
fn thread_row(line: Line, ctx: RowCtx) -> AnyView {
    let Line { row, role } = line;
    let links = ctx.links;
    let fold = |item: &ThreadItem| Fold {
        cursor: item.cursor,
        turn: item.turn,
        folds: ctx.folds,
        open_turn: ctx.open_turn,
        target: ctx.target,
    };
    let turn = row.first().map_or(TurnIndex(0), |item| item.turn);
    // Behind the turn's toggle, or clamped until it opens.
    let hidden = move || role == Role::Detail && !ctx.is_opened(turn);
    let clamped = move || role == Role::Prompt && !ctx.is_opened(turn);
    match row {
        Row::Head {
            turn,
            text,
            so_far,
            note,
            more,
            ..
        } => {
            let placeholder = text.is_none();
            // An empty label (no headline, nothing to say) is not shown.
            let label = text.unwrap_or_else(|| note.label().unwrap_or_default().to_owned());
            // The separator is for screen readers and copied text only.
            let marker = so_far.then(|| {
                view! { <span class="turn-so-far"><span class="visually-hidden">" — "</span>"so far"</span> }
            });
            let summarise = ctx.tldr.is_some().then(|| {
                view! {
                    <button
                        type="button"
                        class="turn-summarise"
                        aria-expanded=move || ctx.is_asked(turn).to_string()
                        on:click=move |_| ctx.toggle_asked(turn)
                    >
                        {move || if ctx.is_asked(turn) { "Hide TL;DR" } else { "Summarise" }}
                    </button>
                }
            });
            view! {
                <li class="turn-headline">
                    <h3 class:turn-note=placeholder>{label}{marker}</h3>
                    <button
                        type="button"
                        class="turn-toggle"
                        hidden=!more
                        aria-expanded=move || ctx.is_opened(turn).to_string()
                        on:click=move |_| ctx.toggle(turn)
                    >
                        // "Show " or "Hide " comes from `app.css`, by state.
                        "full turn"
                    </button>
                    {summarise}
                </li>
            }
            .into_any()
        }
        Row::Tldr { turn, so_far, .. } => ctx
            .tldr
            .map(|card| view! { <li class="turn-tldr">{card.run((turn, so_far))}</li> })
            .into_any(),
        Row::One(one) => {
            let fold = fold(&one);
            let cursor = one.cursor;
            let target = move || ctx.is_target(cursor).then_some("");
            view! { <li class:turn-start=role == Role::Prompt hidden=hidden class:turn-prompt=clamped data-target=target>{item(one, links, fold)}</li> }
                .into_any()
        }
        Row::Tools(calls) => {
            let fold = fold(&calls[0]);
            let cursors: Vec<ThreadCursor> = calls.iter().map(|call| call.cursor).collect();
            let target = move || cursors.iter().any(|c| ctx.is_target(*c)).then_some("");
            view! { <li hidden=hidden data-target=target>{tool_group(calls, links, fold)}</li> }
                .into_any()
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::TurnIndex;

    use protocol::{ThreadContent, ThreadCursor, ThreadItem};

    use super::{hold_open_turn, nearest, settles, window_limit};

    #[test]
    fn a_whole_thread_shows_every_item_held() {
        assert_eq!(window_limit(false, 240), 240);
        assert_eq!(window_limit(true, 240), usize::MAX);
    }

    #[test]
    fn the_open_turn_holds_while_reading_above() {
        let t = |n| Some(TurnIndex(n));
        assert_eq!(hold_open_turn(None, t(2), false, true), t(2), "first load");
        assert_eq!(
            hold_open_turn(t(2), t(3), true, true),
            t(3),
            "at the end: moves"
        );
        assert_eq!(
            hold_open_turn(t(2), t(3), false, true),
            t(2),
            "reading: held"
        );
        assert_eq!(
            hold_open_turn(t(5), t(1), false, true),
            t(1),
            "restarted below"
        );
        assert_eq!(hold_open_turn(t(5), None, false, true), None);
    }

    #[test]
    fn a_view_opened_above_holds_only_once_settled() {
        let t = |n| Some(TurnIndex(n));
        // Pages load oldest first, away from the end, before the reveal.
        let first = hold_open_turn(None, t(2), false, false);
        let second = hold_open_turn(first, t(7), false, false);
        assert_eq!(second, t(7), "loading: follows the newest turn");
        assert_eq!(
            hold_open_turn(second, t(8), false, true),
            t(7),
            "settled and reading above: held"
        );
    }

    #[test]
    fn a_view_settles_once_the_loading_is_done() {
        // The hit's page is in, later pages still load.
        assert!(!settles(false, true, true), "revealed but loading");
        assert!(!settles(false, false, false), "not revealed");
        assert!(settles(false, true, false), "revealed and loaded");
        assert!(settles(true, true, true), "a page loaded on scroll");
    }

    #[test]
    fn a_view_held_while_loading_opens_the_newest_turn() {
        let t = |n| Some(TurnIndex(n));
        // Revealed on the first page; the next pages hold turns 4 and 9.
        let loading = settles(false, true, true);
        let first = hold_open_turn(None, t(3), false, loading);
        let second = hold_open_turn(first, t(4), false, loading);
        let third = hold_open_turn(second, t(9), false, loading);
        assert_eq!(third, t(9), "not stuck at the early turn");
        // The loading done: settled on the newest turn, held from then on.
        let settled = settles(loading, true, false);
        let fourth = hold_open_turn(third, t(9), false, settled);
        assert_eq!(hold_open_turn(fourth, t(12), false, settled), t(9));
    }

    fn item(cursor: u64, turn: u32) -> ThreadItem {
        ThreadItem {
            cursor: ThreadCursor(cursor),
            turn: TurnIndex(turn),
            rev: 1,
            at: None,
            content: ThreadContent::Assistant { text: "x".into() },
        }
    }

    #[test]
    fn a_target_is_the_first_item_at_or_after_the_cursor() {
        let items = [item(3, 1), item(8, 2), item(12, 3)];
        let found = Some((ThreadCursor(8), TurnIndex(2)));
        assert_eq!(nearest(&items, ThreadCursor(5), false), found);
        assert_eq!(nearest(&items, ThreadCursor(8), true), found);
    }

    #[test]
    fn a_cursor_past_the_end_settles_on_the_nearest_item() {
        // Past the end, or a thread numbered afresh: no item reaches it.
        let items = [item(3, 1), item(8, 2)];
        assert_eq!(
            nearest(&items, ThreadCursor(500), false),
            None,
            "a later page may still hold it"
        );
        assert_eq!(
            nearest(&items, ThreadCursor(500), true),
            Some((ThreadCursor(8), TurnIndex(2))),
            "loaded: the last item"
        );
        assert_eq!(nearest(&[], ThreadCursor(500), true), None, "nothing held");
        // Revealed (or nothing to reveal) and loaded: settled.
        assert!(settles(false, true, false));
    }
}
