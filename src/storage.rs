//! Хранилище: JSON с пространствами имён, атомарной записью, резервной копией и версией схемы.
//! Используется для токенов, настроек, кэшей (MAL ID, метки AniSkip, стратегии изображений),
//! позиций просмотра, истории поиска, загрузок.

use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::OnceLock;

pub const SCHEMA_VERSION: u64 = 1;

pub struct Store {
    path: PathBuf,
    data: Mutex<Map<String, Value>>,
}

impl Store {
    pub fn open(path: PathBuf) -> Self {
        let read = |p: &PathBuf| -> Option<Map<String, Value>> {
            let text = std::fs::read_to_string(p).ok()?;
            match serde_json::from_str::<Value>(&text).ok()? {
                Value::Object(m) => Some(m),
                _ => None,
            }
        };
        let bak = path.with_extension("json.bak");
        let mut data = read(&path).or_else(|| read(&bak)).unwrap_or_default();
        // Миграции схемы: пока версия одна, просто проставляем её.
        data.insert("_schema".into(), Value::from(SCHEMA_VERSION));
        Store { path, data: Mutex::new(data) }
    }

    pub fn get<T: DeserializeOwned>(&self, ns: &str, key: &str) -> Option<T> {
        let data = self.data.lock();
        let v = data.get(ns)?.get(key)?.clone();
        serde_json::from_value(v).ok()
    }

    pub fn set<T: Serialize>(&self, ns: &str, key: &str, value: &T) {
        let Ok(v) = serde_json::to_value(value) else { return };
        let mut data = self.data.lock();
        let entry = data.entry(ns.to_string()).or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(m) = entry {
            m.insert(key.to_string(), v);
        }
        self.flush(&data);
    }

    pub fn remove(&self, ns: &str, key: &str) {
        let mut data = self.data.lock();
        if let Some(Value::Object(m)) = data.get_mut(ns) {
            m.remove(key);
        }
        self.flush(&data);
    }

    pub fn entries(&self, ns: &str) -> Vec<(String, Value)> {
        let data = self.data.lock();
        match data.get(ns) {
            Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            _ => Vec::new(),
        }
    }

    pub fn clear_ns(&self, ns: &str) {
        let mut data = self.data.lock();
        data.remove(ns);
        self.flush(&data);
    }

    /// Атомарная запись: tmp → бэкап старого файла → rename.
    fn flush(&self, data: &Map<String, Value>) {
        let Ok(text) = serde_json::to_string(data) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_err() {
            return;
        }
        if self.path.exists() {
            let _ = std::fs::copy(&self.path, self.path.with_extension("json.bak"));
        }
        if std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub fn store() -> &'static Store {
    static S: OnceLock<Store> = OnceLock::new();
    S.get_or_init(|| Store::open(crate::util::data_dir().join("store.json")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("anilot-test-{}", crate::util::now_secs()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.json");
        {
            let s = Store::open(path.clone());
            s.set("ns", "k", &vec![1, 2, 3]);
        }
        let s = Store::open(path);
        assert_eq!(s.get::<Vec<i32>>("ns", "k"), Some(vec![1, 2, 3]));
        s.remove("ns", "k");
        assert_eq!(s.get::<Vec<i32>>("ns", "k"), None);
    }
}
