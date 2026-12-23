//! Videos (design §5): too big for one request, so `POST /v1/videos`
//! declares one ([`NewVideo`], inbound: strict), `PATCH /v1/videos/:id`
//! sends its bytes in chunks, and every answer is its [`VideoStatus`]
//! (outbound: tolerant):
//!
//! ```json
//! { "videoId": "9ca09978-ef89-46fd-9a85-118b84bee7b4", "name": "kitchen.mp4", "totalBytes": 482130000 }
//! { "videoId": "9ca09978-ef89-46fd-9a85-118b84bee7b4", "offset": 4194304, "totalBytes": 482130000, "state": "uploading" }
//! ```
//!
//! Once the last byte is in, the bridge takes still frames from it and
//! transcribes its speech; a prompt may then carry it by its id, like any
//! other attachment ([`crate::Attachments`]).

use serde::{Deserialize, Serialize};

use crate::attachment::FileName;
use crate::error::ValidationError;
use crate::ids::AttachmentId;

/// `POST /v1/videos`: declares a video before its bytes are sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "RawNewVideo")]
pub struct NewVideo {
    video_id: AttachmentId,
    name: FileName,
    total_bytes: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawNewVideo {
    video_id: AttachmentId,
    name: FileName,
    total_bytes: u64,
}

impl TryFrom<RawNewVideo> for NewVideo {
    type Error = ValidationError;

    fn try_from(raw: RawNewVideo) -> Result<Self, Self::Error> {
        Self::new(raw.video_id, raw.name, raw.total_bytes)
    }
}

impl NewVideo {
    /// A video of `total_bytes` bytes called `name`. `video_id` is the
    /// phone's own id for it: declaring it again answers with how much of
    /// it the bridge has, so an interrupted upload resumes.
    ///
    /// # Errors
    ///
    /// It is empty.
    pub fn new(
        video_id: AttachmentId,
        name: FileName,
        total_bytes: u64,
    ) -> Result<Self, ValidationError> {
        if total_bytes == 0 {
            return Err(ValidationError::Empty {
                field: "totalBytes",
            });
        }
        Ok(Self {
            video_id,
            name,
            total_bytes,
        })
    }

    /// The phone's id for it.
    #[must_use]
    pub const fn video_id(&self) -> &AttachmentId {
        &self.video_id
    }

    /// Its file name.
    #[must_use]
    pub const fn name(&self) -> &FileName {
        &self.name
    }

    /// Its exact size in bytes.
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

/// Where a video is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoState {
    /// Waiting for more bytes.
    Uploading,
    /// Complete; its frames and speech are being taken from it.
    Processing,
    /// A prompt may carry it.
    Ready,
    /// It could not be used; see [`VideoStatus::failure`].
    Failed,
    /// A state this app predates.
    #[serde(other)]
    Unknown,
}

/// Why a video could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoFailure {
    /// Not a video the bridge can read (MP4, MOV, 3GP, `WebM`, MKV).
    Unsupported,
    /// Longer than the bridge takes.
    TooLong,
    /// The bridge has no `ffmpeg`.
    Unavailable,
    /// Reading it failed. Declaring it again tries again.
    Processing,
    /// A reason this app predates.
    #[serde(other)]
    Unknown,
}

/// What the bridge made of a video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoSummary {
    /// Its length.
    pub duration_ms: u64,
    /// How many still frames were taken from it.
    pub frames: u32,
    /// What is said in it: empty if nothing is, `None` if its speech could
    /// not be transcribed.
    #[serde(default)]
    pub transcript: Option<String>,
}

/// A video's progress: the answer to every video request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoStatus {
    /// The video.
    pub video_id: AttachmentId,
    /// Bytes received; the next chunk must start here.
    pub offset: u64,
    /// The declared size.
    pub total_bytes: u64,
    /// Where it is.
    pub state: VideoState,
    /// Why it failed, for [`VideoState::Failed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<VideoFailure>,
    /// What was made of it, for [`VideoState::Ready`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<VideoSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "9ca09978-ef89-46fd-9a85-118b84bee7b4";

    #[test]
    fn a_declaration_is_strict() {
        let parse = |json: String| serde_json::from_str::<NewVideo>(&json);
        let ok = parse(format!(
            r#"{{"videoId":"{ID}","name":"kitchen.mp4","totalBytes":5}}"#
        ))
        .unwrap();
        assert_eq!(ok.name().as_str(), "kitchen.mp4");
        assert_eq!(ok.total_bytes(), 5);
        assert_eq!(ok.video_id().as_str(), ID);
        for bad in [
            format!(r#"{{"videoId":"{ID}","name":"kitchen.mp4","totalBytes":0}}"#),
            format!(r#"{{"videoId":"{ID}","name":"../x.mp4","totalBytes":5}}"#),
            format!(r#"{{"videoId":"{ID}","name":"a.mp4","totalBytes":5,"path":"/"}}"#),
            r#"{"videoId":"../x","name":"a.mp4","totalBytes":5}"#.to_owned(),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_status_from_a_newer_bridge_still_reads() {
        let status: VideoStatus = serde_json::from_str(&format!(
            r#"{{"videoId":"{ID}","offset":1,"totalBytes":2,"state":"napping","failure":"bored","extra":1}}"#
        ))
        .unwrap();
        assert_eq!(status.state, VideoState::Unknown);
        assert_eq!(status.failure, Some(VideoFailure::Unknown));
        assert_eq!(status.summary, None);
    }
}
