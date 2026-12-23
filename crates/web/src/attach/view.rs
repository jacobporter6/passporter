//! The page's side of attachments: the attach button, the slot their
//! previews are drawn into, and the state Send depends on. A preview itself
//! (the thumbnail or file name, the upload's progress, the remove button)
//! and the work behind it run in the extras module ([`super::preview`],
//! [`super::upload`]), keeping them out of the app's WASM.

use leptos::html::Div;
use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{AgentId, AttachmentId};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{File, HtmlDivElement, HtmlInputElement};

use super::claims;
use super::state::{
    Attachment, Kept, Kind, Outcome, TOO_LONG_TEXT, full_text, has_room, settle, take_said,
};
use crate::extras::page::Exports;
use crate::idgen::random_key;
use crate::live::Live;
use crate::ui::AppState;
use crate::ui::icons::{Icon, Paths};

/// A paperclip.
const PAPERCLIP: Paths = &[
    "M20 11.5l-7.8 7.8a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7l-8.5 8.5a1.7 1.7 0 0 1-2.4-2.4l7.8-7.8",
];

/// One reply bar's attachments: their state, the slot their previews are
/// drawn in, and the module that draws and sends them.
#[derive(Debug, Clone, Copy)]
pub struct Attach {
    /// The attached photos, videos and files, in the order they were
    /// picked: the agent's, kept while its screen is gone
    /// ([`Live::attached`]).
    pub attached: RwSignal<Vec<Attachment>>,
    /// Where the extras module draws the previews.
    pub slot: NodeRef<Div>,
    /// What a preview's remove button calls, with the attachment's id.
    removed: StoredValue<JsValue, LocalStorage>,
    exports: Exports,
    app: AppState,
}

impl Attach {
    /// The attachments of `agent`, whose composer has `text`. Made in a
    /// component, for the app's handles; the previews are dropped with it,
    /// the uploads carry on. What a video says joins `text` once it is
    /// known, or when the user is back.
    #[must_use]
    pub fn new(app: AppState, live: Live, agent: &AgentId, text: RwSignal<String>) -> Self {
        let attached = live.attached(agent);
        let removed = Closure::<dyn Fn(String)>::new(move |id: String| {
            let _ = attached.try_update(|all| all.retain(|a| a.id.as_str() != id));
        })
        .into_js_value();
        let attach = Self {
            attached,
            slot: NodeRef::new(),
            removed: StoredValue::new_local(removed),
            exports: Exports::current(),
            app,
        };
        let drawn = StoredValue::new_local(None::<HtmlDivElement>);
        attach.slot.on_load(move |slot| {
            for kept in
                attached.with_untracked(|all| all.iter().map(Kept::from).collect::<Vec<_>>())
            {
                attach.show(&kept, &slot);
            }
            drawn.set_value(Some(slot));
        });
        on_cleanup(move || {
            if let Some(slot) = drawn.try_get_value().flatten() {
                let args = js_sys::Array::of1(&slot);
                attach.exports.call_loaded("extras_attach_clear", &args);
            }
        });
        Effect::new(move |_| {
            if attached.with(|all| all.iter().all(|a| a.said.is_none())) {
                return;
            }
            let mut words = text.get_untracked();
            let fits = attached.try_update(|all| take_said(all, &mut words));
            text.set(words);
            if fits == Some(false) {
                app.toast(TOO_LONG_TEXT);
            }
        });
        attach
    }

    /// Draws the preview of `kept` in `slot`.
    fn show(self, kept: &Kept, slot: &HtmlDivElement) {
        let Ok(kept) = serde_json::to_string(kept) else {
            return;
        };
        let args = js_sys::Array::of3(&JsValue::from_str(&kept), slot, &self.removed.get_value());
        spawn_local(async move {
            if let Err(error) = self.exports.call("extras_attach_show", &args).await {
                crate::platform::log_error("could not show the attachment", &error);
            }
        });
    }

    /// The user picked `file`: it joins the attachments, and its preview
    /// and upload start in the extras module. False if it could not be
    /// taken (the user is told why).
    #[must_use]
    pub fn pick(self, file: &File) -> bool {
        if !self.attached.with_untracked(|all| has_room(all)) {
            self.app.toast(full_text());
            return false;
        }
        let Some(id) = random_key().and_then(|key| AttachmentId::new(key.as_str()).ok()) else {
            self.app
                .toast("This browser can't generate secure random ids.");
            return false;
        };
        let Some(slot) = self.slot.get_untracked() else {
            return false;
        };
        let kind = Kind::of(&file.type_(), &file.name());
        let id = if kind.is_video() {
            claims::claim(file, id)
        } else {
            id
        };
        self.attached
            .update(|all| all.push(Attachment::new(id.clone(), kind)));
        let args = js_sys::Array::of4(
            &JsValue::from_str(id.as_str()),
            file,
            &slot,
            &self.removed.get_value(),
        );
        spawn_local(async move {
            let outcome = match self.exports.call("extras_attach", &args).await {
                Ok(answer) => answered(&answer),
                Err(error) => {
                    crate::platform::log_error("could not attach the file", &error);
                    Err("Couldn't start the upload. Check the connection and try again.".to_owned())
                }
            };
            self.attached.try_update(|all| settle(all, &id, outcome));
        });
        true
    }

    /// Attachments `ids` are safe in the outbox: off the composer, which
    /// keeps any picked since.
    pub fn sent(self, ids: &[AttachmentId]) {
        if ids.is_empty() {
            return;
        }
        let _ = self
            .attached
            .try_update(|all| all.retain(|a| !ids.contains(&a.id)));
        for id in ids {
            let args = js_sys::Array::of1(&JsValue::from_str(id.as_str()));
            self.exports.call_loaded("extras_attach_sent", &args);
        }
    }
}

/// The answer of the module's `extras_attach`: a failure's text, or an
/// array with what a video says, if anything.
fn answered(answer: &JsValue) -> Outcome {
    match answer.as_string() {
        Some(why) => Err(why),
        None => Ok(answer
            .dyn_ref::<js_sys::Array>()
            .and_then(|said| said.get(0).as_string())),
    }
}

/// A composer's attach button: the phone offers its files, gallery and
/// (on most phones) camera, and `on_pick` takes each one picked, in order,
/// until it answers false (it could not take that one).
#[component]
pub fn AttachButton(
    on_pick: impl Fn(&File) -> bool + 'static,
    /// Whether nothing may be picked now.
    #[prop(optional, into)]
    disabled: Signal<bool>,
) -> impl IntoView {
    let on_change = move |ev: leptos::ev::Event| {
        let input: HtmlInputElement = event_target(&ev);
        if let Some(files) = input.files() {
            let _ = (0..files.length())
                .filter_map(|i| files.get(i))
                .all(|file| on_pick(&file));
        }
        // The same file can be picked again after a remove.
        input.set_value("");
    };
    view! {
        <label class="icon-button attach-button" title="Attach photos, videos or files">
            <input
                type="file"
                multiple
                class="visually-hidden"
                aria-label="Attach photos, videos or files"
                disabled=disabled
                on:change=on_change
            />
            <Icon paths=PAPERCLIP />
        </label>
    }
}
