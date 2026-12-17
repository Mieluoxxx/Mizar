use std::collections::BTreeMap;
use std::error::Error;
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub type BoxError = Box<dyn Error + Send + Sync>;

#[derive(Debug)]
pub struct DisposableList<T> {
    sn: u64,
    map: BTreeMap<u64, T>,
}

impl<T> Default for DisposableList<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> DisposableList<T> {
    pub fn new() -> Self {
        Self {
            sn: 0,
            map: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn push(&mut self, value: T) -> u64 {
        self.sn += 1;
        let sn = self.sn;
        self.map.insert(sn, value);
        sn
    }

    pub fn remove(&mut self, sn: u64) -> Option<T> {
        self.map.remove(&sn)
    }

    pub fn clear(&mut self) -> Vec<T> {
        let map = std::mem::take(&mut self.map);
        map.into_values().rev().collect()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.map.values()
    }
}

impl<T: Clone> DisposableList<T> {
    pub fn snapshot(&self) -> Vec<T> {
        self.map.values().cloned().collect()
    }
}

pub fn short_type_name<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    full.rsplit("::").next().unwrap_or(full)
}
