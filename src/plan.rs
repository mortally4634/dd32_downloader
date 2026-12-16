//! Turns fetched posts into a de-duplicated list of download tasks.

use crate::archive::ArchiveDb;
use crate::booru::Booru;
use crate::cache::Cache;
use crate::cli::{Args, OnlyArg};
use crate::engine::Engine;
use crate::http::HttpClient;
use crate::kemono::Kemono;
use crate::prompt;
use crate::util::{TargetUrl, ext_of, field, parse_target_url, sanitize_filename};
use anyhow::Result;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

static TAG_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s,]+").unwrap());
static MULTI_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

#[derive(Clone)]
pub struct Task {
    pub client: Arc<HttpClient>,
    pub urls: Vec<String>,
    pub dest: PathBuf,
    pub file_key: String,
    pub post_key: String,
    pub md5: Option<String>,
}

#[derive(Clone, Default)]
pub struct Filters {
    pub include_exts: Option<HashSet<String>>,
    pub exclude_exts: HashSet<String>,
    pub excluded_tags: HashSet<String>,
    pub min_score: Option<i64>,
    pub min_width: Option<u32>,
    pub min_height: Option<u32>,
}

impl Filters {
    pub fn from_args(args: &Args) -> Self {
        let norm = |s: &str| s.trim().to_lowercase().trim_start_matches('.').to_string();
        let mut include: Option<HashSet<String>> = args
            .ext
            .as_deref()
            .map(|e| e.split(',').map(norm).filter(|s| !s.is_empty()).collect());
        if let Some(only) = args.only {
            let preset: HashSet<String> = match only {
                OnlyArg::Images => &["jpg", "jpeg", "png", "webp", "gif", "bmp", "avif", "tiff"][..],
                OnlyArg::Videos => &["mp4", "webm", "mov", "mkv", "m4v", "avi", "flv", "wmv"][..],
                OnlyArg::Archives => &["zip", "rar", "7z", "tar", "gz", "psd", "clip", "blend"][..],
            }
            .iter()
            .map(|s| s.to_string())
            .collect();
            include = Some(match include {
                None => preset,
                Some(inc) => inc.intersection(&preset).cloned().collect(),
            });
        }
        let exclude_exts = args
            .exclude_ext
            .as_deref()
            .map(|e| e.split(',').map(norm).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let excluded_tags = TAG_SPLIT
            .split(args.exclude_tags.as_deref().unwrap_or(""))
            .map(|t| t.trim().trim_start_matches('-').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        Self {
            include_exts: include,
            exclude_exts,
            excluded_tags,
            min_score: args.min_score,
            min_width: args.min_width,
            min_height: args.min_height,
        }
    }

    fn ext_allowed(&self, ext: &str) -> bool {
        !((self.include_exts.as_ref().is_some_and(|inc| !inc.contains(ext))) || self.exclude_exts.contains(ext))
    }
}

#[derive(Default)]
pub struct Plan {
    pub tasks: Vec<Task>,
    pub smart_skipped: usize,
    seen_dests: HashSet<PathBuf>,
    seen_keys: HashSet<String>,
}

pub struct Ctx<'a> {
    pub args: &'a Args,
    pub filters: &'a Filters,
    pub archive: &'a ArchiveDb,
    pub cache: &'a Cache,
    pub output_dir: &'a Path,
    pub save_metadata: bool,
    pub interactive: bool,
}

/// One unit of work: a URL (maybe several comma-separated) and optional tags from a batch file.
#[derive(Clone, Debug)]
pub struct Job {
    pub url: String,
    pub tags: Option<String>,
}

fn write_if_missing(path: &Path, text: &str) {
    if !path.exists() {
        if let Err(e) = std::fs::write(path, text) {
            eprintln!("Warning: could not write {}: {e}", path.display());
        }
    }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

pub fn plan_kemono(ctx: &Ctx, client: &Arc<HttpClient>, job: &Job, first: &TargetUrl, plan: &mut Plan) -> Result<()> {
    let args = ctx.args;
    let mut backend = Kemono::new(client, Some(ctx.cache), args.prefetch, !args.update);
    let url_parts: Vec<String> = job.url.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let post_id = if url_parts.len() == 1 { first.post_id.clone() } else { None };

    let mut creator_input = args.creator.clone();
    if creator_input.is_none() {
        let found: Vec<String> = url_parts
            .iter()
            .map(|u| parse_target_url(u))
            .filter_map(|p| Some(format!("{}/{}", p.service?, p.creator_id?)))
            .collect();
        if !found.is_empty() {
            creator_input = Some(found.join(", "));
        }
    }
    let mut service = args.service.clone().or_else(|| if post_id.is_some() { first.service.clone() } else { None });
    let mut query = args.query.clone().or_else(|| first.query.clone());
    let mut tags_raw = job.tags.clone().or_else(|| args.tags.clone());

    if post_id.is_none() && ctx.interactive {
        if creator_input.is_none() {
            println!("\nCreators (name, service/id, or URL -- comma-separated for multiple)");
            let v = prompt::ask("   Creators [leave blank for global search]: ");
            creator_input = (!v.is_empty()).then_some(v);
        }
        if service.is_none() && creator_input.is_none() {
            let v = prompt::ask("   Service (e.g. patreon, onlyfans, fansly, fanbox) [all]: ");
            service = (!v.is_empty()).then_some(v);
        }
        if tags_raw.is_none() {
            tags_raw = Some(prompt::ask("   Tags (comma/space-separated, -tag to exclude) [all]: "));
        }
        if query.is_none() {
            let v = prompt::ask("   Search keywords [none]: ");
            query = (!v.is_empty()).then_some(v);
        }
    }

    let mut excluded = ctx.filters.excluded_tags.clone();
    let mut tags: Vec<String> = vec![];
    for t in TAG_SPLIT.split(tags_raw.as_deref().unwrap_or("")).map(str::trim).filter(|t| !t.is_empty()) {
        if t.len() > 1 && t.starts_with('-') {
            excluded.insert(t[1..].to_lowercase());
        } else {
            tags.push(t.to_string());
        }
    }
    let limit = prompt::limit(args, post_id.is_none() && ctx.interactive);
    let start = args.start_page.unwrap_or(1);

    let mut posts: Vec<(String, Value)> = vec![];
    if let (Some(pid), Some(svc), Some(ci)) = (&post_id, &service, &creator_input) {
        let (_, cid, display) = backend.resolve_creator(ci, Some(svc), ctx.interactive)?;
        println!("\nFetching post {pid}...");
        posts.push((display, backend.fetch_single_post(svc, &cid, pid)?));
    } else if let Some(ci) = &creator_input {
        for entry in ci.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if client.stopped() {
                break;
            }
            let (svc, cid, display) = backend.resolve_creator(entry, service.as_deref(), ctx.interactive)?;
            println!("\nFetching posts for {display} ({svc}/{cid})...");
            let list = backend.iter_posts(Some(&svc), Some(&cid), query.as_deref(), &tags, limit, start, ctx.archive, args.update)?;
            posts.extend(list.into_iter().map(|p| (display.clone(), p)));
        }
    } else {
        println!("\nFetching posts from global index...");
        let list = backend.iter_posts(None, None, query.as_deref(), &tags, limit, start, ctx.archive, args.update)?;
        for p in list {
            if let Some(s) = &service {
                if !field(&p, "service").unwrap_or_default().eq_ignore_ascii_case(s) {
                    continue;
                }
            }
            posts.push((field(&p, "user").unwrap_or_else(|| "unknown".into()), p));
        }
    }

    for (label, post) in &posts {
        let post_tags: HashSet<String> = match post.get("tags") {
            Some(Value::Array(a)) => a.iter().filter_map(|t| t.as_str().map(str::to_lowercase)).collect(),
            Some(Value::String(s)) => s.trim_matches(|c| c == '{' || c == '}').split(',').map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).collect(),
            _ => HashSet::new(),
        };
        if !excluded.is_empty() && !post_tags.is_disjoint(&excluded) {
            continue;
        }

        let svc = sanitize_filename(&field(post, "service").unwrap_or_else(|| "unknown".into()), 120, false);
        let creator_dir = sanitize_filename(label, 120, false);
        let pid = sanitize_filename(&field(post, "id").unwrap_or_else(|| "0".into()), 120, false);
        let post_key = format!("kemono:{}:{pid}", client.netloc);
        let target_dir = ctx.output_dir.join(&svc).join(&creator_dir);

        if ctx.save_metadata && !args.dry_run {
            let _ = std::fs::create_dir_all(&target_dir);
            write_if_missing(&target_dir.join(format!("{pid}_post.json")), &pretty(post));
            if post.get("content").and_then(Value::as_str).is_some_and(|c| !c.is_empty()) {
                write_if_missing(&target_dir.join(format!("{pid}_post.txt")), &Kemono::format_post_text(post));
            }
        }

        for (idx, item) in Kemono::extract_media(post).iter().enumerate() {
            let idx = idx + 1;
            let name = if item.name.is_empty() { format!("file_{idx}") } else { item.name.clone() };
            let filename = sanitize_filename(&name, 100, true);
            if !ctx.filters.ext_allowed(&ext_of(&filename)) {
                continue;
            }
            let file_key = if item.path.is_empty() { String::new() } else { format!("kemono:{}", item.path) };
            if !file_key.is_empty() && (plan.seen_keys.contains(&file_key) || ctx.archive.has_file(&file_key)) {
                plan.smart_skipped += 1;
                continue;
            }
            let dest = target_dir.join(format!("{pid}_{idx:02}_{filename}"));
            if plan.seen_dests.contains(&dest) {
                continue;
            }
            let urls = backend.build_candidate_urls(&item.path, Some(&item.name), item.server.as_deref());
            if urls.is_empty() {
                continue;
            }
            plan.seen_dests.insert(dest.clone());
            if !file_key.is_empty() {
                plan.seen_keys.insert(file_key.clone());
            }
            plan.tasks.push(Task { client: client.clone(), urls, dest, file_key, post_key: post_key.clone(), md5: None });
        }
    }
    Ok(())
}

pub fn plan_booru(ctx: &Ctx, client: &Arc<HttpClient>, engine: Engine, job: &Job, first: &TargetUrl, api_key: Option<String>, user_id: Option<String>, plan: &mut Plan) -> Result<()> {
    let args = ctx.args;
    let booru = Booru::new(client, engine, api_key, user_id, (!args.update).then_some(ctx.cache), args.prefetch, args.page_size);
    let mut tags_str = job.tags.clone().or_else(|| args.tags.clone()).unwrap_or_else(|| {
        first.tags.clone().or_else(|| first.query.clone()).unwrap_or_default()
    });
    if tags_str.is_empty() && ctx.interactive {
        println!("\nTags (space-separated, -tag to exclude)");
        tags_str = prompt::ask("   Tags [all]: ");
    }
    let mut excluded = ctx.filters.excluded_tags.clone();
    if !matches!(engine, Engine::Shimmie | Engine::Philomena) {
        let existing: HashSet<String> = tags_str.split_whitespace().map(String::from).collect();
        let mut ex: Vec<&String> = excluded.iter().collect();
        ex.sort();
        for t in ex {
            if !existing.contains(&format!("-{t}")) {
                tags_str = format!("{tags_str} -{t}").trim().to_string();
            }
        }
    }
    tags_str = if engine == Engine::Philomena {
        MULTI_SPACE.replace_all(&tags_str, " ").trim().to_string()
    } else {
        TAG_SPLIT.replace_all(&tags_str, " ").trim().to_string()
    };
    for tok in tags_str.split_whitespace() {
        if tok.len() > 1 && tok.starts_with('-') {
            excluded.insert(tok[1..].to_lowercase());
        }
    }
    let limit = prompt::limit(args, ctx.interactive);

    println!("\nFetching posts from {} ({})...", client.netloc, engine.name());
    let posts = booru.fetch_posts(&tags_str, limit, args.start_page.unwrap_or(1), ctx.archive, args.update)?;

    let tag_folder = if tags_str.is_empty() { "all".to_string() } else { sanitize_filename(&tags_str.replace(' ', "_"), 60, false) };
    let target_dir = ctx.output_dir.join(sanitize_filename(&client.netloc, 120, false)).join(tag_folder);

    for post in &posts {
        if !excluded.is_empty() && !Booru::post_tags(post).is_disjoint(&excluded) {
            continue;
        }
        if ctx.filters.min_score.is_some_and(|m| Booru::post_score(post) < m) {
            continue;
        }
        if ctx.filters.min_width.is_some() || ctx.filters.min_height.is_some() {
            if let Some((w, h)) = Booru::post_dimensions(post) {
                if ctx.filters.min_width.is_some_and(|m| w < m) || ctx.filters.min_height.is_some_and(|m| h < m) {
                    continue;
                }
            }
        }
        let Some(file) = booru.extract_full_url_and_name(post) else { continue };
        let filename = sanitize_filename(&file.filename, 110, true);
        let ext = ext_of(&filename);
        if ext != "bin" && !ctx.filters.ext_allowed(&ext) {
            continue;
        }
        if plan.seen_keys.contains(&file.file_key) || ctx.archive.has_file(&file.file_key) {
            plan.smart_skipped += 1;
            continue;
        }
        let dest = target_dir.join(&filename);
        if plan.seen_dests.contains(&dest) {
            continue;
        }
        let pid = sanitize_filename(&field(post, "id").unwrap_or_else(|| "0".into()), 120, false);
        let post_key = format!("{}:{}:{pid}", engine.name(), client.netloc);
        if ctx.save_metadata && !args.dry_run {
            let _ = std::fs::create_dir_all(&target_dir);
            write_if_missing(&target_dir.join(format!("{pid}_post.json")), &pretty(post));
        }
        plan.seen_dests.insert(dest.clone());
        plan.seen_keys.insert(file.file_key.clone());
        plan.tasks.push(Task {
            client: client.clone(),
            urls: vec![file.url],
            dest,
            file_key: file.file_key,
            post_key,
            md5: if args.verify { file.md5 } else { None },
        });
    }
    Ok(())
}

/// Parse a batch file: `URL` or `URL | tags` per line; blank lines and `#` comments ignored.
pub fn parse_batch_file(path: &Path) -> Result<Vec<Job>> {
    let text = std::fs::read_to_string(path)?;
    let mut jobs = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('|') {
            Some((u, t)) => jobs.push(Job { url: u.trim().to_string(), tags: Some(t.trim().to_string()) }),
            None => jobs.push(Job { url: line.to_string(), tags: None }),
        }
    }
    Ok(jobs)
}
