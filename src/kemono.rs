//! Kemono / Coomer / Pawchive backend.

use crate::archive::ArchiveDb;
use crate::cache::Cache;
use crate::pager::fetch_window;
use crate::engine::{Params, q};
use crate::http::HttpClient;
use crate::prompt;
use crate::util::{field, parse_target_url, percent_encode};
use anyhow::{Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

const PAGE_SIZE: usize = 50;
const ACCEPTS: [&str; 2] = ["text/css", "application/json, text/css, */*"];

static DATA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:https?://[^"'\s<>]+)?(/data/[A-Za-z0-9/_\.-]+)"#).unwrap());
static LINK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s"<>']+"#).unwrap());
static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static NL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

#[derive(Debug, Clone)]
pub struct MediaItem {
    pub name: String,
    pub path: String,
    pub server: Option<String>,
}

pub struct Kemono<'a> {
    client: &'a HttpClient,
    api_root: String,
    creators: Option<Vec<Value>>,
    cache: Option<&'a Cache>,
    prefetch: usize,
    /// Whether post pages may be served from the cache (off for --update, which needs fresh data).
    cache_pages: bool,
}

fn file_name_of(p: &str) -> String {
    Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl<'a> Kemono<'a> {
    pub fn new(client: &'a HttpClient, cache: Option<&'a Cache>, prefetch: usize, cache_pages: bool) -> Self {
        Self { api_root: format!("{}/api/v1", client.base_url), client, creators: None, cache, prefetch, cache_pages }
    }

    fn get_creator_name(&self, service: &str, id: &str) -> String {
        let url = format!("{}/{service}/user/{id}/profile", self.api_root);
        if let Ok(data) = self.client.request_json(&url, &[], &ACCEPTS, &[], true) {
            if let Some(n) = field(&data, "name") {
                return n;
            }
        }
        id.to_string()
    }

    fn all_creators(&mut self) -> &[Value] {
        if self.creators.is_none() {
            // The full creator index is several MB; it changes slowly, so cache it for a day.
            let key = format!("creators:{}", self.client.netloc);
            if let Some(Value::Array(a)) = self.cache.and_then(|c| c.get_ttl(&key, 86_400)) {
                self.creators = Some(a);
                return self.creators.as_deref().unwrap_or(&[]);
            }
            let mut found = vec![];
            for ep in ["creators", "creators.txt"] {
                let url = format!("{}/{ep}", self.api_root);
                if let Ok(Value::Array(a)) = self.client.request_json(&url, &[], &ACCEPTS, &[], true) {
                    found = a;
                    break;
                }
            }
            if let (Some(c), false) = (self.cache, found.is_empty()) {
                c.put(&key, &Value::Array(found.clone()));
            }
            self.creators = Some(found);
        }
        self.creators.as_deref().unwrap_or(&[])
    }

    /// Resolve a name / `service/id` / URL to (service, id, display name).
    pub fn resolve_creator(
        &mut self,
        input: &str,
        service_filter: Option<&str>,
        interactive: bool,
    ) -> Result<(String, String, String)> {
        let input = input.trim();
        if input.contains("://") {
            let p = parse_target_url(input);
            if let (Some(s), Some(c)) = (&p.service, &p.creator_id) {
                return Ok((s.clone(), c.clone(), self.get_creator_name(s, c)));
            }
        }
        if input.contains('/') {
            let parts: Vec<&str> = input.split('/').filter(|p| !p.is_empty()).collect();
            if parts.len() >= 2 {
                return Ok((parts[0].into(), parts[1].into(), self.get_creator_name(parts[0], parts[1])));
            }
        }

        println!("Looking up creator '{input}' on {}...", self.client.netloc);
        let creators = self.all_creators().to_vec();
        if creators.is_empty() {
            if let Some(s) = service_filter {
                return Ok((s.into(), input.into(), input.into()));
            }
            bail!("Could not fetch creators index. Enter creator as 'service/creator_id' (e.g. patreon/3295915).");
        }

        let needle = input.to_lowercase();
        let (mut exact, mut partial) = (vec![], vec![]);
        for c in &creators {
            let svc = field(c, "service").unwrap_or_default();
            if service_filter.is_some_and(|f| !svc.eq_ignore_ascii_case(f)) {
                continue;
            }
            let id = field(c, "id").unwrap_or_default().to_lowercase();
            let name = field(c, "name").unwrap_or_default().to_lowercase();
            if id == needle || name == needle {
                exact.push(c);
            } else if name.contains(&needle) {
                partial.push(c);
            }
        }
        let matches = if exact.is_empty() { partial } else { exact };
        if matches.is_empty() {
            bail!("No creator found matching '{input}'.");
        }
        let pick = |m: &Value| -> (String, String, String) {
            let id = field(m, "id").unwrap_or_default();
            (field(m, "service").unwrap_or_default(), id.clone(), field(m, "name").unwrap_or(id))
        };
        if matches.len() == 1 {
            return Ok(pick(matches[0]));
        }
        println!("\nMultiple matching creators found:");
        let shown = &matches[..matches.len().min(20)];
        for (i, m) in shown.iter().enumerate() {
            println!(
                "  {}. {} ({} / {})",
                i + 1,
                field(m, "name").unwrap_or("?".into()),
                field(m, "service").unwrap_or("?".into()),
                field(m, "id").unwrap_or("?".into())
            );
        }
        if matches.len() > 20 {
            println!("  ... and {} more.", matches.len() - 20);
        }
        if !interactive {
            println!("  (non-interactive: using #1)");
            return Ok(pick(shown[0]));
        }
        let choice = prompt::ask("Select creator number [1]: ");
        let idx: usize = if choice.is_empty() { 1 } else { choice.parse().map_err(|_| anyhow!("Invalid creator selection."))? };
        let m = shown.get(idx.wrapping_sub(1)).ok_or_else(|| anyhow!("Invalid creator selection."))?;
        Ok(pick(m))
    }

    pub fn fetch_single_post(&self, service: &str, creator: &str, post_id: &str) -> Result<Value> {
        let url = format!("{}/{service}/user/{creator}/post/{post_id}", self.api_root);
        let data = self.client.request_json(&url, &[], &ACCEPTS, &[], false)?;
        if let Some(post) = data.get("post") {
            let mut post = post.clone();
            if let Some(obj) = post.as_object_mut() {
                if let Some(a) = data.get("attachments").filter(|a| a.as_array().is_some_and(|x| !x.is_empty())) {
                    obj.insert("_resolved_attachments".into(), a.clone());
                }
                if let Some(p) = data.get("previews").filter(|a| a.as_array().is_some_and(|x| !x.is_empty())) {
                    obj.insert("_previews".into(), p.clone());
                }
            }
            return Ok(post);
        }
        Ok(data)
    }

    fn fetch_offset(&self, url: &str, query: Option<&str>, tags: &[String], offset: usize) -> Result<Vec<Value>, crate::http::RequestError> {
        let key = format!("kemono:{url}:{}:{}:{offset}", query.unwrap_or(""), tags.join(","));
        if let Some(Value::Array(a)) = self.cache.filter(|_| self.cache_pages).and_then(|c| c.get(&key)) {
            return Ok(a);
        }
        let mut params: Params = vec![q("o", offset)];
        if let Some(qs) = query {
            params.push(q("q", qs));
        }
        for t in tags {
            params.push(q("tag", t));
        }
        let data = self.client.request_json(url, &params, &ACCEPTS, &[], false)?;
        let batch: Vec<Value> = match &data {
            Value::Object(_) => data.get("posts").and_then(Value::as_array).cloned().unwrap_or_default(),
            Value::Array(a) => a.clone(),
            _ => vec![],
        };
        if let (Some(c), false) = (self.cache.filter(|_| self.cache_pages), batch.is_empty()) {
            c.put(&key, &Value::Array(batch.clone()));
        }
        Ok(batch)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn iter_posts(
        &self,
        service: Option<&str>,
        creator: Option<&str>,
        query: Option<&str>,
        tags: &[String],
        limit: Option<usize>,
        start_page: u32,
        archive: &ArchiveDb,
        stop_on_existing: bool,
    ) -> Result<Vec<Value>> {
        let mut posts: Vec<Value> = vec![];
        let mut offset = (start_page.saturating_sub(1) as usize) * PAGE_SIZE;
        let url = match (service, creator) {
            (Some(s), Some(c)) => format!("{}/{s}/user/{c}/posts", self.api_root),
            _ => format!("{}/posts", self.api_root),
        };
        let window = self.prefetch.max(1);
        'scan: loop {
            if self.client.stopped() {
                break;
            }
            let w = match limit {
                Some(l) => {
                    if posts.len() >= l {
                        break;
                    }
                    window.min((l - posts.len()).div_ceil(PAGE_SIZE).max(1))
                }
                None => window,
            };
            // "pages" here are offsets in units of PAGE_SIZE.
            let slots: Vec<u32> = (0..w as u32).collect();
            let results = fetch_window(&slots, |i| self.fetch_offset(&url, query, tags, offset + i as usize * PAGE_SIZE));

            for res in results {
                let batch = match res {
                    Ok(b) => b,
                    Err(e) if !posts.is_empty() => {
                        eprintln!("  Warning: fetching stopped early ({e}). Continuing with the {} post(s) fetched so far.", posts.len());
                        break 'scan;
                    }
                    Err(e) => return Err(e.into()),
                };
                if batch.is_empty() {
                    break 'scan;
                }
                if stop_on_existing && archive.enabled() {
                    let netloc = &self.client.netloc;
                    if batch.iter().all(|p| archive.has_post(&format!("kemono:{netloc}:{}", field(p, "id").unwrap_or_default()))) {
                        println!("  Reached already-archived posts; stopping early (--update).");
                        break 'scan;
                    }
                }
                let n = batch.len();
                posts.extend(batch);
                if let Some(l) = limit.filter(|l| posts.len() >= *l) {
                    posts.truncate(l);
                    println!("  Fetched {} post(s).", posts.len());
                    return Ok(posts);
                }
                println!("  Fetched {} post(s) so far...", posts.len());
                if n < PAGE_SIZE {
                    break 'scan;
                }
            }
            offset += w * PAGE_SIZE;
        }
        Ok(posts)
    }

    pub fn build_candidate_urls(&self, path: &str, filename: Option<&str>, server: Option<&str>) -> Vec<String> {
        if path.is_empty() {
            return vec![];
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            return vec![path.to_string()];
        }
        let mut clean = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
        if let Some(rest) = clean.strip_prefix("/thumbnail") {
            if rest.starts_with('/') {
                clean = rest.to_string();
            }
        }
        let data_path = if clean.starts_with("/data/") { clean } else { format!("/data{clean}") };
        let qs = filename.filter(|f| !f.is_empty()).map(|f| format!("?f={}", percent_encode(f))).unwrap_or_default();

        let c = self.client;
        let mut out: Vec<String> = vec![];
        let mut push = |u: String| {
            if !out.contains(&u) {
                out.push(u);
            }
        };
        if let Some(s) = server.filter(|s| !s.is_empty()) {
            push(format!("{}{data_path}{qs}", s.trim_end_matches('/')));
        }
        if c.netloc.contains("pawchive") {
            push(format!("{}://file.{}{data_path}{qs}", c.scheme, c.netloc));
        }
        push(format!("{}{data_path}{qs}", c.base_url));
        if ["kemono.cr", "kemono.su", "coomer.st", "coomer.su"].contains(&c.netloc.as_str()) {
            for node in ["n1", "n2", "n3", "n4"] {
                push(format!("{}://{node}.{}{data_path}{qs}", c.scheme, c.netloc));
            }
        }
        out
    }

    pub fn extract_media(post: &Value) -> Vec<MediaItem> {
        let mut items = vec![];
        let mut seen: HashSet<String> = HashSet::new();
        let mut server_by_path = std::collections::HashMap::new();
        for key in ["_previews", "_resolved_attachments"] {
            for e in post.get(key).and_then(Value::as_array).into_iter().flatten() {
                if let (Some(p), Some(s)) = (field(e, "path"), field(e, "server")) {
                    server_by_path.insert(p, s);
                }
            }
        }

        if let Some(f) = post.get("file").filter(|f| f.is_object()) {
            if let Some(p) = field(f, "path") {
                seen.insert(p.clone());
                items.push(MediaItem {
                    name: field(f, "name").unwrap_or_else(|| file_name_of(&p)),
                    server: field(f, "server").or_else(|| server_by_path.get(&p).cloned()),
                    path: p,
                });
            }
        }
        for att in post.get("attachments").and_then(Value::as_array).into_iter().flatten() {
            let Some(p) = field(att, "path") else { continue };
            if !seen.insert(p.clone()) {
                continue;
            }
            items.push(MediaItem {
                name: field(att, "name").unwrap_or_else(|| file_name_of(&p)),
                server: field(att, "server").or_else(|| server_by_path.get(&p).cloned()),
                path: p,
            });
        }

        if let Some(content) = post.get("content").and_then(Value::as_str).filter(|c| c.contains("/data/")) {
            for m in DATA_RE.captures_iter(content) {
                let found = &m[1];
                let rel = found.strip_prefix("/data").unwrap_or(found).to_string();
                if seen.contains(&rel) || seen.contains(found) {
                    continue;
                }
                seen.insert(rel.clone());
                items.push(MediaItem { name: file_name_of(&rel), server: server_by_path.get(&rel).cloned(), path: rel });
            }
        }
        items
    }

    pub fn format_post_text(post: &Value) -> String {
        let title = field(post, "title").unwrap_or_else(|| "Untitled".into());
        let published = field(post, "published").unwrap_or_default();
        let raw = post.get("content").and_then(Value::as_str).unwrap_or("");
        let mut links: Vec<String> = vec![];
        for m in LINK_RE.find_iter(raw) {
            if !links.iter().any(|l| l == m.as_str()) {
                links.push(m.as_str().to_string());
            }
        }
        let plain = html_escape::decode_html_entities(&TAG_RE.replace_all(raw, "\n")).into_owned();
        let plain = NL_RE.replace_all(&plain, "\n\n").trim().to_string();
        let mut lines = vec![
            format!("Title: {title}"),
            format!("Published: {published}"),
            format!("ID: {}", field(post, "id").unwrap_or_default()),
            String::new(),
        ];
        if !plain.is_empty() {
            lines.push(plain);
        }
        if !links.is_empty() {
            lines.push("\n--- Links found in post ---".into());
            lines.extend(links);
        }
        format!("{}\n", lines.join("\n").trim())
    }
}
