//! dd32_downloader - full-quality archiver for Kemono/Coomer and major booru imageboards.

mod archive;
mod booru;
mod cache;
mod cli;
mod creds;
mod download;
mod engine;
mod http;
mod kemono;
mod pager;
mod plan;
mod progress;
mod prompt;
mod util;

use anyhow::{Context, Result, bail};
use archive::ArchiveDb;
use clap::Parser;
use cli::Args;
use engine::{Engine, detect_engine};
use http::{HttpClient, HttpConfig};
use plan::{Ctx, Filters, Job, Plan, Task};
use serde_json::Value;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use util::{DEFAULT_SITE, format_size, normalize_base_url, parse_size_arg, parse_target_url};

fn main() {
    if let Err(e) = run() {
        eprintln!("\nError: {e:#}");
        std::process::exit(1);
    }
}

fn netloc_of(base_url: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .map(|u| match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
        .to_lowercase()
}

fn make_client(args: &Args, base_url: &str, creds: &creds::SiteCreds, stop: &Arc<AtomicBool>) -> Result<Arc<HttpClient>> {
    let mut ua = args.user_agent.clone();
    if ua.is_none() && ["e621", "e926", "e6ai"].iter().any(|k| base_url.to_lowercase().contains(k)) {
        ua = Some("dd32_downloader/2.0 (personal archive client)".into());
    }
    let cookies_path = creds::resolve_cookies_path(creds.cookies_path.as_deref());
    let cookies = creds::load_cookies_txt(cookies_path.as_deref());
    if !cookies.is_empty() {
        println!("Loaded {} cookie(s) from {}", cookies.len(), cookies_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    }
    let cfg = HttpConfig {
        delay: args.delay,
        session_cookie: args.session_cookie.clone(),
        user_agent: ua,
        proxy: args.proxy.clone(),
        cookies,
        retries: args.retries,
        timeout_secs: args.timeout,
        download_timeout_secs: args.download_timeout,
    };
    Ok(Arc::new(HttpClient::new(base_url, &cfg, stop.clone())?))
}

fn run() -> Result<()> {
    let args = Args::parse();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || {
            if stop.swap(true, Ordering::SeqCst) {
                eprintln!("\nForce quit.");
                std::process::exit(130);
            }
            eprintln!("\nInterrupted - finishing up (press Ctrl-C again to force quit)...");
        })
        .context("failed to install Ctrl-C handler")?;
    }

    let min_size = parse_size_arg(args.min_size.as_deref())?;
    let max_size = parse_size_arg(args.max_size.as_deref())?;
    if let (Some(a), Some(b)) = (min_size, max_size) {
        if a > b {
            bail!("--min-size is larger than --max-size");
        }
    }

    let interactive = !args.non_interactive && args.batch_file.is_none() && std::io::stdin().is_terminal();
    if interactive {
        prompt::print_banner();
    }

    // ---- stats mode -------------------------------------------------------------------
    if args.stats {
        let out = PathBuf::from(args.output.clone().unwrap_or_else(|| "./downloads".into()));
        let db = out.join(".dd32_archive.sqlite");
        if !db.exists() {
            println!("No archive database at {}.", db.display());
            return Ok(());
        }
        let archive = ArchiveDb::open(&db, true)?;
        let (files, bytes) = archive.count();
        println!("Archive {}: {files} file(s), {}", db.display(), format_size(bytes));
        return Ok(());
    }

    // ---- retry-failed mode ------------------------------------------------------------
    if args.retry_failed {
        let output_dir = PathBuf::from(args.output.clone().unwrap_or_else(|| "./downloads".into()));
        let workers = args.workers.unwrap_or(prompt::DEFAULT_WORKERS).max(1);
        let archive = ArchiveDb::open(&output_dir.join(".dd32_archive.sqlite"), !args.no_archive)?;
        let fail_jsonl = output_dir.join("failed_downloads.jsonl");
        if !fail_jsonl.exists() {
            println!("No failed_downloads.jsonl found in {}.", output_dir.display());
            return Ok(());
        }
        let base = normalize_base_url(args.url.as_deref().unwrap_or(DEFAULT_SITE));
        let site_creds = prompt::site_credentials(&args, &netloc_of(&base), false);
        let client = make_client(&args, &base, &site_creds, &stop)?;
        let mut tasks = vec![];
        for line in std::fs::read_to_string(&fail_jsonl)?.lines().filter(|l| !l.trim().is_empty()) {
            let rec: Value = serde_json::from_str(line).context("corrupt line in failed_downloads.jsonl")?;
            let s = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let urls: Vec<String> = rec.get("urls").and_then(Value::as_array).map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect()).unwrap_or_default();
            tasks.push(Task { client: client.clone(), urls, dest: PathBuf::from(s("dest")), file_key: s("file_key"), post_key: s("post_key"), md5: None });
        }
        return finish(&args, &output_dir, workers, tasks, 0, min_size, max_size, &archive, &stop, true);
    }

    // ---- normal mode ------------------------------------------------------------------
    let jobs: Vec<Job> = if let Some(bf) = &args.batch_file {
        plan::parse_batch_file(std::path::Path::new(bf)).with_context(|| format!("cannot read batch file {bf}"))?
    } else {
        let url = match &args.url {
            Some(u) => u.clone(),
            None if interactive => prompt::ask_url(),
            None => DEFAULT_SITE.to_string(),
        };
        vec![Job { url, tags: None }]
    };
    if jobs.is_empty() {
        bail!("batch file contains no jobs");
    }

    let settings = prompt::global_settings(&args, interactive);
    let archive = ArchiveDb::open(&settings.output_dir.join(".dd32_archive.sqlite"), !args.no_archive)?;
    let cache_dir = settings.output_dir.join(".dd32_cache");
    if args.clear_cache {
        println!("Cleared {} cached entr(ies).", cache::Cache::clear(&cache_dir));
    }
    let cache = cache::Cache::new(&cache_dir, args.cache_ttl, !args.no_cache);
    let filters = Filters::from_args(&args);
    let ctx = Ctx {
        args: &args,
        filters: &filters,
        archive: &archive,
        cache: &cache,
        output_dir: &settings.output_dir,
        save_metadata: settings.save_metadata,
        interactive,
    };

    let mut plan = Plan::default();
    let batch = jobs.len() > 1 || args.batch_file.is_some();
    for (n, job) in jobs.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if batch {
            println!("\n=== Job {}/{}: {} ===", n + 1, jobs.len(), job.url);
        }
        let result = plan_job(&ctx, job, n == 0, &stop, &mut plan);
        match result {
            Ok(()) => {}
            Err(e) if batch => eprintln!("Job failed: {e:#}"),
            Err(e) => return Err(e),
        }
    }

    finish(&args, &settings.output_dir, settings.workers, plan.tasks, plan.smart_skipped, min_size, max_size, &archive, &stop, false)
}

fn plan_job(ctx: &Ctx, job: &Job, first_job: bool, stop: &Arc<AtomicBool>, plan: &mut Plan) -> Result<()> {
    let args = ctx.args;
    let first_url = job.url.split(',').map(str::trim).find(|s| !s.is_empty()).unwrap_or(DEFAULT_SITE);
    let parsed = parse_target_url(first_url);
    let base_url = parsed.base_url.clone();
    let site_key = netloc_of(&base_url);

    let site_creds = prompt::site_credentials(args, &site_key, ctx.interactive && first_job);
    let client = make_client(args, &base_url, &site_creds, stop)?;

    let engine = match Engine::from_arg(args.engine) {
        Some(e) => e,
        None => {
            // Probing a site's API costs several requests; remember the answer for a week.
            let key = format!("engine:{}", client.netloc);
            let cached = ctx.cache.get_ttl(&key, 7 * 86_400).and_then(|v| v.as_str().and_then(Engine::from_name));
            match cached {
                Some(e) if parsed.service.is_none() => e,
                _ => {
                    let e = detect_engine(&client.netloc, &parsed, &client);
                    ctx.cache.put(&key, &serde_json::json!(e.name()));
                    e
                }
            }
        }
    };
    println!("\nDetected engine: {} ({})", engine.name(), client.netloc);

    if engine == Engine::Kemono {
        plan::plan_kemono(ctx, &client, job, &parsed, plan)
    } else {
        plan::plan_booru(ctx, &client, engine, job, &parsed, site_creds.api_key.clone(), site_creds.user_id.clone(), plan)
    }
}

#[allow(clippy::too_many_arguments)]
fn finish(
    args: &Args,
    output_dir: &std::path::Path,
    workers: usize,
    tasks: Vec<Task>,
    smart_skipped: usize,
    min_size: Option<u64>,
    max_size: Option<u64>,
    archive: &ArchiveDb,
    stop: &Arc<AtomicBool>,
    is_retry: bool,
) -> Result<()> {
    if smart_skipped > 0 {
        println!("Smart archive skipped {smart_skipped} already-archived/duplicate file(s).");
    }
    if tasks.is_empty() {
        println!("Nothing new to download.");
        return Ok(());
    }

    if args.dry_run {
        println!("\nDry run: {} file(s) would be downloaded:", tasks.len());
        for t in &tasks {
            println!("  {}  <-  {}", t.dest.display(), t.urls.first().map(String::as_str).unwrap_or("?"));
        }
        return Ok(());
    }

    println!("\nDownloading {} file(s) using {workers} worker(s)...", tasks.len());
    let start = std::time::Instant::now();
    let sum = download::run(
        &tasks,
        &download::RunOpts { workers, min_size, max_size, archive, stop: stop.clone() },
    );

    download::write_failures(output_dir, &sum.failures, is_retry);
    println!(
        "\nDone in {}! Downloaded: {} ({}), Skipped: {}, Filtered: {}, Failed: {}.",
        progress::fmt_duration(start.elapsed().as_secs_f64()),
        sum.downloaded,
        format_size(sum.bytes),
        sum.skipped + smart_skipped,
        sum.filtered,
        sum.failed
    );
    if stop.load(Ordering::Relaxed) && !sum.aborted {
        eprintln!("Interrupted by user.");
        std::process::exit(130);
    }
    if sum.aborted {
        std::process::exit(2);
    }
    Ok(())
}
