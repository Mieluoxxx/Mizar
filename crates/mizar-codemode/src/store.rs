use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const MAX_KEYS: usize = 256;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const LIMIT: &str = "Session store limit exceeded (256 keys / 4 MiB including keys)";

// 保存 JSON 原文，按实际 UTF-8 字节计费，避免在宿主堆展开成 Value 树。
type Values = HashMap<String, Arc<str>>;

#[derive(Default)]
pub(super) struct SessionStore {
    sessions: Mutex<HashMap<String, Arc<Values>>>,
}

impl SessionStore {
    pub fn unload(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }

    pub fn begin(&self, session: &str) -> Transaction {
        let base = self
            .sessions
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .unwrap_or_default();
        Transaction {
            count: base.len(),
            bytes: size(&base),
            base,
            changes: HashMap::new(),
        }
    }

    pub fn commit(
        &self,
        session: String,
        transaction: &Mutex<Transaction>,
    ) -> Result<(), &'static str> {
        let changes = std::mem::take(&mut transaction.lock().unwrap().changes);
        if changes.is_empty() {
            return Ok(());
        }
        let mut map = self.sessions.lock().unwrap();
        // 以最新快照重验并发提交；超额时不提交任何修改。
        let mut next = map.get(&session).map(|v| (**v).clone()).unwrap_or_default();
        for (key, value) in changes {
            if let Some(value) = value {
                next.insert(key, value);
            } else {
                next.remove(&key);
            }
        }
        if next.len() > MAX_KEYS || size(&next) > MAX_BYTES {
            return Err(LIMIT);
        }
        if next.is_empty() {
            map.remove(&session);
        } else {
            map.insert(session, Arc::new(next));
        }
        Ok(())
    }
}

fn size(values: &Values) -> usize {
    values.iter().map(|(k, v)| k.len() + v.len()).sum()
}

pub(super) struct Transaction {
    count: usize,
    bytes: usize,
    base: Arc<Values>,
    changes: HashMap<String, Option<Arc<str>>>,
}

impl Transaction {
    pub fn get(&self, key: &str) -> Option<Arc<str>> {
        self.changes
            .get(key)
            .cloned()
            .unwrap_or_else(|| self.base.get(key).cloned())
    }

    pub fn set(&mut self, key: String, value: Option<String>) -> Result<(), &'static str> {
        let previous = self.get(&key);
        let mut count = self.count;
        let mut bytes = self.bytes;
        if let Some(old) = previous {
            count -= 1;
            bytes -= key.len() + old.len();
        }
        if let Some(raw) = &value {
            count += 1;
            bytes += key.len() + raw.len();
            if count > MAX_KEYS || bytes > MAX_BYTES {
                return Err(LIMIT);
            }
        }
        self.count = count;
        self.bytes = bytes;
        // 新增后又删除的键无需墓碑，避免反复写删撑大暂存表。
        if value.is_none() && !self.base.contains_key(&key) {
            self.changes.remove(&key);
        } else {
            self.changes.insert(key, value.map(Arc::from));
        }
        Ok(())
    }
}
