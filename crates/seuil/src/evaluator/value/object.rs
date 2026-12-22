//! Insertion-ordered object map stored entirely in the evaluation arena.
//!
//! `Value`s live in a `bumpalo::Bump`, which never runs destructors. A map
//! that keeps its table or its keys on the global heap would therefore never
//! be freed. `ObjectMap` keeps the entries, the key text and the lookup index
//! in the arena, so dropping the arena releases all of it.

use std::hash::{BuildHasher, RandomState};

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::HashTable;

use super::Value;

/// Objects with at most this many keys are searched linearly and carry no
/// hash index. Most JSON objects are this small.
const LINEAR_SCAN_MAX: usize = 8;

/// Iterator over the entries of an [`ObjectMap`], in insertion order.
pub type Entries<'m, 'a> = std::iter::Copied<std::slice::Iter<'m, (&'a str, &'a Value<'a>)>>;

/// Hash index from key to position in `ObjectMap::entries`.
struct Index<'a> {
    /// Randomly seeded, so keys chosen by an attacker cannot force collisions.
    hasher: RandomState,
    table: HashTable<usize, &'a Bump>,
}

/// An insertion-ordered map from string keys to arena values.
pub struct ObjectMap<'a> {
    entries: BumpVec<'a, (&'a str, &'a Value<'a>)>,
    /// Built once the map grows past [`LINEAR_SCAN_MAX`] entries.
    index: Option<&'a mut Index<'a>>,
    /// One more than the deepest nesting of any value ever inserted. A
    /// removal does not lower it, so it can overstate, never understate.
    nesting: u32,
}

impl<'a> ObjectMap<'a> {
    pub fn new_in(arena: &'a Bump) -> Self {
        Self {
            entries: BumpVec::new_in(arena),
            index: None,
            nesting: 1,
        }
    }

    pub fn with_capacity_in(capacity: usize, arena: &'a Bump) -> Self {
        Self {
            entries: BumpVec::with_capacity_in(capacity, arena),
            index: None,
            nesting: 1,
        }
    }

    /// See [`Value::nesting`].
    pub fn nesting(&self) -> u32 {
        self.nesting
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Entries in insertion order.
    pub fn iter(&self) -> Entries<'_, 'a> {
        self.entries.iter().copied()
    }

    /// Keys in insertion order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &'a str> + '_ {
        self.entries.iter().map(|&(key, _)| key)
    }

    pub fn get(&self, key: &str) -> Option<&'a Value<'a>> {
        self.position(key).map(|at| self.entries[at].1)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.position(key).is_some()
    }

    /// Insert `value` under `key`, copying the key into the arena.
    ///
    /// An existing key keeps its position and has its value replaced; the
    /// previous value is returned.
    pub fn insert(&mut self, key: &str, value: &'a Value<'a>) -> Option<&'a Value<'a>> {
        self.nesting = self.nesting.max(value.nesting().saturating_add(1));
        if let Some(at) = self.position(key) {
            return Some(std::mem::replace(&mut self.entries[at].1, value));
        }

        let arena = self.entries.bump();
        let key: &'a str = arena.alloc_str(key);
        let at = self.entries.len();
        self.entries.push((key, value));

        let entries = &self.entries;
        match self.index {
            Some(ref mut index) => {
                let hasher = &index.hasher;
                index
                    .table
                    .insert_unique(hasher.hash_one(key), at, |&i| hasher.hash_one(entries[i].0));
            }
            None if entries.len() > LINEAR_SCAN_MAX => {
                let hasher = RandomState::new();
                let mut table = HashTable::with_capacity_in(entries.len() * 2, arena);
                for (i, &(k, _)) in entries.iter().enumerate() {
                    table.insert_unique(hasher.hash_one(k), i, |&j| hasher.hash_one(entries[j].0));
                }
                self.index = Some(arena.alloc(Index { hasher, table }));
            }
            None => {}
        }
        None
    }

    /// Remove `key`, moving the last entry into its place.
    ///
    /// Like `IndexMap::swap_remove`, this is O(1) and changes the position of
    /// the entry that was last.
    pub fn swap_remove(&mut self, key: &str) -> Option<&'a Value<'a>> {
        let at = self.position(key)?;
        let last = self.entries.len() - 1;

        if let Some(ref mut index) = self.index {
            let entries = &self.entries;
            let hasher = &index.hasher;
            if let Ok(slot) = index.table.find_entry(hasher.hash_one(key), |&i| i == at) {
                slot.remove();
            }
            if at != last {
                let moved = hasher.hash_one(entries[last].0);
                if let Some(slot) = index.table.find_mut(moved, |&i| i == last) {
                    *slot = at;
                }
            }
        }

        Some(self.entries.swap_remove(at).1)
    }

    fn position(&self, key: &str) -> Option<usize> {
        match self.index {
            Some(ref index) => index
                .table
                .find(index.hasher.hash_one(key), |&i| self.entries[i].0 == key)
                .copied(),
            None => self.entries.iter().position(|&(k, _)| k == key),
        }
    }
}

/// Two maps are equal when they hold the same keys with equal values, in any
/// order.
impl PartialEq for ObjectMap<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, value)| other.get(key).is_some_and(|v| *v == *value))
    }
}

impl std::fmt::Debug for ObjectMap<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num<'a>(arena: &'a Bump, n: f64) -> &'a Value<'a> {
        Value::number(arena, n)
    }

    #[test]
    fn keeps_insertion_order_and_replaces_in_place() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        assert!(map.insert("b", num(&arena, 1.0)).is_none());
        assert!(map.insert("a", num(&arena, 2.0)).is_none());
        assert!(map.insert("b", num(&arena, 3.0)).is_some());

        assert_eq!(map.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(map.get("b").unwrap().as_f64(), 3.0);
        assert_eq!(map.len(), 2);
        assert!(map.get("c").is_none());
    }

    /// Checks every operation against `IndexMap`, across the switch from
    /// linear scan to hash index.
    #[test]
    fn matches_indexmap_through_inserts_and_removes() {
        let arena = Bump::new();
        let mut map = ObjectMap::new_in(&arena);
        let mut model: indexmap::IndexMap<String, f64> = indexmap::IndexMap::new();

        // Deterministic pseudo-random walk over a small key space, so keys
        // repeat and removals hit both present and absent keys.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        for step in 0..20_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let key = format!("k{}", (state >> 33) % 40);
            if (state >> 20) % 3 == 0 {
                let ours = map.swap_remove(&key).map(|v| v.as_f64());
                assert_eq!(ours, model.swap_remove(&key), "remove {key} at {step}");
            } else {
                let value = step as f64;
                let ours = map.insert(&key, num(&arena, value)).map(|v| v.as_f64());
                assert_eq!(ours, model.insert(key.clone(), value), "insert {key}");
            }

            assert_eq!(map.len(), model.len());
            let ours: Vec<(&str, f64)> = map.iter().map(|(k, v)| (k, v.as_f64())).collect();
            let theirs: Vec<(&str, f64)> = model.iter().map(|(k, v)| (k.as_str(), *v)).collect();
            assert_eq!(ours, theirs, "order after step {step}");
            for (k, v) in &model {
                assert_eq!(map.get(k).map(|x| x.as_f64()), Some(*v));
            }
        }
    }

    #[test]
    fn equality_ignores_order() {
        let arena = Bump::new();
        let mut left = ObjectMap::new_in(&arena);
        let mut right = ObjectMap::new_in(&arena);
        for i in 0..20 {
            left.insert(&format!("k{i}"), num(&arena, i as f64));
        }
        for i in (0..20).rev() {
            right.insert(&format!("k{i}"), num(&arena, i as f64));
        }
        assert!(left == right);

        right.insert("k3", num(&arena, 99.0));
        assert!(left != right);
    }
}
