//! The extras WASM: the app's rarely used surfaces (the "New agent" and
//! Runbooks sheets, the Settings groups, the link confirm, the search of
//! past sessions, an agent's rename field), with its own Leptos runtime.
//!
//! trunk builds this binary as an ES module (`data-type="worker"` with
//! `data-bindgen-target="web"` in `index.html`): `extras.js` and
//! `extras_bg.wasm`, which `public/module-boot.js` loads the first time
//! one of them opens (`web::extras::page`), keeping this code out of the
//! app's WASM. The logic lives in [`web::extras::mount`] and each
//! feature's `view`; these are only the exports, each surface named by
//! its [`Surface::name`], plus the composer's photo preview and upload
//! ([`web::attach::preview`]) and the read-only view's Resume
//! ([`web::history::resume`]).

use js_sys::{Array, Function, Promise};
use protocol::AttachmentId;
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen_futures::future_to_promise;
use web::attach::preview::Removed;
use web::attach::state::Kept;
use web::extras::Surface;
use web::extras::mount;
use web::{attach, history, platform};
use web_sys::{File, HtmlElement};

/// [`mount::init`]: takes the page's host function. Called once, right after
/// loading. Panics in this module are reported to the console from here
/// on, like the app's.
#[wasm_bindgen]
pub fn extras_init(host: Function) {
    platform::install_panic_hook();
    mount::init(host);
}

/// [`mount::mount`]: draw `surface` in `root`, fed `feed`.
#[wasm_bindgen]
pub fn extras_mount(surface: &str, root: HtmlElement, feed: &str) {
    if let Some(surface) = Surface::named(surface) {
        mount::mount(surface, root, feed);
    }
}

/// [`mount::update`]: a new feed for `surface`. False if it isn't mounted
/// or didn't use it.
#[wasm_bindgen]
#[must_use]
pub fn extras_update(surface: &str, feed: &str) -> bool {
    Surface::named(surface).is_some_and(|surface| mount::update(surface, feed))
}

/// [`mount::unmount`]: remove `surface`.
#[wasm_bindgen]
pub fn extras_unmount(surface: &str) {
    if let Some(surface) = Surface::named(surface) {
        mount::unmount(surface);
    }
}

/// [`attach::preview::attach`]: draws attachment `id`'s preview in `slot`,
/// then uploads `file` (a photo shrunk first); `removed` is called
/// with `id` if the user removes it.
/// A promise of an array once it is on the bridge, with what a video says
/// (if anything) in it, or of the failure's text.
#[wasm_bindgen]
pub fn extras_attach(id: &str, file: File, slot: HtmlElement, removed: Function) -> Promise {
    let id = AttachmentId::new(id);
    future_to_promise(async move {
        let outcome = match id {
            Ok(id) => {
                let removed = calls(removed, &id);
                attach::preview::attach(id, file, slot, removed).await
            }
            Err(error) => Err(error.to_string()),
        };
        Ok(match outcome {
            Ok(said) => said
                .into_iter()
                .map(JsValue::from)
                .collect::<Array>()
                .into(),
            Err(why) => why.into(),
        })
    })
}

/// [`attach::preview::show`]: draws the preview of an attachment picked
/// before (`kept`: a [`Kept`] as JSON) in `slot`; `removed` as for
/// [`extras_attach`].
#[wasm_bindgen]
pub fn extras_attach_show(kept: &str, slot: &HtmlElement, removed: Function) {
    if let Ok(kept) = serde_json::from_str::<Kept>(kept) {
        let removed = calls(removed, &kept.id);
        attach::preview::show(kept, slot, removed);
    }
}

/// Calls `f`, the page's, with `id`.
fn calls(f: Function, id: &AttachmentId) -> Removed {
    let id = JsValue::from_str(id.as_str());
    Box::new(move || {
        let _ = f.call1(&JsValue::NULL, &id);
    })
}

/// [`history::resume::run_named`]: resumes session `id` of agent kind
/// `kind` for the read-only view. A promise of `undefined` once its agent
/// is open, or of what to say instead (`[text, agent id or undefined]`).
#[wasm_bindgen]
pub fn extras_resume(kind: String, id: String) -> Promise {
    future_to_promise(async move { Ok(history::resume::run_named(&kind, &id).await) })
}

/// [`attach::preview::clear_in`]: removes the previews drawn in `slot`.
#[wasm_bindgen]
pub fn extras_attach_clear(slot: &HtmlElement) {
    attach::preview::clear_in(slot);
}

/// [`attach::preview::sent`]: attachment `id` is on its way to the agent.
#[wasm_bindgen]
pub fn extras_attach_sent(id: &str) {
    if let Ok(id) = AttachmentId::new(id) {
        attach::preview::sent(&id);
    }
}

fn main() {}
