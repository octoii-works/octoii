//! Short execution-local slots. Values never borrow a lock across an effect.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::RwLock,
};

pub(super) struct Map<K, V>(Rc<RwLock<BTreeMap<K, V>>>);

impl<K, V> Clone for Map<K, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K, V> Default for Map<K, V> {
    fn default() -> Self {
        Self(Rc::new(RwLock::new(BTreeMap::new())))
    }
}

impl<K: Ord + Clone, V> Map<K, V> {
    pub(super) fn get(&self, key: &K) -> Option<V>
    where
        V: Clone,
    {
        self.0.read().expect("slot map read").get(key).cloned()
    }

    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.0.read().expect("slot map read").contains_key(key)
    }

    pub(super) fn insert(&self, key: K, value: V) -> Option<V> {
        self.update(|rows| rows.insert(key, value))
    }

    pub(super) fn remove(&self, key: &K) -> Option<V> {
        self.update(|rows| rows.remove(key))
    }

    pub(super) fn retain(&self, keep: impl FnMut(&K, &mut V) -> bool) {
        self.update(|rows| rows.retain(keep));
    }

    pub(super) fn keys(&self) -> Vec<K> {
        self.0
            .read()
            .expect("slot map read")
            .keys()
            .cloned()
            .collect()
    }

    pub(super) fn snapshot(&self) -> Vec<(K, V)>
    where
        V: Clone,
    {
        self.0
            .read()
            .expect("slot map read")
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    pub(super) fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<K, V>) -> T) -> T {
        change(&mut self.0.write().expect("slot map write"))
    }
}

pub(super) struct Set<T>(Rc<RwLock<BTreeSet<T>>>);

impl<T> Default for Set<T> {
    fn default() -> Self {
        Self(Rc::new(RwLock::new(BTreeSet::new())))
    }
}

impl<T> Clone for Set<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Ord + Clone> Set<T> {
    pub(super) fn contains(&self, key: &T) -> bool {
        self.0.read().expect("slot set read").contains(key)
    }

    pub(super) fn insert(&self, key: T) -> bool {
        self.0.write().expect("slot set write").insert(key)
    }

    pub(super) fn remove(&self, key: &T) -> bool {
        self.0.write().expect("slot set write").remove(key)
    }

    pub(super) fn snapshot(&self) -> Vec<T> {
        self.0
            .read()
            .expect("slot set read")
            .iter()
            .cloned()
            .collect()
    }
}

#[derive(Clone)]
pub(super) struct Value<T>(Rc<RwLock<T>>);

impl<T: Default> Default for Value<T> {
    fn default() -> Self {
        Self(Rc::new(RwLock::new(T::default())))
    }
}

impl<T> Value<T> {
    pub(super) fn new(value: T) -> Self {
        Self(Rc::new(RwLock::new(value)))
    }

    pub(super) fn get(&self) -> T
    where
        T: Clone,
    {
        self.0.read().expect("slot value read").clone()
    }

    pub(super) fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        change(&mut self.0.write().expect("slot value write"))
    }
}
