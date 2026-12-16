//! Saved per-site credentials and Netscape cookies.txt loading.

use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
}

#[derive(Debug, Clone, Default)]
pub struct SiteCreds {
    pub api_key: Option<String>,
    pub user_id: Option<String>,
    pub cookies_path: Option<String>,
}

/// `credentials/credentials.json` next to the executable (or in the cwd if one exists there).
pub fn creds_file() -> PathBuf {
    let cwd = PathBuf::from("credentials").join("credentials.json");
    if cwd.is_file() {
        return cwd;
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    exe_dir.join("credentials").join("credentials.json")
}

fn load_all() -> Map<String, Value> {
    std::fs::read_to_string(creds_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn load_site(site_key: &str) -> SiteCreds {
    let all = load_all();
    let Some(e) = all.get(site_key).and_then(Value::as_object) else {
        return SiteCreds::default();
    };
    let get = |k: &str| e.get(k).and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty());
    SiteCreds { api_key: get("api_key"), user_id: get("user_id"), cookies_path: get("cookies_path") }
}

pub fn save_site(site_key: &str, creds: &SiteCreds) {
    let mut all = load_all();
    let mut entry = Map::new();
    if let Some(v) = &creds.api_key {
        entry.insert("api_key".into(), json!(v));
    }
    if let Some(v) = &creds.user_id {
        entry.insert("user_id".into(), json!(v));
    }
    if let Some(v) = &creds.cookies_path {
        entry.insert("cookies_path".into(), json!(v));
    }
    if entry.is_empty() {
        all.remove(site_key);
    } else {
        all.insert(site_key.into(), Value::Object(entry));
    }
    let path = creds_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&Value::Object(all)) {
        if let Err(e) = std::fs::write(&path, text) {
            eprintln!("Warning: could not save credentials to {}: {e}", path.display());
        }
    }
}

pub fn mask_secret(val: &str) -> String {
    let n = val.chars().count();
    if n <= 6 {
        "*".repeat(n)
    } else {
        format!("{}{}", "*".repeat(n - 4), val.chars().skip(n - 4).collect::<String>())
    }
}

/// Accept either a cookies.txt file or a folder that contains one.
pub fn resolve_cookies_path(raw: Option<&str>) -> Option<PathBuf> {
    let cleaned = raw?.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if cleaned.is_empty() {
        return None;
    }
    let p = PathBuf::from(cleaned);
    if p.is_dir() {
        let c = p.join("cookies.txt");
        return c.is_file().then_some(c);
    }
    p.is_file().then_some(p)
}

pub fn load_cookies_txt(path: Option<&Path>) -> Vec<Cookie> {
    let Some(path) = path else { return vec![] };
    let Ok(bytes) = std::fs::read(path) else { return vec![] };
    let text = String::from_utf8_lossy(&bytes);
    let mut out = vec![];
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            line = rest;
        } else if line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 7 || parts[5].is_empty() {
            continue;
        }
        out.push(Cookie {
            name: parts[5].into(),
            value: parts[6].into(),
            domain: parts[0].into(),
            path: if parts[2].is_empty() { "/".into() } else { parts[2].into() },
        });
    }
    out
}
