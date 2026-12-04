//! The extras module's preview of the composer's attachment: a photo's
//! thumbnail (or a file's icon and name), the upload's progress and a
//! remove button, drawn into the slot the page hands over
//! ([`super::view::Attach`]). One attachment at a time.

use core::cell::RefCell;

use js_sys::Function;
use leptos::prelude::*;
use protocol::AttachmentId;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{File, HtmlCanvasElement, HtmlElement};

use super::state::{Kind, Phase};
use super::upload;
use crate::extras::mount::Mounted;
use crate::ui::icons::{self, Icon};

/// The preview on screen.
struct Preview {
    id: AttachmentId,
    phase: RwSignal<Phase>,
    _view: Mounted,
}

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
    removed: Function,
) -> Result<(), String> {
    clear();
    let kind = Kind::of(&file.type_(), &file.name());
    let photo = kind.is_photo();
    let label = kind.clone();
    let phase = RwSignal::new(Phase::Uploading);
    let remove = move |_| {
        let _ = removed.call0(&JsValue::NULL);
        clear();
    };
    let view = Mounted::new(
        slot.clone(),
        move || {
            view! {
                <div class=move || phase.with(Phase::class)>
                    <div class="attach-thumb">
                        {if photo {
                            view! { <canvas aria-hidden="true"></canvas> }.into_any()
                        } else {
                            view! { <Icon paths=icons::FILE /> }.into_any()
                        }}
                        <span class="spinner" aria-hidden="true"></span>
                    </div>
                    <p class="attach-status" role="status">{move || phase.with(|p| p.status(&label))}</p>
                    <button type="button" class="icon-button" aria-label="Remove attachment" on:click=remove>
                        <Icon paths=icons::CLOSE />
                    </button>
                </div>
            }
            .into_any()
        },
        |_| false,
    );
    let thumb: Option<HtmlCanvasElement> = slot
        .query_selector("canvas")
        .ok()
        .flatten()
        .and_then(|canvas| canvas.dyn_into().ok());
    PREVIEW.set(Some(Preview {
        id: id.clone(),
        phase,
        _view: view,
    }));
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

/// Removes the preview, if one is on screen.
pub fn clear() {
    // Dropped outside the borrow: unmounting may run arbitrary code.
    let preview = PREVIEW.take();
    drop(preview);
}
