//! The "New agent" sheet, drawn by the extras module
//! ([`crate::extras::mount`]): the pickers, the session's name, the
//! prompt and Start. The
//! page opens the new agent and owns the prompt's dictation, mounted into
//! two slots here (`super::mount_dictation`); its feed is dictated text
//! for the prompt.

use core::cell::RefCell;
use core::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{
    AttachmentId, CreateProjectRequest, ProjectName, ProjectTemplate, SpawnKind, SpawnOptions,
};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{File, HtmlDivElement, HtmlElement};

use super::hold::{HOLD_MS, Hold};
use super::sheet::{self, Attempt, Form, Made, Next, Project};
use crate::attach::state::{
    Attachment, Kept, Kind, TOO_LONG_TEXT, full_text, has_room, settle, take_said,
};
use crate::attach::view::AttachButton;
use crate::attach::{claims, preview};
use crate::extras::mount::{self, Mounted};
use crate::extras::{Ask, Surface};
use crate::idgen::random_key;
use crate::platform::haptic_tick;
use crate::ui::format::now;
use crate::ui::icons::{self, Icon};
use crate::voice::phase::append_transcript;

thread_local! {
    /// The last request sent, until the bridge decides it. Kept for the
    /// whole app session, not the sheet's: closing and reopening the sheet
    /// after "no answer" must still retry with the same key.
    static ATTEMPT: RefCell<Attempt> = RefCell::new(Attempt::default());
    /// What is picked. Outlives the sheet for its attachments: closing it
    /// must not lose a video that took minutes to upload.
    static FORM: ArcRwSignal<Form> = ArcRwSignal::new(Form::default());
}

/// Draws the sheet in `root`. Its feed is dictated text, appended to the
/// prompt.
pub fn mount(root: HtmlElement) -> Mounted {
    let form = FORM.with(Clone::clone);
    if form.with_untracked(|f| f.attached.is_empty()) {
        form.set(Form::default());
    }
    let dictated = form.clone();
    Mounted::new(
        root,
        move || view! { <Sheet form=RwSignal::from(form) /> }.into_any(),
        move |said| {
            dictated
                .try_update(|f| f.prompt = append_transcript(&f.prompt, said))
                .is_some()
        },
    )
}

/// This device was forgotten: so is what it had picked and uploaded.
pub fn forget() {
    preview::forget_all();
    ATTEMPT.take();
    FORM.with(|form| form.set(Form::default()));
}

/// What the sheet's Start is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the user.
    Idle,
    /// The dictation is finishing, then the request is out.
    Starting,
    /// The agent is running; the sheet opens it.
    Opening,
}

#[component]
fn Sheet(form: RwSignal<Form>) -> impl IntoView {
    // The bridge's allowlist once it loads, and what to say until (or
    // instead of) a form: loading, failed, or spawning is off.
    let options = RwSignal::new(None::<SpawnOptions>);
    let notice = RwSignal::new(Some("Loading projects…".to_owned()));
    let error = RwSignal::new(None::<String>);
    // What Start is doing; anything but `Idle` keeps the form still.
    let phase = RwSignal::new(Phase::Idle);

    spawn_local(async move {
        // Mounted by now: focus the dialog, so keys and screen readers
        // start in it.
        focus_by_id("new-agent-sheet");
        match mount::api().spawn_options().await {
            Ok(loaded)
                if (loaded.projects.is_empty() && !loaded.can_create)
                    || loaded.kinds.is_empty() =>
            {
                let _ = notice.try_set(Some(
                    "Starting agents is off: the bridge config has no [spawn] projects.".to_owned(),
                ));
            }
            Ok(loaded) => {
                // An undecided request comes back as it was sent.
                // So does one with attachments, when the sheet was closed.
                if form.try_with_untracked(|f| f.attached.is_empty()) == Some(true) {
                    let shown = ATTEMPT
                        .with_borrow(Attempt::pending_form)
                        .unwrap_or_else(|| Form::for_options(&loaded));
                    let _ = form.try_set(shown);
                }
                let _ = notice.try_set(None);
                let _ = options.try_set(Some(loaded));
            }
            Err(_) => {
                let _ = notice.try_set(Some(
                    "Couldn't load the projects; close and try again.".to_owned(),
                ));
            }
        }
    });

    let close = move || {
        if phase.get_untracked() == Phase::Idle {
            mount::close(Surface::NewAgent);
        }
    };

    let submit = move || {
        if phase.get_untracked() != Phase::Idle {
            return;
        }
        phase.set(Phase::Starting);
        error.set(None);
        spawn_local(async move {
            // What is still being said, or transcribed, is part of the
            // prompt: it joins the form before the request is made.
            let said = mount::ask_outcome(Ask::FinishDictation).await;
            // The sheet may have gone meanwhile: then nothing starts.
            let Some(form) = form.try_get_untracked() else {
                return;
            };
            let built = said.and_then(|()| {
                ATTEMPT
                    .with_borrow_mut(|a| a.request(&form, random_key, now()))
                    .map_err(|why| why.to_string())
            });
            let request = match built {
                Ok(request) => request,
                Err(why) => {
                    let _ = phase.try_set(Phase::Idle);
                    let _ = error.try_set(Some(why));
                    return;
                }
            };
            let attached = form.attached;
            let next = sheet::next(
                mount::api().spawn(&request).await,
                request.prompt.clone(),
                &attached,
            );
            if next.is_final() {
                ATTEMPT.with_borrow_mut(Attempt::settle);
            }
            match next {
                Next::Open(opened) => {
                    // A new agent is running: the page opens it, then
                    // closes the sheet.
                    let _ = phase.try_set(Phase::Opening);
                    // The next sheet starts afresh.
                    for attachment in &attached {
                        preview::sent(&attachment.id);
                    }
                    FORM.with(|f| f.update(|f| f.attached.clear()));
                    if let Ok(json) = serde_json::to_string(&opened) {
                        let _ = mount::ask_later(Ask::OpenAgent, &json.into(), &JsValue::UNDEFINED)
                            .await;
                    }
                }
                Next::Retry(message) | Next::Show(message) => {
                    let _ = phase.try_set(Phase::Idle);
                    let _ = error.try_set(Some(message));
                }
            }
        });
    };

    let on_key = move |ev: leptos::ev::KeyboardEvent| {
        if ev.key() == "Escape" {
            ev.prevent_default();
            close();
        }
    };
    let label = move || {
        if phase.get() == Phase::Idle {
            "Start agent"
        } else {
            "Starting…"
        }
    };

    view! {
        <div class="sheet-backdrop" on:click=move |_| close()></div>
        <section
            id="new-agent-sheet"
            class="sheet new-agent-sheet"
            role="dialog"
            aria-modal="true"
            aria-labelledby="new-agent-title"
            tabindex="-1"
            on:keydown=on_key
        >
            <header class="sheet-header">
                <h2 id="new-agent-title" class="sheet-title">"New agent"</h2>
                <button type="button" class="icon-button" aria-label="Close" on:click=move |_| close()>
                    <Icon paths=icons::CLOSE />
                </button>
            </header>
            <p class="field-help sheet-notice" role="status">{move || notice.get()}</p>
            {move || options.get().map(|loaded| view! {
                <SpawnForm options=loaded form=form phase=phase />
            })}
            <p id="new-agent-error" class="field-error" role="alert">{move || error.get()}</p>
            <button
                type="button"
                class="button button-primary button-block new-agent-start"
                disabled=move || phase.get() != Phase::Idle || options.with(Option::is_none) || !form.with(Form::is_ready)
                on:click=move |_| submit()
            >
                {label}
            </button>
        </section>
    }
}

/// The pickers, the name and the prompt.
#[component]
fn SpawnForm(options: SpawnOptions, form: RwSignal<Form>, phase: RwSignal<Phase>) -> impl IntoView {
    let busy = move || phase.get() != Phase::Idle;
    // The page's dictation goes in these two slots.
    let strip = NodeRef::<leptos::html::Div>::new();
    let mic = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        if let (Some(strip), Some(mic)) = (strip.get(), mic.get()) {
            mount::ask(Ask::MountDictation, &strip, &mic);
        }
    });
    let preview = NodeRef::<leptos::html::Div>::new();
    show_attachments(form, preview);
    // A project made here joins the list without redrawing the rest (the
    // prompt's dictation keeps going).
    let projects = RwSignal::new(sheet::grouped(&options));
    // The most recent few, until "More".
    let expanded = RwSignal::new(false);
    // The projects whose worktrees are showing.
    let open = RwSignal::new(Vec::<ProjectName>::new());
    // A memo, so the chips are redrawn only when the list changes: a hold
    // needs the chip under the finger to stay.
    let shown = Memo::new(move |_| {
        projects.with(|all| {
            form.with(|f| sheet::shown_projects(all, f.project.as_ref(), expanded.get()))
        })
    });
    let templates = options.templates;
    let new_project = options.can_create.then(|| {
        view! { <NewProject projects=projects templates=templates form=form phase=phase /> }
    });
    // One kind needs no picker: it is picked already.
    let kinds = (options.kinds.len() > 1).then(|| {
        choices(
            "Agent",
            options.kinds.into_iter().map(Choice::Kind).collect(),
            form,
            phase,
        )
    });
    view! {
        {move || {
            let (shown, hidden) = shown.get();
            let listed = shown
                .into_iter()
                .map(|project| project_chips(project, open, form, phase))
                .collect_view()
                .into_any();
            let more = (hidden > 0).then(|| view! {
                <button
                    type="button"
                    class="option-chip more-projects"
                    disabled=busy
                    on:click=move |_| expanded.set(true)
                >
                    {format!("More ({hidden})")}
                </button>
            });
            view! { {picker("Project", listed, phase)} {more} }
        }}
        {new_project}
        {kinds}
        <div class="sheet-group">
            <label class="field-label" for="new-agent-name">"Name"</label>
            <input
                id="new-agent-name"
                class="field"
                type="text"
                autocomplete="off"
                maxlength=protocol::MAX_SESSION_NAME_CHARS.to_string()
                placeholder="Optional, e.g. fix login bug"
                aria-describedby="new-agent-error"
                disabled=busy
                prop:value=move || form.with(|f| f.name.clone())
                on:input=move |ev| form.update(|f| f.name = event_target_value(&ev))
            />
        </div>
        <div class="sheet-group">
            <label class="field-label" for="new-agent-prompt">"First prompt (optional)"</label>
            <div class="slot" node_ref=strip></div>
            <div class="attach-slot" node_ref=preview></div>
            <div class="composer new-agent-composer">
                <AttachButton
                    disabled=Signal::derive(busy)
                    on_pick=move |file| {
                        preview.get_untracked().is_some_and(|slot| pick(form, file, slot))
                    }
                />
                <textarea
                    id="new-agent-prompt"
                    class="composer-input"
                    placeholder="What should it do?"
                    aria-describedby="new-agent-error"
                    disabled=busy
                    prop:value=move || form.with(|f| f.prompt.clone())
                    on:input=move |ev| form.update(|f| f.prompt = event_target_value(&ev))
                ></textarea>
                <div class="slot" node_ref=mic></div>
            </div>
        </div>
    }
}

/// Draws the attachments of an undecided request shown again in `slot`, and
/// removes whatever previews are there when the sheet closes (their uploads
/// carry on).
fn show_attachments(form: RwSignal<Form>, slot: NodeRef<leptos::html::Div>) {
    let drawn = StoredValue::new_local(None::<HtmlDivElement>);
    slot.on_load(move |slot| {
        drawn.set_value(Some(slot.clone()));
        let kept: Vec<Kept> = form.with_untracked(|f| f.attached.iter().map(Kept::from).collect());
        for kept in kept {
            let removed = removes(kept.id.clone());
            preview::show(kept, &slot, removed);
        }
    });
    on_cleanup(move || {
        if let Some(slot) = drawn.try_get_value().flatten() {
            preview::clear_in(&slot);
        }
    });
}

/// The user picked `file` for the first prompt: it joins any others, its
/// preview is drawn in `slot` and its upload starts. False if it could not
/// be taken (the user is told why).
fn pick(form: RwSignal<Form>, file: &File, slot: HtmlDivElement) -> bool {
    if !form.with_untracked(|f| has_room(&f.attached)) {
        mount::toast(&full_text());
        return false;
    }
    let Some(id) = random_key().and_then(|key| AttachmentId::new(key.as_str()).ok()) else {
        mount::toast("This browser can't generate secure random ids.");
        return false;
    };
    let kind = Kind::of(&file.type_(), &file.name());
    let id = if kind.is_video() {
        claims::claim(file, id)
    } else {
        id
    };
    form.update(|f| f.attached.push(Attachment::new(id.clone(), kind)));
    let file = file.clone();
    spawn_local(async move {
        let removed = removes(id.clone());
        let outcome = preview::attach(id.clone(), file, slot.into(), removed).await;
        // Not `form`: the sheet may have closed meanwhile.
        let form = FORM.with(Clone::clone);
        let fits = form.try_update(|f| {
            settle(&mut f.attached, &id, outcome);
            take_said(&mut f.attached, &mut f.prompt)
        });
        if fits == Some(false) {
            mount::toast(TOO_LONG_TEXT);
        }
    });
    true
}

/// What the remove button of attachment `id`'s preview does.
fn removes(id: AttachmentId) -> preview::Removed {
    Box::new(move || {
        ATTEMPT.with_borrow_mut(|attempt| attempt.removed(&id));
        FORM.with(|form| form.update(|f| f.attached.retain(|a| a.id != id)));
    })
}

/// "New project…": a name and what it starts with, then Create, which
/// makes a repository on the bridge (`POST /v1/projects`), lists it first
/// (it is the newest) and picks it. Only the name and the template are
/// sent; the bridge decides where it goes and how it is made.
#[component]
fn NewProject(
    projects: RwSignal<Vec<Project>>,
    templates: Vec<ProjectTemplate>,
    form: RwSignal<Form>,
    phase: RwSignal<Phase>,
) -> impl IntoView {
    let open = RwSignal::new(false);
    let typed = RwSignal::new(String::new());
    let creating = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let pick = move |project: ProjectName| {
        let _ = projects.try_update(|all| {
            if !all.iter().any(|listed| listed.has(&project)) {
                all.insert(0, Project::new(project.clone()));
            }
        });
        let _ = form.try_update(|f| {
            f.project = Some(project);
            f.template = ProjectTemplate::Empty;
        });
        let _ = typed.try_set(String::new());
        let _ = open.try_set(false);
    };
    let create = move || {
        if creating.get_untracked() {
            return;
        }
        let name = match sheet::project_name(&typed.get_untracked()) {
            Ok(name) => name,
            Err(why) => {
                error.set(Some(why.to_owned()));
                return;
            }
        };
        creating.set(true);
        error.set(None);
        spawn_local(async move {
            let request = CreateProjectRequest {
                name: name.clone(),
                template: form.with_untracked(|f| f.template),
            };
            match sheet::made(mount::api().create_project(&request).await) {
                Made::Created(project) => pick(project),
                Made::Exists(message) => {
                    // Listed now (an earlier try made it, or it was there
                    // all along): pick it; else say why not.
                    match mount::api().spawn_options().await {
                        Ok(loaded) if loaded.projects.contains(&name) => {
                            let _ = projects.try_set(sheet::grouped(&loaded));
                            pick(name);
                        }
                        _ => {
                            let _ = error.try_set(Some(message));
                        }
                    }
                }
                Made::Show(message) => {
                    let _ = error.try_set(Some(message));
                }
            }
            let _ = creating.try_set(false);
        });
    };
    let toggle = move |_| {
        open.update(|o| *o = !*o);
        error.set(None);
    };
    // Empty, then what the bridge can scaffold; no picker when it can't.
    let starts = (!templates.is_empty()).then(|| {
        let all = core::iter::once(ProjectTemplate::Empty).chain(templates);
        choices(
            "Start with",
            all.map(Choice::Template).collect(),
            form,
            phase,
        )
    });
    view! {
        <div class="sheet-group">
            <button
                type="button"
                class="option-chip new-project-toggle"
                aria-expanded=move || open.get().to_string()
                aria-controls="new-project-form"
                disabled=move || phase.get() != Phase::Idle
                on:click=toggle
            >
                "New project…"
            </button>
            <form
                id="new-project-form"
                class="sheet-group new-project-form"
                hidden=move || !open.get()
                novalidate=true
                on:submit=move |ev| {
                    ev.prevent_default();
                    create();
                }
            >
                <label class="field-label" for="new-project-name">
                    "New project (a git repository on the bridge)"
                </label>
                {starts}
                <div class="code-row">
                    <input
                        id="new-project-name"
                        class="field"
                        type="text"
                        autocomplete="off"
                        autocapitalize="none"
                        spellcheck="false"
                        maxlength=protocol::MAX_PROJECT_NAME_LEN.to_string()
                        placeholder="garden-planner"
                        aria-invalid=move || error.with(Option::is_some).to_string()
                        aria-describedby="new-project-error"
                        disabled=move || creating.get() || phase.get() != Phase::Idle
                        prop:value=move || typed.get()
                        on:input=move |ev| typed.set(event_target_value(&ev))
                    />
                    <button
                        type="submit"
                        class="button button-secondary"
                        disabled=move || creating.get() || phase.get() != Phase::Idle
                    >
                        {move || if creating.get() { "Creating…" } else { "Create" }}
                    </button>
                </div>
                <p id="new-project-error" class="field-error" role="alert">
                    {move || error.get()}
                </p>
            </form>
        </div>
    }
}

/// One pick of the form: a project, a kind, or a new project's template.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Choice {
    Project(ProjectName),
    Kind(SpawnKind),
    Template(ProjectTemplate),
}

impl Choice {
    fn label(&self) -> String {
        match self {
            Self::Project(name) => name.as_str().to_owned(),
            Self::Kind(kind) => kind.label().to_owned(),
            Self::Template(template) => template.label().to_owned(),
        }
    }

    fn is_picked(&self, form: &Form) -> bool {
        match self {
            Self::Project(name) => form.project.as_ref() == Some(name),
            Self::Kind(kind) => form.kind == Some(*kind),
            Self::Template(template) => form.template == *template,
        }
    }

    fn pick(&self, form: &mut Form) {
        match self {
            Self::Project(name) => form.project = Some(name.clone()),
            Self::Kind(kind) => form.kind = Some(*kind),
            Self::Template(template) => form.template = *template,
        }
    }
}

/// A radio group of chips under `legend`. The pickers share one copy of
/// the view code ([`picker`], [`chip`]: the WASM size budget).
fn choices(
    legend: &'static str,
    choices: Vec<Choice>,
    form: RwSignal<Form>,
    phase: RwSignal<Phase>,
) -> AnyView {
    let chips = choices
        .into_iter()
        .map(|choice| chip(choice, form, None))
        .collect_view();
    picker(legend, chips.into_any(), phase)
}

/// The radio group itself, around its chips. No long-press menu: a hold on
/// a project means its worktrees.
fn picker(legend: &'static str, chips: AnyView, phase: RwSignal<Phase>) -> AnyView {
    view! {
        <fieldset class="sheet-group" disabled=move || phase.get() != Phase::Idle>
            <legend class="field-label">{legend}</legend>
            <div
                class="option-chips"
                role="radiogroup"
                aria-label=legend
                on:contextmenu=|ev| ev.prevent_default()
            >
                {chips}
            </div>
        </fieldset>
    }
    .into_any()
}

/// One chip: a tap picks `choice`, unless it `closes` an open project.
fn chip(choice: Choice, form: RwSignal<Form>, closes: Option<Callback<(), bool>>) -> AnyView {
    let label = choice.label();
    let shown = choice.clone();
    view! {
        <button
            type="button"
            role="radio"
            class="option-chip"
            aria-checked=move || form.with(|f| shown.is_picked(f)).to_string()
            on:click=move |_| {
                if !closes.is_some_and(|close| close.run(())) {
                    form.update(|f| choice.pick(f));
                }
            }
        >
            {label}
        </button>
    }
    .into_any()
}

/// A press on a chip that may become a hold: the [`Hold`] and its timer.
#[derive(Clone, Copy)]
struct Press {
    hold: StoredValue<Hold>,
    timer: StoredValue<Option<TimeoutHandle>>,
    /// What a hold does.
    held: Callback<()>,
}

impl Press {
    fn new(held: Callback<()>) -> Self {
        let press = Self {
            hold: StoredValue::new(Hold::default()),
            timer: StoredValue::new(None),
            held,
        };
        on_cleanup(move || press.stop());
        press
    }

    /// Forgets the last press's timer.
    fn stop(self) {
        if let Some(timer) = self.timer.try_update_value(Option::take).flatten() {
            timer.clear();
        }
    }

    /// The pointer went down; only when `enabled` may it become a hold.
    fn down(self, ev: &web_sys::PointerEvent, enabled: bool) {
        self.stop();
        let holds = enabled && ev.is_primary() && ev.button() == 0;
        let at = holds.then(|| (ev.client_x(), ev.client_y()));
        self.hold.update_value(|h| h.down(at));
        let ripe = move || {
            if self.hold.try_update_value(Hold::ripe) == Some(true) {
                haptic_tick();
                self.held.run(());
            }
        };
        let timer = set_timeout_with_handle(ripe, Duration::from_millis(HOLD_MS));
        self.timer.set_value(timer.ok());
    }
}

/// A project's chip and, when it has worktrees, how many: holding the chip
/// or tapping the count shows them under it (and adds it to `open`). A tap
/// on the chip then hides them again and picks nothing.
fn project_chips(
    project: Project,
    open: RwSignal<Vec<ProjectName>>,
    form: RwSignal<Form>,
    phase: RwSignal<Phase>,
) -> AnyView {
    let name = project.name.clone();
    if project.worktrees.is_empty() {
        return chip(Choice::Project(name), form, None);
    }
    let set_open = {
        let name = name.clone();
        move |show: bool| {
            let _ = open.try_update(|all| {
                all.retain(|other| *other != name);
                if show {
                    all.push(name.clone());
                }
            });
        }
    };
    let is_open = {
        let name = name.clone();
        Callback::new(move |()| open.with(|all| all.contains(&name)))
    };
    let close = {
        let set_open = set_open.clone();
        Callback::new(move |()| {
            let was_open = is_open.run(());
            set_open(false);
            was_open
        })
    };

    let press = {
        let set_open = set_open.clone();
        Press::new(Callback::new(move |()| set_open(true)))
    };
    let count = project.worktrees.len();
    let id = format!("worktrees-{name}");
    let described = format!(
        "{count} worktree{} of {name}",
        if count == 1 { "" } else { "s" }
    );
    let worktrees = Memo::new(move |_| {
        form.with(|f| project.shown_worktrees(f.project.as_ref(), is_open.run(())))
    });
    view! {
        <div
            class="project-chip"
            on:pointerdown=move |ev| press.down(&ev, phase.get_untracked() == Phase::Idle)
            on:pointermove=move |ev| {
                press.hold.update_value(|h| h.moved((ev.client_x(), ev.client_y())));
            }
            on:pointerup=move |_| press.hold.update_value(Hold::up)
            on:pointercancel=move |_| press.hold.update_value(Hold::up)
            // The release of a hold: no click from it, wherever the finger
            // is now (the sheet may have grown under it).
            on:touchend=move |ev| {
                if press.hold.try_update_value(Hold::released) == Some(true) {
                    ev.prevent_default();
                }
            }
            on:click:capture=move |ev| {
                if press.hold.try_update_value(|h| h.eats_click(ev.detail())) == Some(true) {
                    ev.stop_propagation();
                }
            }
        >
            {chip(Choice::Project(name), form, Some(close))}
            <button
                type="button"
                class="option-chip worktree-count"
                aria-label=described.clone()
                aria-expanded=move || is_open.run(()).to_string()
                aria-controls=id.clone()
                on:click=move |_| set_open(!is_open.run(()))
            >
                {count.to_string()}
                <Icon paths=icons::CHEVRON_DOWN />
            </button>
        </div>
        <div
            id=id
            class="option-chips worktree-chips"
            role="group"
            aria-label=described
        >
            {move || {
                worktrees
                    .get()
                    .into_iter()
                    .map(|name| chip(Choice::Project(name), form, None))
                    .collect_view()
            }}
        </div>
    }
    .into_any()
}

/// Focuses the element with `id`, if there is one.
fn focus_by_id(id: &str) {
    if let Some(element) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        // Only ever our own `<section>`, an HTML element.
        let _ = element.unchecked_into::<HtmlElement>().focus();
    }
}
