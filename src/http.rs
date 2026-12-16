//! HTTP client: shared adaptive throttle, retries, JSON/text fetching and resumable downloads.

use crate::creds::Cookie;
use crate::progress::Progress;
use crate::util::{self, ext_of, normalize_base_url, sniff_extension};
use anyhow::{Context, Result};
use regex::Regex;
use reqwest::blocking::Client;
use reqwest::cookie::Jar;
use serde_json::{Value, json};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// How many 429 responses we tolerate for one request before giving up.
const RATE_LIMIT_RETRIES: u32 = 12;

static CD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)filename\*?=(?:UTF-8'')?["']?([^"';\r\n]+)"#).unwrap()
});

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub delay: f64,
    pub session_cookie: Option<String>,
    pub user_agent: Option<String>,
    pub proxy: Option<String>,
    pub cookies: Vec<Cookie>,
    pub retries: u32,
    pub timeout_secs: u64,
    pub download_timeout_secs: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            delay: 0.5,
            session_cookie: None,
            user_agent: None,
            proxy: None,
            cookies: vec![],
            retries: 4,
            timeout_secs: 30,
            download_timeout_secs: 1800,
        }
    }
}

/// Failure of a (text/JSON) request, with the HTTP status when there was one.
#[derive(Debug, Clone)]
pub struct RequestError {
    pub url: String,
    pub status: Option<u16>,
    pub detail: String,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Request failed for {}: {}", self.url, self.detail)
    }
}
impl std::error::Error for RequestError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlStatus {
    Downloaded,
    Skipped,
    Filtered,
}

#[derive(Debug)]
pub struct DlOutcome {
    pub status: DlStatus,
    pub size: u64,
    pub elapsed: f64,
    pub dest: PathBuf,
}

#[derive(Debug)]
pub enum DlError {
    Cancelled,
    /// Final failure message (includes hints).
    Failed(String),
}

impl fmt::Display for DlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DlError::Cancelled => write!(f, "Download cancelled"),
            DlError::Failed(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Default)]
pub struct DlOptions<'a> {
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub expected_md5: Option<&'a str>,
    pub progress: Option<&'a Progress>,
}

/// One attempt's internal error.
enum AttemptErr {
    Cancelled,
    /// (message, looks like a connect/timeout problem)
    Fail(String, bool),
}

enum Step {
    Done(DlOutcome),
    NextUrl,
    Retry,
}

struct Throttle {
    last: Option<Instant>,
    cooldown_until: Option<Instant>,
    delay: f64,
    base_delay: f64,
    ok_streak: u32,
}

pub struct HttpClient {
    pub base_url: String,
    pub netloc: String,
    pub scheme: String,
    client: Client,
    throttle: Mutex<Throttle>,
    retries: u32,
    timeout: Duration,
    download_timeout: Duration,
    stop: Arc<AtomicBool>,
}

fn retry_after(resp: &reqwest::blocking::Response) -> Option<f64> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| *v >= 0.0)
}

fn header_str(resp: &reqwest::blocking::Response, name: &str) -> Option<String> {
    resp.headers().get(name).and_then(|v| v.to_str().ok()).map(String::from)
}

impl HttpClient {
    pub fn new(base_url: &str, cfg: &HttpConfig, stop: Arc<AtomicBool>) -> Result<Self> {
        let base_url = normalize_base_url(base_url);
        let parsed = Url::parse(&base_url).context("invalid base URL")?;
        let netloc = match parsed.port() {
            Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
            None => parsed.host_str().unwrap_or("").to_string(),
        };

        let jar = Jar::default();
        for c in &cfg.cookies {
            let host = c.domain.trim_start_matches('.');
            if let Ok(u) = Url::parse(&format!("https://{host}/")) {
                jar.add_cookie_str(
                    &format!("{}={}; Domain={}; Path={}", c.name, c.value, host, c.path),
                    &u,
                );
            }
        }
        if let Some(sc) = &cfg.session_cookie {
            jar.add_cookie_str(&format!("session={sc}; Path=/"), &parsed);
        }

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("Accept-Language", "en-US,en;q=0.9".parse().unwrap());
        if let Ok(v) = format!("{base_url}/").parse() {
            headers.insert("Referer", v);
        }

        let mut b = Client::builder()
            .user_agent(cfg.user_agent.clone().unwrap_or_else(|| DEFAULT_USER_AGENT.into()))
            .default_headers(headers)
            .cookie_provider(Arc::new(jar))
            .connect_timeout(Duration::from_secs(10))
            // The blocking client defaults to a 30s *total* timeout, which would kill big downloads;
            // API calls set their own per-request timeout and downloads use `download_timeout`.
            .timeout(None::<Duration>)
            .tcp_keepalive(Duration::from_secs(30))
            // Many CDNs have flaky IPv6; the Python tool forced IPv4 too.
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        if let Some(p) = &cfg.proxy {
            b = b.proxy(reqwest::Proxy::all(p).context("invalid --proxy URL")?);
        }
        let client = b.build().context("failed to build HTTP client")?;

        Ok(Self {
            scheme: parsed.scheme().to_string(),
            base_url,
            netloc,
            client,
            throttle: Mutex::new(Throttle {
                last: None,
                cooldown_until: None,
                delay: cfg.delay.max(0.0),
                base_delay: cfg.delay.max(0.0),
                ok_streak: 0,
            }),
            retries: cfg.retries.max(1),
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            download_timeout: Duration::from_secs(cfg.download_timeout_secs.max(10)),
            stop,
        })
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Sleep that wakes early if the user pressed Ctrl-C. Returns false if interrupted.
    pub fn sleep(&self, secs: f64) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        loop {
            if self.stopped() {
                return false;
            }
            let now = Instant::now();
            if now >= end {
                return true;
            }
            std::thread::sleep((end - now).min(Duration::from_millis(200)));
        }
    }

    /// Reserve the next request slot (shared across threads) and wait for it.
    fn pace(&self) {
        let at = {
            let mut t = self.throttle.lock().unwrap();
            let now = Instant::now();
            let mut slot = now;
            if let Some(last) = t.last {
                slot = slot.max(last + Duration::from_secs_f64(t.delay));
            }
            if let Some(cd) = t.cooldown_until {
                slot = slot.max(cd);
            }
            t.last = Some(slot);
            slot
        };
        let now = Instant::now();
        if at > now {
            self.sleep((at - now).as_secs_f64());
        }
    }

    /// A 429 happened: pause every thread and permanently slow down a bit.
    fn note_rate_limited(&self, wait: f64) {
        let mut t = self.throttle.lock().unwrap();
        let until = Instant::now() + Duration::from_secs_f64(wait);
        t.cooldown_until = Some(t.cooldown_until.map_or(until, |c| c.max(until)));
        t.delay = (t.delay * 1.5).clamp(1.0, 5.0);
        t.ok_streak = 0;
    }

    /// After a run of successes, drift back toward the requested delay.
    fn note_success(&self) {
        let mut t = self.throttle.lock().unwrap();
        t.ok_streak += 1;
        if t.ok_streak >= 50 && t.delay > t.base_delay {
            t.delay = (t.delay / 1.25).max(t.base_delay);
            t.ok_streak = 0;
        }
    }

    fn err(url: &str, status: Option<u16>, detail: impl Into<String>) -> RequestError {
        RequestError { url: url.into(), status, detail: detail.into() }
    }

    /// GET a URL and return the body text, with retry/backoff/rate-limit handling.
    pub fn get_body(
        &self,
        url: &str,
        params: &[(String, String)],
        headers: &[(String, String)],
        quiet: bool,
    ) -> Result<String, RequestError> {
        let mut attempt = 0u32;
        let mut rl_hits = 0u32;
        let mut last: Option<RequestError> = None;

        while attempt < self.retries {
            if self.stopped() {
                return Err(Self::err(url, None, "cancelled"));
            }
            attempt += 1;
            self.pace();
            let mut rb = self.client.get(url).timeout(self.timeout);
            if !params.is_empty() {
                rb = rb.query(params);
            }
            for (k, v) in headers {
                rb = rb.header(k.as_str(), v.as_str());
            }
            match rb.send() {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    match status {
                        429 | 500 | 502 | 503 | 504 => {
                            last = Some(Self::err(url, Some(status), format!("HTTP {status}")));
                            let ra = retry_after(&resp);
                            let wait;
                            if status == 429 {
                                rl_hits += 1;
                                if rl_hits >= RATE_LIMIT_RETRIES {
                                    break;
                                }
                                attempt -= 1; // rate limiting has its own budget
                                wait = ra.unwrap_or_else(|| f64::from(2u32.pow(rl_hits.min(6))).min(60.0));
                            } else {
                                wait = ra.unwrap_or_else(|| f64::from(2u32.pow(attempt.min(5))).min(20.0));
                            }
                            if !quiet {
                                eprintln!("  [HTTP {status}] Retrying in {wait}s...");
                            }
                            if status == 429 {
                                self.note_rate_limited(wait); // paused via pace()
                            } else if !self.sleep(wait) {
                                return Err(Self::err(url, None, "cancelled"));
                            }
                        }
                        s if s >= 400 => {
                            let reason = resp.status().canonical_reason().unwrap_or("error");
                            return Err(Self::err(url, Some(s), format!("HTTP {s} {reason}")));
                        }
                        _ => match resp.text() {
                            Ok(t) => {
                                self.note_success();
                                return Ok(t);
                            }
                            Err(e) => {
                                last = Some(Self::err(url, None, e.to_string()));
                                if quiet || attempt >= self.retries {
                                    break;
                                }
                                self.sleep(f64::from(2u32.pow(attempt.min(4))).min(15.0));
                            }
                        },
                    }
                }
                Err(e) => {
                    last = Some(Self::err(url, None, error_chain(&e)));
                    if quiet || attempt >= self.retries {
                        break;
                    }
                    let wait = f64::from(2u32.pow(attempt.min(4))).min(15.0);
                    eprintln!("  [Error: {}] Retrying in {wait}s...", error_chain(&e));
                    if !self.sleep(wait) {
                        return Err(Self::err(url, None, "cancelled"));
                    }
                }
            }
        }
        Err(last.unwrap_or_else(|| Self::err(url, None, "unknown error")))
    }

    pub fn request_text(&self, url: &str, params: &[(String, String)], quiet: bool) -> Result<String, RequestError> {
        self.get_body(url, params, &[], quiet)
    }

    /// GET JSON. Tries each `Accept` candidate in turn if the server answers 403/406.
    pub fn request_json(
        &self,
        url: &str,
        params: &[(String, String)],
        accepts: &[&str],
        extra_headers: &[(String, String)],
        quiet: bool,
    ) -> Result<Value, RequestError> {
        let default = ["application/json, text/css, */*"];
        let accepts = if accepts.is_empty() { &default[..] } else { accepts };
        let mut last: Option<RequestError> = None;
        for accept in accepts {
            let mut headers = vec![("Accept".to_string(), accept.to_string())];
            headers.extend_from_slice(extra_headers);
            match self.get_body(url, params, &headers, quiet) {
                Ok(text) => {
                    if text.trim().is_empty() {
                        return Ok(json!([]));
                    }
                    return serde_json::from_str(&text)
                        .map_err(|e| Self::err(url, None, format!("invalid JSON ({e})")));
                }
                Err(e) if matches!(e.status, Some(403) | Some(406)) => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| Self::err(url, None, "unknown error")))
    }

    fn backoff_wait(&self, secs: f64) -> Result<(), AttemptErr> {
        if self.sleep(secs) { Ok(()) } else { Err(AttemptErr::Cancelled) }
    }

    /// Download the first working URL in `urls` to `dest` (resumable, with extension resolution).
    pub fn download_file(&self, urls: &[String], dest: &Path, opts: &DlOptions) -> Result<DlOutcome, DlError> {
        let mut dest = dest.to_path_buf();
        let is_bin = |p: &Path| ext_of(&p.to_string_lossy()) == "bin";

        if is_bin(&dest) {
            if let Some(found) = existing_with_stem(&dest) {
                let size = fs::metadata(&found).map(|m| m.len()).unwrap_or(0);
                return Ok(DlOutcome { status: DlStatus::Skipped, size, elapsed: 0.0, dest: found });
            }
        } else if let Ok(m) = fs::metadata(&dest) {
            if m.len() > 0 {
                return Ok(DlOutcome { status: DlStatus::Skipped, size: m.len(), elapsed: 0.0, dest });
            }
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| DlError::Failed(format!("cannot create {}: {e}", parent.display())))?;
        }
        let mut tmp = PathBuf::from(format!("{}.part", dest.display()));

        let mut last_err = String::new();
        let mut saw_403 = false;

        'urls: for url in urls {
            for attempt in 1..=self.retries {
                if self.stopped() {
                    return Err(DlError::Cancelled);
                }
                match self.download_once(url, &mut dest, &mut tmp, opts, attempt, &mut saw_403, &mut last_err) {
                    Ok(Step::Done(o)) => return Ok(o),
                    Ok(Step::NextUrl) => continue 'urls,
                    Ok(Step::Retry) => continue,
                    Err(AttemptErr::Cancelled) => return Err(DlError::Cancelled),
                    Err(AttemptErr::Fail(msg, netish)) => {
                        last_err = msg;
                        if netish && attempt >= 2 {
                            continue 'urls;
                        }
                        if attempt < self.retries {
                            if self.backoff_wait(f64::from(2u32.pow(attempt.min(4))).min(10.0)).is_err() {
                                return Err(DlError::Cancelled);
                            }
                        }
                    }
                }
            }
        }

        let lower = last_err.to_lowercase();
        let hint = if lower.contains("timed out") || lower.contains("timeout") || lower.contains("connect") {
            " (Tip: CDN node timed out - try a VPN, --proxy, or a mirror)"
        } else if saw_403 {
            " (Tip: lower --workers, increase --delay, or pass --user-agent / --cookies)"
        } else {
            ""
        };
        let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Err(DlError::Failed(format!("Failed to download {name}: {last_err}{hint}")))
    }

    #[allow(clippy::too_many_arguments)]
    fn download_once(
        &self,
        url: &str,
        dest: &mut PathBuf,
        tmp: &mut PathBuf,
        opts: &DlOptions,
        attempt: u32,
        saw_403: &mut bool,
        last_err: &mut String,
    ) -> Result<Step, AttemptErr> {
        let net = |e: reqwest::Error| {
            let netish = e.is_timeout() || e.is_connect();
            AttemptErr::Fail(error_chain(&e), netish)
        };

        self.pace();
        let existing = fs::metadata(&*tmp).map(|m| m.len()).unwrap_or(0);
        let mut rb = self
            .client
            .get(url)
            .timeout(self.download_timeout)
            .header("Accept", "*/*")
            // Never let the server gzip a media file: it would break our size accounting.
            .header("Accept-Encoding", "identity");
        if existing > 0 {
            rb = rb.header("Range", format!("bytes={existing}-"));
        }
        let t0 = Instant::now();
        let mut resp = rb.send().map_err(net)?;
        let status = resp.status().as_u16();

        match status {
            404 => {
                *last_err = format!("HTTP 404 Not Found for url: {url}");
                return Ok(Step::NextUrl);
            }
            416 => {
                let _ = fs::remove_file(&*tmp);
                return Ok(Step::Retry);
            }
            403 => {
                *saw_403 = true;
                *last_err = format!("403 Forbidden for url: {url}");
                return Ok(Step::NextUrl);
            }
            429 | 500 | 502 | 503 | 504 => {
                let wait = retry_after(&resp)
                    .unwrap_or_else(|| f64::from(2u32.pow(attempt.min(5))).min(20.0));
                *last_err = format!("HTTP {status} for url: {url}");
                if status == 429 {
                    self.note_rate_limited(wait);
                } else {
                    self.backoff_wait(wait)?;
                }
                return Ok(Step::Retry);
            }
            s if !(200..300).contains(&s) => {
                return Err(AttemptErr::Fail(format!("HTTP {s} for url: {url}"), false));
            }
            _ => {}
        }

        let resumed = status == 206 && existing > 0;
        let content_len = header_str(&resp, "content-length").and_then(|s| s.trim().parse::<u64>().ok());
        let content_range = header_str(&resp, "content-range");

        let mut expected_total: Option<u64> = None;
        if resumed {
            if let Some(cr) = &content_range {
                expected_total = cr.rsplit('/').next().and_then(|t| t.trim().parse().ok());
            }
            if expected_total.is_none() {
                expected_total = content_len.map(|l| existing + l);
            }
        } else {
            expected_total = content_len;
        }

        if let Some(total) = expected_total {
            if opts.min_size.is_some_and(|m| total < m) || opts.max_size.is_some_and(|m| total > m) {
                let _ = fs::remove_file(&*tmp);
                return Ok(Step::Done(DlOutcome { status: DlStatus::Filtered, size: total, elapsed: 0.0, dest: dest.clone() }));
            }
        }

        let current_name = |d: &Path| d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(p) = opts.progress {
            p.set_current(&current_name(dest));
        }

        if ext_of(&dest.to_string_lossy()) == "bin" {
            if let Some(ext) = resolve_bin_ext(&resp) {
                dest.set_extension(ext.trim_start_matches('.'));
                if let Ok(m) = fs::metadata(&*dest) {
                    if m.len() > 0 {
                        return Ok(Step::Done(DlOutcome { status: DlStatus::Skipped, size: m.len(), elapsed: 0.0, dest: dest.clone() }));
                    }
                }
                if let Some(p) = opts.progress {
                    p.set_current(&current_name(dest));
                }
            }
        }

        // Open the .part file: append when the server honoured our Range, otherwise restart.
        let mut file: File = if resumed {
            OpenOptions::new().append(true).open(&*tmp)
        } else {
            File::create(&*tmp)
        }
        .map_err(|e| AttemptErr::Fail(format!("cannot write {}: {e}", tmp.display()), false))?;

        let mut written = if resumed { existing } else { 0 };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if self.stopped() {
                return Err(AttemptErr::Cancelled);
            }
            let n = match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    let msg = e.to_string();
                    let netish = e.kind() == std::io::ErrorKind::TimedOut || msg.contains("timed out");
                    return Err(AttemptErr::Fail(format!("read error: {msg}"), netish));
                }
            };
            file.write_all(&buf[..n])
                .map_err(|e| AttemptErr::Fail(format!("write error: {e}"), false))?;
            written += n as u64;
            if let Some(p) = opts.progress {
                p.add_bytes(n as u64);
            }
        }
        drop(file);

        if let Some(total) = expected_total {
            if total > 0 && written < total {
                return Err(AttemptErr::Fail(format!("Incomplete download ({written}/{total} bytes)"), false));
            }
        }
        if opts.min_size.is_some_and(|m| written < m) || opts.max_size.is_some_and(|m| written > m) {
            let _ = fs::remove_file(&*tmp);
            return Ok(Step::Done(DlOutcome { status: DlStatus::Filtered, size: written, elapsed: 0.0, dest: dest.clone() }));
        }

        if ext_of(&dest.to_string_lossy()) == "bin" {
            if let Some(sniffed) = sniff_extension(tmp) {
                dest.set_extension(sniffed.trim_start_matches('.'));
                if let Ok(m) = fs::metadata(&*dest) {
                    if m.len() > 0 {
                        let _ = fs::remove_file(&*tmp);
                        return Ok(Step::Done(DlOutcome { status: DlStatus::Skipped, size: m.len(), elapsed: 0.0, dest: dest.clone() }));
                    }
                }
            }
        }

        if let Some(want) = opts.expected_md5 {
            match md5_of_file(tmp) {
                Ok(got) if got.eq_ignore_ascii_case(want) => {}
                Ok(got) => {
                    let _ = fs::remove_file(&*tmp);
                    return Err(AttemptErr::Fail(format!("MD5 mismatch (expected {want}, got {got})"), false));
                }
                Err(e) => return Err(AttemptErr::Fail(format!("cannot hash file: {e}"), false)),
            }
        }

        fs::rename(&*tmp, &*dest)
            .or_else(|_| fs::copy(&*tmp, &*dest).map(|_| ()).and_then(|_| fs::remove_file(&*tmp)))
            .map_err(|e| AttemptErr::Fail(format!("cannot move file into place: {e}"), false))?;
        self.note_success();
        let elapsed = t0.elapsed().as_secs_f64().max(0.001);
        Ok(Step::Done(DlOutcome { status: DlStatus::Downloaded, size: written, elapsed, dest: dest.clone() }))
    }
}

/// Render a reqwest error with its full source chain (the top-level text is often useless).
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

pub fn md5_of_file(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut ctx = md5::Context::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.consume(&buf[..n]);
    }
    Ok(format!("{:x}", ctx.finalize()))
}

/// For `NAME.bin` destinations: an already-downloaded sibling `NAME.*` (not .part).
fn existing_with_stem(dest: &Path) -> Option<PathBuf> {
    let stem = dest.file_stem()?.to_string_lossy().to_string();
    let dir = dest.parent()?;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let name = p.file_name()?.to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix(&format!("{stem}.")) else { continue };
        if rest.eq_ignore_ascii_case("part") || rest.to_ascii_lowercase().ends_with(".part") {
            continue;
        }
        if p.is_file() && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

/// Work out a real extension for an extension-less download from its response headers.
fn resolve_bin_ext(resp: &reqwest::blocking::Response) -> Option<String> {
    const BAD: &[&str] = &[".bin", ".dat", ".exe", ".obj", ".dll"];
    if let Some(cd) = header_str(resp, "content-disposition") {
        if let Some(m) = CD_RE.captures(&cd) {
            let name = util::percent_decode(m[1].trim());
            let e = ext_of(&name);
            if !e.is_empty() && !BAD.contains(&format!(".{e}").as_str()) {
                return Some(format!(".{e}"));
            }
        }
    }
    let final_path = resp.url().path().to_string();
    let e = ext_of(&util::percent_decode(&final_path));
    if !e.is_empty() && !BAD.contains(&format!(".{e}").as_str()) && !matches!(e.as_str(), "php" | "html") {
        return Some(format!(".{e}"));
    }
    let ct = header_str(resp, "content-type")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let guessed = match ct.as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/avif" => ".avif",
        "image/bmp" => ".bmp",
        "image/svg+xml" => ".svg",
        "image/tiff" => ".tiff",
        "video/webm" => ".webm",
        "video/mp4" => ".mp4",
        "video/quicktime" => ".mov",
        "video/x-matroska" => ".mkv",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "application/pdf" => ".pdf",
        "application/zip" => ".zip",
        _ => return None,
    };
    Some(guessed.to_string())
}
