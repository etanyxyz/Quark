//! Tiny in-memory TTL cache for browse results (PLAN.md Phase 2).
//! Browse pages are small; correctness beats cleverness here.

use std::time::{Duration, Instant};

use std::collections::HashMap;

pub struct TtlCache<V> {
    map: HashMap<String, (Instant, V)>,
    ttl: Duration,
    max: usize,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(ttl: Duration, max: usize) -> Self {
        Self {
            map: HashMap::new(),
            ttl,
            max,
        }
    }

    pub fn get(&mut self, key: &str) -> Option<V> {
        match self.map.get(key) {
            Some((at, v)) if at.elapsed() < self.ttl => Some(v.clone()),
            Some(_) => {
                self.map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn insert(&mut self, key: String, value: V) {
        if self.map.len() >= self.max {
            // Drop the oldest quarter to amortise the eviction cost.
            let cut = self.max / 4 + 1;
            let mut ages: Vec<(Instant, String)> =
                self.map.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
            ages.sort_unstable();
            for (_, k) in ages.into_iter().take(cut) {
                self.map.remove(&k);
            }
        }
        self.map.insert(key, (Instant::now(), value));
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Drop every entry whose key starts with `prefix` (after a mutation).
    pub fn remove_prefix(&mut self, prefix: &str) {
        self.map.retain(|k, _| !k.starts_with(prefix));
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_and_miss() {
        let mut c = TtlCache::new(Duration::from_secs(60), 8);
        c.insert("a".into(), 1u32);
        assert_eq!(c.get("a"), Some(1));
        assert_eq!(c.get("b"), None);
    }

    #[test]
    fn expiry() {
        let mut c = TtlCache::new(Duration::from_millis(5), 8);
        c.insert("a".into(), 1u32);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(c.get("a"), None);
    }

    #[test]
    fn eviction_bounds_size() {
        let mut c = TtlCache::new(Duration::from_secs(60), 4);
        for i in 0..10 {
            c.insert(format!("k{i}"), i);
            assert!(c.len() <= 4);
        }
    }
}
