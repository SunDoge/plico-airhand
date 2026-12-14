//! Count- and byte-limited caches for derived renderer resources.
use lru::LruCache;
use std::{hash::Hash, num::NonZeroUsize};

pub(crate) struct ByteLru<K, V> {
    entries: LruCache<K, (V, usize)>,
    bytes: usize,
}

impl<K: Hash + Eq, V> ByteLru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(capacity).unwrap()),
            bytes: 0,
        }
    }

    pub(crate) fn sparse(capacity: usize) -> Self {
        Self {
            entries: LruCache::sparse(NonZeroUsize::new(capacity).unwrap()),
            bytes: 0,
        }
    }

    #[inline]
    pub(crate) fn get(&mut self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    pub(crate) fn stats(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    #[cfg(any(
        test,
        all(
            feature = "system-text",
            any(target_os = "linux", target_os = "macos", target_os = "windows")
        ),
        all(feature = "web", target_arch = "wasm32"),
    ))]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// Make room before inserting. An oversized entry drains the cache but is
    /// not retained. Returns the number of displaced or replaced entries.
    #[inline]
    pub(crate) fn put(&mut self, key: K, value: V, bytes: usize, limit: usize) -> u64 {
        let mut evicted = 0;
        while self.bytes + bytes > limit || self.entries.len() == self.entries.cap().get() {
            let Some((_, (_, old_bytes))) = self.entries.pop_lru() else {
                break;
            };
            self.bytes -= old_bytes;
            evicted += 1;
        }
        if bytes <= limit {
            if let Some((_, old_bytes)) = self.entries.put(key, (value, bytes)) {
                self.bytes -= old_bytes;
                evicted += 1;
            }
            self.bytes += bytes;
        }
        evicted
    }

    /// Replace matching keys before checking bytes to preserve other entries.
    #[cfg(any(
        test,
        all(
            feature = "system-text",
            any(target_os = "macos", target_os = "windows")
        )
    ))]
    #[inline]
    pub(crate) fn push(&mut self, key: K, value: V, bytes: usize, limit: usize) {
        if bytes > limit {
            return;
        }
        if let Some((_, (_, old_bytes))) = self.entries.push(key, (value, bytes)) {
            self.bytes -= old_bytes;
        }
        self.bytes += bytes;
        while self.bytes > limit {
            let Some((_, (_, old_bytes))) = self.entries.pop_lru() else {
                break;
            };
            self.bytes -= old_bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ByteLru;

    #[test]
    fn caches_preserve_their_replacement_and_oversize_policies() {
        let mut cache = ByteLru::new(2);
        cache.put(1, 'a', 2, 4);
        cache.put(2, 'b', 2, 4);
        assert_eq!(cache.get(&1), Some(&'a'));
        assert_eq!(cache.put(1, 'c', 2, 4), 2);
        assert_eq!(cache.stats(), (1, 2));
        cache.push(2, 'b', 2, 4);
        cache.push(1, 'd', 2, 4);
        assert_eq!(cache.get(&2), Some(&'b'));
        assert_eq!(cache.get(&1), Some(&'d'));
        cache.push(3, 'z', 5, 4);
        assert_eq!(cache.stats(), (2, 4));
        assert_eq!(cache.put(3, 'z', 5, 4), 2);
        assert_eq!(cache.stats(), (0, 0));
        cache.put(1, 'a', 2, 4);
        cache.clear();
        assert_eq!(cache.stats(), (0, 0));
    }
}
