//! Interactive prompts (only used when stdin is a terminal and --non-interactive is off).

use crate::cli::Args;
use crate::creds::{self, SiteCreds, mask_secret, resolve_cookies_path};
use crate::util::DEFAULT_SITE;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub const DEFAULT_WORKERS: usize = 3;

const BANNER: &str = r#"
     _     _ _____ ____          _                     _                 _
  __| | __| |___ /|___ \        | | _____      ___ __ | | ___   __ _  __| | ___ _ __
 / _` |/ _` | |_ \  __) |     __| |/ _ \ \ /\ / / '_ \| |/ _ \ / _` |/ _` |/ _ \ '__|
| (_| | (_| |___) |/ __/     / _` | (_) \ V  V /| | | | | (_) | (_| | (_| |  __/ |
 \__,_|\__,_|____/|_____|____\__,_|\___/ \_/\_/ |_| |_|_|\___/ \__,_|\__,_|\___|_|
                       |_____|
"#;

pub fn print_banner() {
    println!("{}", BANNER.trim_matches('\n'));
    println!(
        "dd32_downloader (Rust) -- full-quality archiver & booru downloader\n\
         supports: kemono, coomer, pawchive, danbooru, gelbooru, rule34, paheal, e621, moebooru, \
         sankaku, derpibooru, szurubooru, nuuru (soybooru)\n"
    );
}

/// Print a prompt and read one trimmed line (empty on EOF).
pub fn ask(msg: &str) -> String {
    print!("{msg}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(_) => line.trim().to_string(),
        Err(_) => String::new(),
    }
}

pub struct Settings {
    pub output_dir: PathBuf,
    pub workers: usize,
    pub save_metadata: bool,
}

/// Prompt for URL when none was supplied. Returns the raw (possibly comma-separated) URL text.
pub fn ask_url() -> String {
    println!("1. Site or Target URL (site root, creator URL(s), or booru search URL)");
    let v = ask(&format!("   URL [{DEFAULT_SITE}]: "));
    if v.is_empty() { DEFAULT_SITE.to_string() } else { v }
}

pub fn global_settings(args: &Args, interactive: bool) -> Settings {
    let output_dir = if let Some(o) = &args.output {
        o.clone()
    } else if interactive {
        println!("\nOutput Folder");
        let v = ask("   Output directory [./downloads]: ");
        if v.is_empty() { "./downloads".into() } else { v }
    } else {
        "./downloads".into()
    };

    let workers = if let Some(w) = args.workers {
        w.max(1)
    } else if interactive {
        println!("\nConcurrency (1-3 is safest against rate limits)");
        loop {
            let raw = ask(&format!("   Download workers [{DEFAULT_WORKERS}]: "));
            if raw.is_empty() {
                break DEFAULT_WORKERS;
            }
            match raw.parse::<usize>() {
                Ok(n) if n >= 1 => break n,
                Ok(_) => println!("   Please enter a positive integer (1 or greater)."),
                Err(_) => println!("   Please enter a valid integer."),
            }
        }
    } else {
        DEFAULT_WORKERS
    };

    let mut save_metadata = args.save_metadata;
    if !save_metadata && interactive {
        let raw = ask("\nSave post metadata JSON/text? (y/N): ").to_lowercase();
        save_metadata = raw == "y" || raw == "yes";
    }
    Settings { output_dir: PathBuf::from(output_dir), workers, save_metadata }
}

/// Resolve (and, interactively, ask for) credentials for one site, then persist them.
pub fn site_credentials(args: &Args, site_key: &str, interactive: bool) -> SiteCreds {
    let saved = creds::load_site(site_key);
    let mut api_key = args.api_key.clone().or(saved.api_key.clone());
    let mut user_id = args.user_id.clone().or(saved.user_id.clone());

    if interactive {
        if args.api_key.is_none() {
            println!("\nAPI Credentials for {site_key} (optional; type 'clear' to remove saved credentials)");
            let hint = api_key.as_deref().map(|k| format!("saved: {}", mask_secret(k))).unwrap_or("none".into());
            let v = ask(&format!("   API Key [{hint}]: "));
            if v.eq_ignore_ascii_case("clear") {
                api_key = None;
                user_id = None;
            } else if !v.is_empty() {
                api_key = Some(v);
            }
        }
        if api_key.is_some() && args.user_id.is_none() {
            let hint = user_id.as_deref().map(|u| format!("saved: {u}")).unwrap_or("none".into());
            let v = ask(&format!("   User ID / Login [{hint}]: "));
            if v.eq_ignore_ascii_case("clear") {
                user_id = None;
            } else if !v.is_empty() {
                user_id = Some(v);
            }
        }
    }

    let mut cookies_path = if args.cookies.is_some() {
        resolve_cookies_path(args.cookies.as_deref())
    } else {
        resolve_cookies_path(saved.cookies_path.as_deref())
    };
    if let Some(c) = &args.cookies {
        if cookies_path.is_none() {
            eprintln!("Warning: Could not find cookies.txt at '{c}'.");
        }
    } else if interactive {
        println!("\nCookies (optional path to cookies.txt or folder containing cookies.txt; type 'clear' to remove)");
        loop {
            let hint = cookies_path.as_ref().map(|p| format!("saved: {}", p.display())).unwrap_or("none".into());
            let raw = ask(&format!("   Cookies path [{hint}]: "));
            if raw.is_empty() {
                break;
            }
            if raw.eq_ignore_ascii_case("clear") {
                cookies_path = None;
                break;
            }
            if let Some(p) = resolve_cookies_path(Some(&raw)) {
                cookies_path = Some(p);
                break;
            }
            println!("   Could not find cookies.txt at that path or folder. Try again or press Enter to skip.");
        }
    }

    let out = SiteCreds {
        api_key,
        user_id,
        cookies_path: cookies_path.map(|p| p.to_string_lossy().into_owned()),
    };
    // Only persist in interactive runs or when the user passed something explicitly.
    if interactive || args.api_key.is_some() || args.user_id.is_some() || args.cookies.is_some() {
        creds::save_site(site_key, &out);
    }
    out
}

/// "Max posts to check" prompt, honouring --limit.
pub fn limit(args: &Args, allow_prompt: bool) -> Option<usize> {
    if args.limit.is_some() {
        return args.limit;
    }
    if !allow_prompt {
        return None;
    }
    loop {
        let raw = ask("   Max posts to check [all]: ");
        if raw.is_empty() {
            return None;
        }
        match raw.parse::<usize>() {
            Ok(n) if n >= 1 => return Some(n),
            Ok(_) => println!("   Please enter a positive integer (1 or greater)."),
            Err(_) => println!("   Please enter a valid integer."),
        }
    }
}
