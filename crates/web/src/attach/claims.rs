//! Which video of the phone's has which id, in `localStorage`.
//!
//! The bridge keeps an unfinished upload for a day, but the picked file is
//! gone once the app restarts. The user picks it again; it gets the id it
//! had, and the bridge says how much of it there already is.
//!
//! A video is known by its size and time of change, never its name. An
//! entry is held by the page that wrote it (its `performance.timeOrigin`,
//! the same for the app and the extras module), so a video attached twice
//! is two videos.

use protocol::AttachmentId;
use web_sys::{File, Storage};

const KEY: &str = "passporter.videos";
/// Most videos remembered; the oldest goes first.
const MAX_CLAIMS: usize = 16;
/// The holder of an entry anyone may take.
const FREE: &str = "0";

/// One remembered video: a line `holder id file`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Claim {
    holder: String,
    id: String,
    file: String,
}

/// The remembered videos, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Claims(Vec<Claim>);

impl Claims {
    /// What [`Self::text`] wrote; lines that aren't entries are dropped.
    fn parse(text: &str) -> Self {
        let claim = |line: &str| {
            let mut words = line.split(' ').map(str::to_owned);
            Some(Claim {
                holder: words.next()?,
                id: words.next()?,
                file: words.next()?,
            })
        };
        Self(text.lines().filter_map(claim).collect())
    }

    fn text(&self) -> String {
        let line = |c: &Claim| format!("{} {} {}\n", c.holder, c.id, c.file);
        self.0.iter().map(line).collect()
    }

    /// The id `file` had with another holder, or else `fresh`; `holder`
    /// holds it now.
    fn claim(&mut self, holder: &str, file: String, fresh: String) -> String {
        let had = self
            .0
            .iter()
            .position(|c| c.file == file && c.holder != holder);
        let id = had.map_or(fresh, |at| self.0.remove(at).id);
        self.0.push(Claim {
            holder: holder.to_owned(),
            id: id.clone(),
            file,
        });
        let over = self.0.len().saturating_sub(MAX_CLAIMS);
        self.0.drain(..over);
        id
    }

    fn release(&mut self, id: &str) {
        for claim in self.0.iter_mut().filter(|c| c.id == id) {
            FREE.clone_into(&mut claim.holder);
        }
    }

    fn forget(&mut self, id: &str) {
        self.0.retain(|c| c.id != id);
    }
}

/// `number` in JavaScript's words: Rust's float formatting is too much code
/// for the WASM size budget.
fn digits(number: f64) -> String {
    js_sys::Number::from(number)
        .to_string_with_radix(10)
        .map_or_else(|_| String::new(), String::from)
}

fn storage() -> Option<Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

/// Changes the stored claims with `f`. Without storage nothing is
/// remembered, and an interrupted upload starts over.
fn change<R>(f: impl FnOnce(&mut Claims) -> R) -> R {
    let storage = storage();
    let text = storage
        .as_ref()
        .and_then(|s| s.get_item(KEY).ok().flatten());
    let mut claims = Claims::parse(&text.unwrap_or_default());
    let result = f(&mut claims);
    if let Some(storage) = storage {
        let _ = storage.set_item(KEY, &claims.text());
    }
    result
}

/// The id for the video `file`: the one it had before the app restarted
/// (or before it failed), or else `fresh`.
#[must_use]
pub fn claim(file: &File, fresh: AttachmentId) -> AttachmentId {
    let holder = web_sys::window()
        .and_then(|w| w.performance())
        .map_or(0.0, |p| p.time_origin());
    let holder = digits(holder);
    let known = digits(file.size()) + "-" + &digits(file.last_modified());
    let id = change(|claims| claims.claim(&holder, known, fresh.as_str().to_owned()));
    AttachmentId::new(id).unwrap_or(fresh)
}

/// Video `id` failed and was removed: picked again, it carries on.
pub fn release(id: &AttachmentId) {
    change(|claims| claims.release(id.as_str()));
}

/// Video `id` was sent or removed: picked again, it is another one.
pub fn forget(id: &AttachmentId) {
    change(|claims| claims.forget(id.as_str()));
}

/// This device was forgotten: under its next name the ids are refused.
pub fn clear() {
    if let Some(storage) = storage() {
        let _ = storage.remove_item(KEY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(claims: &mut Claims, holder: &str, file: &str, fresh: &str) -> String {
        claims.claim(holder, file.to_owned(), fresh.to_owned())
    }

    #[test]
    fn a_video_picked_after_a_restart_has_its_old_id() {
        let mut claims = Claims::default();
        assert_eq!(claim(&mut claims, "1", "9-5", "a"), "a");
        let mut claims = Claims::parse(&claims.text());
        assert_eq!(claim(&mut claims, "2", "9-5", "b"), "a");
        assert_eq!(claims.0.len(), 1);
        assert_eq!(claim(&mut claims, "2", "8-5", "c"), "c");
    }

    #[test]
    fn a_video_attached_twice_is_two_videos() {
        let mut claims = Claims::default();
        assert_eq!(claim(&mut claims, "1", "9-5", "a"), "a");
        assert_eq!(claim(&mut claims, "1", "9-5", "b"), "b");
        claims.release("a");
        assert_eq!(claim(&mut claims, "1", "9-5", "c"), "a");
        claims.forget("a");
        claims.forget("b");
        assert_eq!(claims.text(), "");
    }

    #[test]
    fn the_oldest_goes_first_and_nonsense_is_dropped() {
        let mut claims = Claims::parse("garbage\n\n1 a 9-5\n");
        assert_eq!(claims.0.len(), 1);
        for i in 0..MAX_CLAIMS {
            let new = format!("n{i}");
            claim(&mut claims, "1", &new, &new);
        }
        assert_eq!(claims.0.len(), MAX_CLAIMS);
        assert_eq!(claim(&mut claims, "2", "9-5", "b"), "b");
    }
}
