//! Small pure helpers: filenames, sizes, URL parsing, magic-byte sniffing.

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::Value;
use std::path::Path;
use std::sync::LazyLock;
use url::Url;

pub const DEFAULT_SITE: &str = "https://kemono.cr";

const WIN_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

static BAD_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());
static MULTI_WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static SCHEME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap());
static SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(\d+(?:\.\d+)?)\s*(b|kb|mb|gb|tb)?\s*$").unwrap());
static POST_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^/]+)/user/([^/]+)/post/([^/]+)$").unwrap());
static USER_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^/]+)/user/([^/]+)(?:/posts)?$").unwrap());

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// Make a string safe to use as a single Windows/Unix path component.
pub fn sanitize_filename(name: &str, max_len: usize, preserve_ext: bool) -> String {
    let cleaned = BAD_CHARS.replace_all(name, "_");
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    let cleaned = MULTI_WS.replace_all(&cleaned, " ");
    let mut cleaned = cleaned.trim_end_matches([' ', '.']).to_string();
    if cleaned.is_empty() {
        cleaned = "untitled".into();
    }
    if preserve_ext && cleaned.chars().count() > max_len {
        let (stem, ext) = split_ext(&cleaned);
        let ext_len = ext.chars().count();
        if !ext.is_empty() && ext_len < max_len {
            let stem = truncate_chars(stem, max_len - ext_len);
            cleaned = format!("{}{}", stem.trim_end_matches([' ', '.']), ext);
        } else {
            cleaned = truncate_chars(&cleaned, max_len).trim_end_matches([' ', '.']).to_string();
        }
    } else {
        cleaned = truncate_chars(&cleaned, max_len).trim_end_matches([' ', '.']).to_string();
    }
    let stem = split_ext(&cleaned).0.to_ascii_uppercase();
    if WIN_RESERVED.contains(&stem.as_str()) {
        cleaned = format!("_{cleaned}");
    }
    if cleaned.is_empty() { "untitled".into() } else { cleaned }
}

/// Lower-cased extension without the dot ("" if none).
pub fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Guess a file extension from its magic bytes.
pub fn sniff_extension(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 64];
    let n = std::fs::File::open(path).ok()?.read(&mut head).ok()?;
    sniff_bytes(&head[..n])
}

pub fn sniff_bytes(head: &[u8]) -> Option<&'static str> {
    if head.len() < 4 {
        return None;
    }
    if head.starts_with(b"\xff\xd8\xff") {
        return Some(".jpg");
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some(".gif");
    }
    if head.starts_with(b"RIFF") && head.len() >= 12 && &head[8..12] == b"WEBP" {
        return Some(".webp");
    }
    if head.starts_with(b"BM") {
        return Some(".bmp");
    }
    if head.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some(".webm");
    }
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return Some(match &head[8..12] {
            b"avif" | b"avis" => ".avif",
            b"qt  " => ".mov",
            _ => ".mp4",
        });
    }
    if head.starts_with(b"OggS") {
        return Some(".ogg");
    }
    if head.starts_with(b"%PDF-") {
        return Some(".pdf");
    }
    if head.starts_with(b"PK\x03\x04") {
        return Some(".zip");
    }
    if head.starts_with(b"7z\xbc\xaf\x27\x1c") {
        return Some(".7z");
    }
    if head.starts_with(b"Rar!") {
        return Some(".rar");
    }
    if head.starts_with(b"8BPS") {
        return Some(".psd");
    }
    let lower = head.to_ascii_lowercase();
    let trimmed = lower.iter().position(|b| !b.is_ascii_whitespace()).map(|i| &lower[i..]).unwrap_or(&[]);
    if (trimmed.starts_with(b"<svg") || trimmed.starts_with(b"<?xml"))
        && lower.windows(4).any(|w| w == b"<svg")
    {
        return Some(".svg");
    }
    None
}

pub fn format_size(num_bytes: u64) -> String {
    let mut size = num_bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if size < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{} B", size as u64) } else { format!("{size:.1} {unit}") };
        }
        size /= 1024.0;
    }
    format!("{num_bytes} B")
}

pub fn parse_size_arg(raw: Option<&str>) -> Result<Option<u64>> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let Some(m) = SIZE_RE.captures(raw) else {
        bail!("Invalid size format: '{raw}' (use e.g. 500KB, 25MB, 2GB)");
    };
    let val: f64 = m[1].parse()?;
    let mult: f64 = match m.get(2).map(|u| u.as_str().to_ascii_lowercase()).as_deref() {
        None | Some("b") => 1.0,
        Some("kb") => 1024.0,
        Some("mb") => 1024f64.powi(2),
        Some("gb") => 1024f64.powi(3),
        _ => 1024f64.powi(4),
    };
    Ok(Some((val * mult) as u64))
}

fn with_scheme(raw: &str) -> String {
    if SCHEME_RE.is_match(raw) { raw.to_string() } else { format!("https://{raw}") }
}

pub fn normalize_base_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return DEFAULT_SITE.into();
    }
    match Url::parse(&with_scheme(raw)) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{}://{h}:{p}", u.scheme()),
            (Some(h), None) => format!("{}://{h}", u.scheme()),
            _ => DEFAULT_SITE.into(),
        },
        Err(_) => DEFAULT_SITE.into(),
    }
}

/// Everything we can learn from a user-supplied URL.
#[derive(Debug, Clone, Default)]
pub struct TargetUrl {
    pub base_url: String,
    pub service: Option<String>,
    pub creator_id: Option<String>,
    pub post_id: Option<String>,
    pub query: Option<String>,
    pub tags: Option<String>,
}

pub fn parse_target_url(raw: &str) -> TargetUrl {
    let raw = raw.trim();
    if raw.is_empty() {
        return TargetUrl { base_url: DEFAULT_SITE.into(), ..Default::default() };
    }
    let Ok(parsed) = Url::parse(&with_scheme(raw)) else {
        return TargetUrl { base_url: normalize_base_url(raw), ..Default::default() };
    };
    let base_url = normalize_base_url(raw);
    let path = parsed.path().trim_matches('/').to_string();
    let mut out = TargetUrl { base_url, ..Default::default() };

    if let Some(c) = POST_PATH.captures(&path) {
        out.service = Some(c[1].into());
        out.creator_id = Some(c[2].into());
        out.post_id = Some(c[3].into());
    } else if let Some(c) = USER_PATH.captures(&path) {
        out.service = Some(c[1].into());
        out.creator_id = Some(c[2].into());
    }
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "q" if out.query.is_none() => out.query = Some(v.into_owned()),
            "tags" if out.tags.is_none() => out.tags = Some(v.into_owned()),
            _ => {}
        }
    }
    if out.tags.is_none() && path.starts_with("post/list/") {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() >= 3 {
            out.tags = Some(percent_decode(parts[2]));
        }
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|d| d as u8)
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 3 <= bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// URL-encode a path segment / query value.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Render a JSON scalar (string / number) as a String, like Python's `str()`.
pub fn val_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Non-empty string field of a JSON object.
pub fn field(v: &Value, key: &str) -> Option<String> {
    val_str(v.get(key)).filter(|s| !s.is_empty())
}

/// Deterministic 64-bit FNV-1a hash (stable across runs, unlike `DefaultHasher`).
pub fn stable_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_basic() {
        assert_eq!(sanitize_filename("a<b>c:d", 120, false), "a_b_c_d");
        assert_eq!(sanitize_filename("CON", 120, false), "_CON");
        assert_eq!(sanitize_filename("  ..  ", 120, false), "untitled");
        let long = format!("{}.png", "x".repeat(200));
        let s = sanitize_filename(&long, 50, true);
        assert!(s.ends_with(".png") && s.chars().count() <= 50);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size_arg(Some("2KB")).unwrap(), Some(2048));
        assert!(parse_size_arg(Some("abc")).is_err());
        assert_eq!(format_size(1536), "1.5 KB");
    }

    #[test]
    fn urls() {
        let t = parse_target_url("https://kemono.cr/patreon/user/123/post/456");
        assert_eq!(t.service.as_deref(), Some("patreon"));
        assert_eq!(t.post_id.as_deref(), Some("456"));
        let t = parse_target_url("rule34.xxx/index.php?tags=a+b");
        assert_eq!(t.tags.as_deref(), Some("a b"));
        assert_eq!(percent_decode("a%20b%2"), "a b%2");
    }

    #[test]
    fn sniff() {
        assert_eq!(sniff_bytes(b"\x89PNG\r\n\x1a\nxxxx"), Some(".png"));
        assert_eq!(sniff_bytes(b"abc"), None);
    }
}
