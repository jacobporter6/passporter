//! A press and hold on a chip, free of the DOM so it is tested on the
//! host. The hold acts while the finger is still down, so whatever its
//! release would do is dropped ([`Hold::released`], [`Hold::eats_click`]);
//! a finger that moves is scrolling, not holding.

/// How long a press is held before it counts. Under the phone's own long
/// press (400 to 500 ms), so the chip opens no later than people expect.
pub const HOLD_MS: u64 = 400;

/// How far a finger may drift, in CSS pixels, and still be holding. About
/// where the browser starts to scroll.
const SLOP: i32 = 10;

/// One chip's press, as its pointer events arrive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hold {
    /// Where the press started, while it may still become a hold.
    from: Option<(i32, i32)>,
    /// The press became a hold, and its release has not been dropped yet.
    held: bool,
}

impl Hold {
    /// The pointer went down at `at`: a hold may start. `None` for one
    /// that can't hold (a second finger, another mouse button).
    pub const fn down(&mut self, at: Option<(i32, i32)>) {
        self.from = at;
        self.held = false;
    }

    /// The pointer moved to `to`: too far, and it is no hold.
    pub fn moved(&mut self, to: (i32, i32)) {
        self.from = self
            .from
            .filter(|from| from.0.abs_diff(to.0).max(from.1.abs_diff(to.1)) <= SLOP.unsigned_abs());
    }

    /// The pointer came up, or the browser took it to scroll.
    pub const fn up(&mut self) {
        self.from = None;
    }

    /// [`HOLD_MS`] passed since [`Self::down`]: whether this is a hold now.
    pub const fn ripe(&mut self) -> bool {
        self.held = self.from.is_some();
        self.from = None;
        self.held
    }

    /// The finger lifted: whether it ends a hold, so the browser must not
    /// make a click of it.
    pub const fn released(&mut self) -> bool {
        core::mem::replace(&mut self.held, false)
    }

    /// Whether a click is the release of a held mouse button (which, unlike
    /// a touch, clicks regardless), so it must do nothing. `detail` is the
    /// event's: 0 for the keyboard's and a screen reader's, which count.
    pub const fn eats_click(&mut self, detail: i32) -> bool {
        self.released() && detail != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pressed() -> Hold {
        let mut hold = Hold::default();
        hold.down(Some((100, 100)));
        hold
    }

    #[test]
    fn a_still_press_is_a_hold_and_its_release_does_nothing() {
        let mut touch = pressed();
        touch.moved((104, 93));
        assert!(touch.ripe());
        touch.up();
        assert!(touch.released(), "no click from this touch");
        assert!(!touch.eats_click(1), "the next tap counts");

        let mut mouse = pressed();
        assert!(mouse.ripe());
        mouse.up();
        assert!(mouse.eats_click(1));
        assert!(!mouse.eats_click(1), "only its own click");
    }

    #[test]
    fn a_short_a_moved_or_a_second_press_is_no_hold() {
        let mut tap = pressed();
        tap.up();
        assert!(!tap.ripe());
        assert!(!tap.released());
        assert!(!tap.eats_click(1), "a tap is a tap");

        let mut scroll = pressed();
        scroll.moved((100, 111));
        scroll.moved((100, 100));
        assert!(!scroll.ripe(), "moved away and back");

        let mut pinch = pressed();
        pinch.down(None);
        assert!(!pinch.ripe());
    }

    #[test]
    fn a_new_press_or_the_keyboard_is_never_taken_for_the_release() {
        // The held chip moved from under the mouse, so no click came.
        let mut hold = pressed();
        assert!(hold.ripe());
        assert!(!hold.eats_click(0), "Enter on the chip");
        let mut hold = pressed();
        assert!(hold.ripe());
        hold.down(Some((0, 0)));
        hold.up();
        assert!(!hold.eats_click(1));
    }
}
