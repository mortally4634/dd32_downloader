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
