//! Concurrent download pool with live progress, archive recording and failure logging.

use crate::archive::ArchiveDb;
use crate::http::{DlError, DlOptions, DlOutcome, DlStatus};
use crate::plan::Task;
use crate::progress::Progress;
use crate::util::format_size;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

#[derive(Default, Debug)]
pub struct Summary {
    pub downloaded: usize,
    pub skipped: usize,
    pub filtered: usize,
    pub failed: usize,
    pub bytes: u64,
    pub aborted: bool,
    pub failures: Vec<Value>,
}

pub struct RunOpts<'a> {
    pub workers: usize,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    pub archive: &'a ArchiveDb,
    pub stop: Arc<AtomicBool>,
}

pub fn run(tasks: &[Task], opts: &RunOpts) -> Summary {
    let total = tasks.len();
    let progress = Progress::new(total);
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel::<(usize, Result<DlOutcome, DlError>)>();
    let mut sum = Summary::default();
    let mut consecutive_timeouts = 0u32;
    let workers = opts.workers.clamp(1, total.max(1));

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let (next, progress) = (&next, &progress);
            scope.spawn(move || {
                loop {
                    if opts.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(task) = tasks.get(i) else { break };
                    let dl = DlOptions {
                        min_size: opts.min_size,
                        max_size: opts.max_size,
                        expected_md5: task.md5.as_deref(),
                        progress: Some(progress),
                    };
                    let res = task.client.download_file(&task.urls, &task.dest, &dl);
                    if tx.send((i, res)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);

        let mut done = 0usize;
        for (i, res) in rx {
            let task = &tasks[i];
            let folder = task.dest.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            match res {
                Ok(o) => {
                    done += 1;
                    consecutive_timeouts = 0;
                    let name = o.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    match o.status {
                        DlStatus::Downloaded => {
                            sum.downloaded += 1;
                            sum.bytes += o.size;
                            opts.archive.record_file(&task.file_key, &task.post_key, &o.dest, o.size);
                            let bps = (o.size as f64 / o.elapsed) as u64;
                            progress.step(&format!(
                                "+ [{done}/{total}] {name} ({folder} | {} @ {}/s)",
                                format_size(o.size),
                                format_size(bps)
                            ));
                        }
                        DlStatus::Skipped => {
                            sum.skipped += 1;
                            opts.archive.record_file(&task.file_key, &task.post_key, &o.dest, o.size);
                            progress.step(&format!("- [{done}/{total}] {name} (exists, {})", format_size(o.size)));
                        }
                        DlStatus::Filtered => {
                            sum.filtered += 1;
                            progress.step(&format!("~ [{done}/{total}] {name} (filtered: {})", format_size(o.size)));
                        }
                    }
                }
                Err(DlError::Cancelled) => {}
                Err(e) => {
                    done += 1;
                    sum.failed += 1;
                    let msg = e.to_string();
                    let name = task.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    sum.failures.push(json!({
                        "dest": task.dest.to_string_lossy(),
                        "urls": task.urls,
                        "file_key": task.file_key,
                        "post_key": task.post_key,
                        "error": msg,
                    }));
                    progress.step(&format!("! [{done}/{total}] {name} ({folder}): {msg}"));
                    let lower = msg.to_lowercase();
                    if lower.contains("timed out") || lower.contains("connect") {
                        consecutive_timeouts += 1;
                        if consecutive_timeouts >= 10 && sum.downloaded == 0 {
                            opts.stop.store(true, Ordering::Relaxed);
                            sum.aborted = true;
                            progress.log("\nAborting: 10 consecutive CDN connection timeouts. Try a VPN, pass --proxy, or use a mirror.");
                        }
                    } else {
                        consecutive_timeouts = 0;
                    }
                }
            }
        }
    });
    progress.finish();
    sum
}

/// Write failed_downloads.txt / .jsonl (or remove stale ones after a fully successful retry).
pub fn write_failures(output_dir: &Path, failures: &[Value], clean_if_empty: bool) {
    let txt = output_dir.join("failed_downloads.txt");
    let jsonl = output_dir.join("failed_downloads.jsonl");
    if failures.is_empty() {
        if clean_if_empty {
            let _ = std::fs::remove_file(&txt);
            let _ = std::fs::remove_file(&jsonl);
        }
        return;
    }
    let _ = std::fs::create_dir_all(output_dir);
    let lines_txt: Vec<String> = failures
        .iter()
        .map(|r| format!("{} | {}", r["dest"].as_str().unwrap_or(""), r["error"].as_str().unwrap_or("")))
        .collect();
    let lines_json: Vec<String> = failures.iter().map(|r| r.to_string()).collect();
    let _ = std::fs::write(&txt, lines_txt.join("\n") + "\n");
    let _ = std::fs::write(&jsonl, lines_json.join("\n") + "\n");
    println!("\nSaved {} failure(s) to {} (rerun with --retry-failed)", failures.len(), txt.display());
}
