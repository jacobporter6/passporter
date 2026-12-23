//! Attachments from a composer (design §5), the reply bar's or the "New
//! agent" sheet's: pick photos or any files from the phone, see
//! their previews, and send them with the prompt.
//!
//! - [`state`]: photo or file, the upload, the Send gate and what the
//!   prompt carries; pure, tested on the host.
//! - [`view`] (the app): the attach button, the preview's slot and the
//!   attachment's state.
//! - [`preview`] and [`upload`] (the extras module): the preview (a
//!   photo's thumbnail or a file's name, progress, remove), decoding and
//!   shrinking a photo to a 2048 px JPEG, and `POST /v1/attachments`, all
//!   kept out of the app's WASM.
//!
//! The upload starts as soon as something is picked, while the user types;
//! Send waits for it. The prompt then goes through the outbox like any
//! other, naming the attachment by its id, so a dead zone after the upload
//! costs nothing.

pub mod preview;
pub mod state;
pub mod upload;
pub mod view;
