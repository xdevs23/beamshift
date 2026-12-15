// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::fmt;
use std::hash::Hash;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateRegistration<K> {
    key: K,
}

impl<K> DuplicateRegistration<K> {
    #[must_use]
    pub const fn new(key: K) -> Self {
        Self { key }
    }

    #[must_use]
    pub const fn key(&self) -> &K {
        &self.key
    }

    #[must_use]
    pub fn into_key(self) -> K {
        self.key
    }
}

impl<K: fmt::Display> fmt::Display for DuplicateRegistration<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate registration for key '{}'", self.key)
    }
}

impl<K: fmt::Debug + fmt::Display> Error for DuplicateRegistration<K> {}

#[derive(Debug)]
pub struct LayerRegistry<K, V> {
    entries: Vec<(K, V)>,
    index: HashMap<K, usize>,
}

impl<K, V> Default for LayerRegistry<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> LayerRegistry<K, V> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, value)| (key, value))
    }

    #[must_use]
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &K> {
        self.entries.iter().map(|(key, _)| key)
    }

    #[must_use]
    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.entries.iter().map(|(_, value)| value)
    }

    #[must_use]
    pub fn into_values(self) -> impl ExactSizeIterator<Item = V> {
        self.entries.into_iter().map(|(_, value)| value)
    }
}

impl<K, V> LayerRegistry<K, V>
where
    K: Eq + Hash + Clone,
{
    pub fn register(&mut self, key: K, value: V) -> Result<(), DuplicateRegistration<K>> {
        match self.index.entry(key.clone()) {
            Entry::Occupied(..) => Err(DuplicateRegistration::new(key)),
            Entry::Vacant(vacant) => {
                let slot = vacant.insert(0);
                *slot = self.entries.len();
                self.entries.push((key, value));
                Ok(())
            }
        }
    }
}

impl<K, V> LayerRegistry<K, V>
where
    K: Eq + Hash,
{
    #[must_use]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.index
            .get(key)
            .and_then(|&position| self.entries.get(position).map(|(_, value)| value))
    }

    #[must_use]
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.index.contains_key(key)
    }
}

impl<K, V> IntoIterator for LayerRegistry<K, V> {
    type Item = (K, V);
    type IntoIter = std::vec::IntoIter<(K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a, K, V> IntoIterator for &'a LayerRegistry<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = std::iter::Map<std::slice::Iter<'a, (K, V)>, fn(&'a (K, V)) -> (&'a K, &'a V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter().map(|(key, value)| (key, value))
    }
}

#[derive(Debug, Default)]
pub struct Registry {
    entries: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl Registry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push<T: ?Sized + Send + Sync + 'static>(&mut self, implementation: Arc<T>) {
        let slot = self
            .entries
            .entry(TypeId::of::<Vec<Arc<T>>>())
            .or_insert_with(|| Box::new(Vec::<Arc<T>>::new()));
        if let Some(items) = slot.downcast_mut::<Vec<Arc<T>>>() {
            items.push(implementation);
        }
    }

    #[must_use]
    pub fn all<T: ?Sized + Send + Sync + 'static>(&self) -> &[Arc<T>] {
        self.entries
            .get(&TypeId::of::<Vec<Arc<T>>>())
            .and_then(|boxed| boxed.downcast_ref::<Vec<Arc<T>>>())
            .map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn len<T: ?Sized + Send + Sync + 'static>(&self) -> usize {
        self.all::<T>().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests;
