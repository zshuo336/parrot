// SPDX-License-Identifier: AGPL-3.0-only
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Default)]
struct Usage {
    count: usize,
    bytes: usize,
}

impl Usage {
    fn fits(self, bytes: usize, limit: Self) -> bool {
        self.count < limit.count && bytes <= limit.bytes - self.bytes
    }
}

#[derive(Default)]
struct Ledger {
    total: Usage,
    sources: HashMap<Arc<str>, Usage>,
}

pub(super) struct Budget {
    total: Usage,
    source: Usage,
    used: Mutex<Ledger>,
}

impl Budget {
    pub(super) fn new(
        count: usize,
        bytes: usize,
        source_count: usize,
        source_bytes: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            total: Usage { count, bytes },
            source: Usage {
                count: source_count,
                bytes: source_bytes,
            },
            used: Mutex::default(),
        })
    }

    pub(super) fn acquire(self: &Arc<Self>, source: &str, bytes: usize) -> Option<Permit> {
        let mut used = self.used.lock().unwrap();
        if !used.total.fits(bytes, self.total) {
            return None;
        }
        let source = match used.sources.get_key_value(source) {
            Some((key, usage)) if usage.fits(bytes, self.source) => key.clone(),
            Some(_) => return None,
            None if bytes <= self.source.bytes => Arc::from(source),
            None => return None,
        };
        let usage = used.sources.entry(source.clone()).or_default();
        usage.count += 1;
        usage.bytes += bytes;
        used.total.count += 1;
        used.total.bytes += bytes;
        Some(Permit {
            budget: self.clone(),
            source,
            bytes,
        })
    }
}

pub(super) struct Permit {
    budget: Arc<Budget>,
    source: Arc<str>,
    bytes: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap();
        let usage = used
            .sources
            .get_mut(&self.source)
            .expect("live source reservation");
        usage.count -= 1;
        usage.bytes -= self.bytes;
        if usage.count == 0 {
            used.sources.remove(&self.source);
        }
        used.total.count -= 1;
        used.total.bytes -= self.bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_limits_and_retirement_release_both_charges() {
        let budget = Budget::new(3, 12, 2, 8);
        let a = budget.acquire("a", 8).unwrap();
        assert!(budget.acquire("a", 1).is_none());
        let empty = budget.acquire("a", 0).unwrap();
        assert!(budget.acquire("a", 0).is_none());
        assert!(budget.acquire("too-large", 9).is_none());
        let b = budget.acquire("b", 4).unwrap();
        assert!(budget.acquire("c", 0).is_none());
        assert_eq!(budget.used.lock().unwrap().sources.len(), 2);
        drop(a);
        let c = budget.acquire("c", 8).unwrap();
        drop((b, c, empty));
        let used = budget.used.lock().unwrap();
        assert_eq!((used.total.count, used.total.bytes), (0, 0));
        assert!(used.sources.is_empty());
    }
}
