//! The page's side of an attachment: the attach button, the slot its
//! preview is drawn into, and the state Send depends on. The preview itself
//! (the thumbnail or file name, the upload's progress, the remove button)
//! and the work behind it run in the extras module ([`super::preview`],
//! [`super::upload`]), keeping them out of the app's WASM.

use leptos::html::Div;
use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{AgentId, AttachmentId};
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::{File, HtmlDivElement, HtmlInputElement};

use super::state::{Attachment, Kept, Kind};
use crate::extras::page::Exports;
use crate::idgen::random_key;
use crate::live::Live;
use crate::ui::AppState;
use crate::ui::icons::{Icon, Paths};

/// A paperclip.
const PAPERCLIP: Paths = &[
    "M20 11.5l-7.8 7.8a5 5 0 0 1-7.1-7.1l8.5-8.5a3.3 3.3 0 0 1 4.7 4.7l-8.5 8.5a1.7 1.7 0 0 1-2.4-2.4l7.8-7.8",
];

/// One reply bar's attachment: its state, the slot its preview is drawn
/// in, and the module that draws and sends it.
#[derive(Debug, Clone, Copy)]
pub struct Attach {
    /// The attached photo or file, if any.
    pub attached: RwSignal<Option<Attachment>>,
    /// Where the extras module draws the preview.
    pub slot: NodeRef<Div>,
    /// What the preview's remove button calls.
    removed: StoredValue<JsValue, LocalStorage>,
    exports: Exports,
    app: AppState,
}

impl Attach {
    /// What was kept for `agent` ([`Live::kept_attachment`]: a first
    /// prompt's that was not sent), else nothing yet. Made in a component,
    /// for the app's handles; the preview is dropped with it.
    #[must_use]
    pub fn new(app: AppState, live: Live, agent: &AgentId) -> Self {
        let kept = live.kept_attachment(agent);
        let attached = RwSignal::new(kept.clone().map(Attachment::from));
        let removed = Closure::<dyn Fn()>::new(move || {
            let _ = attached.try_set(None);
        })
        .into_js_value();
        let attach = Self {
            attached,
            slot: NodeRef::new(),
            removed: StoredValue::new_local(removed),
            exports: Exports::current(),
            app,
        };
        on_cleanup(move || attach.clear());
        if let Some(kept) = kept {
            let id = kept.id.clone();
            attach.slot.on_load(move |slot| attach.show(kept, &slot));
            // Kept until it is sent, removed or replaced.
            Effect::new(move |_| {
                if attached.with(|a| a.as_ref().is_none_or(|a| a.id != id)) {
                    live.forget_attachment(&id);
                }
            });
        }
        attach
    }

    /// Draws the preview of `kept` in `slot`.
    fn show(self, kept: Kept, slot: &HtmlDivElement) {
        let args = js_sys::Array::of4(
            &JsValue::from_str(kept.id.as_str()),
            &kept.name.map_or(JsValue::UNDEFINED, JsValue::from),
            slot,
            &self.removed.get_value(),
        );
        spawn_local(async move {
            if let Err(error) = self.exports.call("extras_attach_show", &args).await {
                crate::platform::log_error("could not show the attachment", &error);
            }
        });
    }

    /// The user picked `file`: it replaces any attachment, and its preview
    /// and upload start in the extras module.
    pub fn pick(self, file: &File) {
        let Some(id) = random_key().and_then(|key| AttachmentId::new(key.as_str()).ok()) else {
            self.app
                .toast("This browser can't generate secure random ids.");
            return;
        };
        let Some(slot) = self.slot.get_untracked() else {
            return;
        };
        let kind = Kind::of(&file.type_(), &file.name());
        self.attached.set(Some(Attachment::new(id.clone(), kind)));
        let args = js_sys::Array::of4(
            &JsValue::from_str(id.as_str()),
            file,
            &slot,
            &self.removed.get_value(),
        );
        spawn_local(async move {
            let outcome = match self.exports.call("extras_attach", &args).await {
                Ok(answer) => answer.as_string().map_or(Ok(()), Err),
                Err(error) => {
                    crate::platform::log_error("could not attach the file", &error);
                    Err("Couldn't start the upload. Check the connection and try again.".to_owned())
                }
            };
            self.attached.try_update(|attached| {
                if let Some(attached) = attached {
                    attached.settle(&id, outcome);
                }
            });
        });
    }

    /// Attachment `id` is safe in the outbox: off the composer, unless
    /// another one replaced it meanwhile.
    pub fn sent(self, id: &AttachmentId) {
        let same = self
            .attached
            .try_with_untracked(|attached| attached.as_ref().is_some_and(|a| &a.id == id));
        if same == Some(true) {
            let _ = self.attached.try_set(None);
            self.clear();
        }
    }

    /// Removes the preview, if the extras module drew one.
    fn clear(self) {
        self.exports.call_loaded("extras_attach_clear");
    }
}

/// A composer's attach button: the phone offers its files, gallery and
/// (on most phones) camera, and `on_pick` takes the one picked.
#[component]
pub fn AttachButton(
    on_pick: impl Fn(&File) + 'static,
    /// Whether nothing may be picked now.
    #[prop(optional, into)]
    disabled: Signal<bool>,
) -> impl IntoView {
    let on_change = move |ev: leptos::ev::Event| {
        let input: HtmlInputElement = event_target(&ev);
        if let Some(file) = input.files().and_then(|files| files.get(0)) {
            on_pick(&file);
        }
        // The same file can be picked again after a remove.
        input.set_value("");
    };
    view! {
        <label class="icon-button attach-button" title="Attach a photo or file">
            <input
                type="file"
                class="visually-hidden"
                aria-label="Attach a photo or file"
                disabled=disabled
                on:change=on_change
            />
            <Icon paths=PAPERCLIP />
        </label>
    }
}
