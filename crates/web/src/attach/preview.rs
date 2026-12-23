//! The extras module's previews of the composer's attachments: each a photo's
//! thumbnail (or a file's icon and name), the upload's progress and a
//! remove button, drawn into the slot the page hands over
//! ([`super::view::Attach`]) or the "New agent" sheet's own
//! ([`crate::spawn::view`]), one under the other in the order picked.

use core::cell::RefCell;

use leptos::prelude::*;
use protocol::AttachmentId;
use wasm_bindgen::JsCast;
use web_sys::{File, HtmlCanvasElement, HtmlElement};

use super::state::{Attachment, Kept, Kind, Phase};
use super::upload;
use crate::extras::mount::Mounted;
use crate::ui::icons::{self, Icon};

/// A preview on screen.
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
    static PREVIEWS: RefCell<Vec<Preview>> = const { RefCell::new(Vec::new()) };
}

/// Draws attachment `id`'s preview in `slot` (after any others), then
/// uploads `file` (a photo shrunk first) once the uploads before it are
/// over. `removed` is called if the user removes it; if its preview is gone
/// before its turn, nothing is uploaded.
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
        .last_element_child()
        .and_then(|preview| preview.query_selector("canvas").ok().flatten())
        .and_then(|canvas| canvas.dyn_into().ok());
    let turn = upload::turn().await;
    if !PREVIEWS.with_borrow(|all| all.iter().any(|p| p.id == id)) {
        return Ok(());
    }
    let outcome = upload::attach(&id, &file, &kind, thumb.as_ref()).await;
    drop(turn);
    PREVIEWS.with_borrow(|all| {
        if let Some(preview) = all.iter().find(|p| p.id == id) {
            preview.phase.set(
                outcome
                    .clone()
                    .map_or_else(Phase::Failed, |()| Phase::Ready),
            );
        }
    });
    outcome
}

/// Draws `kept`, already on the bridge, in `slot` (after any others):
/// with an icon, for the picked file is gone. `removed` as for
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
    let phase = RwSignal::new(phase);
    let this = id.clone();
    let remove = move |_| {
        removed();
        clear(&this);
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
    let preview = Preview {
        id,
        phase,
        slot: slot.clone(),
        _view: view,
    };
    PREVIEWS.with_borrow_mut(|all| all.push(preview));
}

/// Removes the previews drawn in `slot`.
pub fn clear_in(slot: &HtmlElement) {
    take(|preview| &preview.slot == slot);
}

/// Removes attachment `id`'s preview, if it is on screen.
pub fn clear(id: &AttachmentId) {
    take(|preview| &preview.id == id);
}

/// Removes the previews `gone` picks.
fn take(gone: impl Fn(&Preview) -> bool) {
    // Dropped outside the borrow: unmounting may run arbitrary code.
    let taken: Vec<_> = PREVIEWS.with_borrow_mut(|all| all.extract_if(.., |p| gone(p)).collect());
    drop(taken);
}
