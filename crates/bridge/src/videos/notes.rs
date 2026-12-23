//! `index.md`, the page an agent is pointed at for a video: what the
//! folder holds, how to use and keep it, and a timeline pairing each still
//! frame with what was being said.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use crate::audio::clean_text;

/// A still kept from the video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Frame {
    /// When it shows.
    pub(super) at: Duration,
    /// Its file name, in `frames/`.
    pub(super) file: String,
}

/// Something said in the video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Said {
    /// When.
    pub(super) at: Duration,
    /// As the recognizer gave it: one that continues the word before it
    /// does not begin with a space.
    pub(super) text: String,
}

/// Everything the page says.
#[derive(Debug)]
pub(super) struct Notes<'a> {
    /// The video's name on the phone, made safe.
    pub(super) name: &'a str,
    /// The folder, as an absolute path.
    pub(super) folder: &'a Path,
    /// The video's file name in the folder.
    pub(super) video: &'a str,
    pub(super) duration: Duration,
    pub(super) frames: &'a [Frame],
    /// `None` if the speech could not be transcribed.
    pub(super) speech: Option<&'a [Said]>,
}

/// `4:05`, or `1:02:03` past an hour.
pub(super) fn clock(at: Duration) -> String {
    let secs = at.as_secs();
    let (hours, minutes, secs) = (secs / 3600, secs / 60 % 60, secs % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// All that was said, as one line of prose.
pub(super) fn transcript(speech: &[Said]) -> String {
    clean_text(&speech.iter().map(|s| s.text.as_str()).collect::<String>())
}

impl Notes<'_> {
    /// The page, in Markdown.
    pub(super) fn page(&self) -> String {
        let Self {
            name,
            folder,
            video,
            duration,
            frames,
            speech,
        } = self;
        let mut page = format!(
            "# Video: {name}\n\n\
             The user filmed this ({length}) and sent it from their phone. \
             You can't play it, so it has been taken apart into still frames \
             and a transcript.\n\n\
             - `{video}`: the video itself (for `ffmpeg`, if you need a frame \
             between these).\n\
             - `frames/`: {count} stills, named by when they show \
             (`02m05s.jpg` is 2:05). Open them as images.\n\
             - `index.md`: this page.\n\n\
             ## Using it\n\n\
             1. **Keep it first.** This folder is deleted within 7 days. \
             Unless the user says otherwise, copy all of it into the project \
             you are working in, under `assets/videos/<date>-<short name>/` \
             or wherever the project keeps such things, and work from the \
             copy:\n   `{folder}`\n\
             2. Don't commit the video: add it to `.gitignore`. Commit this \
             page and only the frames the work relies on.\n\
             3. What the user typed with the video says what to do, and wins \
             where the two differ. The transcript was made by a machine: \
             check names, numbers and dimensions against the frames, and ask \
             about any that matter and don't fit.\n\
             4. Measurements are only as good as what was said aloud. Don't \
             read them off a frame without saying that they are estimates.\n\n\
             ## Timeline\n\n",
            length = clock(*duration),
            count = frames.len(),
            folder = folder.display(),
        );
        match speech {
            None => page
                .push_str("The speech could not be transcribed. If it matters, tell the user.\n\n"),
            Some([]) => page.push_str("Nothing is said in it.\n\n"),
            Some(_) => {}
        }
        let mut speech = speech.unwrap_or_default().iter().peekable();
        for (i, frame) in frames.iter().enumerate() {
            let until = frames.get(i + 1).map(|next| next.at);
            let mut words = String::new();
            // A piece that continues a word stays with the word.
            while let Some(said) = speech.next_if(|said| {
                until.is_none_or(|until| said.at < until) || continues(&words, &said.text)
            }) {
                words.push_str(&said.text);
            }
            let _ = write!(page, "- {} `frames/{}`", clock(frame.at), frame.file);
            let words = clean_text(&words);
            if !words.is_empty() {
                let _ = write!(page, ": \"{words}\"");
            }
            page.push('\n');
        }
        page
    }
}

/// Whether `next` carries on the last word of `words`. Only in scripts with
/// letter case: others (Japanese, Thai) put no spaces between words, so
/// every piece would seem to.
fn continues(words: &str, next: &str) -> bool {
    let of_word = |c: char| c.is_lowercase() || c.is_uppercase() || c.is_ascii_digit();
    words.ends_with(of_word) && next.starts_with(|c: char| of_word(c) || c.is_ascii_punctuation())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(secs: u64, file: &str) -> Frame {
        Frame {
            at: Duration::from_secs(secs),
            file: file.to_owned(),
        }
    }

    fn said(secs: u64, text: &str) -> Said {
        Said {
            at: Duration::from_secs(secs),
            text: text.to_owned(),
        }
    }

    fn page(speech: Option<&[Said]>) -> String {
        Notes {
            name: "kitchen.mp4",
            folder: Path::new("/state/videos/id/kitchen"),
            video: "video.mp4",
            duration: Duration::from_secs(8),
            frames: &[frame(1, "00m01s.jpg"), frame(5, "00m05s.jpg")],
            speech,
        }
        .page()
    }

    #[test]
    fn each_frame_has_what_was_said_from_it_to_the_next() {
        let speech = [
            said(0, " This wall is four met"),
            said(5, "res."),
            said(6, " The light\n goes here."),
        ];
        let page = page(Some(&speech));
        assert!(
            page.contains("- 0:01 `frames/00m01s.jpg`: \"This wall is four metres.\"\n"),
            "{page}"
        );
        assert!(
            page.contains("- 0:05 `frames/00m05s.jpg`: \"The light goes here.\"\n"),
            "{page}"
        );
        assert!(page.contains("`/state/videos/id/kitchen`"));
        assert_eq!(
            transcript(&speech),
            "This wall is four metres. The light goes here."
        );
    }

    #[test]
    fn speech_without_spaces_is_spread_over_the_frames() {
        let page = page(Some(&[said(0, "この壁は"), said(6, "照明はここ")]));
        assert!(
            page.contains("`frames/00m01s.jpg`: \"この壁は\"\n"),
            "{page}"
        );
        assert!(
            page.contains("`frames/00m05s.jpg`: \"照明はここ\"\n"),
            "{page}"
        );
    }

    #[test]
    fn silence_and_a_failed_transcription_are_told_apart() {
        assert!(page(Some(&[])).contains("Nothing is said in it."));
        assert!(page(None).contains("could not be transcribed"));
        assert!(page(None).contains("- 0:05 `frames/00m05s.jpg`\n"));
    }

    #[test]
    fn clocks_read_as_on_a_player() {
        assert_eq!(clock(Duration::from_millis(5_900)), "0:05");
        assert_eq!(clock(Duration::from_secs(3_723)), "1:02:03");
    }
}
