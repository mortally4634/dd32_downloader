//! SQLite archive of downloaded files (schema-compatible with the Python version).

use anyhow::Result;
use rusqlite::{Connection, params};
use std::path::Path;
use std::collections::HashSet;
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct ArchiveDb {
    conn: Option<Mutex<Connection>>,
    /// In-memory copies of the key columns: membership checks are O(1) instead of a SQL query
    /// per post, which matters when a scan checks tens of thousands of posts.
    files: RwLock<HashSet<String>>,
    posts: RwLock<HashSet<String>>,
}

impl ArchiveDb {
    pub fn open(path: &Path, enabled: bool) -> Result<Self> {
        if !enabled {
            return Ok(Self { conn: None, files: Default::default(), posts: Default::default() });
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        // WAL + relaxed sync: many small inserts are much faster and still crash-safe.
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS archived_files (
                file_key TEXT PRIMARY KEY,
                post_key TEXT,
                dest_path TEXT,
                size_bytes INTEGER,
                downloaded_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_post_key ON archived_files(post_key);",
        )?;
        let load = |sql: &str| -> Result<HashSet<String>> {
            let mut st = conn.prepare(sql)?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.flatten().collect())
        };
        let files = load("SELECT file_key FROM archived_files WHERE file_key IS NOT NULL")?;
        let posts = load("SELECT DISTINCT post_key FROM archived_files WHERE post_key IS NOT NULL")?;
        Ok(Self { conn: Some(Mutex::new(conn)), files: RwLock::new(files), posts: RwLock::new(posts) })
    }

    pub fn enabled(&self) -> bool {
        self.conn.is_some()
    }

    pub fn has_file(&self, file_key: &str) -> bool {
        self.conn.is_some() && !file_key.is_empty() && self.files.read().map(|f| f.contains(file_key)).unwrap_or(false)
    }

    pub fn has_post(&self, post_key: &str) -> bool {
        self.conn.is_some() && !post_key.is_empty() && self.posts.read().map(|p| p.contains(post_key)).unwrap_or(false)
    }

    pub fn record_file(&self, file_key: &str, post_key: &str, dest: &Path, size: u64) {
        let Some(conn) = &self.conn else { return };
        if file_key.is_empty() {
            return;
        }
        if let Ok(mut f) = self.files.write() {
            f.insert(file_key.to_string());
        }
        if !post_key.is_empty() {
            if let Ok(mut p) = self.posts.write() {
                p.insert(post_key.to_string());
            }
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if let Ok(conn) = conn.lock() {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO archived_files
                 (file_key, post_key, dest_path, size_bytes, downloaded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![file_key, post_key, dest.to_string_lossy(), size as i64, now as i64],
            );
        }
    }

    /// Total number of archived files (for the `--stats` summary).
    pub fn count(&self) -> (u64, u64) {
        let Some(conn) = &self.conn else { return (0, 0) };
        let Ok(conn) = conn.lock() else { return (0, 0) };
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM archived_files",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .unwrap_or((0, 0))
    }
}
