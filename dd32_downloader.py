#!/usr/bin/env python3

from __future__ import annotations

import argparse
import base64
import html
import importlib.util
import json
import mimetypes
import os
import re
from collections import deque
import shutil
import sqlite3
import subprocess
import sys
import threading
import time
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import closing
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, quote, unquote, urlencode, urlparse

for _stream in (sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass


def ensure_dependencies() -> None:
    required = ["requests"]
    optional = ["curl_cffi"]

    for pkg in required:
        if importlib.util.find_spec(pkg) is None:
            print(f"Installing required package '{pkg}'...")
            subprocess.check_call([sys.executable, "-m", "pip", "install", pkg])

    for pkg in optional:
        if importlib.util.find_spec(pkg) is None:
            print(f"Installing recommended package '{pkg}'...")
            try:
                subprocess.check_call([sys.executable, "-m", "pip", "install", pkg])
            except subprocess.CalledProcessError:
                print(
                    f"Warning: Could not install optional package '{pkg}'. Continuing with 'requests'.",
                    file=sys.stderr,
                )


ensure_dependencies()


try:
    from curl_cffi import requests as cffi_requests
    from curl_cffi.curl import CurlOpt
    HAS_CURL_CFFI = True
except ImportError:
    cffi_requests = None
    CurlOpt = None
    HAS_CURL_CFFI = False

import requests


DEFAULT_SITE = "https://kemono.cr"
DEFAULT_WORKERS = 3
DEFAULT_USER_AGENT = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) "
    "AppleWebKit/537.36 (KHTML, like Gecko) "
    "Chrome/131.0.0.0 Safari/537.36"
)
KEMONO_PAGE_SIZE = 50
BOORU_PAGE_SIZE = 100
DEFAULT_TIMEOUT = 30
MAX_RETRIES = 4

MEDIA_PRESETS: dict[str, set[str]] = {
    "images": {"jpg", "jpeg", "png", "webp", "gif", "bmp", "avif", "tiff"},
    "videos": {"mp4", "webm", "mov", "mkv", "m4v", "avi", "flv", "wmv"},
    "archives": {"zip", "rar", "7z", "tar", "gz", "psd", "clip", "blend"},
}

_WIN_RESERVED = {
    "CON", "PRN", "AUX", "NUL",
    *(f"COM{i}" for i in range(1, 10)),
    *(f"LPT{i}" for i in range(1, 10)),
}

ASCII_BANNER = r"""
     _     _ _____ ____          _                     _                 _
  __| | __| |___ /|___ \        | | _____      ___ __ | | ___   __ _  __| | ___ _ __
 / _` |/ _` | |_ \  __) |     __| |/ _ \ \ /\ / / '_ \| |/ _ \ / _` |/ _` |/ _ \ '__|
| (_| | (_| |___) |/ __/     / _` | (_) \ V  V /| | | | | (_) | (_| | (_| |  __/ |
 \__,_|\__,_|____/|_____|____\__,_|\___/ \_/\_/ |_| |_|_|\___/ \__,_|\__,_|\___|_|
                       |_____|
"""


def sanitize_filename(name: str, max_len: int = 120, preserve_ext: bool = False) -> str:
    cleaned = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", name).strip().strip(".")
    cleaned = re.sub(r"\s+", " ", cleaned).rstrip(" .")
    if not cleaned:
        cleaned = "untitled"
    if preserve_ext and len(cleaned) > max_len:
        stem = Path(cleaned).stem
        ext = Path(cleaned).suffix
        if ext and len(ext) < max_len:
            cleaned = f"{stem[:max_len - len(ext)].rstrip(' .')}{ext}"
        else:
            cleaned = cleaned[:max_len].rstrip(" .")
    else:
        cleaned = cleaned[:max_len].rstrip(" .")
    if Path(cleaned).stem.upper() in _WIN_RESERVED:
        cleaned = f"_{cleaned}"
    return cleaned or "untitled"


def sniff_extension(file_path: Path) -> str | None:
    try:
        with open(file_path, "rb") as f:
            head = f.read(64)
    except OSError:
        return None
    if len(head) < 4:
        return None
    if head.startswith(b"\xff\xd8\xff"):
        return ".jpg"
    if head.startswith(b"\x89PNG\r\n\x1a\n"):
        return ".png"
    if head.startswith((b"GIF87a", b"GIF89a")):
        return ".gif"
    if head.startswith(b"RIFF") and len(head) >= 12 and head[8:12] == b"WEBP":
        return ".webp"
    if head.startswith(b"BM"):
        return ".bmp"
    if head.startswith(b"\x1a\x45\xdf\xa3"):
        return ".webm"
    if len(head) >= 12 and head[4:8] == b"ftyp":
        brand = head[8:12]
        if brand in (b"avif", b"avis"):
            return ".avif"
        if brand == b"qt  ":
            return ".mov"
        return ".mp4"
    if head.startswith(b"OggS"):
        return ".ogg"
    if head.startswith(b"%PDF-"):
        return ".pdf"
    if head.startswith(b"PK\x03\x04"):
        return ".zip"
    if head.startswith(b"7z\xbc\xaf\x27\x1c"):
        return ".7z"
    if head.startswith(b"Rar!"):
        return ".rar"
    if head.startswith(b"8BPS"):
        return ".psd"
    stripped = head.lstrip()
    if stripped.startswith((b"<svg", b"<?xml")) and b"<svg" in head.lower():
        return ".svg"
    return None


def format_size(num_bytes: int) -> str:
    size = float(num_bytes)
    for unit in ("B", "KB", "MB", "GB"):
        if size < 1024.0 or unit == "GB":
            return f"{size:.1f} {unit}" if unit != "B" else f"{int(size)} B"
        size /= 1024.0
    return f"{num_bytes} B"


def parse_size_arg(raw: str | None) -> int | None:
    if not raw:
        return None
    m = re.match(r"^\s*(\d+(?:\.\d+)?)\s*(b|kb|mb|gb|tb)?\s*$", raw, re.IGNORECASE)
    if not m:
        raise ValueError(f"Invalid size format: '{raw}' (use e.g. 500KB, 25MB, 2GB)")
    val = float(m.group(1))
    unit = (m.group(2) or "b").lower()
    mult = {"b": 1, "kb": 1024, "mb": 1024 ** 2, "gb": 1024 ** 3, "tb": 1024 ** 4}[unit]
    return int(val * mult)


def normalize_base_url(raw_url: str) -> str:
    raw_url = raw_url.strip()
    if not raw_url:
        return DEFAULT_SITE
    if not re.match(r"^https?://", raw_url, re.IGNORECASE):
        raw_url = "https://" + raw_url
    parsed = urlparse(raw_url)
    return f"{parsed.scheme}://{parsed.netloc}"


def parse_target_url(raw_url: str) -> dict[str, str | None]:
    raw_url = raw_url.strip()
    if not raw_url:
        return {
            "base_url": DEFAULT_SITE,
            "service": None,
            "creator_id": None,
            "post_id": None,
            "query": None,
            "tags": None,
        }
    if not re.match(r"^https?://", raw_url, re.IGNORECASE):
        raw_url = "https://" + raw_url

    parsed = urlparse(raw_url)
    base_url = f"{parsed.scheme}://{parsed.netloc}"
    path = parsed.path.strip("/")

    service = None
    creator_id = None
    post_id = None

    m_post = re.match(r"^([^/]+)/user/([^/]+)/post/([^/]+)$", path)
    m_user = re.match(r"^([^/]+)/user/([^/]+)(?:/posts)?$", path)
    if m_post:
        service, creator_id, post_id = m_post.groups()
    elif m_user:
        service, creator_id = m_user.groups()

    qs = parse_qs(parsed.query)
    query = qs["q"][0] if "q" in qs and qs["q"] else None
    tags = qs["tags"][0] if "tags" in qs and qs["tags"] else None

    if not tags and path.startswith("post/list/"):
        parts = path.split("/")
        if len(parts) >= 3:
            tags = unquote(parts[2])

    return {
        "base_url": base_url,
        "service": service,
        "creator_id": creator_id,
        "post_id": post_id,
        "query": query,
        "tags": tags,
    }


class ArchiveDB:

    def __init__(self, db_path: Path, enabled: bool = True):
        self.enabled = enabled
        self.db_path = db_path
        self._lock = threading.Lock()
        self._conn: sqlite3.Connection | None = None
        if self.enabled:
            db_path.parent.mkdir(parents=True, exist_ok=True)
            self._conn = sqlite3.connect(str(db_path), check_same_thread=False)
            self._conn.execute(
                """
                CREATE TABLE IF NOT EXISTS archived_files (
                    file_key TEXT PRIMARY KEY,
                    post_key TEXT,
                    dest_path TEXT,
                    size_bytes INTEGER,
                    downloaded_at INTEGER
                )
                """
            )
            self._conn.execute("CREATE INDEX IF NOT EXISTS idx_post_key ON archived_files(post_key)")
            self._conn.commit()

    def has_file(self, file_key: str) -> bool:
        if not self.enabled or self._conn is None or not file_key:
            return False
        with self._lock:
            row = self._conn.execute(
                "SELECT 1 FROM archived_files WHERE file_key = ? LIMIT 1",
                (file_key,),
            ).fetchone()
            return row is not None

    def has_post(self, post_key: str) -> bool:
        if not self.enabled or self._conn is None or not post_key:
            return False
        with self._lock:
            row = self._conn.execute(
                "SELECT 1 FROM archived_files WHERE post_key = ? LIMIT 1",
                (post_key,),
            ).fetchone()
            return row is not None

    def record_file(self, file_key: str, post_key: str, dest_path: Path, size_bytes: int) -> None:
        if not self.enabled or self._conn is None or not file_key:
            return
        with self._lock:
            self._conn.execute(
                """
                INSERT OR REPLACE INTO archived_files (file_key, post_key, dest_path, size_bytes, downloaded_at)
                VALUES (?, ?, ?, ?, ?)
                """,
                (file_key, post_key, str(dest_path), size_bytes, int(time.time())),
            )
            self._conn.commit()

    def close(self) -> None:
        if self._conn is not None:
            self._conn.close()
            self._conn = None


def detect_engine(netloc: str, url_info: dict[str, str | None], client: HttpClient) -> str:
    host = netloc.lower()
    if url_info.get("service") and url_info.get("creator_id"):
        return "kemono"
    if any(k in host for k in ("kemono.", "coomer.", "pawchive.")):
        return "kemono"
    if any(k in host for k in ("donmai.us", "aibooru.")):
        return "danbooru"
    if any(k in host for k in ("e621.", "e926.", "e6ai.")):
        return "e621"
    if any(k in host for k in ("gelbooru.", "rule34.xxx", "safebooru.org", "xbooru.", "realbooru.", "tbib.org", "hypnohub.", "mspabooru.", "booru.org")):
        return "gelbooru"
    if any(k in host for k in ("paheal.net", "rule34hentai.")):
        return "shimmie"
    if any(k in host for k in ("sankakucomplex.", "sankaku.app")):
        return "sankaku"
    if any(k in host for k in ("yande.re", "konachan.", "lolibooru.", "sakugabooru.")):
        return "moebooru"
    if any(k in host for k in ("derpibooru.", "ponybooru.", "twibooru.", "manebooru.", "furbooru.", "ponerpics.", "tantabus.")):
        return "philomena"
    if "soybooru." in host:
        return "nuuru"
    if any(k in host for k in ("bcbnsfw.", "snootbooru.")):
        return "szurubooru"

    probes = [
        ("kemono", f"{client.base_url}/api/v1/posts", {"o": 0}),
        ("danbooru", f"{client.base_url}/posts.json", {"limit": 1}),
        ("szurubooru", f"{client.base_url}/api/posts/", {"limit": 1, "offset": 0}),
        ("gelbooru", f"{client.base_url}/index.php", {"page": "dapi", "s": "post", "q": "index", "json": 1, "limit": 1}),
        ("moebooru", f"{client.base_url}/post.json", {"limit": 1}),
        ("philomena", f"{client.base_url}/api/v1/json/search/images", {"q": "*", "per_page": 1}),
    ]
    for engine, url, params in probes:
        try:
            data = client.request_json(url, params=params, quiet=True)
            if engine == "danbooru" and isinstance(data, dict) and "posts" in data:
                return "e621"
            if engine == "danbooru" and isinstance(data, list):
                return "danbooru"
            if engine == "szurubooru" and isinstance(data, dict) and ("results" in data or "posts" in data):
                return "szurubooru"
            if engine == "kemono" and (isinstance(data, list) or (isinstance(data, dict) and "posts" in data)):
                return "kemono"
            if engine == "gelbooru" and (isinstance(data, list) or (isinstance(data, dict) and "post" in data)):
                return "gelbooru"
            if engine == "moebooru" and isinstance(data, list):
                return "moebooru"
            if engine == "philomena" and isinstance(data, dict) and "images" in data:
                return "philomena"
        except Exception:
            continue

    try:
        rss_text = client.request_text(f"{client.base_url}/rss/images/1", quiet=True)
        if "<rss" in rss_text and "<channel>" in rss_text:
            return "shimmie"
    except Exception:
        pass

    try:
        nuuru_html = client.request_text(f"{client.base_url}/booru", quiet=True)
        if "/post/view/" in nuuru_html or "/api/booru/posts" in nuuru_html:
            return "nuuru"
    except Exception:
        pass

    return "kemono"


def resolve_cookies_path(raw_path: str | None) -> Path | None:
    if not raw_path:
        return None
    cleaned = raw_path.strip().strip('"').strip("'")
    if not cleaned:
        return None
    p = Path(cleaned)
    if p.is_dir():
        candidate = p / "cookies.txt"
        return candidate if candidate.is_file() else None
    return p if p.is_file() else None


def load_cookies_txt(cookies_path: Path | None) -> list[tuple[str, str, str, str]]:
    if not cookies_path or not cookies_path.is_file():
        return []
    cookies: list[tuple[str, str, str, str]] = []
    for raw_line in cookies_path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("#HttpOnly_"):
            line = line[len("#HttpOnly_"):]
        elif line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 7:
            continue
        domain, _flag, c_path, _secure, _expiry, name, value = parts[:7]
        if name:
            cookies.append((name, value, domain, c_path or "/"))
    return cookies


class HttpClient:

    def __init__(
        self,
        base_url: str,
        delay: float = 0.5,
        session_cookie: str | None = None,
        user_agent: str | None = None,
        proxy: str | None = None,
        cookies: list[tuple[str, str, str, str]] | None = None,
    ):
        self.base_url = normalize_base_url(base_url)
        self.netloc = urlparse(self.base_url).netloc
        self.scheme = urlparse(self.base_url).scheme
        self.delay = delay
        self._session_cookie = session_cookie
        self._cookies = cookies or []
        self._user_agent = user_agent or DEFAULT_USER_AGENT
        self._proxy = proxy
        self._rate_lock = threading.Lock()
        self._last_request_ts = 0.0
        self._base_delay = delay
        self._cooldown_until = 0.0
        self._ok_streak = 0
        self._thread_local = threading.local()

    def _get_session(self) -> Any:
        sess = getattr(self._thread_local, "session", None)
        if sess is not None:
            return sess
        if HAS_CURL_CFFI:
            curl_opts = {}
            if CurlOpt is not None and hasattr(CurlOpt, "IPRESOLVE"):
                curl_opts[CurlOpt.IPRESOLVE] = 1
            sess = cffi_requests.Session(impersonate="chrome", curl_options=curl_opts)
        else:
            sess = requests.Session()
        sess.headers.update({
            "User-Agent": self._user_agent,
            "Accept-Language": "en-US,en;q=0.9",
            "Referer": f"{self.base_url}/",
        })
        for name, value, domain, c_path in self._cookies:
            try:
                sess.cookies.set(name, value, domain=domain, path=c_path)
            except Exception:
                pass
        if self._session_cookie:
            sess.cookies.set("session", self._session_cookie, domain=self.netloc)
        if self._proxy:
            sess.proxies = {"http": self._proxy, "https": self._proxy}
        self._thread_local.session = sess
        return sess

    def _pace_request(self) -> None:
        with self._rate_lock:
            now = time.monotonic()
            # Honor a shared cooldown so every worker thread backs off after a 429.
            wait = max(self._cooldown_until - now, self.delay - (now - self._last_request_ts))
            if wait > 0:
                time.sleep(wait)
            self._last_request_ts = time.monotonic()

    def _note_rate_limited(self, wait: float) -> None:
        """Record a 429: pause all threads and permanently slow down (adaptive throttle)."""
        with self._rate_lock:
            self._cooldown_until = max(self._cooldown_until, time.monotonic() + wait)
            self.delay = min(max(self.delay * 1.5, 1.0), 5.0)
            self._ok_streak = 0

    def _note_success(self) -> None:
        """After a run of successes, gradually speed back up toward the requested delay."""
        with self._rate_lock:
            self._ok_streak += 1
            if self._ok_streak >= 50 and self.delay > self._base_delay:
                self.delay = max(self._base_delay, self.delay / 1.25)
                self._ok_streak = 0

    def request_text(self, url: str, params: dict[str, Any] | None = None, quiet: bool = False) -> str:
        last_err: Exception | None = None
        # Rate limiting (429) gets a much larger retry budget with longer backoff
        # than other transient errors, so long paginated fetches survive throttling.
        max_attempts = MAX_RETRIES
        rate_limit_attempts = 12
        attempt = 0
        rl_hits = 0
        while attempt < max_attempts:
            attempt += 1
            try:
                self._pace_request()
                resp = self._get_session().get(url, params=params, timeout=DEFAULT_TIMEOUT)
                if resp.status_code in (400, 401, 404):
                    resp.raise_for_status()
                if resp.status_code in (429, 500, 502, 503, 504):
                    last_err = RuntimeError(f"HTTP {resp.status_code}")
                    retry_after = resp.headers.get("Retry-After")
                    if resp.status_code == 429:
                        rl_hits += 1
                        if rl_hits >= rate_limit_attempts:
                            break
                        attempt -= 1  # don't consume the normal retry budget
                        backoff = min(2 ** rl_hits, 60)
                    else:
                        backoff = min(2 ** attempt, 20)
                    wait = float(retry_after) if (retry_after and retry_after.isdigit()) else backoff
                    if not quiet:
                        print(f"  [HTTP {resp.status_code}] Retrying in {wait}s...", file=sys.stderr)
                    if resp.status_code == 429:
                        self._note_rate_limited(wait)  # pauses all threads via _pace_request
                    else:
                        time.sleep(wait)
                    continue
                resp.raise_for_status()
                self._note_success()
                return resp.text
            except Exception as exc:
                last_err = exc
                resp_obj = getattr(exc, "response", None)
                if resp_obj is not None and getattr(resp_obj, "status_code", None) in (400, 401, 404):
                    raise RuntimeError(f"Request failed for {url}: {exc}") from exc
                if attempt >= max_attempts or quiet:
                    break
                time.sleep(min(2 ** attempt, 15))
        raise RuntimeError(f"Request failed for {url}: {last_err}")

    def request_json(
        self,
        url: str,
        params: dict[str, Any] | None = None,
        accept_candidates: list[str] | None = None,
        quiet: bool = False,
        extra_headers: dict[str, str] | None = None,
    ) -> Any:
        accept_list = accept_candidates or ["application/json, text/css, */*"]
        last_err: Exception | None = None

        for accept_val in accept_list:
            headers = {"Accept": accept_val}
            if extra_headers:
                headers.update(extra_headers)
            for attempt in range(1, MAX_RETRIES + 1):
                try:
                    self._pace_request()
                    resp = self._get_session().get(url, params=params, headers=headers, timeout=DEFAULT_TIMEOUT)
                    if resp.status_code in (400, 401, 404, 410, 422):
                        resp.raise_for_status()
                    if resp.status_code in (403, 406):
                        last_err = RuntimeError(f"HTTP {resp.status_code} Forbidden for {url}")
                        break
                    if resp.status_code in (429, 500, 502, 503, 504):
                        retry_after = resp.headers.get("Retry-After")
                        wait = float(retry_after) if (retry_after and retry_after.isdigit()) else min(2 ** attempt, 20)
                        if not quiet:
                            print(f"  [HTTP {resp.status_code}] Retrying in {wait}s...", file=sys.stderr)
                        if resp.status_code == 429:
                            self._note_rate_limited(wait)
                        else:
                            time.sleep(wait)
                        last_err = RuntimeError(f"HTTP {resp.status_code}")
                        continue
                    resp.raise_for_status()
                    self._note_success()
                    if not resp.text or not resp.text.strip():
                        return []
                    return resp.json()
                except Exception as exc:
                    last_err = exc
                    resp_obj = getattr(exc, "response", None)
                    if resp_obj is not None and getattr(resp_obj, "status_code", None) in (400, 401, 404, 410, 422):
                        raise RuntimeError(f"Request failed for {url}: {exc}") from exc
                    if attempt == MAX_RETRIES or quiet:
                        break
                    wait = min(2 ** attempt, 15)
                    print(f"  [Error: {exc}] Retrying in {wait}s...", file=sys.stderr)
                    time.sleep(wait)

        raise RuntimeError(f"Request failed for {url}: {last_err}")

    def download_file(
        self,
        candidate_urls: list[str],
        dest_path: Path,
        stop_event: threading.Event | None = None,
        progress: Any | None = None,
        min_size: int | None = None,
        max_size: int | None = None,
        ui_slots: threading.Semaphore | None = None,
    ) -> tuple[str, int, float, Path]:
        if dest_path.suffix.lower() == ".bin":
            for existing_cand in dest_path.parent.glob(f"{dest_path.stem}.*"):
                if existing_cand.suffix.lower() != ".part" and existing_cand.is_file() and existing_cand.stat().st_size > 0:
                    return "skipped", existing_cand.stat().st_size, 0.0, existing_cand
        elif dest_path.exists() and dest_path.stat().st_size > 0:
            return "skipped", dest_path.stat().st_size, 0.0, dest_path

        dest_path.parent.mkdir(parents=True, exist_ok=True)
        tmp_path = dest_path.with_suffix(dest_path.suffix + ".part")

        last_err: Exception | None = None
        saw_403 = False
        current_name = dest_path.name

        try:
            for url in candidate_urls:
                if stop_event and stop_event.is_set():
                    raise InterruptedError("Download cancelled")
                for attempt in range(1, MAX_RETRIES + 1):
                    if stop_event and stop_event.is_set():
                        raise InterruptedError("Download cancelled")
                    try:
                        self._pace_request()
                        existing_size = tmp_path.stat().st_size if tmp_path.exists() else 0
                        file_headers = {"Accept": "*/*", "Referer": f"{self.base_url}/"}
                        if existing_size > 0:
                            file_headers["Range"] = f"bytes={existing_size}-"

                        t0 = time.monotonic()
                        with closing(self._get_session().get(
                            url,
                            headers=file_headers,
                            stream=True,
                            timeout=(10, 60),
                            allow_redirects=True,
                        )) as resp:
                            if resp.status_code == 404:
                                break
                            if resp.status_code == 416:
                                tmp_path.unlink(missing_ok=True)
                                continue
                            if resp.status_code == 403:
                                saw_403 = True
                                last_err = RuntimeError(f"403 Forbidden for url: {url}")
                                break
                            if resp.status_code in (429, 500, 502, 503, 504):
                                retry_after = resp.headers.get("Retry-After")
                                if resp.status_code == 429:
                                    with self._rate_lock:
                                        self.delay = min(max(self.delay * 1.5, 1.0), 5.0)
                                wait = float(retry_after) if (retry_after and retry_after.isdigit()) else min(2 ** attempt, 20)
                                if stop_event:
                                    stop_event.wait(wait)
                                else:
                                    time.sleep(wait)
                                continue
                            resp.raise_for_status()

                            resumed = resp.status_code == 206 and existing_size > 0
                            cl_header = resp.headers.get("Content-Length") or resp.headers.get("content-length")
                            cr_header = resp.headers.get("Content-Range") or resp.headers.get("content-range")
                            content_len = int(cl_header) if cl_header and cl_header.isdigit() else None

                            expected_total: int | None = None
                            if resumed and cr_header and "/" in cr_header:
                                total_part = cr_header.rsplit("/", 1)[-1].strip()
                                if total_part.isdigit():
                                    expected_total = int(total_part)
                            elif resumed and content_len is not None:
                                expected_total = existing_size + content_len
                            elif not resumed:
                                expected_total = content_len

                            if expected_total is not None:
                                if min_size is not None and expected_total < min_size:
                                    tmp_path.unlink(missing_ok=True)
                                    return "filtered", expected_total, 0.0, dest_path
                                if max_size is not None and expected_total > max_size:
                                    tmp_path.unlink(missing_ok=True)
                                    return "filtered", expected_total, 0.0, dest_path

                            if progress is not None:
                                progress.set_current(current_name)

                            if dest_path.suffix.lower() == ".bin":
                                resolved_ext = None
                                cd = resp.headers.get("Content-Disposition") or resp.headers.get("content-disposition") or ""
                                m_cd = re.search(r'filename\*?=(?:UTF-8\'\')?["\']?([^"\';\r\n]+)', cd, re.IGNORECASE)
                                if m_cd:
                                    cd_ext = Path(unquote(m_cd.group(1).strip())).suffix.lower()
                                    if cd_ext and cd_ext not in (".bin", ".dat", ".exe"):
                                        resolved_ext = cd_ext
                                if not resolved_ext:
                                    final_url = str(getattr(resp, "url", "") or "")
                                    if final_url:
                                        u_ext = Path(unquote(urlparse(final_url).path)).suffix.lower()
                                        if u_ext and u_ext not in (".bin", ".dat", ".exe", ".php", ".html"):
                                            resolved_ext = u_ext
                                if not resolved_ext:
                                    ct = (resp.headers.get("Content-Type") or resp.headers.get("content-type") or "").split(";")[0].strip().lower()
                                    ct_map = {
                                        "image/jpeg": ".jpg",
                                        "image/jpg": ".jpg",
                                        "image/png": ".png",
                                        "image/gif": ".gif",
                                        "image/webp": ".webp",
                                        "image/avif": ".avif",
                                        "image/bmp": ".bmp",
                                        "image/svg+xml": ".svg",
                                        "video/webm": ".webm",
                                        "video/mp4": ".mp4",
                                        "video/quicktime": ".mov",
                                        "video/x-matroska": ".mkv",
                                    }
                                    guessed = ct_map.get(ct) or mimetypes.guess_extension(ct)
                                    if guessed and guessed.lower() not in (".bin", ".dat", ".exe", ".obj", ".dll"):
                                        resolved_ext = guessed.lower()
                                if resolved_ext:
                                    dest_path = dest_path.with_suffix(resolved_ext)
                                    current_name = dest_path.name
                                    if dest_path.exists() and dest_path.stat().st_size > 0:
                                        return "skipped", dest_path.stat().st_size, 0.0, dest_path

                            mode = "ab" if resumed else "wb"
                            written = existing_size if resumed else 0
                            newly_downloaded = 0
                            with open(tmp_path, mode) as f:
                                for chunk in resp.iter_content(chunk_size=65536):
                                    if stop_event and stop_event.is_set():
                                        raise InterruptedError("Download cancelled")
                                    if chunk:
                                        f.write(chunk)
                                        written += len(chunk)
                                        newly_downloaded += len(chunk)
                                        if progress is not None:
                                            progress.add_bytes(len(chunk))

                        if expected_total is not None and expected_total > 0 and written < expected_total:
                            raise IOError(f"Incomplete download ({written}/{expected_total} bytes)")
                        if (min_size is not None and written < min_size) or (max_size is not None and written > max_size):
                            tmp_path.unlink(missing_ok=True)
                            return "filtered", written, 0.0, dest_path

                        if dest_path.suffix.lower() == ".bin":
                            sniffed = sniff_extension(tmp_path)
                            if sniffed:
                                dest_path = dest_path.with_suffix(sniffed)
                                if dest_path.exists() and dest_path.stat().st_size > 0:
                                    tmp_path.unlink(missing_ok=True)
                                    return "skipped", dest_path.stat().st_size, 0.0, dest_path

                        tmp_path.replace(dest_path)
                        elapsed = max(time.monotonic() - t0, 0.001)
                        return "downloaded", written, elapsed, dest_path
                    except InterruptedError:
                        raise
                    except Exception as exc:
                        last_err = exc
                        err_str = str(exc)
                        if any(k in err_str.lower() for k in ("failed to connect", "connecttimeout", "timed out")):
                            if attempt >= 2:
                                break
                        if attempt < MAX_RETRIES:
                            backoff = min(2 ** attempt, 10)
                            if stop_event:
                                stop_event.wait(backoff)
                            else:
                                time.sleep(backoff)
        finally:
            pass


        hint = ""
        err_msg = str(last_err or "")
        if any(k in err_msg.lower() for k in ("failed to connect", "connecttimeout", "timed out")):
            hint = " (Tip: CDN node timed out — try a VPN, --proxy, or a mirror)"
        elif saw_403 and not HAS_CURL_CFFI:
            hint = " (Tip: lower --workers, increase --delay, or pass --user-agent / --session-cookie)"
        raise RuntimeError(f"Failed to download {dest_path.name}: {last_err}{hint}")


class KemonoBackend:
    ACCEPT_HEADERS = ["text/css", "application/json, text/css, */*"]

    def __init__(self, client: HttpClient):
        self.client = client
        self.api_root = f"{client.base_url}/api/v1"
        self._creators_cache: list[dict[str, Any]] | None = None

    def get_creator_name(self, service: str, creator_id: str) -> str:
        try:
            data = self.client.request_json(
                f"{self.api_root}/{service}/user/{creator_id}/profile",
                accept_candidates=self.ACCEPT_HEADERS,
                quiet=True,
            )
            if isinstance(data, dict) and data.get("name"):
                return str(data["name"])
        except Exception:
            pass
        return creator_id

    def get_all_creators(self) -> list[dict[str, Any]]:
        if self._creators_cache is not None:
            return self._creators_cache
        for endpoint in (f"{self.api_root}/creators", f"{self.api_root}/creators.txt"):
            try:
                data = self.client.request_json(endpoint, accept_candidates=self.ACCEPT_HEADERS, quiet=True)
                if isinstance(data, list):
                    self._creators_cache = data
                    return data
            except Exception:
                continue
        self._creators_cache = []
        return []

    def resolve_creator(self, creator_input: str, service_filter: str | None = None) -> tuple[str, str, str]:
        creator_input = creator_input.strip()
        if "://" in creator_input:
            parsed = parse_target_url(creator_input)
            if parsed["service"] and parsed["creator_id"]:
                svc, cid = parsed["service"], parsed["creator_id"]
                return svc, cid, self.get_creator_name(svc, cid)

        if "/" in creator_input:
            parts = [p for p in creator_input.split("/") if p]
            if len(parts) >= 2:
                svc, cid = parts[0], parts[1]
                return svc, cid, self.get_creator_name(svc, cid)

        print(f"Looking up creator '{creator_input}' on {self.client.netloc}...")
        creators = self.get_all_creators()
        if not creators:
            if service_filter:
                return service_filter, creator_input, creator_input
            raise ValueError(
                "Could not fetch creators index. Enter creator as 'service/creator_id' (e.g. patreon/3295915)."
            )

        needle = creator_input.lower()
        exact, partial = [], []
        for c in creators:
            if service_filter and str(c.get("service", "")).lower() != service_filter.lower():
                continue
            c_id = str(c.get("id", ""))
            c_name = str(c.get("name", ""))
            if c_id.lower() == needle or c_name.lower() == needle:
                exact.append(c)
            elif needle in c_name.lower():
                partial.append(c)

        matches = exact or partial
        if not matches:
            raise ValueError(f"No creator found matching '{creator_input}'.")
        if len(matches) == 1:
            m = matches[0]
            return str(m["service"]), str(m["id"]), str(m.get("name") or m["id"])

        print("\nMultiple matching creators found:")
        shown = matches[:20]
        for idx, m in enumerate(shown, start=1):
            print(f"  {idx}. {m.get('name', '?')} ({m.get('service', '?')} / {m.get('id', '?')})")
        if len(matches) > 20:
            print(f"  ... and {len(matches) - 20} more.")
        choice = input("Select creator number [1]: ").strip() or "1"
        try:
            selected = shown[int(choice) - 1]
            return str(selected["service"]), str(selected["id"]), str(selected.get("name") or selected["id"])
        except (ValueError, IndexError) as exc:
            raise ValueError("Invalid creator selection.") from exc

    def fetch_single_post(self, service: str, creator_id: str, post_id: str) -> dict[str, Any]:
        data = self.client.request_json(
            f"{self.api_root}/{service}/user/{creator_id}/post/{post_id}",
            accept_candidates=self.ACCEPT_HEADERS,
        )
        if isinstance(data, dict) and "post" in data:
            post = data["post"]
            if data.get("attachments"):
                post["_resolved_attachments"] = data["attachments"]
            if data.get("previews"):
                post["_previews"] = data["previews"]
            return post
        return data

    def iter_posts(
        self,
        service: str | None,
        creator_id: str | None,
        query: str | None,
        tags: list[str],
        limit: int | None,
        archive: ArchiveDB | None = None,
        stop_on_existing: bool = False,
    ) -> list[dict[str, Any]]:
        posts: list[dict[str, Any]] = []
        offset = 0
        url = (
            f"{self.api_root}/{service}/user/{creator_id}/posts"
            if (service and creator_id)
            else f"{self.api_root}/posts"
        )
        while True:
            params: dict[str, Any] = {"o": offset}
            if query:
                params["q"] = query
            if tags:
                params["tag"] = tags
            data = self.client.request_json(url, params=params, accept_candidates=self.ACCEPT_HEADERS)
            batch = data.get("posts", []) if isinstance(data, dict) else (data or [])
            if not batch:
                break

            if stop_on_existing and archive and archive.enabled:
                all_seen = all(
                    archive.has_post(f"kemono:{self.client.netloc}:{p.get('id')}")
                    for p in batch
                )
                if all_seen:
                    print("  Reached already-archived posts; stopping early (--update).")
                    break

            posts.extend(batch)
            print(f"  Fetched {len(posts)} post(s) so far...")
            if limit and len(posts) >= limit:
                return posts[:limit]
            if len(batch) < KEMONO_PAGE_SIZE:
                break
            offset += KEMONO_PAGE_SIZE
        return posts

    def build_candidate_urls(self, path: str, filename: str | None = None, server: str | None = None) -> list[str]:
        if not path:
            return []
        if path.startswith("http://") or path.startswith("https://"):
            return [path]
        clean_path = path if path.startswith("/") else f"/{path}"
        if clean_path.startswith("/thumbnail/"):
            clean_path = clean_path[len("/thumbnail"):]
        data_path = clean_path if clean_path.startswith("/data/") else f"/data{clean_path}"
        qs = f"?{urlencode({'f': filename})}" if filename else ""

        candidates: list[str] = []
        if server:
            candidates.append(f"{server.rstrip('/')}{data_path}{qs}")
        if "pawchive" in self.client.netloc:
            candidates.append(f"{self.client.scheme}://file.{self.client.netloc}{data_path}{qs}")
        candidates.append(f"{self.client.base_url}{data_path}{qs}")
        if self.client.netloc in ("kemono.cr", "kemono.su", "coomer.st", "coomer.su"):
            for node in ("n1", "n2", "n3", "n4"):
                node_url = f"{self.client.scheme}://{node}.{self.client.netloc}{data_path}{qs}"
                if node_url not in candidates:
                    candidates.append(node_url)
        return candidates

    @staticmethod
    def extract_media(post: dict[str, Any]) -> list[dict[str, str | None]]:
        items: list[dict[str, str | None]] = []
        seen: set[str] = set()
        server_by_path: dict[str, str] = {}
        for key in ("_previews", "_resolved_attachments"):
            for entry in post.get(key) or []:
                if isinstance(entry, dict) and entry.get("path") and entry.get("server"):
                    server_by_path[entry["path"]] = entry["server"]

        main_file = post.get("file")
        if isinstance(main_file, dict) and main_file.get("path"):
            p = main_file["path"]
            seen.add(p)
            items.append({
                "name": main_file.get("name") or Path(p).name,
                "path": p,
                "server": main_file.get("server") or server_by_path.get(p),
            })

        for att in post.get("attachments") or []:
            if isinstance(att, dict) and att.get("path"):
                p = att["path"]
                if p in seen:
                    continue
                seen.add(p)
                items.append({
                    "name": att.get("name") or Path(p).name,
                    "path": p,
                    "server": att.get("server") or server_by_path.get(p),
                })

        content_html = post.get("content") or ""
        if isinstance(content_html, str) and "/data/" in content_html:
            for match in re.findall(r"""(?:https?://[^"'\s<>]+)?(/data/[A-Za-z0-9/_\.-]+)""", content_html):
                rel = match[len("/data"):] if match.startswith("/data/") else match
                if rel in seen or match in seen:
                    continue
                seen.add(rel)
                items.append({"name": Path(rel).name, "path": rel, "server": server_by_path.get(rel)})
        return items

    @staticmethod
    def format_post_text(post: dict[str, Any]) -> str:
        title = post.get("title") or "Untitled"
        published = post.get("published") or ""
        raw_html = post.get("content") or ""
        links = re.findall(r'https?://[^\s"<>\']+', raw_html)
        plain = html.unescape(re.sub(r"<[^>]+>", "\n", raw_html))
        plain = re.sub(r"\n{3,}", "\n\n", plain).strip()
        lines = [f"Title: {title}", f"Published: {published}", f"ID: {post.get('id')}", ""]
        if plain:
            lines.append(plain)
        if links:
            lines.append("\n--- Links found in post ---")
            lines.extend(dict.fromkeys(links))
        return "\n".join(lines).strip() + "\n"


class BooruBackend:
    def __init__(self, client: HttpClient, engine: str, api_key: str | None = None, user_id: str | None = None):
        self.client = client
        self.engine = engine
        self.api_key = api_key
        self.user_id = user_id

    def fetch_posts(
        self,
        tags: str,
        limit: int | None,
        archive: ArchiveDB | None = None,
        stop_on_existing: bool = False,
    ) -> list[dict[str, Any]]:
        posts: list[dict[str, Any]] = []
        page = 0 if self.engine == "gelbooru" else 1
        per_page = 40 if self.engine == "sankaku" else (50 if self.engine == "philomena" else BOORU_PAGE_SIZE)
        prev_nuuru_ids: list[str] | None = None

        while True:
            if limit and len(posts) >= limit:
                return posts[:limit]

            if self.engine == "danbooru":
                params: dict[str, Any] = {"tags": tags, "page": page, "limit": per_page}
                if self.api_key and self.user_id:
                    params["login"] = self.user_id
                    params["api_key"] = self.api_key
                try:
                    data = self.client.request_json(f"{self.client.base_url}/posts.json", params=params)
                except RuntimeError as exc:
                    if page > 1 and ("410" in str(exc) or "422" in str(exc)):
                        batch = []
                    else:
                        raise
                else:
                    batch = data if isinstance(data, list) else []

            elif self.engine == "e621":
                params = {"tags": tags, "page": page, "limit": per_page}
                if self.api_key and self.user_id:
                    params["login"] = self.user_id
                    params["api_key"] = self.api_key
                data = self.client.request_json(f"{self.client.base_url}/posts.json", params=params)
                batch = data.get("posts", []) if isinstance(data, dict) else []

            elif self.engine == "gelbooru":
                params = {
                    "page": "dapi",
                    "s": "post",
                    "q": "index",
                    "json": 1,
                    "tags": tags,
                    "pid": page,
                    "limit": per_page,
                }
                if self.api_key and self.user_id:
                    params["user_id"] = self.user_id
                    params["api_key"] = self.api_key
                api_base = (
                    f"{self.client.scheme}://api.rule34.xxx"
                    if self.client.netloc in ("rule34.xxx", "www.rule34.xxx")
                    else self.client.base_url
                )
                page_attempts = 3 if posts else 1
                for page_try in range(1, page_attempts + 1):
                    try:
                        try:
                            raw_text = self.client.request_text(f"{api_base}/index.php", params=params)
                        except RuntimeError as exc:
                            if "403" in str(exc) and not api_base.startswith(f"{self.client.scheme}://api."):
                                raw_text = self.client.request_text(
                                    f"{self.client.scheme}://api.{self.client.netloc}/index.php",
                                    params=params,
                                )
                            else:
                                raise
                        break
                    except RuntimeError as exc:
                        if not posts:
                            raise
                        if page_try < page_attempts:
                            print(
                                f"  Page {page} failed ({exc}); cooling down 60s "
                                f"(attempt {page_try}/{page_attempts})...",
                                file=sys.stderr,
                            )
                            time.sleep(60)
                            continue
                        print(
                            f"  Warning: fetching stopped early ({exc}). "
                            f"Continuing with the {len(posts)} post(s) fetched so far.",
                            file=sys.stderr,
                        )
                        return posts
                batch = self._parse_gelbooru_response(raw_text)

            elif self.engine == "moebooru":
                params = {"tags": tags, "page": page, "limit": per_page}
                data = self.client.request_json(f"{self.client.base_url}/post.json", params=params)
                batch = data if isinstance(data, list) else []

            elif self.engine == "sankaku":
                api_url = (
                    "https://i.sankakuapi.com/posts"
                    if "idol." in self.client.netloc.lower()
                    else "https://sankakuapi.com/posts"
                )
                params = {"tags": tags, "page": page, "limit": per_page}
                try:
                    data = self.client.request_json(api_url, params=params)
                except RuntimeError as exc:
                    if page > 1 and ("401" in str(exc) or "403" in str(exc)):
                        batch = []
                    else:
                        raise
                else:
                    batch = data if isinstance(data, list) else (data.get("data", []) if isinstance(data, dict) else [])

            elif self.engine == "shimmie":
                pos_tags = [t for t in tags.split() if not t.startswith("-")]
                tag_slug = quote(" ".join(pos_tags)) if pos_tags else ""
                rss_url = (
                    f"{self.client.base_url}/rss/images/{tag_slug}/{page}"
                    if tag_slug
                    else f"{self.client.base_url}/rss/images/{page}"
                )
                try:
                    xml_text = self.client.request_text(rss_url)
                    batch = self._parse_shimmie_rss(xml_text)
                except RuntimeError as exc:
                    if "404" in str(exc):
                        batch = []
                    else:
                        raise

            elif self.engine == "philomena":
                params = {"q": tags or "*", "page": page, "per_page": per_page}
                if self.api_key:
                    params["key"] = self.api_key
                data = self.client.request_json(f"{self.client.base_url}/api/v1/json/search/images", params=params)
                batch = data.get("images", []) if isinstance(data, dict) else []

            elif self.engine == "szurubooru":
                offset = (page - 1) * per_page
                params = {"offset": offset, "limit": per_page}
                if tags:
                    params["query"] = tags
                extra_headers: dict[str, str] | None = None
                if self.user_id and self.api_key:
                    tok = base64.b64encode(f"{self.user_id}:{self.api_key}".encode("utf-8")).decode("ascii")
                    extra_headers = {"Authorization": f"Token {tok}"}
                data = self.client.request_json(
                    f"{self.client.base_url}/api/posts/",
                    params=params,
                    accept_candidates=["application/json"],
                    extra_headers=extra_headers,
                )
                batch = (data.get("results") or data.get("posts") or []) if isinstance(data, dict) else []

            elif self.engine == "nuuru":
                params = {"page": page}
                if tags:
                    params["q"] = tags
                try:
                    html_text = self.client.request_text(f"{self.client.base_url}/booru", params=params)
                    batch = self._parse_nuuru_html(html_text, self.client.base_url)
                except RuntimeError as exc:
                    if "404" in str(exc):
                        batch = []
                    else:
                        raise
                cur_ids = [str(p.get("id")) for p in batch]
                if prev_nuuru_ids is not None and cur_ids == prev_nuuru_ids:
                    batch = []
                prev_nuuru_ids = cur_ids

            else:
                batch = []

            if not batch:
                break

            if stop_on_existing and archive and archive.enabled:
                all_seen = all(
                    archive.has_post(f"{self.engine}:{self.client.netloc}:{p.get('id')}")
                    for p in batch
                )
                if all_seen:
                    print("  Reached already-archived posts; stopping early (--update).")
                    break

            posts.extend(batch)
            print(f"  Fetched {len(posts)} post(s) so far...")
            if limit and len(posts) >= limit:
                return posts[:limit]
            if self.engine not in ("shimmie", "nuuru") and len(batch) < per_page:
                break
            page += 1
        return posts

    @staticmethod
    def _parse_gelbooru_response(raw_text: str) -> list[dict[str, Any]]:
        stripped = (raw_text or "").strip()
        if not stripped:
            return []
        if stripped.startswith("<"):
            root = ET.fromstring(stripped)
            out: list[dict[str, Any]] = []
            for el in root.findall(".//post"):
                out.append(dict(el.attrib))
            return out
        data = json.loads(stripped)
        if isinstance(data, dict):
            return data.get("post", []) or []
        if isinstance(data, list):
            return data
        return []

    @staticmethod
    def _parse_nuuru_html(html_text: str, base_url: str) -> list[dict[str, Any]]:
        items: list[dict[str, Any]] = []
        seen_ids: set[str] = set()
        link_pattern = re.compile(
            r'<a[^>]+href=["\']([^"\']*?/post/view/(\d+)[^"\']*)["\']([^>]*)>(.*?)</a>',
            re.IGNORECASE | re.DOTALL,
        )
        for href, post_id, a_attrs, inner in link_pattern.findall(html_text):
            if post_id in seen_ids:
                continue
            seen_ids.add(post_id)
            tag_parts: list[str] = []
            for blob in (a_attrs, inner):
                for attr in ("data-tags", "title", "alt"):
                    m_attr = re.search(rf'{attr}=["\']([^"\']+)["\']', blob, re.IGNORECASE)
                    if m_attr:
                        tag_parts.append(html.unescape(m_attr.group(1)))
            full_source = href if href.startswith("http") else f"{base_url}{href if href.startswith('/') else '/' + href}"
            items.append({
                "id": post_id,
                "file_url": f"{base_url}/api/booru/posts/{post_id}/file",
                "tags": " ".join(tag_parts),
                "source": full_source,
            })
        if not items:
            for post_id in dict.fromkeys(re.findall(r'/post/view/(\d+)', html_text)):
                items.append({
                    "id": post_id,
                    "file_url": f"{base_url}/api/booru/posts/{post_id}/file",
                    "tags": "",
                    "source": f"{base_url}/post/view/{post_id}",
                })
        return items

    @staticmethod
    def _parse_shimmie_rss(xml_text: str) -> list[dict[str, Any]]:
        items: list[dict[str, Any]] = []
        root = ET.fromstring(xml_text)
        ns = {"media": "http://search.yahoo.com/mrss/"}
        for item in root.findall("./channel/item"):
            link = item.findtext("link") or ""
            m_id = re.search(r"/(\d+)(?:$|[/?])", link)
            post_id = m_id.group(1) if m_id else str(abs(hash(link)))
            media_el = item.find("media:content", ns)
            if media_el is None:
                media_el = item.find("enclosure")
            file_url = media_el.attrib.get("url") if media_el is not None else None
            if not file_url:
                desc = item.findtext("description") or ""
                for pat in (
                    r'(?:href|src)=["\'](https?://[^"\']+/_images/[^"\']+)["\']',
                    r'<enclosure[^>]+url=["\'](https?://[^"\']+)["\']',
                    r'(?:href|src)=["\'](https?://[^"\']+\.(?:jpg|jpeg|png|gif|webp|webm|mp4)[^"\']*)["\']',
                ):
                    m_url = re.search(pat, desc, re.IGNORECASE)
                    if m_url:
                        file_url = m_url.group(1)
                        break
            if file_url:
                cat_tags = [c.text.strip() for c in item.findall("category") if c.text and c.text.strip()]
                title_tags = item.findtext("title") or ""
                merged_tags = " ".join(cat_tags) if cat_tags else title_tags
                if cat_tags and title_tags:
                    merged_tags = f"{title_tags} {merged_tags}"
                items.append({
                    "id": post_id,
                    "file_url": file_url,
                    "tags": merged_tags,
                    "source": link,
                })
        return items

    @staticmethod
    def get_post_tags(post: dict[str, Any]) -> set[str]:
        for key in ("tag_string", "tags"):
            val = post.get(key)
            if isinstance(val, str):
                return {t.strip().lower() for t in val.replace(",", " ").split() if t.strip()}
            if isinstance(val, dict):
                merged: set[str] = set()
                for sub in val.values():
                    if isinstance(sub, list):
                        merged.update(str(t).lower() for t in sub)
                return merged
            if isinstance(val, list):
                out: set[str] = set()
                for t in val:
                    if isinstance(t, dict):
                        names = t.get("names")
                        if isinstance(names, list):
                            out.update(str(n).lower() for n in names if n)
                        else:
                            out.add(str(t.get("tagName") or t.get("name") or t).lower())
                    else:
                        out.add(str(t).lower())
                return out
        return set()

    @staticmethod
    def get_post_score(post: dict[str, Any]) -> int:
        score = post.get("score")
        if isinstance(score, dict):
            return int(score.get("total") or 0)
        try:
            return int(score or 0)
        except (TypeError, ValueError):
            return 0

    def extract_full_url_and_name(self, post: dict[str, Any]) -> tuple[str | None, str, str]:
        post_id = str(post.get("id") or "0")
        url: str | None = None
        ext: str | None = None
        hash_key = str(post.get("md5") or "")

        if self.engine == "danbooru":
            url = post.get("file_url") or post.get("large_file_url")
            if not url:
                variants = (post.get("media_asset") or {}).get("variants") or []
                for v in variants:
                    if isinstance(v, dict) and v.get("type") == "original" and v.get("url"):
                        url = v["url"]
                        break
            ext = post.get("file_ext")
        elif self.engine == "e621":
            fobj = post.get("file") or {}
            url = fobj.get("url")
            ext = fobj.get("ext")
            hash_key = hash_key or str(fobj.get("md5") or "")
        elif self.engine in ("gelbooru", "shimmie"):
            url = post.get("file_url")
            image_name = post.get("image") or ""
            if not url and post.get("directory") and image_name:
                url = f"{self.client.base_url}/images/{post['directory']}/{image_name}"
            ext = Path(image_name).suffix.lstrip(".") if image_name else None
        elif self.engine == "moebooru":
            url = post.get("file_url") or post.get("jpeg_url") or post.get("sample_url")
            ext = post.get("file_ext")
        elif self.engine == "sankaku":
            url = post.get("file_url") or post.get("sample_url")
            mime = str(post.get("file_type") or "")
            ext = mime.split("/")[-1] if "/" in mime else None
        elif self.engine == "philomena":
            reps = post.get("representations") or {}
            url = reps.get("full") or post.get("view_url")
            ext = post.get("format")
            hash_key = hash_key or str(post.get("sha512_hash") or "")
        elif self.engine == "szurubooru":
            url = post.get("contentUrl") or post.get("content_url")
            mime = str(post.get("mimeType") or post.get("mime_type") or "")
            ext = mime.split("/")[-1] if "/" in mime else None
            hash_key = hash_key or str(post.get("checksumMD5") or post.get("checksum") or "")
        elif self.engine == "nuuru":
            url = post.get("file_url")
            ext = post.get("ext")
            hash_key = hash_key or f"{self.client.netloc}:{post_id}"

        if url and url.startswith("//"):
            url = f"{self.client.scheme}:{url}"
        elif url and url.startswith("/"):
            url = f"{self.client.base_url}{url}"

        if not url:
            return None, "", ""

        url_name = Path(unquote(urlparse(url).path)).name
        if url_name and "." in url_name:
            filename = f"{post_id}_{url_name}"
        elif ext:
            filename = f"{post_id}.{ext.lstrip('.')}"
        else:
            filename = f"{post_id}.bin"

        file_key = f"{self.engine}:{hash_key}" if hash_key else f"{self.engine}:{url}"
        return url, filename, file_key


class CliProgress:

    def __init__(self, total_files: int):
        self.total_files = max(1, total_files)
        self.completed_files = 0
        self.total_bytes = 0
        self.current_name = ""
        self.start_ts = time.monotonic()
        self._last_draw_ts = 0.0
        self._samples: deque[tuple[float, int]] = deque()
        self._lock = threading.Lock()
        self._is_tty = sys.stdout.isatty()

    @staticmethod
    def _fmt_eta(seconds: float) -> str:
        if seconds <= 0 or seconds > 359999:
            return "--:--"
        s = int(seconds)
        m, sec = divmod(s, 60)
        h, m = divmod(m, 60)
        return f"{h:02d}:{m:02d}:{sec:02d}" if h else f"{m:02d}:{sec:02d}"

    def _render_bar(self) -> str:
        pct = min(100, int((self.completed_files / self.total_files) * 100))
        bar_w = 24
        filled = int((self.completed_files / self.total_files) * bar_w)
        bar = "#" * filled + "-" * (bar_w - filled)
        now = time.monotonic()
        elapsed = max(now - self.start_ts, 0.001)
        cutoff = now - 5.0
        while self._samples and self._samples[0][0] < cutoff:
            self._samples.popleft()
        if len(self._samples) >= 2:
            dt = max(now - self._samples[0][0], 0.1)
            speed = int(sum(b for _, b in self._samples) / dt)
        else:
            speed = int(self.total_bytes / elapsed)
        if self.completed_files > 0:
            rate = self.completed_files / elapsed
            eta = self._fmt_eta((self.total_files - self.completed_files) / max(rate, 1e-6))
        else:
            eta = "--:--"
        line = (
            f"[{bar}] {pct:3d}%  {self.completed_files}/{self.total_files}  "
            f"{format_size(self.total_bytes)} @ {format_size(speed)}/s  ETA {eta}"
        )
        if self.current_name:
            line += f" | {self.current_name}"
        cols = shutil.get_terminal_size((100, 24)).columns
        if len(line) >= cols:
            line = line[: max(10, cols - 4)] + "..."
        return line

    def _draw_unlocked(self, force: bool = False) -> None:
        if not self._is_tty:
            return
        now = time.monotonic()
        if not force and (now - self._last_draw_ts) < 0.15:
            return
        self._last_draw_ts = now
        cols = shutil.get_terminal_size((100, 24)).columns
        text_line = self._render_bar()
        sys.stdout.write("\r" + text_line.ljust(max(0, cols - 1)))
        sys.stdout.flush()

    def set_current(self, name: str) -> None:
        with self._lock:
            self.current_name = name
            self._draw_unlocked()

    def add_bytes(self, n: int) -> None:
        with self._lock:
            self.total_bytes += n
            self._samples.append((time.monotonic(), n))
            self._draw_unlocked()

    def step(self, message: str | None = None) -> None:
        with self._lock:
            self.completed_files += 1
            if self._is_tty:
                cols = shutil.get_terminal_size((100, 24)).columns
                sys.stdout.write("\r" + (" " * max(0, cols - 1)) + "\r")
            if message:
                print(message, flush=True)
            if self.completed_files < self.total_files:
                self._draw_unlocked(force=True)

    def clear(self) -> None:
        if not self._is_tty:
            return
        with self._lock:
            cols = shutil.get_terminal_size((100, 24)).columns
            sys.stdout.write("\r" + (" " * max(0, cols - 1)) + "\r")
            sys.stdout.flush()


CREDS_FILE = Path(__file__).resolve().parent / "credentials" / "credentials.json"


def load_all_credentials() -> dict[str, dict[str, str]]:
    if not CREDS_FILE.is_file():
        return {}
    try:
        data = json.loads(CREDS_FILE.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def save_site_credentials(site_key: str, api_key: str | None, user_id: str | None, cookies_path: Path | None) -> None:
    data = load_all_credentials()
    entry: dict[str, str] = {}
    if api_key:
        entry["api_key"] = api_key
    if user_id:
        entry["user_id"] = user_id
    if cookies_path:
        entry["cookies_path"] = str(cookies_path)
    if entry:
        data[site_key] = entry
    elif site_key in data:
        del data[site_key]
    CREDS_FILE.parent.mkdir(parents=True, exist_ok=True)
    CREDS_FILE.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf-8")


def _mask_secret(val: str) -> str:
    if len(val) <= 6:
        return "*" * len(val)
    return "*" * (len(val) - 4) + val[-4:]


def print_banner() -> None:
    print(ASCII_BANNER.strip("\n"))
    print(
        "dd32_downloader -- full-quality archiver & booru downloader\n"
        "supports: kemono, coomer, pawchive, danbooru, gelbooru, rule34, paheal, e621, moebooru, sankaku, derpibooru, szurubooru, nuuru (soybooru)\n"
    )


def prompt_user_inputs(args: argparse.Namespace) -> dict[str, Any]:
    if not args.non_interactive:
        print_banner()

    if args.retry_failed:
        output_dir = args.output or "./downloads"
        workers = max(1, args.workers) if args.workers is not None else DEFAULT_WORKERS
        return {
            "url_parts": [args.url or DEFAULT_SITE],
            "parsed_first": parse_target_url(args.url or DEFAULT_SITE),
            "base_url": normalize_base_url(args.url or DEFAULT_SITE),
            "output_dir": Path(output_dir),
            "workers": workers,
            "save_metadata": args.save_metadata,
            "api_key": args.api_key,
            "user_id": args.user_id,
            "cookies_path": resolve_cookies_path(args.cookies),
        }

    url_input = args.url
    if not url_input:
        print("1. Site or Target URL (site root, creator URL(s), or booru search URL)")
        url_input = input(f"   URL [{DEFAULT_SITE}]: ").strip() or DEFAULT_SITE

    url_parts = [u.strip() for u in url_input.split(",") if u.strip()]
    parsed = parse_target_url(url_parts[0])
    base_url = parsed["base_url"] or DEFAULT_SITE

    if args.output:
        output_dir = args.output
    elif not args.non_interactive:
        print("\nOutput Folder")
        output_dir = input("   Output directory [./downloads]: ").strip() or "./downloads"
    else:
        output_dir = "./downloads"

    if args.workers is not None:
        workers = max(1, args.workers)
    elif not args.non_interactive:
        print("\nConcurrency (1-3 is safest against rate limits)")
        while True:
            workers_raw = input(f"   Download workers [{DEFAULT_WORKERS}]: ").strip()
            if not workers_raw:
                workers = DEFAULT_WORKERS
                break
            try:
                workers = int(workers_raw)
                if workers >= 1:
                    break
                print("   Please enter a positive integer (1 or greater).")
            except ValueError:
                print("   Please enter a valid integer.")
    else:
        workers = DEFAULT_WORKERS

    save_meta = args.save_metadata
    if not save_meta and not args.non_interactive:
        meta_raw = input("\nSave post metadata JSON/text? (y/N): ").strip().lower()
        save_meta = meta_raw in ("y", "yes")

    site_key = urlparse(base_url).netloc.lower()
    saved_creds = load_all_credentials().get(site_key, {})

    api_key = args.api_key or saved_creds.get("api_key")
    user_id = args.user_id or saved_creds.get("user_id")
    if not args.non_interactive:
        if not args.api_key:
            print("\nAPI Credentials (optional; type 'clear' to remove saved credentials)")
            key_hint = f"saved: {_mask_secret(api_key)}" if api_key else "none"
            key_in = input(f"   API Key [{key_hint}]: ").strip()
            if key_in.lower() == "clear":
                api_key = None
                user_id = None
            elif key_in:
                api_key = key_in
        if api_key and not args.user_id:
            uid_hint = f"saved: {user_id}" if user_id else "none"
            uid_in = input(f"   User ID / Login [{uid_hint}]: ").strip()
            if uid_in.lower() == "clear":
                user_id = None
            elif uid_in:
                user_id = uid_in

    cookies_path = resolve_cookies_path(args.cookies) if args.cookies else resolve_cookies_path(saved_creds.get("cookies_path"))
    if args.cookies and not cookies_path:
        print(f"Warning: Could not find cookies.txt at '{args.cookies}'.", file=sys.stderr)
    elif not args.cookies and not args.non_interactive:
        print("\nCookies (optional path to cookies.txt or folder containing cookies.txt; type 'clear' to remove)")
        while True:
            c_hint = f"saved: {cookies_path}" if cookies_path else "none"
            cookies_raw = input(f"   Cookies path [{c_hint}]: ").strip()
            if not cookies_raw:
                break
            if cookies_raw.lower() == "clear":
                cookies_path = None
                break
            resolved = resolve_cookies_path(cookies_raw)
            if resolved:
                cookies_path = resolved
                break
            print("   Could not find cookies.txt at that path or folder. Try again or press Enter to skip.")

    save_site_credentials(site_key, api_key, user_id, cookies_path)

    return {
        "url_parts": url_parts,
        "parsed_first": parsed,
        "base_url": base_url,
        "output_dir": Path(output_dir),
        "workers": workers,
        "save_metadata": save_meta,
        "api_key": api_key,
        "user_id": user_id,
        "cookies_path": cookies_path,
    }


def prompt_limit(args: argparse.Namespace, allow_prompt: bool) -> int | None:
    if args.limit is not None:
        return args.limit
    if not allow_prompt or args.non_interactive:
        return None
    while True:
        raw = input("   Max posts to check [all]: ").strip()
        if not raw:
            return None
        try:
            val = int(raw)
            if val >= 1:
                return val
            print("   Please enter a positive integer (1 or greater).")
        except ValueError:
            print("   Please enter a valid integer.")


def main() -> None:
    parser = argparse.ArgumentParser(
        prog="dd32_downloader.py",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        description="Smart full-quality downloader for Kemono/Coomer archives and major Booru imageboards.",
        epilog="""Examples:
  python dd32_downloader.py
  python dd32_downloader.py --url https://coomer.st/ --creator onlyfans/creator --only videos --update
  python dd32_downloader.py --url https://danbooru.donmai.us/ --tags "1girl solo" --min-score 20 --limit 100
  python dd32_downloader.py --url https://rule34.xxx/ --tags "animated" --exclude-tags "ai_generated" --user-id ID --api-key KEY
  python dd32_downloader.py --retry-failed -o ./downloads
""",
    )
    parser.add_argument("--url", help=f"Site URL, creator URL, or booru URL (default: {DEFAULT_SITE})")
    parser.add_argument(
        "--engine",
        choices=["auto", "kemono", "danbooru", "gelbooru", "e621", "moebooru", "sankaku", "shimmie", "philomena"],
        default="auto",
    )
    parser.add_argument("--creator", help="Kemono/Coomer creator name, ID, or service/id (comma-separated for multiple)")
    parser.add_argument("--service", help="Kemono/Coomer service filter (e.g. patreon, onlyfans, fansly, fanbox)")
    parser.add_argument("--tags", help="Tag filter (comma-separated for Kemono; space-separated for Booru)")
    parser.add_argument("--exclude-tags", help="Blacklist tags (comma or space-separated)")
    parser.add_argument("--query", help="Kemono/Coomer search keyword filter")
    parser.add_argument("--only", choices=["images", "videos", "archives"], help="Download only a specific media type")
    parser.add_argument("--ext", help="Only download these extensions (comma-separated, e.g. png,jpg,mp4)")
    parser.add_argument("--exclude-ext", help="Skip these extensions (comma-separated, e.g. zip,psd)")
    parser.add_argument("--min-size", help="Skip files smaller than size (e.g. 100KB, 1MB)")
    parser.add_argument("--max-size", help="Skip files larger than size (e.g. 500MB, 2GB)")
    parser.add_argument("--min-score", type=int, default=None, help="Minimum score threshold for Booru posts")
    parser.add_argument("--output", "-o", help="Output directory (default: ./downloads)")
    parser.add_argument("--limit", type=int, help="Maximum number of posts to fetch")
    parser.add_argument("--workers", type=int, default=None, help=f"Concurrent file downloads (default: {DEFAULT_WORKERS})")
    parser.add_argument("--delay", type=float, default=0.5, help="Delay between requests in seconds (default: 0.5)")
    parser.add_argument("--user-agent", help="Custom User-Agent header")
    parser.add_argument("--session-cookie", help="Optional session cookie value")
    parser.add_argument("--cookies", help="Optional path to cookies.txt or directory containing it")
    parser.add_argument("--api-key", help="Optional Booru API key")
    parser.add_argument("--user-id", help="Optional Booru user ID / login")
    parser.add_argument("--proxy", help="Optional HTTP/SOCKS proxy URL (e.g. http://127.0.0.1:7890)")
    parser.add_argument("--save-metadata", action="store_true", help="Save post JSON and extracted text/links")
    parser.add_argument("--update", action="store_true", help="Smart incremental sync: stop scanning once hitting archived posts")
    parser.add_argument("--no-archive", action="store_true", help="Disable SQLite archive deduplication database")
    parser.add_argument("--retry-failed", action="store_true", help="Retry items from <output>/failed_downloads.jsonl")
    parser.add_argument("--non-interactive", action="store_true", help="Skip remaining interactive prompts")
    args = parser.parse_args()

    min_size_bytes = parse_size_arg(args.min_size)
    max_size_bytes = parse_size_arg(args.max_size)

    base_cfg = prompt_user_inputs(args)
    parsed_first = base_cfg["parsed_first"]

    ua = args.user_agent
    if not ua and any(k in base_cfg["base_url"].lower() for k in ("e621", "e926", "e6ai")):
        ua = "dd32_downloader/1.0 (personal archive client)"

    loaded_cookies = load_cookies_txt(base_cfg.get("cookies_path"))
    if loaded_cookies:
        print(f"Loaded {len(loaded_cookies)} cookie(s) from {base_cfg['cookies_path']}")

    client = HttpClient(
        base_url=base_cfg["base_url"],
        delay=args.delay,
        session_cookie=args.session_cookie,
        user_agent=ua,
        proxy=args.proxy,
        cookies=loaded_cookies,
    )
    archive = ArchiveDB(base_cfg["output_dir"] / ".dd32_archive.sqlite", enabled=not args.no_archive)

    include_exts: set[str] | None = (
        {e.strip().lower().lstrip(".") for e in args.ext.split(",") if e.strip()} if args.ext else None
    )
    if args.only:
        preset_exts = MEDIA_PRESETS[args.only]
        include_exts = preset_exts if include_exts is None else (include_exts & preset_exts)
    exclude_exts = {e.strip().lower().lstrip(".") for e in args.exclude_ext.split(",") if e.strip()} if args.exclude_ext else set()
    excluded_tags = {t.strip().lower().lstrip("-") for t in re.split(r"[\s,]+", args.exclude_tags or "") if t.strip().lstrip("-")}

    download_tasks: list[tuple[list[str], Path, str, str]] = []
    seen_dests: set[Path] = set()
    seen_keys: set[str] = set()
    smart_skipped = 0

    if args.retry_failed:
        fail_jsonl = base_cfg["output_dir"] / "failed_downloads.jsonl"
        if not fail_jsonl.exists():
            print(f"No failed_downloads.jsonl found in {base_cfg['output_dir']}.")
            archive.close()
            return
        for line in fail_jsonl.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            rec = json.loads(line)
            download_tasks.append((rec["urls"], Path(rec["dest"]), rec.get("file_key", ""), rec.get("post_key", "")))
    else:
        engine = args.engine if args.engine != "auto" else detect_engine(client.netloc, parsed_first, client)
        print(f"\nDetected engine: {engine} ({client.netloc})")

        if engine == "kemono":
            backend = KemonoBackend(client)
            url_parts = base_cfg["url_parts"]
            post_id = parsed_first["post_id"] if len(url_parts) == 1 else None
            creator_input = args.creator
            if not creator_input:
                parsed_creators = []
                for u in url_parts:
                    pu = parse_target_url(u)
                    if pu["service"] and pu["creator_id"]:
                        parsed_creators.append(f"{pu['service']}/{pu['creator_id']}")
                if parsed_creators:
                    creator_input = ", ".join(parsed_creators)

            service = args.service or (parsed_first["service"] if post_id else None)
            query = args.query or parsed_first["query"]
            tags_raw = args.tags

            if not post_id and not args.non_interactive:
                if not creator_input:
                    print("\nCreators (name, service/id, or URL -- comma-separated for multiple)")
                    creator_input = input("   Creators [leave blank for global search]: ").strip() or None
                if not service and not creator_input:
                    service = input("   Service (e.g. patreon, onlyfans, fansly, fanbox) [all]: ").strip() or None
                if tags_raw is None:
                    tags_raw = input("   Tags (comma/space-separated, -tag to exclude) [all]: ").strip()
                if not query:
                    query = input("   Search keywords [none]: ").strip() or None

            raw_tag_list = [t.strip() for t in re.split(r"[\s,]+", tags_raw or "") if t.strip()]
            tags = []
            for t in raw_tag_list:
                if t.startswith("-") and len(t) > 1:
                    excluded_tags.add(t[1:].lower())
                else:
                    tags.append(t)
            limit = prompt_limit(args, allow_prompt=not post_id)

            posts_to_process: list[tuple[str, dict[str, Any]]] = []
            if post_id and service and creator_input:
                _, cid, display_name = backend.resolve_creator(creator_input, service)
                print(f"\nFetching post {post_id}...")
                posts_to_process.append((display_name, backend.fetch_single_post(service, cid, post_id)))
            elif creator_input:
                for entry in [c.strip() for c in creator_input.split(",") if c.strip()]:
                    svc, cid, display_name = backend.resolve_creator(entry, service)
                    print(f"\nFetching posts for {display_name} ({svc}/{cid})...")
                    for p in backend.iter_posts(svc, cid, query, tags, limit, archive=archive, stop_on_existing=args.update):
                        posts_to_process.append((display_name, p))
            else:
                print("\nFetching posts from global index...")
                for p in backend.iter_posts(None, None, query, tags, limit, archive=archive, stop_on_existing=args.update):
                    if service and str(p.get("service", "")).lower() != service.lower():
                        continue
                    posts_to_process.append((str(p.get("user") or "unknown"), p))

            for creator_label, post in posts_to_process:
                raw_tags = post.get("tags") or []
                if isinstance(raw_tags, str):
                    raw_tags = [t.strip() for t in raw_tags.strip("{}").split(",") if t.strip()]
                post_tags = {str(t).lower() for t in raw_tags}
                if excluded_tags and (post_tags & excluded_tags):
                    continue

                svc = sanitize_filename(str(post.get("service") or "unknown"))
                creator_dir = sanitize_filename(creator_label)
                pid = sanitize_filename(str(post.get("id") or "0"))
                post_key = f"kemono:{client.netloc}:{pid}"
                target_dir = base_cfg["output_dir"] / svc / creator_dir

                if base_cfg["save_metadata"]:
                    target_dir.mkdir(parents=True, exist_ok=True)
                    meta_file = target_dir / f"{pid}_post.json"
                    if not meta_file.exists():
                        meta_file.write_text(json.dumps(post, indent=2, ensure_ascii=False), encoding="utf-8")
                    if post.get("content"):
                        txt_file = target_dir / f"{pid}_post.txt"
                        if not txt_file.exists():
                            txt_file.write_text(backend.format_post_text(post), encoding="utf-8")

                for idx, item in enumerate(backend.extract_media(post), start=1):
                    filename = sanitize_filename(item["name"] or f"file_{idx}", max_len=100, preserve_ext=True)
                    ext = Path(filename).suffix.lower().lstrip(".")
                    if (include_exts is not None and ext not in include_exts) or ext in exclude_exts:
                        continue
                    rel_path = item["path"] or ""
                    file_key = f"kemono:{rel_path}" if rel_path else ""
                    if file_key and (file_key in seen_keys or archive.has_file(file_key)):
                        smart_skipped += 1
                        continue
                    dest = target_dir / f"{pid}_{idx:02d}_{filename}"
                    if dest in seen_dests:
                        continue
                    urls = backend.build_candidate_urls(rel_path, item["name"], item["server"])
                    if urls:
                        seen_dests.add(dest)
                        if file_key:
                            seen_keys.add(file_key)
                        download_tasks.append((urls, dest, file_key, post_key))

        else:
            booru = BooruBackend(
                client,
                engine,
                api_key=base_cfg.get("api_key"),
                user_id=base_cfg.get("user_id"),
            )
            tags_str = args.tags if args.tags is not None else (parsed_first["tags"] or parsed_first["query"] or "")
            if not tags_str and not args.non_interactive:
                print("\nTags (space-separated, -tag to exclude)")
                tags_str = input("   Tags [all]: ").strip()
            if engine not in ("shimmie", "philomena"):
                existing_toks = set(tags_str.split())
                for ex_t in sorted(excluded_tags):
                    if f"-{ex_t}" not in existing_toks:
                        tags_str = f"{tags_str} -{ex_t}".strip()
            if engine == "philomena":
                tags_str = re.sub(r"\s+", " ", tags_str).strip()
            else:
                tags_str = re.sub(r"[,\s]+", " ", tags_str).strip()
            for tok in tags_str.split():
                if tok.startswith("-") and len(tok) > 1:
                    excluded_tags.add(tok[1:].lower())
            limit = prompt_limit(args, allow_prompt=True)

            print(f"\nFetching posts from {client.netloc} ({engine})...")
            try:
                posts = booru.fetch_posts(tags_str, limit, archive=archive, stop_on_existing=args.update)
            except RuntimeError as exc:
                if ("401" in str(exc) or "403" in str(exc)) and engine == "gelbooru":
                    print(
                        f"\nError: {client.netloc} returned {exc}. "
                        "Make sure you entered a valid User ID & API Key (and/or cookies.txt if behind Cloudflare).",
                        file=sys.stderr,
                    )
                    archive.close()
                    return
                raise
            tag_folder = sanitize_filename(tags_str.replace(" ", "_"), max_len=60) if tags_str else "all"
            target_dir = base_cfg["output_dir"] / sanitize_filename(client.netloc) / tag_folder

            for post in posts:
                if excluded_tags and (booru.get_post_tags(post) & excluded_tags):
                    continue
                if args.min_score is not None and booru.get_post_score(post) < args.min_score:
                    continue

                url, raw_filename, file_key = booru.extract_full_url_and_name(post)
                if not url:
                    continue
                filename = sanitize_filename(raw_filename, max_len=110, preserve_ext=True)
                ext = Path(filename).suffix.lower().lstrip(".")
                if ext != "bin" and ((include_exts is not None and ext not in include_exts) or ext in exclude_exts):
                    continue
                if file_key in seen_keys or archive.has_file(file_key):
                    smart_skipped += 1
                    continue
                dest = target_dir / filename
                if dest in seen_dests:
                    continue

                pid = sanitize_filename(str(post.get("id") or "0"))
                post_key = f"{engine}:{client.netloc}:{pid}"
                if base_cfg["save_metadata"]:
                    target_dir.mkdir(parents=True, exist_ok=True)
                    meta_file = target_dir / f"{pid}_post.json"
                    if not meta_file.exists():
                        meta_file.write_text(json.dumps(post, indent=2, ensure_ascii=False), encoding="utf-8")

                seen_dests.add(dest)
                seen_keys.add(file_key)
                download_tasks.append(([url], dest, file_key, post_key))

    if smart_skipped:
        print(f"Smart archive skipped {smart_skipped} already-archived/duplicate file(s).")

    if not download_tasks:
        print("Nothing new to download.")
        archive.close()
        return

    print(f"\nDownloading {len(download_tasks)} file(s) using {base_cfg['workers']} worker(s)...")
    stats = {"downloaded": 0, "skipped": 0, "filtered": 0, "failed": 0}
    failed_records: list[dict[str, Any]] = []
    total_bytes_downloaded = 0
    consecutive_timeouts = 0
    run_start = time.monotonic()
    stop_event = threading.Event()
    pool = ThreadPoolExecutor(max_workers=base_cfg["workers"])

    cli_progress = CliProgress(len(download_tasks))

    try:
        futures = {
            pool.submit(
                client.download_file,
                urls,
                dest,
                stop_event,
                cli_progress,
                min_size_bytes,
                max_size_bytes,
            ): (urls, dest, file_key, post_key)
            for urls, dest, file_key, post_key in download_tasks
        }
        for i, fut in enumerate(as_completed(futures), start=1):
            urls, dest, file_key, post_key = futures[fut]
            folder_label = dest.parent.name
            try:
                status, size_bytes, elapsed, dest = fut.result()
                stats[status] += 1
                consecutive_timeouts = 0
                if status == "downloaded":
                    total_bytes_downloaded += size_bytes
                    archive.record_file(file_key, post_key, dest, size_bytes)
                    speed_bps = size_bytes / elapsed
                    cli_progress.step(
                        f"+ [{i}/{len(download_tasks)}] {dest.name} "
                        f"({folder_label} | {format_size(size_bytes)} @ {format_size(int(speed_bps))}/s)"
                    )
                elif status == "skipped":
                    archive.record_file(file_key, post_key, dest, size_bytes)
                    cli_progress.step(
                        f"- [{i}/{len(download_tasks)}] {dest.name} (exists, {format_size(size_bytes)})"
                    )
                else:
                    cli_progress.step(
                        f"~ [{i}/{len(download_tasks)}] {dest.name} (filtered: {format_size(size_bytes)})"
                    )
            except Exception as exc:
                stats["failed"] += 1
                failed_records.append({
                    "dest": str(dest),
                    "urls": urls,
                    "file_key": file_key,
                    "post_key": post_key,
                    "error": str(exc),
                })
                cli_progress.step(
                    f"! [{i}/{len(download_tasks)}] {dest.name} ({folder_label}): {exc}"
                )
                if "timed out" in str(exc).lower() or "failed to connect" in str(exc).lower():
                    consecutive_timeouts += 1
                    if consecutive_timeouts >= 10 and stats["downloaded"] == 0:
                        stop_event.set()
                        pool.shutdown(wait=False, cancel_futures=True)
                        cli_progress.clear()
                        print(
                            "\nAborting: 10 consecutive CDN connection timeouts. "
                            "Try a VPN, pass --proxy, or use a mirror.",
                            file=sys.stderr,
                        )
                        break
                else:
                    consecutive_timeouts = 0
        cli_progress.clear()
    except KeyboardInterrupt:
        stop_event.set()
        pool.shutdown(wait=False, cancel_futures=True)
        cli_progress.clear()
        archive.close()
        print("\nInterrupted by user.", file=sys.stderr, flush=True)
        os._exit(130)
    finally:
        pool.shutdown(wait=False)
        archive.close()

    total_elapsed = max(time.monotonic() - run_start, 0.001)
    if failed_records:
        base_cfg["output_dir"].mkdir(parents=True, exist_ok=True)
        fail_txt = base_cfg["output_dir"] / "failed_downloads.txt"
        fail_jsonl = base_cfg["output_dir"] / "failed_downloads.jsonl"
        fail_txt.write_text(
            "\n".join(f"{r['dest']} | {r['error']}" for r in failed_records) + "\n",
            encoding="utf-8",
        )
        fail_jsonl.write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in failed_records) + "\n",
            encoding="utf-8",
        )
        print(f"\nSaved {len(failed_records)} failure(s) to {fail_txt} (rerun with --retry-failed)")

    print(
        f"\nDone in {total_elapsed:.1f}s! Downloaded: {stats['downloaded']} ({format_size(total_bytes_downloaded)}), "
        f"Skipped: {stats['skipped'] + smart_skipped}, Filtered: {stats['filtered']}, Failed: {stats['failed']}."
    )


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        print("\nInterrupted by user.", file=sys.stderr, flush=True)
        os._exit(130)