//! Generic byte-capacity LRU cache.
//!
//! [`ByteLru`] keeps at most `capacity_bytes` worth of entries, where every entry
//! carries its own size in bytes. Lookups go through a `HashMap`, recency is
//! tracked with an intrusive doubly linked list stored in a `Vec`, and removed
//! slots are recycled through a free list. `get`, `insert`, `remove` and
//! eviction are all O(1) (amortised for the `Vec` growth); no external crates are
//! used.
//!
//! # Semantics
//!
//! * [`get`](ByteLru::get) is a cache hit and moves the entry to the
//!   most-recently-used end; [`contains`](ByteLru::contains) does not change
//!   recency. `get`, `remove` and `contains` accept any borrowed form of the key
//!   (`&str` for a `String` key, `&Path` for a `PathBuf` key, ...), like
//!   `HashMap`.
//! * [`insert`](ByteLru::insert) returns the entries evicted to make room, least
//!   recently used first. An entry whose `size_bytes` is larger than the total
//!   capacity can never fit: the insert is rejected, the cache is left untouched
//!   (an existing entry for the same key is kept) and the value is dropped. The
//!   returned `Vec` is empty in that case; call [`contains`](ByteLru::contains)
//!   or [`bytes`](ByteLru::bytes) if you need to know whether the insert took
//!   effect.
//! * Replacing an existing key releases its old size first and drops the old
//!   value; it is not reported as an eviction. If the new size no longer fits
//!   together with the remaining entries, other (least recently used) entries
//!   are evicted.
//! * [`clear`](ByteLru::clear) returns every entry from least to most recently
//!   used.
//! * Zero-byte entries are allowed: they never consume capacity and are never
//!   evicted by capacity pressure.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

/// One occupied slot in the recency list.
struct Entry<K, V> {
    key: K,
    value: V,
    size: u64,
    /// More recently used neighbour (towards the head).
    prev: Option<usize>,
    /// Less recently used neighbour (towards the tail).
    next: Option<usize>,
}

/// A byte-capacity least-recently-used cache.
///
/// See the [module documentation](self) for the exact insertion and eviction
/// semantics.
pub struct ByteLru<K, V> {
    map: HashMap<K, usize>,
    entries: Vec<Option<Entry<K, V>>>,
    free: Vec<usize>,
    /// Most recently used slot.
    head: Option<usize>,
    /// Least recently used slot; the next eviction candidate.
    tail: Option<usize>,
    bytes: u64,
    capacity: u64,
}

impl<K: Eq + Hash + Clone, V> ByteLru<K, V> {
    /// Creates an empty cache that holds at most `capacity_bytes` bytes.
    pub fn new(capacity_bytes: u64) -> Self {
        Self {
            map: HashMap::new(),
            entries: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            bytes: 0,
            capacity: capacity_bytes,
        }
    }

    /// Returns the value stored for `key` and marks it as most recently used.
    ///
    /// `key` may be any borrowed form of `K` that hashes and compares like `K`.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &index = self.map.get(key)?;
        self.detach(index);
        self.link_front(index);
        self.entries[index].as_ref().map(|entry| &entry.value)
    }

    /// Inserts `value` under `key` with the given size and returns the entries
    /// evicted to make room, least recently used first.
    ///
    /// If `size_bytes` exceeds the total capacity the entry is rejected, the
    /// cache is left unchanged (including any existing entry for `key`) and the
    /// returned vector is empty. Otherwise an existing entry for `key` is
    /// replaced first (its old size is released and its old value dropped), then
    /// least-recently-used entries are evicted until the new entry fits.
    pub fn insert(&mut self, key: K, value: V, size_bytes: u64) -> Vec<(K, V)> {
        if size_bytes > self.capacity {
            // A single entry can never fit: reject without disturbing the cache.
            return Vec::new();
        }
        if let Some(index) = self.map.remove(&key) {
            let old = self.take_entry(index);
            self.bytes -= old.size;
        }
        let mut evicted = Vec::new();
        while self.bytes > self.capacity - size_bytes {
            let Some(tail) = self.tail else {
                // Cannot happen while `bytes` is accounted correctly; stop rather
                // than loop forever if it ever did.
                break;
            };
            let old = self.take_entry(tail);
            self.map.remove(&old.key);
            self.bytes -= old.size;
            evicted.push((old.key, old.value));
        }
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.entries.push(None);
                self.entries.len() - 1
            }
        };
        self.entries[index] = Some(Entry {
            key: key.clone(),
            value,
            size: size_bytes,
            prev: None,
            next: None,
        });
        self.link_front(index);
        self.map.insert(key, index);
        self.bytes += size_bytes;
        evicted
    }

    /// Removes `key` and returns its value, releasing its size.
    ///
    /// `key` may be any borrowed form of `K` that hashes and compares like `K`.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let index = self.map.remove(key)?;
        let old = self.take_entry(index);
        self.bytes -= old.size;
        Some(old.value)
    }

    /// Returns whether `key` is present without changing its recency.
    ///
    /// `key` may be any borrowed form of `K` that hashes and compares like `K`.
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.contains_key(key)
    }

    /// Number of entries currently stored.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Returns `true` when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Sum of the sizes of all stored entries, in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Total byte budget of the cache.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Removes every entry for which `keep(&key, &value)` returns `false`,
    /// returning the removed `(key, value)` pairs from least to most recently
    /// used.
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) -> Vec<(K, V)> {
        let mut removed = Vec::new();
        let mut cursor = self.tail;
        while let Some(index) = cursor {
            let (prev, should_drop) = {
                let entry = self.entries[index]
                    .as_ref()
                    .expect("a linked LRU node must occupy its slot");
                (entry.prev, !keep(&entry.key, &entry.value))
            };
            if should_drop {
                let entry = self.take_entry(index);
                self.map.remove(&entry.key);
                self.bytes -= entry.size;
                removed.push((entry.key, entry.value));
            }
            cursor = prev;
        }
        removed
    }

    /// Removes all entries and returns them from least to most recently used.
    pub fn clear(&mut self) -> Vec<(K, V)> {
        let mut removed = Vec::with_capacity(self.map.len());
        let mut cursor = self.tail;
        while let Some(index) = cursor {
            let entry = self.entries[index]
                .take()
                .expect("a linked LRU node must occupy its slot");
            cursor = entry.prev;
            removed.push((entry.key, entry.value));
        }
        self.map.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
        self.free.clear();
        self.free.extend(0..self.entries.len());
        removed
    }

    /// Unlinks `index` from the recency list; the slot stays occupied.
    fn detach(&mut self, index: usize) {
        let (prev, next) = {
            let entry = self.entries[index]
                .as_ref()
                .expect("an LRU index must point at an occupied slot");
            (entry.prev, entry.next)
        };
        match prev {
            Some(prev) => {
                self.entries[prev]
                    .as_mut()
                    .expect("an LRU index must point at an occupied slot")
                    .next = next;
            }
            None => self.head = next,
        }
        match next {
            Some(next) => {
                self.entries[next]
                    .as_mut()
                    .expect("an LRU index must point at an occupied slot")
                    .prev = prev;
            }
            None => self.tail = prev,
        }
    }

    /// Links the occupied slot `index` at the most-recently-used end.
    fn link_front(&mut self, index: usize) {
        let old_head = self.head;
        {
            let entry = self.entries[index]
                .as_mut()
                .expect("an LRU index must point at an occupied slot");
            entry.prev = None;
            entry.next = old_head;
        }
        match old_head {
            Some(head) => {
                self.entries[head]
                    .as_mut()
                    .expect("an LRU index must point at an occupied slot")
                    .prev = Some(index);
            }
            None => self.tail = Some(index),
        }
        self.head = Some(index);
    }

    /// Unlinks and removes the occupied slot `index`, recycling it.
    fn take_entry(&mut self, index: usize) -> Entry<K, V> {
        self.detach(index);
        let entry = self.entries[index]
            .take()
            .expect("an LRU index must point at an occupied slot");
        self.free.push(index);
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(capacity: u64) -> ByteLru<String, i32> {
        ByteLru::new(capacity)
    }

    fn key(name: &str) -> String {
        name.to_owned()
    }

    #[test]
    fn new_cache_is_empty() {
        let mut lru = cache(100);
        assert_eq!(lru.capacity(), 100);
        assert_eq!(lru.len(), 0);
        assert!(lru.is_empty());
        assert_eq!(lru.bytes(), 0);
        assert!(!lru.contains(&key("a")));
        assert_eq!(lru.get(&key("a")), None);
        assert_eq!(lru.remove(&key("a")), None);
    }

    #[test]
    fn insert_get_and_remove_track_bytes_and_len() {
        let mut lru = cache(100);
        assert!(lru.insert(key("a"), 1, 30).is_empty());
        assert!(lru.insert(key("b"), 2, 20).is_empty());
        assert_eq!(lru.len(), 2);
        assert!(!lru.is_empty());
        assert_eq!(lru.bytes(), 50);
        assert!(lru.contains(&key("a")));
        assert_eq!(lru.get(&key("a")), Some(&1));
        assert_eq!(lru.get(&key("b")), Some(&2));
        assert_eq!(lru.remove(&key("a")), Some(1));
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 20);
        assert!(!lru.contains(&key("a")));
        assert_eq!(lru.get(&key("a")), None);
        assert_eq!(lru.remove(&key("a")), None);
    }

    #[test]
    fn insert_evicts_the_least_recently_used_entry() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 30);
        lru.insert(key("b"), 2, 30);
        lru.insert(key("c"), 3, 30);
        // Touch a and c; b is now the least recently used.
        assert_eq!(lru.get(&key("a")), Some(&1));
        assert_eq!(lru.get(&key("c")), Some(&3));
        let evicted = lru.insert(key("d"), 4, 30);
        assert_eq!(evicted, vec![(key("b"), 2)]);
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.bytes(), 90);
        assert!(!lru.contains(&key("b")));
        assert!(lru.contains(&key("a")));
        assert!(lru.contains(&key("c")));
        assert!(lru.contains(&key("d")));
    }

    #[test]
    fn insert_evicts_multiple_entries_in_lru_order() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 40);
        lru.insert(key("b"), 2, 40);
        lru.insert(key("c"), 3, 10);
        // 90 bytes used; a 70-byte entry needs a and b to go (10 + 70 = 80 <= 100).
        let evicted = lru.insert(key("d"), 4, 70);
        assert_eq!(evicted, vec![(key("a"), 1), (key("b"), 2)]);
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 80);
        assert!(lru.contains(&key("c")));
        assert!(lru.contains(&key("d")));
    }

    #[test]
    fn insert_exactly_fills_capacity_without_evicting() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 60);
        let evicted = lru.insert(key("b"), 2, 40);
        assert!(evicted.is_empty());
        assert_eq!(lru.bytes(), 100);
        assert_eq!(lru.len(), 2);
        assert!(lru.contains(&key("a")));
        assert!(lru.contains(&key("b")));
    }

    #[test]
    fn overwriting_a_key_releases_its_old_size() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 60);
        lru.insert(key("b"), 2, 30);
        // Replacing a (60 -> 20) must not evict b: 30 + 20 = 50 fits.
        let evicted = lru.insert(key("a"), 10, 20);
        assert!(evicted.is_empty(), "unexpected evictions: {evicted:?}");
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 50);
        assert_eq!(lru.get(&key("a")), Some(&10));
        assert_eq!(lru.get(&key("b")), Some(&2));
    }

    #[test]
    fn overwriting_with_a_larger_entry_evicts_other_entries() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 20);
        lru.insert(key("b"), 2, 30);
        lru.insert(key("c"), 3, 20);
        // Order (LRU -> MRU): a, b, c. Replace a with 60 bytes: b (30) is evicted,
        // 20 + 60 = 80 <= 100.
        let evicted = lru.insert(key("a"), 11, 60);
        assert_eq!(evicted, vec![(key("b"), 2)]);
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 80);
        assert_eq!(lru.get(&key("a")), Some(&11));
        assert!(lru.contains(&key("c")));
        assert!(!lru.contains(&key("b")));
    }

    #[test]
    fn oversized_entry_is_rejected_without_touching_the_cache() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 50);
        let evicted = lru.insert(key("big"), 2, 101);
        assert!(evicted.is_empty());
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 50);
        assert!(!lru.contains(&key("big")));
        assert_eq!(lru.get(&key("big")), None);
        // An oversized replacement for an existing key is rejected too; the old
        // value and its accounting stay.
        let evicted = lru.insert(key("a"), 99, 101);
        assert!(evicted.is_empty());
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 50);
        assert_eq!(lru.get(&key("a")), Some(&1));
        // The same key with an acceptable size still replaces the old value.
        let evicted = lru.insert(key("a"), 5, 100);
        assert!(evicted.is_empty());
        assert_eq!(lru.bytes(), 100);
        assert_eq!(lru.get(&key("a")), Some(&5));
    }

    #[test]
    fn zero_capacity_rejects_positive_sizes_but_accepts_zero_size_entries() {
        let mut lru = ByteLru::<String, i32>::new(0);
        assert!(lru.insert(key("a"), 1, 1).is_empty());
        assert!(lru.is_empty());
        assert_eq!(lru.bytes(), 0);
        // Zero-byte entries fit any capacity and never trigger eviction.
        assert!(lru.insert(key("z"), 2, 0).is_empty());
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 0);
        assert_eq!(lru.get(&key("z")), Some(&2));
        assert!(lru.insert(key("z2"), 3, 0).is_empty());
        assert_eq!(lru.len(), 2);
    }

    #[test]
    fn zero_size_entries_do_not_consume_capacity() {
        let mut lru = cache(10);
        lru.insert(key("a"), 1, 10);
        lru.insert(key("z"), 2, 0);
        assert_eq!(lru.bytes(), 10);
        assert_eq!(lru.len(), 2);
        // A new 10-byte entry evicts the LRU entry: a is older than z, so a goes.
        let evicted = lru.insert(key("b"), 3, 10);
        assert_eq!(evicted, vec![(key("a"), 1)]);
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 10);
        assert!(lru.contains(&key("z")));
        assert!(lru.contains(&key("b")));
    }

    #[test]
    fn remove_returns_the_value_and_frees_capacity() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 30);
        lru.insert(key("b"), 2, 30);
        lru.insert(key("c"), 3, 30);
        assert_eq!(lru.remove(&key("b")), Some(2));
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 60);
        assert!(!lru.contains(&key("b")));
        // Removing b freed 30 bytes, so a 40-byte entry now fits without eviction.
        let evicted = lru.insert(key("d"), 4, 40);
        assert!(evicted.is_empty());
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.bytes(), 100);
    }

    #[test]
    fn retain_removes_matching_entries_and_updates_accounting() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 20);
        lru.insert(key("b"), 2, 30);
        lru.insert(key("c"), 3, 15);
        lru.insert(key("d"), 4, 25);
        // Touch b so recency order (LRU -> MRU) is: a, c, d, b.
        assert_eq!(lru.get(&key("b")), Some(&2));
        let removed = lru.retain(|k, _| k == "b" || k == "c");
        assert_eq!(removed, vec![(key("a"), 1), (key("d"), 4)]);
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.bytes(), 45);
        assert!(!lru.contains(&key("a")));
        assert!(!lru.contains(&key("d")));
        assert!(lru.contains(&key("b")));
        assert!(lru.contains(&key("c")));
        // Recency order among survivors is preserved: c is older than b.
        let evicted = lru.insert(key("e"), 5, 70);
        assert_eq!(evicted, vec![(key("c"), 3)]);
        assert_eq!(lru.bytes(), 100);
        assert!(lru.contains(&key("b")));
        assert!(lru.contains(&key("e")));
    }

    #[test]
    fn clear_returns_entries_from_least_to_most_recently_used() {
        let mut lru = cache(100);
        lru.insert(key("a"), 1, 10);
        lru.insert(key("b"), 2, 10);
        lru.insert(key("c"), 3, 10);
        assert_eq!(lru.get(&key("a")), Some(&1)); // order (LRU -> MRU): b, c, a
        let removed = lru.clear();
        assert_eq!(removed, vec![(key("b"), 2), (key("c"), 3), (key("a"), 1)]);
        assert!(lru.is_empty());
        assert_eq!(lru.len(), 0);
        assert_eq!(lru.bytes(), 0);
        assert_eq!(lru.capacity(), 100);
        assert!(!lru.contains(&key("a")));
        assert_eq!(lru.get(&key("a")), None);
        // The cache is reusable after clear.
        assert!(lru.insert(key("x"), 9, 100).is_empty());
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 100);
    }

    #[test]
    fn clear_on_empty_cache_returns_nothing() {
        let mut lru = cache(10);
        assert!(lru.clear().is_empty());
        assert!(lru.is_empty());
        assert_eq!(lru.bytes(), 0);
    }

    #[test]
    fn repeated_insert_and_remove_cycles_keep_accounting_consistent() {
        let mut lru = cache(50);
        for round in 0..500 {
            for i in 0..7 {
                lru.insert(format!("k{i}"), round * 10 + i, 10);
            }
            assert!(
                lru.len() <= 5,
                "capacity 50 holds at most five 10-byte entries"
            );
            assert_eq!(lru.bytes(), lru.len() as u64 * 10);
            assert!(lru.get(&key("k6")).is_some());
            for i in (0..7).step_by(2) {
                lru.remove(&format!("k{i}"));
            }
            assert_eq!(lru.bytes(), lru.len() as u64 * 10);
        }
        let len_before = lru.len();
        let removed = lru.clear();
        assert_eq!(removed.len(), len_before);
        assert!(lru.is_empty());
        assert_eq!(lru.bytes(), 0);
    }
}
