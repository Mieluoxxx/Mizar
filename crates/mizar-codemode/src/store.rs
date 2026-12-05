use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

type Values = Arc<HashMap<String, Arc<Value>>>;
pub(super) type LegacyStore = Arc<Mutex<HashMap<String, HashMap<String, Value>>>>;
type Changes = HashMap<String, Option<Arc<Value>>>;

pub(super) enum SessionStore {
    Shared(Mutex<HashMap<String, Values>>),
    Legacy(LegacyStore),
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::Shared(Mutex::default())
    }
}

impl SessionStore {
    pub fn begin(&self, session: &str) -> Transaction {
        let base = match self {
            Self::Shared(map) => map
                .lock()
                .unwrap()
                .get(session)
                .cloned()
                .unwrap_or_default(),
            Self::Legacy(map) => map
                .lock()
                .unwrap()
                .get(session)
                .map(|values| {
                    Arc::new(
                        values
                            .iter()
                            .map(|(k, v)| (k.clone(), Arc::new(v.clone())))
                            .collect(),
                    )
                })
                .unwrap_or_default(),
        };
        Transaction {
            base,
            changes: HashMap::new(),
        }
    }
    pub fn commit(&self, session: String, transaction: &Mutex<Transaction>) {
        let changes = {
            let mut tx = transaction.lock().unwrap();
            tx.base = Arc::default();
            std::mem::take(&mut tx.changes)
        };
        if changes.is_empty() {
            return;
        }
        match self {
            Self::Shared(map) => {
                let mut map = map.lock().unwrap();
                let values = Arc::make_mut(map.entry(session).or_default());
                for (key, value) in changes {
                    if let Some(v) = value {
                        values.insert(key, v);
                    } else {
                        values.remove(&key);
                    }
                }
            }
            Self::Legacy(map) => {
                let mut map = map.lock().unwrap();
                let values = map.entry(session).or_default();
                for (key, value) in changes {
                    if let Some(v) = value {
                        values.insert(key, Arc::unwrap_or_clone(v));
                    } else {
                        values.remove(&key);
                    }
                }
            }
        }
    }
}

pub(super) struct Transaction {
    base: Values,
    pub changes: Changes,
}
impl Transaction {
    pub fn get(&self, key: &str) -> Option<Arc<Value>> {
        match self.changes.get(key) {
            Some(value) => value.clone(),
            None => self.base.get(key).cloned(),
        }
    }
}
