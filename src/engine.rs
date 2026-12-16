//! Site engine enumeration and auto-detection.

use crate::cli::EngineArg;
use crate::http::HttpClient;
use crate::util::TargetUrl;
use serde_json::Value;

pub type Params = Vec<(String, String)>;

pub fn q(k: &str, v: impl ToString) -> (String, String) {
    (k.to_string(), v.to_string())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Engine {
    Kemono,
    Danbooru,
    E621,
    Gelbooru,
    Shimmie,
    Sankaku,
    Moebooru,
    Philomena,
    Nuuru,
    Szurubooru,
}

impl Engine {
    pub fn name(self) -> &'static str {
        match self {
            Engine::Kemono => "kemono",
            Engine::Danbooru => "danbooru",
            Engine::E621 => "e621",
            Engine::Gelbooru => "gelbooru",
            Engine::Shimmie => "shimmie",
            Engine::Sankaku => "sankaku",
            Engine::Moebooru => "moebooru",
            Engine::Philomena => "philomena",
            Engine::Nuuru => "nuuru",
            Engine::Szurubooru => "szurubooru",
        }
    }

    pub fn from_name(n: &str) -> Option<Engine> {
        [
            Engine::Kemono, Engine::Danbooru, Engine::E621, Engine::Gelbooru, Engine::Shimmie,
            Engine::Sankaku, Engine::Moebooru, Engine::Philomena, Engine::Nuuru, Engine::Szurubooru,
        ]
        .into_iter()
        .find(|e| e.name() == n)
    }

    pub fn from_arg(a: EngineArg) -> Option<Engine> {
        Some(match a {
            EngineArg::Auto => return None,
            EngineArg::Kemono => Engine::Kemono,
            EngineArg::Danbooru => Engine::Danbooru,
            EngineArg::Gelbooru => Engine::Gelbooru,
            EngineArg::E621 => Engine::E621,
            EngineArg::Moebooru => Engine::Moebooru,
            EngineArg::Sankaku => Engine::Sankaku,
            EngineArg::Shimmie => Engine::Shimmie,
            EngineArg::Philomena => Engine::Philomena,
            EngineArg::Szurubooru => Engine::Szurubooru,
            EngineArg::Nuuru => Engine::Nuuru,
        })
    }
}

fn any(host: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| host.contains(n))
}

/// Guess the engine from the hostname; fall back to probing well-known API endpoints.
pub fn detect_engine(netloc: &str, url: &TargetUrl, client: &HttpClient) -> Engine {
    let host = netloc.to_ascii_lowercase();
    if url.service.is_some() && url.creator_id.is_some() {
        return Engine::Kemono;
    }
    if any(&host, &["kemono.", "coomer.", "pawchive."]) {
        return Engine::Kemono;
    }
    if any(&host, &["donmai.us", "aibooru."]) {
        return Engine::Danbooru;
    }
    if any(&host, &["e621.", "e926.", "e6ai."]) {
        return Engine::E621;
    }
    if any(
        &host,
        &["derpibooru.", "ponybooru.", "twibooru.", "manebooru.", "furbooru.", "ponerpics.", "tantabus."],
    ) {
        return Engine::Philomena;
    }
    if any(
        &host,
        &["gelbooru.", "rule34.xxx", "safebooru.org", "xbooru.", "realbooru.", "tbib.org", "hypnohub.", "mspabooru.", ".booru.org"],
    ) {
        return Engine::Gelbooru;
    }
    if any(&host, &["paheal.net", "rule34hentai."]) {
        return Engine::Shimmie;
    }
    if any(&host, &["sankakucomplex.", "sankaku.app"]) {
        return Engine::Sankaku;
    }
    if any(&host, &["yande.re", "konachan.", "lolibooru.", "sakugabooru."]) {
        return Engine::Moebooru;
    }
    if host.contains("soybooru.") {
        return Engine::Nuuru;
    }
    if any(&host, &["bcbnsfw.", "snootbooru."]) {
        return Engine::Szurubooru;
    }

    let base = &client.base_url;
    let probes: Vec<(Engine, String, Params)> = vec![
        (Engine::Kemono, format!("{base}/api/v1/posts"), vec![q("o", 0)]),
        (Engine::Danbooru, format!("{base}/posts.json"), vec![q("limit", 1)]),
        (Engine::Szurubooru, format!("{base}/api/posts/"), vec![q("limit", 1), q("offset", 0)]),
        (
            Engine::Gelbooru,
            format!("{base}/index.php"),
            vec![q("page", "dapi"), q("s", "post"), q("q", "index"), q("json", 1), q("limit", 1)],
        ),
        (Engine::Moebooru, format!("{base}/post.json"), vec![q("limit", 1)]),
        (
            Engine::Philomena,
            format!("{base}/api/v1/json/search/images"),
            vec![q("q", "*"), q("per_page", 1)],
        ),
    ];
    for (engine, url, params) in probes {
        let Ok(data) = client.request_json(&url, &params, &[], &[], true) else { continue };
        let is_list = data.is_array();
        let has = |k: &str| data.get(k).is_some();
        match engine {
            Engine::Danbooru if data.is_object() && has("posts") => return Engine::E621,
            Engine::Danbooru if is_list => return Engine::Danbooru,
            Engine::Szurubooru if data.is_object() && (has("results") || has("posts")) => return Engine::Szurubooru,
            Engine::Kemono if is_list || (data.is_object() && has("posts")) => return Engine::Kemono,
            Engine::Gelbooru if is_list || (data.is_object() && has("post")) => return Engine::Gelbooru,
            Engine::Moebooru if is_list => return Engine::Moebooru,
            Engine::Philomena if data.is_object() && has("images") => return Engine::Philomena,
            _ => {}
        }
    }

    if let Ok(rss) = client.request_text(&format!("{base}/rss/images/1"), &[], true) {
        if rss.contains("<rss") && rss.contains("<channel>") {
            return Engine::Shimmie;
        }
    }
    if let Ok(page) = client.request_text(&format!("{base}/booru"), &[], true) {
        if page.contains("/post/view/") || page.contains("/api/booru/posts") {
            return Engine::Nuuru;
        }
    }
    Engine::Kemono
}

/// JSON value -> list of objects (accepts an array, or a single object).
pub fn as_list(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![v.clone()],
        _ => vec![],
    }
}
