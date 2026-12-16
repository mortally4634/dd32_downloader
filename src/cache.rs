//! On-disk JSON cache for API pages, creator indexes and engine detection.
//!
//! Each entry is one small file named after a stable hash of its key. The key is stored inside
//! the file too, so a hash collision can never return the wrong data.

use crate::util::stable_hash;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Cache {
    dir: PathBuf,
    ttl_secs: u64,
    enabled: bool,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Cache {
    pub fn new(dir: &Path, ttl_secs: u64, enabled: bool) -> Self {
        Self { dir: dir.to_path_buf(), ttl_secs, enabled: enabled && ttl_secs > 0 }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{:016x}.json", stable_hash(key)))
    }

    /// Fetch with the default TTL.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.get_ttl(key, self.ttl_secs)
    }

    /// Fetch with a custom TTL (e.g. a day for creator indexes).
    pub fn get_ttl(&self, key: &str, ttl_secs: u64) -> Option<Value> {
        if !self.enabled {
            return None;
        }
        let text = std::fs::read_to_string(self.path(key)).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        if v.get("key")?.as_str()? != key {
            return None;
        }
        if now_secs().saturating_sub(v.get("ts")?.as_u64()?) > ttl_secs {
            return None;
        }
        v.get("data").cloned()
    }

    pub fn put(&self, key: &str, data: &Value) {
        if !self.enabled {
            return;
        }
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let entry = json!({"key": key, "ts": now_secs(), "data": data});
        let path = self.path(key);
        let tmp = path.with_extension("tmp");
        // Write-then-rename so a crash never leaves a half-written entry.
        if std::fs::write(&tmp, entry.to_string()).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Delete everything in the cache directory. Returns the number of entries removed.
    pub fn clear(dir: &Path) -> usize {
        let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
        rd.flatten().filter(|e| std::fs::remove_file(e.path()).is_ok()).count()
    }
}
