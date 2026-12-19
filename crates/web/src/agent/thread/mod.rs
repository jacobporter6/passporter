//! The thread panel of the live agent screen: fetches the agent's
//! [`ThreadPage`](protocol::ThreadPage)s into the shared [`ThreadModel`],
//! follows live `thread_items` events, and shows the thread through
//! [`ThreadBody`], with the TL;DR cards and the scroll that follows new
//! items.
//!
//! [`ThreadBody`] renders items whatever holds them: each finished turn's
//! headline above it, messages as safe Markdown ([`crate::ui::markdown`]),
//! tool calls and diffs collapsed to one line with plain-text bodies.
//!
//! Long threads stay skimmable on a phone: long assistant messages fold to
//! their first lines, runs of tool calls fold into one row, and the newest
//! turn starts unfolded. What the user unfolds or folds is kept per row for
//! the life of the page.
//!
//! By default the thread is summary-first ([`Layout`]): each turn shows
//! its prompt clamped to two lines, its headline (or a placeholder, and
//! its last assistant message while there is no headline; a provisional
//! headline, made from a turn still in progress, is marked "so far" and
//! keeps the last message too) and, under the
//! latest finished turn, the TL;DR card. Every turn's head has
//! "Summarise", which shows that turn's TL;DR card under it, whatever its
//! length (provisional, "so far", for the turn in progress). The rest of
//! the turn (prose,
//! tool calls, diffs) is rendered but hidden behind the turn's "Show full
//! turn"; the turn in progress shows only its latest assistant message,
//! folded. The setting "Show full transcripts by default" restores the
//! whole transcript.
//!
//! The find in the thread ([`crate::find`], opened beside the panel
//! tabs) steps through matching messages: [`ThreadBody`] reveals each,
//! however far back, from the thread held here.

mod body;
mod group;
mod rows;

use std::collections::HashMap;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{Agent, AgentId, AgentStatus, Seq, THREAD_FOLLOW_EVERY, ThreadCursor};

pub(crate) use body::{BodyUi, Layout, ThreadBody, TldrSlot};

use super::model::{Sync, ThreadModel};
use super::tldr_view::TldrCard;
use crate::find::Finder;
use crate::live::{Conn, Live, use_live};
use crate::session;
use crate::ui::AppState;
use crate::ui::follow::{FollowBottom, Missed, scroll_to_bottom};
use crate::ui::icons::{self, Icon};
use crate::ui::reactive::depend;
use crate::ui::use_app;

/// Items per page request.
const PAGE_LIMIT: u32 = 200;
/// Safety stop for one sync: pages fetched before giving up for now.
const MAX_PAGES: usize = 50;
/// How long after a turn finishes its missing headline reads as being
/// made ("Summarising…"); after that only the fallback message shows.
const SUMMARISING_MS: u64 = 90_000;

/// Thread state that lives with the agent screen, so it outlasts the panel
/// (switching to Screen and back): what arrived out of view, the user's
/// fold and TL;DR choices, and the find in the thread.
#[derive(Debug, Clone, Copy)]
pub struct ThreadUi {
    /// New items arrived below where the user is reading (see
    /// [`JumpToLatest`]).
    pub missed: Missed,
    body: BodyUi,
    /// The find bar is open.
    pub finding: RwSignal<bool>,
    /// What the find bar steps to ([`crate::find`]).
    pub finder: Finder,
}

impl ThreadUi {
    /// Nothing missed, nothing chosen.
    #[must_use]
    pub fn new() -> Self {
        Self {
            missed: Missed::new(),
            body: BodyUi::new(),
            finding: RwSignal::new(false),
            finder: Finder::new(),
        }
    }
}

impl Default for ThreadUi {
    fn default() -> Self {
        Self::new()
    }
}

/// The thread panel for agent `id` (`agent`: its list entry), with the
/// TL;DR card under its latest finished turn (`finished_seq`: see
/// [`super::tldr::finished_seq`]).
#[component]
pub fn ThreadView(
    id: AgentId,
    ui: ThreadUi,
    agent: Memo<Option<Agent>>,
    finished_seq: Signal<Option<Seq>>,
) -> impl IntoView {
    let app = use_app();
    let live = use_live();
    let loading = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    live.threads.update(|threads| {
        threads.entry(id.clone()).or_default();
    });

    let sync = syncer(app, live, id.clone(), loading, error);

    keep_synced(live, id.clone(), sync.clone());

    let model = thread_memo(live.threads, id.clone());
    // Done syncing: a find step to an item the thread lacks finds nothing.
    Effect::new(move |_| ui.finder.complete.set(!loading.get()));
    let empty = Memo::new(move |_| model.with(ThreadModel::is_empty));
    let inferred = Memo::new(move |_| model.with(ThreadModel::inferred));
    let follow = FollowBottom::noting(ui.missed);
    follow.on_arrival(
        move || model.with(|m| m.items().next_back().map(|l| (l.cursor, l.rev))),
        arrived,
    );
    on_cleanup(move || ui.missed.clear());
    let tldr: TldrSlot = Callback::new(move |(turn, so_far)| {
        view! { <TldrCard id=id.clone() finished_seq=finished_seq turn=turn so_far=so_far /> }
            .into_any()
    });

    let retry = sync.clone();
    view! {
        <div class="thread" class:thread-inferred=move || inferred.get() aria-busy=move || loading.get().to_string()>
            <Show when=move || empty.get() && !loading.get() && error.get().is_none()>
                <p class="thread-note">"No transcript for this agent — see Screen."</p>
            </Show>
            <Show when=move || empty.get() && loading.get()>
                <div class="skeleton" aria-hidden="true"><span></span><span></span><span></span></div>
            </Show>
            <ThreadBody
                model=model.into()
                layout=layout(app, agent)
                ui=ui.body
                at_end=Signal::derive(move || follow.at_end())
                tldr=tldr
                finder=ui.finder
            />
            {move || error.get().map(|message| {
                let retry = retry.clone();
                view! {
                    <div class="inline-error" role="alert">
                        <span>{format!("Couldn't load the thread: {message}")}</span>
                        <button type="button" class="button button-secondary button-small" on:click=move |_| retry()>"Retry"</button>
                    </div>
                }
            })}
        </div>
    }
}

/// Agent `id`'s thread out of `threads`, as a memo. `threads` holds every
/// agent's thread and notifies on any change, so the memo tracks only this
/// thread's revision: another agent's event costs a lookup, and this one's
/// a copy of the thread, compared by revision alone.
fn thread_memo(threads: RwSignal<HashMap<AgentId, ThreadModel>>, id: AgentId) -> Memo<ThreadModel> {
    let rev = Memo::new({
        let id = id.clone();
        move |_| threads.with(|t| t.get(&id).map(ThreadModel::rev))
    });
    Memo::new_with_compare(
        move |_| {
            // Read, not just tracked (see `crate::ui::reactive`).
            depend(&rev);
            threads.with_untracked(|t| t.get(&id).cloned().unwrap_or_default())
        },
        |old, new| old.map(ThreadModel::rev) != new.map(ThreadModel::rev),
    )
}

/// What lays the thread out, from the agent's list entry: whether it works
/// on its newest turn, and whether its latest turn just finished (so a
/// missing headline is likely still being made). A memo, so a clock tick
/// or a seq bump lays nothing out again until a flag flips.
fn layout(app: AppState, agent: Memo<Option<Agent>>) -> Signal<Layout> {
    Memo::new(move |_| {
        agent.with(|a| {
            a.as_ref().map_or_else(Layout::default, |a| Layout {
                busy: matches!(a.status, AgentStatus::Working | AgentStatus::Blocked),
                summarising: a.status.is_ready()
                    && a.status_since.millis_until(app.now.get()) < SUMMARISING_MS,
            })
        })
    })
    .into()
}

/// A sync starter for one thread: single flight, with a follow-up run when
/// asked again meanwhile, or when an event came before the first page and
/// was dropped ([`ThreadModel::take_missed`]).
fn syncer(
    app: AppState,
    live: Live,
    id: AgentId,
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
) -> impl Fn() + Clone + 'static {
    // A sync asked for while one runs (e.g. an epoch reset mid-fetch) runs
    // again right after it, so the thread never stays half-loaded.
    let again = StoredValue::new(false);
    move || {
        if !app.paired.get_untracked() {
            return;
        }
        if loading.get_untracked() {
            again.set_value(true);
            return;
        }
        loading.set(true);
        error.set(None);
        let id = id.clone();
        spawn_local(async move {
            loop {
                again.try_set_value(false);
                let result = sync_thread(live, app, id.clone()).await;
                if let Err(message) = result {
                    let _ = error.try_set(Some(message));
                    break;
                }
                // Untracked: taking the mark changes nothing shown.
                let (unloaded, missed) = live
                    .threads
                    .try_update_untracked(|t| {
                        t.get_mut(&id)
                            .map_or((false, false), |m| (!m.is_loaded(), m.take_missed()))
                    })
                    .unwrap_or((false, false));
                if again.try_get_value() != Some(true) && !unloaded && !missed {
                    break;
                }
            }
            let _ = loading.try_set(false);
        });
    }
}

/// Runs `sync` on open, whenever the model is reset (epoch change), when
/// the stream comes back (events may have been missed meanwhile), and every
/// [`THREAD_FOLLOW_EVERY`] while live, so the bridge keeps pushing the
/// thread's items however long the user stays.
fn keep_synced(live: Live, id: AgentId, sync: impl Fn() + Clone + 'static) {
    let follow = sync.clone();
    let keepalive = set_interval_with_handle(
        move || {
            if live.conn.try_get_untracked() == Some(Conn::Live) {
                follow();
            }
        },
        THREAD_FOLLOW_EVERY,
    );
    if let Ok(keepalive) = keepalive {
        on_cleanup(move || keepalive.clear());
    }
    let loaded = Memo::new(move |_| {
        live.threads
            .with(|t| t.get(&id).is_some_and(ThreadModel::is_loaded))
    });
    Effect::new(move |previous: Option<(bool, Conn)>| {
        let now = (loaded.get(), live.conn.get());
        let reconnected = now.1 == Conn::Live && previous.map(|p| p.1) != Some(Conn::Live);
        if !now.0 || reconnected {
            sync();
        }
        now
    });
}

/// Fetches pages from the model's resume cursor until the bridge has
/// nothing more, restarting from the top on an epoch change.
async fn sync_thread(live: Live, app: AppState, id: AgentId) -> Result<(), String> {
    let api = session::api(app);
    for _ in 0..MAX_PAGES {
        let since = live
            .threads
            .with_untracked(|t| t.get(&id).and_then(ThreadModel::resume));
        let page = api
            .thread(id.clone(), since, Some(PAGE_LIMIT))
            .await
            .map_err(|e| e.to_string())?;
        let mut outcome = Sync::Ignored;
        live.threads.try_update(|threads| {
            outcome = threads
                .entry(id.clone())
                .or_default()
                .apply_page(page, since);
        });
        match outcome {
            Sync::Merged { more: true } | Sync::Refetch => {}
            Sync::Merged { more: false } | Sync::Ignored => return Ok(()),
        }
    }
    Ok(())
}

/// "Jump to latest": floats above the reply bar while items arrived below
/// where the user is reading.
#[component]
pub fn JumpToLatest(missed: Missed) -> impl IntoView {
    view! {
        <button
            type="button"
            class="jump-latest"
            hidden=move || !missed.get()
            on:click=move |_| {
                scroll_to_bottom();
                missed.clear();
            }
        >
            <Icon paths=icons::ARROW_DOWN />
            "Latest"
        </button>
    }
}

/// Whether the thread's end moved on: a newer last item, or a newer
/// revision of it. Showing earlier items, or emptying and refilling on a
/// reload, is not news.
#[expect(
    clippy::ref_option,
    reason = "the shape FollowBottom::on_arrival compares"
)]
fn arrived(previous: &Option<(ThreadCursor, u64)>, current: &Option<(ThreadCursor, u64)>) -> bool {
    matches!((previous, current), (Some(p), Some(c)) if c > p)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use leptos::prelude::*;
    use protocol::{
        AgentId, ThreadContent, ThreadCursor, ThreadEpoch, ThreadItem, ThreadPage, TurnIndex,
    };

    use super::{ThreadModel, arrived, thread_memo};

    #[test]
    fn the_thread_memo_follows_a_page_applied_after_its_first_read() {
        let a: AgentId = "w1:p1".parse().expect("id");
        let b: AgentId = "w1:p2".parse().expect("id");
        let threads = RwSignal::new(HashMap::from([
            (a.clone(), ThreadModel::default()),
            (b.clone(), ThreadModel::default()),
        ]));
        let model = thread_memo(threads, a.clone());
        assert!(model.with(ThreadModel::is_empty), "nothing fetched yet");

        let page = ThreadPage {
            epoch: ThreadEpoch("e".to_owned()),
            items: vec![ThreadItem {
                cursor: ThreadCursor(1),
                turn: TurnIndex(1),
                rev: 1,
                at: None,
                content: ThreadContent::User {
                    text: "hello".into(),
                },
            }],
            resume_cursor: ThreadCursor(1),
            truncated_before: None,
            has_more: false,
            headlines: Vec::new(),
            inferred: false,
        };
        threads.update(|t| {
            t.get_mut(&a).expect("held").apply_page(page.clone(), None);
        });
        assert_eq!(model.with(ThreadModel::len), 1, "the page shows");

        threads.update(|t| {
            t.get_mut(&b).expect("held").apply_page(page, None);
        });
        assert_eq!(model.with(ThreadModel::len), 1, "another thread's page");
    }

    #[test]
    fn only_a_moving_end_is_news() {
        let at = |cursor, rev| Some((ThreadCursor(cursor), rev));
        assert!(arrived(&at(4, 4), &at(5, 5)), "a new item");
        assert!(arrived(&at(4, 4), &at(4, 7)), "the last item grew");
        assert!(!arrived(&at(4, 4), &at(4, 4)), "show earlier: same end");
        assert!(!arrived(&at(4, 4), &None), "a reload empties");
        assert!(!arrived(&None, &at(9, 9)), "and refills");
        assert!(!arrived(&at(9, 9), &at(3, 3)), "a restart below");
    }
}
