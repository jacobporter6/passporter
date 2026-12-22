//! The extras module's preview of the composer's attachment: a photo's
//! thumbnail (or a file's icon and name), the upload's progress and a
//! remove button, drawn into the slot the page hands over
//! ([`super::view::Attach`]) or the "New agent" sheet's own
//! ([`crate::spawn::view`]). One attachment at a time.

use core::cell::RefCell;

use leptos::prelude::*;
use protocol::AttachmentId;
use wasm_bindgen::JsCast;
use web_sys::{File, HtmlCanvasElement, HtmlElement};

use super::state::{Attachment, Kept, Kind, Phase};
use super::upload;
use crate::extras::mount::Mounted;
use crate::ui::icons::{self, Icon};

/// The preview on screen.
struct Preview {
    id: AttachmentId,
    phase: RwSignal<Phase>,
    slot: HtmlElement,
    _view: Mounted,
}

/// Called when the user removes the attachment. Boxed, so the page's and
/// the sheet's share one copy of the code (the WASM size budget).
pub type Removed = Box<dyn Fn()>;

thread_local! {
    static PREVIEW: RefCell<Option<Preview>> = const { RefCell::new(None) };
}

/// Draws attachment `id`'s preview in `slot` (replacing any other), then
/// uploads `file` (a photo shrunk first). `removed` is called if the user
/// removes it.
///
/// # Errors
///
/// What to tell the user if the photo could not be sent.
pub async fn attach(
    id: AttachmentId,
    file: File,
    slot: HtmlElement,
    removed: Removed,
) -> Result<(), String> {
    let kind = Kind::of(&file.type_(), &file.name());
    draw(
        id.clone(),
        kind.clone(),
        Phase::Uploading,
        kind.is_photo(),
        &slot,
        removed,
    );
    let thumb: Option<HtmlCanvasElement> = slot
        .query_selector("canvas")
        .ok()
        .flatten()
        .and_then(|canvas| canvas.dyn_into().ok());
    let outcome = upload::attach(&id, &file, &kind, thumb.as_ref()).await;
    PREVIEW.with_borrow(|preview| {
        if let Some(preview) = preview.as_ref().filter(|p| p.id == id) {
            preview.phase.set(
                outcome
                    .clone()
                    .map_or_else(Phase::Failed, |()| Phase::Ready),
            );
        }
    });
    outcome
}

/// Draws `kept`, already on the bridge, in `slot` (replacing any other
/// preview): with an icon, for the picked file is gone. `removed` as for
/// [`attach`].
pub fn show(kept: Kept, slot: &HtmlElement, removed: Removed) {
    let Attachment { id, kind, phase } = kept.into();
    draw(id, kind, phase, false, slot, removed);
}

/// Draws the preview of attachment `id`, a `kind` at `phase`, in `slot`,
/// with a canvas for its `thumbnail` or else an icon.
fn draw(
    id: AttachmentId,
    kind: Kind,
    phase: Phase,
    thumbnail: bool,
    slot: &HtmlElement,
    removed: Removed,
) {
    clear();
    let phase = RwSignal::new(phase);
    let remove = move |_| {
        removed();
        clear();
    };
    let view = Mounted::new(
        slot.clone(),
        move || {
            view! {
                <div class=move || phase.with(Phase::class)>
                    <div class="attach-thumb">
                        {if thumbnail {
                            view! { <canvas aria-hidden="true"></canvas> }.into_any()
                        } else {
                            view! { <Icon paths=icons::FILE /> }.into_any()
                        }}
                        <span class="spinner" aria-hidden="true"></span>
                    </div>
                    <p class="attach-status" role="status">{move || phase.with(|p| p.status(&kind))}</p>
                    <button type="button" class="icon-button" aria-label="Remove attachment" on:click=remove>
                        <Icon paths=icons::CLOSE />
                    </button>
                </div>
            }
            .into_any()
        },
        |_| false,
    );
    PREVIEW.set(Some(Preview {
        id,
        phase,
        slot: slot.clone(),
        _view: view,
    }));
}

/// Removes the preview drawn in `slot`, if it is still the one on screen
/// (another composer may have drawn its own since).
pub fn clear_in(slot: &HtmlElement) {
    if PREVIEW.with_borrow(|preview| preview.as_ref().is_some_and(|p| &p.slot == slot)) {
        clear();
    }
}

/// Removes the preview, if one is on screen.
pub fn clear() {
    // Dropped outside the borrow: unmounting may run arbitrary code.
    let preview = PREVIEW.take();
    drop(preview);
}
