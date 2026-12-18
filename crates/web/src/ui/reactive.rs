//! Depending on a reactive value without using it.
//!
//! **Rule:** an effect or memo that must re-run when a value changes, but
//! does not use the value, calls [`depend`] on it, never
//! [`Track::track`](leptos::prelude::Track::track). `track()` only adds the
//! subscription edge. A memo (or a `Signal` made from one) runs, and
//! subscribes to its own sources, only once something **reads** it, so a
//! memo that is only ever tracked never runs, never hears of a change, and
//! never notifies whoever tracks it. [`depend`] reads the value, so it works
//! for every source. `clippy.toml` disallows `Track::track` to keep it that
//! way; a [`Trigger`](leptos::prelude::Trigger), which has no value to
//! read, is the one exception.

use leptos::prelude::*;

/// Makes the running effect or memo depend on `source`: it re-runs
/// whenever `source` changes. Reads the value (and drops it), so a memo
/// behind `source` runs and subscribes to its own sources; see the
/// [module docs](self).
pub fn depend<S>(source: &S)
where
    S: With,
{
    source.with(|_| ());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A memo that re-counts each run, depending on `inner` through `how`.
    fn runs_of(inner: Memo<u32>, how: fn(Memo<u32>)) -> (Memo<u32>, RwSignal<u32>) {
        let runs = RwSignal::new(0_u32);
        let outer = Memo::new(move |_| {
            how(inner);
            runs.update_untracked(|n| *n += 1);
            runs.get_untracked()
        });
        (outer, runs)
    }

    #[test]
    fn a_memo_depended_on_wakes_its_dependant() {
        let source = RwSignal::new(1_u32);
        let inner = Memo::new(move |_| source.get() * 2);
        let (outer, runs) = runs_of(inner, |m| depend(&m));
        outer.get();
        source.set(2);
        outer.get();
        assert_eq!(runs.get_untracked(), 2, "re-ran after the change");
    }

    #[test]
    fn a_signal_made_from_a_memo_depended_on_wakes_its_dependant() {
        let source = RwSignal::new(1_u32);
        let inner: Signal<u32> = Signal::from(Memo::new(move |_| source.get() * 2));
        let runs = RwSignal::new(0_u32);
        let outer = Memo::new(move |_| {
            depend(&inner);
            runs.update_untracked(|n| *n += 1);
        });
        outer.get();
        source.set(2);
        outer.get();
        assert_eq!(runs.get_untracked(), 2, "re-ran after the change");
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "shows why track() is disallowed")]
    fn a_memo_only_tracked_never_wakes_its_dependant() {
        let source = RwSignal::new(1_u32);
        let inner = Memo::new(move |_| source.get() * 2);
        let (outer, runs) = runs_of(inner, |m| m.track());
        outer.get();
        source.set(2);
        outer.get();
        assert_eq!(runs.get_untracked(), 1, "never heard of the change");
    }
}
