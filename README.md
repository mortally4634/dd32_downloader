# dd32_downloader

Booru, and in general downloader written in originally Python, then in Rust.

Archives full-quality files from Kemono/Coomer/Pawchive and booru-style imageboards
(Danbooru, Gelbooru/rule34.xxx, e621, Moebooru, Sankaku, Shimmie/Paheal, Philomena/Derpibooru,
Szurubooru, Nuuru).

## Build

```
cargo build --release      # -> target/release/dd32_downloader.exe
cargo test
```

The Windows build uses the GNU toolchain (MSYS2 `gcc` on `PATH`). The original Python
implementation is kept as `dd32_downloader.py` for reference.

## Use

```
dd32_downloader                                   # interactive
dd32_downloader --url https://coomer.st/ --creator onlyfans/name --only videos --update
dd32_downloader --url https://rule34.xxx/ --tags animated --user-id ID --api-key KEY
dd32_downloader --batch-file jobs.txt --non-interactive --verify
dd32_downloader --retry-failed -o ./downloads
dd32_downloader --help
```

`jobs.txt`: one `URL` or `URL | tags` per line; `#` starts a comment.

## Speed and caching

- `--prefetch N` fetches N result pages at once; `--page-size N` asks for more posts per page.
  Request starts are still spaced by `--delay`, which adapts upward automatically on HTTP 429.
- API pages, the Kemono creator index and engine detection are cached in
  `<output>/.dd32_cache/` (`--cache-ttl`, `--no-cache`, `--clear-cache`). Re-running after a
  crash replays cached pages without touching the network. `--update` always fetches fresh pages.
- Downloaded files are tracked in `<output>/.dd32_archive.sqlite`, so repeat runs skip them.

## Secrets

Saved API keys and cookie paths live in `credentials/credentials.json` next to the executable.
`credentials/`, `downloads/` and build output are git-ignored; never commit them.
