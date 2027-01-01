//! A bounded, opt-in 30 Hz repaint probe for the native desk.
//!
//! It changes one small marker so Rune cannot discard the frames as unchanged. This
//! measures full-desk presents, not the cost of the player's eventual arc geometry.

use std::time::{Duration, Instant};

pub(crate) const MAX_SECONDS: u64 = crate::protocol::MAX_PROBE_SECONDS;
const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 30);

pub(crate) struct RedrawProbe {
    end: Instant,
    next: Instant,
    phase: bool,
}

impl RedrawProbe {
    pub(crate) fn new(now: Instant, seconds: u64) -> Result<Self, &'static str> {
        if !(1..=MAX_SECONDS).contains(&seconds) {
            return Err("probe duration must be between 1 and 300 seconds");
        }
        Ok(Self { end: now + Duration::from_secs(seconds), next: now + PERIOD, phase: false })
    }

    pub(crate) fn phase(&self) -> bool { self.phase }

    /// Returns whether the marker changed, or `None` after the deadline. Missed deadlines are
    /// skipped, never replayed as a burst after a stalled UI or a hidden window.
    pub(crate) fn advance(&mut self, now: Instant) -> Option<bool> {
        if now >= self.end { return None; }
        if now < self.next { return Some(false); }
        self.phase = !self.phase;
        let missed = now.duration_since(self.next).as_nanos() / PERIOD.as_nanos();
        self.next += PERIOD * (missed as u32 + 1);
        Some(true)
    }

    pub(crate) fn due(&self) -> Instant { self.next.min(self.end) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_is_bounded_and_expiry_is_final() {
        let now = Instant::now();
        assert!(RedrawProbe::new(now, 0).is_err());
        assert!(RedrawProbe::new(now, MAX_SECONDS + 1).is_err());
        assert!(RedrawProbe::new(now, MAX_SECONDS).is_ok());
        let mut probe = RedrawProbe::new(now, 1).unwrap();
        assert_eq!(probe.advance(now + Duration::from_secs(1)), None);
    }

    #[test]
    fn each_due_tick_changes_the_marker_without_catching_up_missed_ticks() {
        let now = Instant::now();
        let mut probe = RedrawProbe::new(now, 5).unwrap();
        assert!(!probe.phase());
        assert_eq!(probe.advance(now), Some(false));
        assert_eq!(probe.advance(now + PERIOD), Some(true));
        assert!(probe.phase());
        assert_eq!(probe.advance(now + PERIOD), Some(false));
        assert_eq!(probe.advance(now + PERIOD * 10), Some(true));
        assert!(!probe.phase());
        assert_eq!(probe.due(), now + PERIOD * 11);
    }
}
