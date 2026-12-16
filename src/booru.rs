//! Booru-style imageboard backends (Danbooru, e621, Gelbooru, Moebooru, Sankaku, Shimmie,
//! Philomena, Szurubooru, Nuuru).

use crate::archive::ArchiveDb;
use crate::cache::Cache;
use crate::pager::fetch_window;
use crate::engine::{Engine, Params, as_list, q};
use crate::http::{HttpClient, RequestError};
use crate::util::{field, percent_decode, percent_encode, stable_hash, val_str};
use anyhow::{Result, bail};
use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

const PAGE_SIZE: usize = 100;

static NUURU_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a[^>]+href=["']([^"']*?/post/view/(\d+)[^"']*)["']([^>]*)>(.*?)</a>"#).unwrap()
});
static NUURU_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/post/view/(\d+)").unwrap());
static SHIMMIE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\d+)(?:$|[/?])").unwrap());
static DESC_PATS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r#"(?i)(?:href|src)=["'](https?://[^"']+/_images/[^"']+)["']"#,
        r#"(?i)<enclosure[^>]+url=["'](https?://[^"']+)["']"#,
        r#"(?i)(?:href|src)=["'](https?://[^"']+\.(?:jpg|jpeg|png|gif|webp|webm|mp4)[^"']*)["']"#,
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});
static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// What we need to download one post's file.
#[derive(Debug, Clone)]
pub struct BooruFile {
    pub url: String,
    pub filename: String,
    pub file_key: String,
    /// Hex MD5 of the original file, when the site reports one.
    pub md5: Option<String>,
}

pub struct Booru<'a> {
    client: &'a HttpClient,
    engine: Engine,
    api_key: Option<String>,
    user_id: Option<String>,
    cache: Option<&'a Cache>,
    /// How many result pages to request concurrently.
    prefetch: usize,
    /// Explicit `--page-size`, if any.
    page_size: Option<usize>,
}

impl<'a> Booru<'a> {
    pub fn new(
        client: &'a HttpClient,
        engine: Engine,
        api_key: Option<String>,
        user_id: Option<String>,
        cache: Option<&'a Cache>,
        prefetch: usize,
        page_size: Option<usize>,
    ) -> Self {
        Self { client, engine, api_key, user_id, cache, prefetch, page_size }
    }

    /// Largest page the site documents. Fewer, bigger requests = faster scans.
    fn per_page(&self) -> usize {
        if let Some(n) = self.page_size {
            return n.clamp(1, 1000);
        }
        match self.engine {
            Engine::Sankaku => 40,
            Engine::Philomena => 50,
            Engine::Danbooru => 200,
            Engine::E621 => 320,
            Engine::Gelbooru if self.client.netloc.ends_with("rule34.xxx") => 1000,
            _ => PAGE_SIZE,
        }
    }

    fn fetch_page_cached(&self, page: u32, tags: &str, per_page: usize) -> Result<Vec<Value>, RequestError> {
        let key = format!("page:{}:{}:{tags}:{per_page}:{page}", self.engine.name(), self.client.netloc);
        if let Some(cache) = self.cache {
            if let Some(Value::Array(a)) = cache.get(&key) {
                return Ok(a);
            }
        }
        let batch = self.fetch_page(page, tags, per_page)?;
        if let (Some(cache), false) = (self.cache, batch.is_empty()) {
            cache.put(&key, &Value::Array(batch.clone()));
        }
        Ok(batch)
    }

    fn with_login(&self, params: &mut Params) {
        if let (Some(k), Some(u)) = (&self.api_key, &self.user_id) {
            params.push(q("login", u));
            params.push(q("api_key", k));
        }
    }

    fn json(&self, url: &str, params: &Params) -> Result<Value, RequestError> {
        self.client.request_json(url, params, &[], &[], false)
    }

    /// Fetch one page of results. `Ok(vec![])` means "no more results".
    fn fetch_page(&self, page: u32, tags: &str, per_page: usize) -> Result<Vec<Value>, RequestError> {
        let base = &self.client.base_url;
        let status_in = |e: &RequestError, codes: &[u16]| e.status.is_some_and(|s| codes.contains(&s));
        match self.engine {
            Engine::Danbooru => {
                let mut p: Params = vec![q("tags", tags), q("page", page), q("limit", per_page)];
                self.with_login(&mut p);
                match self.json(&format!("{base}/posts.json"), &p) {
                    Ok(d) => Ok(d.as_array().cloned().unwrap_or_default()),
                    Err(e) if page > 1 && status_in(&e, &[410, 422]) => Ok(vec![]),
                    Err(e) => Err(e),
                }
            }
            Engine::E621 => {
                let mut p: Params = vec![q("tags", tags), q("page", page), q("limit", per_page)];
                self.with_login(&mut p);
                let d = self.json(&format!("{base}/posts.json"), &p)?;
                Ok(d.get("posts").and_then(Value::as_array).cloned().unwrap_or_default())
            }
            Engine::Gelbooru => {
                let mut p: Params = vec![
                    q("page", "dapi"),
                    q("s", "post"),
                    q("q", "index"),
                    q("json", 1),
                    q("tags", tags),
                    q("pid", page),
                    q("limit", per_page),
                ];
                if let (Some(k), Some(u)) = (&self.api_key, &self.user_id) {
                    p.push(q("user_id", u));
                    p.push(q("api_key", k));
                }
                let c = self.client;
                let api_base = if c.netloc == "rule34.xxx" || c.netloc == "www.rule34.xxx" {
                    format!("{}://api.rule34.xxx", c.scheme)
                } else {
                    c.base_url.clone()
                };
                let api_prefix = format!("{}://api.", c.scheme);
                let text = match c.request_text(&format!("{api_base}/index.php"), &p, false) {
                    Ok(t) => t,
                    Err(e) if e.status == Some(403) && !api_base.starts_with(&api_prefix) => {
                        c.request_text(&format!("{api_prefix}{}/index.php", c.netloc), &p, false)?
                    }
                    Err(e) => return Err(e),
                };
                parse_gelbooru(&text).map_err(|m| RequestError { url: api_base, status: None, detail: m })
            }
            Engine::Moebooru => {
                let p: Params = vec![q("tags", tags), q("page", page), q("limit", per_page)];
                let d = self.json(&format!("{base}/post.json"), &p)?;
                Ok(d.as_array().cloned().unwrap_or_default())
            }
            Engine::Sankaku => {
                let api = if self.client.netloc.to_lowercase().contains("idol.") {
                    "https://i.sankakuapi.com/posts"
                } else {
                    "https://sankakuapi.com/posts"
                };
                let p: Params = vec![q("tags", tags), q("page", page), q("limit", per_page)];
                match self.json(api, &p) {
                    Ok(d) => Ok(match &d {
                        Value::Array(a) => a.clone(),
                        Value::Object(_) => d.get("data").and_then(Value::as_array).cloned().unwrap_or_default(),
                        _ => vec![],
                    }),
                    Err(e) if page > 1 && status_in(&e, &[401, 403]) => Ok(vec![]),
                    Err(e) => Err(e),
                }
            }
            Engine::Shimmie => {
                let pos: Vec<&str> = tags.split_whitespace().filter(|t| !t.starts_with('-')).collect();
                let slug = percent_encode(&pos.join(" "));
                let url = if pos.is_empty() {
                    format!("{base}/rss/images/{page}")
                } else {
                    format!("{base}/rss/images/{slug}/{page}")
                };
                match self.client.request_text(&url, &[], false) {
                    Ok(t) => parse_shimmie_rss(&t).map_err(|m| RequestError { url, status: None, detail: m }),
                    Err(e) if e.status == Some(404) => Ok(vec![]),
                    Err(e) => Err(e),
                }
            }
            Engine::Philomena => {
                let mut p: Params = vec![
                    q("q", if tags.is_empty() { "*" } else { tags }),
                    q("page", page),
                    q("per_page", per_page),
                ];
                if let Some(k) = &self.api_key {
                    p.push(q("key", k));
                }
                let d = self.json(&format!("{base}/api/v1/json/search/images"), &p)?;
                Ok(d.get("images").and_then(Value::as_array).cloned().unwrap_or_default())
            }
            Engine::Szurubooru => {
                let offset = (page.saturating_sub(1) as usize) * per_page;
                let mut p: Params = vec![q("offset", offset), q("limit", per_page)];
                if !tags.is_empty() {
                    p.push(q("query", tags));
                }
                let mut headers = vec![];
                if let (Some(u), Some(k)) = (&self.user_id, &self.api_key) {
                    let tok = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{k}"));
                    headers.push(("Authorization".to_string(), format!("Token {tok}")));
                }
                let d = self.client.request_json(&format!("{base}/api/posts/"), &p, &["application/json"], &headers, false)?;
                let list = d.get("results").or_else(|| d.get("posts")).and_then(Value::as_array).cloned();
                Ok(list.unwrap_or_default())
            }
            Engine::Nuuru => {
                let mut p: Params = vec![q("page", page)];
                if !tags.is_empty() {
                    p.push(q("q", tags));
                }
                match self.client.request_text(&format!("{base}/booru"), &p, false) {
                    Ok(t) => Ok(parse_nuuru_html(&t, base)),
                    Err(e) if e.status == Some(404) => Ok(vec![]),
                    Err(e) => Err(e),
                }
            }
            Engine::Kemono => Ok(vec![]),
        }
    }

    pub fn fetch_posts(
        &self,
        tags: &str,
        limit: Option<usize>,
        start_page: u32,
        archive: &ArchiveDb,
        stop_on_existing: bool,
    ) -> Result<Vec<Value>> {
        let mut posts: Vec<Value> = vec![];
        let first_page: u32 = if self.engine == Engine::Gelbooru { 0 } else { 1 };
        let mut page = first_page + start_page.saturating_sub(1);
        let per_page = self.per_page();
        let window = if self.engine == Engine::Nuuru { 1 } else { self.prefetch.max(1) };
        let mut prev_nuuru: Option<Vec<String>> = None;
        let netloc = &self.client.netloc;

        'scan: loop {
            if self.client.stopped() {
                break;
            }
            // Don't request far past --limit.
            let w = match limit {
                Some(l) => {
                    if posts.len() >= l {
                        break;
                    }
                    window.min((l - posts.len()).div_ceil(per_page).max(1))
                }
                None => window,
            };
            let pages: Vec<u32> = (page..page + w as u32).collect();
            let results = fetch_window(&pages, |p| self.fetch_page_cached(p, tags, per_page));

            for (&p, res) in pages.iter().zip(results) {
                let mut batch = match res {
                    Ok(b) => b,
                    Err(e) if posts.is_empty() => {
                        if e.status.is_some_and(|s| s == 401 || s == 403) && self.engine == Engine::Gelbooru {
                            bail!(
                                "{netloc} returned {e}. Make sure you entered a valid User ID & API Key                                  (and/or cookies.txt if behind Cloudflare)."
                            );
                        }
                        return Err(e.into());
                    }
                    Err(first_err) => {
                        // A long scan can hit a throttling wall late; cool down and retry the page
                        // instead of throwing away everything fetched so far.
                        let mut last = first_err;
                        let mut recovered = None;
                        for try_no in 1..=3 {
                            eprintln!("  Page {p} failed ({last}); cooling down 60s (attempt {try_no}/3)...");
                            if !self.client.sleep(60.0) {
                                return Ok(posts);
                            }
                            match self.fetch_page_cached(p, tags, per_page) {
                                Ok(b) => {
                                    recovered = Some(b);
                                    break;
                                }
                                Err(e) => last = e,
                            }
                        }
                        match recovered {
                            Some(b) => b,
                            None => {
                                eprintln!(
                                    "  Warning: fetching stopped early ({last}). Continuing with the {} post(s) fetched so far.",
                                    posts.len()
                                );
                                return Ok(posts);
                            }
                        }
                    }
                };

                if self.engine == Engine::Nuuru {
                    let cur: Vec<String> = batch.iter().map(|x| field(x, "id").unwrap_or_default()).collect();
                    if prev_nuuru.as_ref() == Some(&cur) {
                        batch.clear();
                    }
                    prev_nuuru = Some(cur);
                }
                if batch.is_empty() {
                    break 'scan;
                }
                if stop_on_existing && archive.enabled() {
                    let eng = self.engine.name();
                    if batch.iter().all(|x| archive.has_post(&format!("{eng}:{netloc}:{}", field(x, "id").unwrap_or_default()))) {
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
                if !matches!(self.engine, Engine::Shimmie | Engine::Nuuru) && n < per_page {
                    break 'scan;
                }
            }
            page += w as u32;
        }
        Ok(posts)
    }

    pub fn post_tags(post: &Value) -> HashSet<String> {
        for key in ["tag_string", "tags"] {
            match post.get(key) {
                Some(Value::String(s)) => {
                    return s.replace(',', " ").split_whitespace().map(|t| t.to_lowercase()).collect();
                }
                Some(Value::Object(o)) => {
                    let mut out = HashSet::new();
                    for sub in o.values() {
                        if let Some(a) = sub.as_array() {
                            out.extend(a.iter().filter_map(|t| val_str(Some(t))).map(|t| t.to_lowercase()));
                        }
                    }
                    return out;
                }
                Some(Value::Array(a)) => {
                    let mut out = HashSet::new();
                    for t in a {
                        if let Value::Object(_) = t {
                            if let Some(names) = t.get("names").and_then(Value::as_array) {
                                out.extend(names.iter().filter_map(|n| val_str(Some(n))).map(|n| n.to_lowercase()));
                            } else if let Some(n) = field(t, "tagName").or_else(|| field(t, "name")) {
                                out.insert(n.to_lowercase());
                            }
                        } else if let Some(s) = val_str(Some(t)) {
                            out.insert(s.to_lowercase());
                        }
                    }
                    return out;
                }
                _ => {}
            }
        }
        HashSet::new()
    }

    pub fn post_score(post: &Value) -> i64 {
        match post.get("score") {
            Some(Value::Object(o)) => o.get("total").and_then(Value::as_i64).unwrap_or(0),
            Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
            _ => 0,
        }
    }

    /// (width, height) in pixels if the site reports them.
    pub fn post_dimensions(post: &Value) -> Option<(u32, u32)> {
        let num = |v: Option<&Value>| -> Option<u32> {
            match v? {
                Value::Number(n) => n.as_u64().map(|x| x as u32),
                Value::String(s) => s.trim().parse().ok(),
                _ => None,
            }
        };
        let pairs = [
            (post.get("image_width"), post.get("image_height")),
            (post.get("width"), post.get("height")),
            (post.get("file").and_then(|f| f.get("width")), post.get("file").and_then(|f| f.get("height"))),
            (post.get("original_width"), post.get("original_height")),
        ];
        pairs.into_iter().find_map(|(w, h)| Some((num(w)?, num(h)?)))
    }

    pub fn extract_full_url_and_name(&self, post: &Value) -> Option<BooruFile> {
        let post_id = field(post, "id").unwrap_or_else(|| "0".into());
        let mut url: Option<String> = None;
        let mut ext: Option<String> = None;
        let mut hash_key = field(post, "md5").unwrap_or_default();
        let c = self.client;

        match self.engine {
            Engine::Danbooru => {
                url = field(post, "file_url").or_else(|| field(post, "large_file_url"));
                if url.is_none() {
                    let variants = post.get("media_asset").and_then(|m| m.get("variants")).and_then(Value::as_array);
                    url = variants.and_then(|vs| {
                        vs.iter()
                            .find(|v| field(v, "type").as_deref() == Some("original") && field(v, "url").is_some())
                            .and_then(|v| field(v, "url"))
                    });
                }
                ext = field(post, "file_ext");
            }
            Engine::E621 => {
                let f = post.get("file").cloned().unwrap_or(json!({}));
                url = field(&f, "url");
                ext = field(&f, "ext");
                if hash_key.is_empty() {
                    hash_key = field(&f, "md5").unwrap_or_default();
                }
            }
            Engine::Gelbooru | Engine::Shimmie => {
                url = field(post, "file_url");
                let image = field(post, "image").unwrap_or_default();
                if url.is_none() {
                    if let (Some(dir), false) = (field(post, "directory"), image.is_empty()) {
                        url = Some(format!("{}/images/{dir}/{image}", c.base_url));
                    }
                }
                if !image.is_empty() {
                    ext = Path::new(&image).extension().map(|e| e.to_string_lossy().into_owned());
                }
            }
            Engine::Moebooru => {
                url = field(post, "file_url").or_else(|| field(post, "jpeg_url")).or_else(|| field(post, "sample_url"));
                ext = field(post, "file_ext");
            }
            Engine::Sankaku => {
                url = field(post, "file_url").or_else(|| field(post, "sample_url"));
                let mime = field(post, "file_type").unwrap_or_default();
                ext = mime.rsplit_once('/').map(|(_, e)| e.to_string());
            }
            Engine::Philomena => {
                url = post.get("representations").and_then(|r| field(r, "full")).or_else(|| field(post, "view_url"));
                ext = field(post, "format");
                if hash_key.is_empty() {
                    hash_key = field(post, "sha512_hash").unwrap_or_default();
                }
            }
            Engine::Szurubooru => {
                url = field(post, "contentUrl").or_else(|| field(post, "content_url"));
                let mime = field(post, "mimeType").or_else(|| field(post, "mime_type")).unwrap_or_default();
                ext = mime.rsplit_once('/').map(|(_, e)| e.to_string());
                if hash_key.is_empty() {
                    hash_key = field(post, "checksumMD5").or_else(|| field(post, "checksum")).unwrap_or_default();
                }
            }
            Engine::Nuuru => {
                url = field(post, "file_url");
                ext = field(post, "ext");
                if hash_key.is_empty() {
                    hash_key = format!("{}:{post_id}", c.netloc);
                }
            }
            Engine::Kemono => {}
        }

        let mut url = url?;
        if url.starts_with("//") {
            url = format!("{}:{url}", c.scheme);
        } else if url.starts_with('/') {
            url = format!("{}{url}", c.base_url);
        }

        let path = url.split(['?', '#']).next().unwrap_or("");
        let url_name = percent_decode(path.rsplit('/').next().unwrap_or(""));
        let filename = if !url_name.is_empty() && url_name.contains('.') {
            format!("{post_id}_{url_name}")
        } else if let Some(e) = ext.filter(|e| !e.is_empty()) {
            format!("{post_id}.{}", e.trim_start_matches('.'))
        } else {
            format!("{post_id}.bin")
        };

        let file_key = if hash_key.is_empty() {
            format!("{}:{url}", self.engine.name())
        } else {
            format!("{}:{hash_key}", self.engine.name())
        };
        let md5 = (hash_key.len() == 32 && hash_key.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash_key.to_lowercase());
        Some(BooruFile { url, filename, file_key, md5 })
    }
}

fn parse_gelbooru(raw: &str) -> Result<Vec<Value>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(vec![]);
    }
    if s.starts_with('<') {
        let doc = roxmltree::Document::parse(s).map_err(|e| format!("invalid XML ({e})"))?;
        let mut out = vec![];
        for n in doc.descendants().filter(|n| n.is_element() && n.tag_name().name() == "post") {
            let mut m = Map::new();
            for a in n.attributes() {
                m.insert(a.name().to_string(), Value::String(a.value().to_string()));
            }
            out.push(Value::Object(m));
        }
        return Ok(out);
    }
    let data: Value = serde_json::from_str(s).map_err(|e| format!("invalid JSON ({e})"))?;
    Ok(match &data {
        Value::Object(_) => data.get("post").map(as_list).unwrap_or_default(),
        Value::Array(a) => a.clone(),
        _ => vec![],
    })
}

fn parse_shimmie_rss(xml: &str) -> Result<Vec<Value>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("invalid RSS ({e})"))?;
    let mut items = vec![];
    let Some(channel) = doc.root_element().children().find(|n| n.has_tag_name("channel")) else {
        return Ok(items);
    };
    for item in channel.children().filter(|n| n.has_tag_name("item")) {
        let text_of = |name: &str| -> String {
            item.children()
                .find(|n| n.is_element() && n.tag_name().name() == name && n.tag_name().namespace().is_none())
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let link = text_of("link");
        let post_id = SHIMMIE_ID
            .captures(&link)
            .map(|c| c[1].to_string())
            .unwrap_or_else(|| stable_hash(&link).to_string());

        let media = item
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "content" && n.tag_name().namespace() == Some("http://search.yahoo.com/mrss/"))
            .or_else(|| item.children().find(|n| n.is_element() && n.tag_name().name() == "enclosure"));
        let mut file_url = media.and_then(|m| m.attribute("url")).map(String::from);
        if file_url.is_none() {
            let desc = text_of("description");
            file_url = DESC_PATS.iter().find_map(|re| re.captures(&desc).map(|c| c[1].to_string()));
        }
        let Some(file_url) = file_url else { continue };

        let cats: Vec<String> = item
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "category")
            .filter_map(|n| n.text())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let title = text_of("title");
        let mut tags = if cats.is_empty() { title.clone() } else { cats.join(" ") };
        if !cats.is_empty() && !title.is_empty() {
            tags = format!("{title} {tags}");
        }
        items.push(json!({"id": post_id, "file_url": file_url, "tags": tags, "source": link}));
    }
    Ok(items)
}

fn parse_nuuru_html(page: &str, base: &str) -> Vec<Value> {
    let mut items = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let attr_re: Vec<Regex> = ["data-tags", "title", "alt"]
        .iter()
        .map(|a| Regex::new(&format!(r#"(?i){a}=["']([^"']+)["']"#)).unwrap())
        .collect();
    for c in NUURU_LINK.captures_iter(page) {
        let (href, id, attrs, inner) = (&c[1], c[2].to_string(), &c[3], &c[4]);
        if !seen.insert(id.clone()) {
            continue;
        }
        let mut tag_parts = vec![];
        for blob in [attrs, inner] {
            for re in &attr_re {
                if let Some(m) = re.captures(blob) {
                    tag_parts.push(html_escape::decode_html_entities(&m[1]).into_owned());
                }
            }
        }
        let source = if href.starts_with("http") {
            href.to_string()
        } else if href.starts_with('/') {
            format!("{base}{href}")
        } else {
            format!("{base}/{href}")
        };
        items.push(json!({
            "id": id,
            "file_url": format!("{base}/api/booru/posts/{id}/file"),
            "tags": WS.replace_all(&tag_parts.join(" "), " "),
            "source": source,
        }));
    }
    if items.is_empty() {
        let mut ids: Vec<String> = vec![];
        for c in NUURU_ID.captures_iter(page) {
            if !ids.contains(&c[1].to_string()) {
                ids.push(c[1].to_string());
            }
        }
        for id in ids {
            items.push(json!({
                "id": id,
                "file_url": format!("{base}/api/booru/posts/{id}/file"),
                "tags": "",
                "source": format!("{base}/post/view/{id}"),
            }));
        }
    }
    items
}
