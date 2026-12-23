//! The page's side of attachments: the attach button, the slot their
//! previews are drawn into, and the state Send depends on. A preview itself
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

use super::state::{Attachment, Kept, Kind, full_text, has_room, settle};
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
    /// The attached photos and files, in the order they were picked.
    pub attached: RwSignal<Vec<Attachment>>,
    /// Where the extras module draws the previews.
    pub slot: NodeRef<Div>,
    /// What a preview's remove button calls, with the attachment's id.
    removed: StoredValue<JsValue, LocalStorage>,
    exports: Exports,
    app: AppState,
}

impl Attach {
    /// What was kept for `agent` ([`Live::kept_attachments`]: a first
    /// prompt's that was not sent), else nothing yet. Made in a component,
    /// for the app's handles; the previews are dropped with it.
    #[must_use]
    pub fn new(app: AppState, live: Live, agent: &AgentId) -> Self {
        let kept = live.kept_attachments(agent);
        let attached: RwSignal<Vec<_>> =
            RwSignal::new(kept.iter().cloned().map(Attachment::from).collect());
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
        on_cleanup(move || {
            let ids = attached.try_with_untracked(|all| all.iter().map(|a| a.id.clone()).collect());
            attach.clear(&ids.unwrap_or_else(Vec::new));
        });
        if !kept.is_empty() {
            let ids: Vec<_> = kept.iter().map(|k| k.id.clone()).collect();
            attach.slot.on_load(move |slot| {
                for kept in kept {
                    attach.show(kept, &slot);
                }
            });
            // Each is kept until it is sent or removed.
            Effect::new(move |_| {
                attached.with(|all| {
                    for id in ids.iter().filter(|id| all.iter().all(|a| &a.id != *id)) {
                        live.forget_attachment(id);
                    }
                });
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
                Ok(answer) => answer.as_string().map_or(Ok(()), Err),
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
        self.clear(ids);
    }

    /// Removes the previews of `ids`, those the extras module drew.
    fn clear(self, ids: &[AttachmentId]) {
        for id in ids {
            let args = js_sys::Array::of1(&JsValue::from_str(id.as_str()));
            self.exports.call_loaded("extras_attach_clear", &args);
        }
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
        <label class="icon-button attach-button" title="Attach photos or files">
            <input
                type="file"
                multiple
                class="visually-hidden"
                aria-label="Attach photos or files"
                disabled=disabled
                on:change=on_change
            />
            <Icon paths=PAPERCLIP />
        </label>
    }
}
