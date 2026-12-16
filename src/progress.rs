//! Thread-safe progress bar with live throughput and per-file log lines.

use crate::util::format_size;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Shared {
    total_bytes: AtomicU64,
    samples: Mutex<VecDeque<(Instant, u64)>>,
    start: Instant,
}

impl Shared {
    fn speed(&self) -> u64 {
        let now = Instant::now();
        let mut s = self.samples.lock().unwrap();
        while s.front().is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(5)) {
            s.pop_front();
        }
        if s.len() >= 2 {
            let dt = now.duration_since(s.front().unwrap().0).as_secs_f64().max(0.1);
            (s.iter().map(|(_, b)| *b).sum::<u64>() as f64 / dt) as u64
        } else {
            let el = self.start.elapsed().as_secs_f64().max(0.001);
            (self.total_bytes.load(Ordering::Relaxed) as f64 / el) as u64
        }
    }
}

pub struct Progress {
    bar: ProgressBar,
    shared: Arc<Shared>,
    tty: bool,
}

impl Progress {
    pub fn new(total_files: usize) -> Self {
        let tty = std::io::stderr().is_terminal();
        let bar = ProgressBar::with_draw_target(
            Some(total_files.max(1) as u64),
            if tty { ProgressDrawTarget::stderr_with_hz(8) } else { ProgressDrawTarget::hidden() },
        );
        let shared = Arc::new(Shared {
            total_bytes: AtomicU64::new(0),
            samples: Mutex::new(VecDeque::new()),
            start: Instant::now(),
        });
        let (s1, s2) = (shared.clone(), shared.clone());
        let style = ProgressStyle::with_template(
            "[{bar:24}] {percent:>3}%  {pos}/{len}  {total} @ {speed}/s  ETA {eta} | {msg}",
        )
        .unwrap()
        .progress_chars("#>-")
        .with_key("total", move |_: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{}", format_size(s1.total_bytes.load(Ordering::Relaxed)));
        })
        .with_key("speed", move |_: &ProgressState, w: &mut dyn std::fmt::Write| {
            let _ = write!(w, "{}", format_size(s2.speed()));
        });
        bar.set_style(style);
        bar.enable_steady_tick(Duration::from_millis(250));
        Self { bar, shared, tty }
    }

    pub fn set_current(&self, name: &str) {
        self.bar.set_message(name.to_string());
    }

    pub fn add_bytes(&self, n: u64) {
        self.shared.total_bytes.fetch_add(n, Ordering::Relaxed);
        self.shared.samples.lock().unwrap().push_back((Instant::now(), n));
    }

    /// Print a line above the bar (or plainly when not a terminal).
    pub fn log(&self, msg: &str) {
        if self.tty {
            self.bar.println(msg);
        } else {
            println!("{msg}");
        }
    }

    /// One file finished (any outcome).
    pub fn step(&self, msg: &str) {
        self.log(msg);
        self.bar.inc(1);
    }

    pub fn finish(&self) {
        self.bar.finish_and_clear();
    }
}

/// Format seconds as H:MM:SS / M:SS for the final summary.
pub fn fmt_duration(secs: f64) -> String {
    let s = secs as u64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    let mut out = String::new();
    if h > 0 {
        let _ = write!(out, "{h}h {m:02}m {sec:02}s");
    } else if m > 0 {
        let _ = write!(out, "{m}m {sec:02}s");
    } else {
        let _ = write!(out, "{secs:.1}s");
    }
    out
}
