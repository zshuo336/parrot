// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

// A fresh legacy receiver starts at one and compares nonzero serials in a
// ring of size u32::MAX. A resumed serial must also be ahead of every
// forgotten cursor, including when its receiver's worker is still alive.
const HALF: u32 = u32::MAX / 2;

pub(crate) struct DirectSequences {
    capacity: usize,
    exact: HashMap<Arc<str>, u32>,
    reclaimable: VecDeque<Arc<str>>,
    retired_floor: u32,
    last_wide: u64,
}

impl Default for DirectSequences {
    fn default() -> Self {
        Self::new(parrot_config::Defaults::direct_sequence_capacity())
    }
}

impl DirectSequences {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            exact: HashMap::new(),
            reclaimable: VecDeque::new(),
            retired_floor: 0,
            last_wide: u64::from(u32::MAX),
        }
    }

    pub(crate) fn next(&mut self, peer: &str) -> Option<u32> {
        if let Some(last) = self.exact.get_mut(peer) {
            let next = last.wrapping_add(1).max(1);
            *last = next;
            // Once a peer has crossed the half-range, even a low cursor
            // after wrap cannot prove that its receiver has also wrapped.
            if next == HALF + 1 {
                self.reclaimable.retain(|key| &**key != peer);
            }
            return Some(next);
        }
        if peer.len() > u16::MAX as usize {
            return None;
        }
        if self.exact.len() >= self.capacity {
            if let Some(key) = self.reclaimable.pop_front() {
                let last = self.exact.remove(&key).expect("indexed direct peer");
                self.retired_floor = self.retired_floor.max(last);
            } else {
                // All exact cursors are in the upper half. A low-half serial
                // may still be issued without storing another peer identity.
                if self.retired_floor == HALF {
                    return None;
                }
                self.retired_floor += 1;
                return Some(self.retired_floor);
            }
        }
        let next = self.retired_floor + 1;
        let key: Arc<str> = peer.into();
        if next <= HALF {
            self.reclaimable.push_back(key.clone());
        }
        self.exact.insert(key, next);
        Some(next)
    }

    pub(crate) fn next_wire(&mut self, peer: &str, wide: bool) -> Option<u64> {
        if let Some(serial) = self.next(peer) {
            return Some(serial.into());
        }
        if !wide || peer.len() > u16::MAX as usize || self.last_wide >= u64::MAX - 1 {
            return None;
        }
        self.last_wide += 1;
        Some(self.last_wide)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.exact.len()
    }

    #[cfg(test)]
    pub(crate) fn get(&self, peer: &str) -> Option<&u32> {
        self.exact.get(peer)
    }

    #[cfg(test)]
    pub(crate) fn seed(&mut self, peer: &str, cursor: u32) {
        assert!(!self.exact.contains_key(peer) && self.exact.len() < self.capacity);
        let key: Arc<str> = peer.into();
        self.exact.insert(key.clone(), cursor);
        if cursor <= HALF {
            self.reclaimable.push_back(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_sequence_churn_bounds_names_and_resumes_above_forgotten_values() {
        let mut table = DirectSequences::new(2);
        for n in 1..=10 {
            assert_eq!(table.next("returning"), Some(n));
        }
        for i in 0..4096 {
            assert!(table.next(&format!("peer-{i}")).is_some());
            assert!(table.len() <= 2 && table.reclaimable.len() <= 2);
        }
        assert!(table.get("returning").is_none());
        let resumed = table.next("returning").unwrap();
        assert!(resumed > 10 && resumed <= HALF + 1);
        assert_eq!(table.next("returning"), Some(resumed + 1));
    }

    #[test]
    fn direct_sequence_half_range_preserves_live_history_and_rejects_ambiguous_admission() {
        let mut table = DirectSequences::new(2);
        table.seed("low", HALF);
        table.seed("wrapping", u32::MAX - 1);
        assert_eq!(table.next("replacement"), Some(HALF + 1));
        assert_eq!(table.next("wrapping"), Some(u32::MAX));
        assert_eq!(table.next("wrapping"), Some(1));
        assert_eq!(table.next("new"), None);
        assert_eq!(table.next("low"), None);
        assert_eq!(table.next("wrapping"), Some(2));
        assert_eq!(table.next("replacement"), Some(HALF + 2));
        assert_eq!(table.len(), 2);
        assert!(table.reclaimable.is_empty());
    }

    #[test]
    fn direct_sequence_pinned_peers_leave_safe_serials_available_for_other_peers() {
        let mut table = DirectSequences::new(1);
        table.seed("resident", HALF - 1);
        assert_eq!(table.next("resident"), Some(HALF));
        assert_eq!(table.next("resident"), Some(HALF + 1));
        for next in 1..=10 {
            assert_eq!(table.next("other"), Some(next));
        }
        assert_eq!(table.next("resident"), Some(HALF + 2));
        assert_eq!(table.len(), 1);
    }
}
