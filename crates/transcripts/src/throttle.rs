//! Rate-limiting the directory scans of a lookup.

use std::time::{Duration, Instant};

/// Default minimum time between directory scans in a lookup
/// ([`Lookup`](crate::Lookup), [`FolderLookup`](crate::FolderLookup),
/// [`CodexLookup`](crate::CodexLookup)).
pub const DEFAULT_SCAN_INTERVAL: Duration = Duration::from_secs(5);

/// At most one scan per interval, for [`Lookup`](crate::Lookup),
/// [`FolderLookup`](crate::FolderLookup) and
/// [`CodexLookup`](crate::CodexLookup).
#[derive(Debug, Clone)]
pub(crate) struct Throttle {
    interval: Duration,
    last: Option<Instant>,
}

impl Default for Throttle {
    fn default() -> Self {
        Self {
            interval: DEFAULT_SCAN_INTERVAL,
            last: None,
        }
    }
}

impl Throttle {
    /// Sets the minimum time between scans.
    pub(crate) fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// Whether a scan may run at `now`; if so, it counts as run.
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < self.interval)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}
