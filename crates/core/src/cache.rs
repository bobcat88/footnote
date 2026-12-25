//! A small process-wide map for the settings, policy and estimator caches.
use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// At most `max` entries: a new key past the cap clears the map first. A poisoned lock is recovered, because every
/// entry is written whole.
pub(crate) struct BoundedCache<K, V> {
    max: usize,
    map: OnceLock<Mutex<HashMap<K, V>>>,
}

impl<K: Eq + Hash, V> BoundedCache<K, V> {
    pub(crate) const fn new(max: usize) -> Self {
        Self {
            max,
            map: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<K, V>> {
        self.map
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// What `hit` takes from the entry of `key`; `hit` returns `None` for a stale entry.
    pub(crate) fn get<Q, R>(&self, key: &Q, hit: impl FnOnce(&V) -> Option<R>) -> Option<R>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.lock().get(key).and_then(hit)
    }

    pub(crate) fn insert(&self, key: K, value: V) {
        let mut map = self.lock();
        if map.len() >= self.max && !map.contains_key(&key) {
            map.clear();
        }
        map.insert(key, value);
    }

    pub(crate) fn remove<Q>(&self, key: &Q)
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.lock().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_key_past_the_cap_clears_the_map_and_a_known_key_does_not() {
        let cache = BoundedCache::<String, u8>::new(2);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        cache.insert("a".into(), 3);
        assert_eq!(cache.get("a", |v| Some(*v)), Some(3));
        assert_eq!(cache.get("b", |v| Some(*v)), Some(2));
        cache.insert("c".into(), 4);
        assert_eq!(cache.get("a", |v| Some(*v)), None);
        assert_eq!(cache.get("c", |v| Some(*v)), Some(4));
        assert_eq!(cache.get("c", |_| None::<u8>), None, "stale entry");
        cache.remove("c");
        assert_eq!(cache.get("c", |v| Some(*v)), None);
    }

    #[test]
    fn a_poisoned_lock_is_recovered() {
        static CACHE: BoundedCache<u8, u8> = BoundedCache::new(4);
        CACHE.insert(1, 1);
        let panicked = std::thread::spawn(|| CACHE.get(&1, |_| -> Option<u8> { panic!("poison") }));
        assert!(panicked.join().is_err());
        assert_eq!(CACHE.get(&1, |v| Some(*v)), Some(1));
        CACHE.insert(2, 2);
        assert_eq!(CACHE.get(&2, |v| Some(*v)), Some(2));
    }
}
