//! Command-line interface definition.

use clap::{Parser, ValueEnum};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum EngineArg {
    Auto,
    Kemono,
    Danbooru,
    Gelbooru,
    E621,
    Moebooru,
    Sankaku,
    Shimmie,
    Philomena,
    Szurubooru,
    Nuuru,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum OnlyArg {
    Images,
    Videos,
    Archives,
}

#[derive(Parser, Debug)]
#[command(
    name = "dd32_downloader",
    version,
    about = "Smart full-quality downloader for Kemono/Coomer archives and major Booru imageboards.",
    after_help = "Examples:\n  \
dd32_downloader\n  \
dd32_downloader --url https://coomer.st/ --creator onlyfans/creator --only videos --update\n  \
dd32_downloader --url https://danbooru.donmai.us/ --tags \"1girl solo\" --min-score 20 --limit 100\n  \
dd32_downloader --url https://rule34.xxx/ --tags animated --exclude-tags ai_generated --user-id ID --api-key KEY\n  \
dd32_downloader --batch-file jobs.txt --non-interactive --verify\n  \
dd32_downloader --retry-failed -o ./downloads"
)]
pub struct Args {
    /// Site URL, creator URL, or booru URL (comma-separated for several Kemono creators)
    #[arg(long)]
    pub url: Option<String>,
    /// Force a site engine instead of auto-detecting it
    #[arg(long, value_enum, default_value = "auto")]
    pub engine: EngineArg,
    /// Kemono/Coomer creator name, ID, or service/id (comma-separated for multiple)
    #[arg(long)]
    pub creator: Option<String>,
    /// Kemono/Coomer service filter (patreon, onlyfans, fansly, fanbox...)
    #[arg(long)]
    pub service: Option<String>,
    /// Tag filter (comma-separated for Kemono; space-separated for Booru)
    #[arg(long, allow_hyphen_values = true)]
    pub tags: Option<String>,
    /// Blacklist tags (comma or space-separated)
    #[arg(long, allow_hyphen_values = true)]
    pub exclude_tags: Option<String>,
    /// Kemono/Coomer search keyword filter
    #[arg(long)]
    pub query: Option<String>,
    /// Download only a specific media type
    #[arg(long, value_enum)]
    pub only: Option<OnlyArg>,
    /// Only download these extensions (comma-separated, e.g. png,jpg,mp4)
    #[arg(long)]
    pub ext: Option<String>,
    /// Skip these extensions (comma-separated, e.g. zip,psd)
    #[arg(long)]
    pub exclude_ext: Option<String>,
    /// Skip files smaller than this (e.g. 100KB, 1MB)
    #[arg(long)]
    pub min_size: Option<String>,
    /// Skip files larger than this (e.g. 500MB, 2GB)
    #[arg(long)]
    pub max_size: Option<String>,
    /// Minimum score threshold for Booru posts
    #[arg(long, allow_negative_numbers = true)]
    pub min_score: Option<i64>,
    /// Minimum image width in pixels (Booru, when the site reports it)
    #[arg(long)]
    pub min_width: Option<u32>,
    /// Minimum image height in pixels (Booru, when the site reports it)
    #[arg(long)]
    pub min_height: Option<u32>,
    /// Output directory
    #[arg(short, long)]
    pub output: Option<String>,
    /// Maximum number of posts to fetch
    #[arg(long)]
    pub limit: Option<usize>,
    /// First results page to fetch (resume a long scan where it stopped)
    #[arg(long)]
    pub start_page: Option<u32>,
    /// Concurrent file downloads (default 3)
    #[arg(long)]
    pub workers: Option<usize>,
    /// Delay between requests in seconds (auto-adapts upward on HTTP 429)
    #[arg(long, default_value_t = 0.5)]
    pub delay: f64,
    /// Result pages to fetch concurrently while scanning (1 = sequential)
    #[arg(long, default_value_t = 4)]
    pub prefetch: usize,
    /// Override the number of posts requested per page (booru only; max 1000)
    #[arg(long)]
    pub page_size: Option<usize>,
    /// How long cached API pages stay valid, in seconds (0 disables the cache)
    #[arg(long, default_value_t = 3600)]
    pub cache_ttl: u64,
    /// Don't read or write the API response cache
    #[arg(long)]
    pub no_cache: bool,
    /// Delete the API response cache before running
    #[arg(long)]
    pub clear_cache: bool,
    /// Retries per request for transient errors
    #[arg(long, default_value_t = 4)]
    pub retries: u32,
    /// Timeout for API requests, in seconds
    #[arg(long, default_value_t = 30)]
    pub timeout: u64,
    /// Max seconds for a single file download (guards against stalled connections)
    #[arg(long, default_value_t = 1800)]
    pub download_timeout: u64,
    /// Custom User-Agent header
    #[arg(long)]
    pub user_agent: Option<String>,
    /// Optional session cookie value
    #[arg(long)]
    pub session_cookie: Option<String>,
    /// Path to cookies.txt or a directory containing it
    #[arg(long)]
    pub cookies: Option<String>,
    /// Booru API key
    #[arg(long)]
    pub api_key: Option<String>,
    /// Booru user ID / login
    #[arg(long)]
    pub user_id: Option<String>,
    /// HTTP/SOCKS proxy URL (e.g. http://127.0.0.1:7890)
    #[arg(long)]
    pub proxy: Option<String>,
    /// Save post JSON and extracted text/links
    #[arg(long)]
    pub save_metadata: bool,
    /// Incremental sync: stop scanning once archived posts are reached
    #[arg(long)]
    pub update: bool,
    /// Disable the SQLite archive deduplication database
    #[arg(long)]
    pub no_archive: bool,
    /// Retry items from <output>/failed_downloads.jsonl
    #[arg(long)]
    pub retry_failed: bool,
    /// Check MD5 of downloaded files against the site's hash (Booru) and retry on mismatch
    #[arg(long)]
    pub verify: bool,
    /// Fetch and filter posts, print what would be downloaded, then exit
    #[arg(long)]
    pub dry_run: bool,
    /// Read several jobs from a text file: one `URL` or `URL | tags` per line (# for comments)
    #[arg(long)]
    pub batch_file: Option<String>,
    /// Print archive statistics for the output directory and exit
    #[arg(long)]
    pub stats: bool,
    /// Skip all interactive prompts
    #[arg(long)]
    pub non_interactive: bool,
}
