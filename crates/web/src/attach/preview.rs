//! The extras module's previews of the composer's attachments: each a photo's
//! thumbnail (or a file's icon and name), the upload's progress and a
//! remove button, drawn into the slot the page hands over
//! ([`super::view::Attach`]) or the "New agent" sheet's own
//! ([`crate::spawn::view`]), one under the other in the order picked.
//!
//! A preview goes with the screen it is on; the upload behind it (a
//! [`Job`]) does not, and is drawn again where it is when the user comes
//! back ([`show`]). It ends when the attachment is sent or removed.

use core::cell::RefCell;

use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::AttachmentId;
use wasm_bindgen::JsCast;
use web_sys::{File, HtmlCanvasElement, HtmlElement};

use super::state::{Attachment, Kept, Kind, Outcome, Phase};
use super::{claims, upload, video};
use crate::extras::mount::Mounted;
use crate::ui::icons::{self, Icon};

/// An upload, under way or over.
struct Job {
    id: AttachmentId,
    /// Outlives any preview of it.
    phase: ArcRwSignal<Phase>,
}

/// A preview on screen.
struct Preview {
    id: AttachmentId,
    slot: HtmlElement,
    _view: Mounted,
}

/// Called when the user removes the attachment. Boxed, so the page's and
/// the sheet's share one copy of the code (the WASM size budget).
pub type Removed = Box<dyn Fn()>;

thread_local! {
    static JOBS: RefCell<Vec<Job>> = const { RefCell::new(Vec::new()) };
    static PREVIEWS: RefCell<Vec<Preview>> = const { RefCell::new(Vec::new()) };
}

/// Where the upload of `id` is, unless it was sent or removed.
fn phase_of(id: &AttachmentId) -> Option<ArcRwSignal<Phase>> {
    JOBS.with_borrow(|all| all.iter().find(|j| &j.id == id).map(|j| j.phase.clone()))
}

/// Draws attachment `id`'s preview in `slot` (after any others), then
/// uploads `file` (a photo shrunk first) once the uploads before it are
/// over. `removed` is called if the user removes it; if it is gone before
/// its turn, nothing is uploaded.
///
/// # Errors
///
/// What to tell the user if it could not be sent.
pub async fn attach(id: AttachmentId, file: File, slot: HtmlElement, removed: Removed) -> Outcome {
    let kind = Kind::of(&file.type_(), &file.name());
    let phase = ArcRwSignal::new(Phase::Uploading);
    JOBS.with_borrow_mut(|all| {
        all.push(Job {
            id: id.clone(),
            phase: phase.clone(),
        });
    });
    let thumbnail = kind.is_photo();
    draw(id.clone(), kind.clone(), phase, thumbnail, &slot, removed);
    let thumb: Option<HtmlCanvasElement> = slot
        .last_element_child()
        .and_then(|preview| preview.query_selector("canvas").ok().flatten())
        .and_then(|canvas| canvas.dyn_into().ok());
    let turn = upload::turn(kind.is_video()).await;
    if phase_of(&id).is_none() {
        return Ok(None);
    }
    let outcome = if kind.is_video() {
        let show = |now| phase_of(&id).map(|phase| phase.set(now)).is_some();
        video::upload(&id, &file, show).await
    } else {
        let sent = upload::attach(&id, &file, &kind, thumb.as_ref()).await;
        sent.map(|()| None)
    };
    drop(turn);
    if let Some(phase) = phase_of(&id) {
        phase.set(match &outcome {
            Ok(_) => Phase::Ready,
            Err(why) => Phase::Failed(why.clone()),
        });
    }
    outcome
}

/// Draws `kept` in `slot` (after any others) where its upload is, or as it
/// was kept if it isn't known here: with an icon, for the picked file is
/// gone. `removed` as for [`attach`].
pub fn show(kept: Kept, slot: &HtmlElement, removed: Removed) {
    let Attachment {
        id, kind, phase, ..
    } = kept.into();
    let phase = phase_of(&id).unwrap_or_else(|| ArcRwSignal::new(phase));
    draw(id, kind, phase, false, slot, removed);
}

/// Draws the preview of attachment `id`, a `kind` at `phase`, in `slot`,
/// with a canvas for its `thumbnail` or else an icon.
fn draw(
    id: AttachmentId,
    kind: Kind,
    phase: ArcRwSignal<Phase>,
    thumbnail: bool,
    slot: &HtmlElement,
    removed: Removed,
) {
    let this = id.clone();
    let video = kind.is_video();
    let now = phase.clone();
    let remove = move |_| {
        removed();
        if video {
            abandon(&this, matches!(now.get_untracked(), Phase::Failed(_)));
        }
        end(&this);
    };
    let class = phase.clone();
    let view = Mounted::new(
        slot.clone(),
        move || {
            view! {
                <div class=move || class.with(Phase::class)>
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
        slot: slot.clone(),
        _view: view,
    };
    PREVIEWS.with_borrow_mut(|all| all.push(preview));
}

/// The user removed video `id`: the bridge deletes it, unless it `failed`,
/// when picking it again carries on with what is there.
fn abandon(id: &AttachmentId, failed: bool) {
    if failed {
        claims::release(id);
        return;
    }
    claims::forget(id);
    let id = id.clone();
    spawn_local(async move { video::discard(&id).await });
}

/// This device was forgotten, and what it uploaded with it: every upload
/// stops.
pub fn forget_all() {
    claims::clear();
    JOBS.take();
}

/// Attachment `id` was sent.
pub fn sent(id: &AttachmentId) {
    claims::forget(id);
    end(id);
}

/// Attachment `id` is off its message: its preview goes, and its upload
/// stops.
fn end(id: &AttachmentId) {
    JOBS.with_borrow_mut(|all| all.retain(|job| &job.id != id));
    take(|preview| &preview.id == id);
}

/// Removes the previews drawn in `slot`; their uploads carry on.
pub fn clear_in(slot: &HtmlElement) {
    take(|preview| &preview.slot == slot);
}

/// Removes the previews `gone` picks.
fn take(gone: impl Fn(&Preview) -> bool) {
    // Dropped outside the borrow: unmounting may run arbitrary code.
    let taken: Vec<_> = PREVIEWS.with_borrow_mut(|all| all.extract_if(.., |p| gone(p)).collect());
    drop(taken);
}
