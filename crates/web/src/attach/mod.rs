//! Attachments from a composer (design §5), the reply bar's or the "New
//! agent" sheet's: pick photos or any files from the phone, see
//! their previews, and send them with the prompt.
//!
//! - [`state`]: photo or file, the upload, the Send gate and what the
//!   prompt carries; pure, tested on the host.
//! - [`view`] (the app): the attach button, the preview's slot and the
//!   attachment's state.
//! - [`preview`], [`upload`] and [`video`] (the extras module): the preview
//!   (a photo's thumbnail or a file's name, progress, remove), decoding and
//!   shrinking a photo to a 2048 px JPEG, `POST /v1/attachments`, and a
//!   video in chunks to `/v1/videos`, all kept out of the app's WASM.
//! - [`claims`]: which video of the phone's has which id, so one cut short
//!   by a restart of the app carries on when it is picked again.
//!
//! What a video says joins the composer's text once the bridge has
//! transcribed it, for the user to read and change before Send.
//!
//! The upload starts as soon as something is picked, while the user types;
//! Send waits for it. The prompt then goes through the outbox like any
//! other, naming the attachment by its id, so a dead zone after the upload
//! costs nothing. Uploads belong to the agent, not its screen: they carry
//! on while the user looks at another one.

pub mod claims;
pub mod preview;
pub mod state;
pub mod upload;
pub mod video;
pub mod view;
