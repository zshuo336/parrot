// SPDX-License-Identifier: AGPL-3.0-only
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Probe {
    sequence: u64,
    sent: Option<Instant>,
    measurement: Option<(Instant, Duration)>,
}

impl Probe {
    pub(super) fn begin(&mut self, now: Instant, lifetime: Duration) -> u64 {
        if self
            .sent
            .is_some_and(|sent| now.duration_since(sent) < lifetime)
        {
            // Keep sending liveness traffic while a slower timed probe is in flight.
            return 0;
        }
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.sent = Some(now);
        self.sequence
    }

    pub(super) fn ack(&mut self, cid: u64, now: Instant, lifetime: Duration) {
        if cid != self.sequence || cid == 0 {
            return;
        }
        if let Some(sent) = self.sent.take() {
            let elapsed = now.duration_since(sent);
            if elapsed < lifetime {
                self.measurement = now.checked_add(lifetime).map(|expires| (expires, elapsed));
            }
        }
    }

    pub(super) fn sample(&self, now: Instant) -> Option<Duration> {
        self.measurement
            .filter(|(expires, _)| now < *expires)
            .map(|(_, rtt)| rtt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_live_physical_probe_can_publish_or_refresh_a_sample() {
        let mut probe = Probe::default();
        let start = Instant::now();
        let lifetime = Duration::from_millis(100);
        let later = start + Duration::from_millis(10);
        let first = probe.begin(start, lifetime);
        assert_ne!(first, 0);
        assert_eq!(probe.begin(later, lifetime), 0);
        for unrelated in [0, first + 1] {
            probe.ack(unrelated, later, lifetime);
            assert_eq!(probe.sample(later), None);
        }
        probe.ack(first, later, lifetime);
        assert_eq!(probe.sample(later), Some(later - start));
        let second = probe.begin(later, lifetime);
        probe.ack(first, later + lifetime, lifetime);
        assert_eq!(probe.sample(later + lifetime), None);
        let third = probe.begin(later + lifetime, lifetime);
        assert_ne!(third, second);
        probe.ack(second, later + lifetime, lifetime);
        probe.ack(third, later + 2 * lifetime, lifetime);
        assert_eq!(probe.sample(later + 2 * lifetime), None);
    }
}
