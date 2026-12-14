from __future__ import annotations

import asyncio
import hashlib
import logging
import random
import re
import time
from collections import OrderedDict
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from urllib.parse import quote, urljoin, urlparse

import httpx

from .llm import _is_disallowed_ip_host, detect_image_mime
from .store import MEME_MAX_FILE_BYTES, normalize_meme_tags

logger = logging.getLogger(__name__)

MEMECUB_SEARCH_URL = "https://memecub.com/api/v1/search"
CHINESEBQB_REPO = "zhaoolee/ChineseBQB"
CHINESEBQB_CONTENTS_URL = f"https://api.github.com/repos/{CHINESEBQB_REPO}/contents"

_ALLOWED_EXACT_HOSTS = frozenset(
    {
        "memecub.com",
        "www.memecub.com",
        "gpic.code-nav.cn",
        "raw.githubusercontent.com",
        "objects.githubusercontent.com",
        "media.githubusercontent.com",
        "cdn.jsdelivr.net",
        "fastly.jsdelivr.net",
    }
)
_ALLOWED_HOST_SUFFIXES = (
    ".memecub.com",
    ".code-nav.cn",
    ".githubusercontent.com",
)
_SUPPORTED_IMG_EXTS = frozenset({".gif", ".jpg", ".jpeg", ".png", ".webp"})
_SUPPORTED_IMG_MIMES = frozenset({"image/png", "image/jpeg", "image/gif", "image/webp"})
_QQ_PREFERRED_EXTS = frozenset({".gif", ".jpg", ".jpeg", ".png"})
_MIME_TO_EXT = {
    "image/png": ".png",
    "image/jpeg": ".jpg",
    "image/gif": ".gif",
    "image/webp": ".webp",
}

_BQB_SKIP_DIRS = frozenset(
    {
        ".github",
        ".git",
        "assets",
        "content",
        "docs",
        "layouts",
        "public",
        "scripts",
        "site",
        "static",
        "themes",
    }
)
_BQB_DIR_RE = re.compile(r"^(\d{2,4})([A-Za-z0-9-]*)_(.+)$")
_EMOJI_TRIM_RE = re.compile(r"[\U00010000-\U0010ffff\u2600-\u27bf\ufe0f\u200d]+")
_HEX_OR_NUM_RE = re.compile(r"^[0-9a-f_-]{1,}$", re.IGNORECASE)
_MEMECUB_PUNCT_STRIP = "。.,，、!！?？~～()（）[]【】<>《》\"'“”‘’#·•:：;；-_ \t\r\n"

_APPROVED_URL_TTL = 7200.0
_APPROVED_URL_MAX = 500
_SEARCH_CACHE_TTL = 600.0
_SEARCH_CACHE_MAX = 32
_BQB_CATS_TTL = 6 * 3600.0
_BQB_ITEMS_TTL = 2 * 3600.0
_BQB_ITEMS_MAX_CATS = 8
_MEMECUB_429_COOLDOWN = 1800.0


class RemoteMemeError(RuntimeError):
    """Raised when an upstream remote meme library request or download fails."""

    def __init__(self, message: str, *, status_code: int = 502) -> None:
        super().__init__(message)
        self.status_code = status_code


@dataclass(slots=True)
class RemoteMemeItem:
    source: str  # "memecub" | "chinesebqb"
    remote_id: str
    title: str
    url: str
    filename: str
    tags: str
    kind: str = ""
    width: int = 0
    height: int = 0
    size_bytes: int = 0
    commercial_use: bool | None = None

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "source": self.source,
            "remote_id": self.remote_id,
            "title": self.title,
            "url": self.url,
            "preview_url": f"/api/memes/remote/preview?url={quote(self.url, safe='')}",
            "filename": self.filename,
            "tags": self.tags,
            "kind": self.kind,
            "width": self.width,
            "height": self.height,
            "size_bytes": self.size_bytes,
            "commercial_use": self.commercial_use,
        }


@dataclass(slots=True)
class BQBCategory:
    dir_name: str
    code: str
    label: str
    tag_name: str

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "dir_name": self.dir_name,
            "code": self.code,
            "label": self.label,
            "tag_name": self.tag_name,
        }


def is_allowlisted_host(hostname: str) -> bool:
    host = (hostname or "").strip().lower().rstrip(".")
    if not host:
        return False
    if host in _ALLOWED_EXACT_HOSTS:
        return True
    return any(host.endswith(suf) for suf in _ALLOWED_HOST_SUFFIXES)


def _strip_emoji(text: str) -> str:
    return " ".join(_EMOJI_TRIM_RE.sub("", text or "").split()).strip()


def parse_bqb_category(dir_name: str) -> BQBCategory | None:
    """Convert a ChineseBQB folder like '010Cat_是喵星人啦🐱BQB' into a clean display label and tag."""
    name = (dir_name or "").strip()
    if not name or name.startswith(".") or name.lower() in _BQB_SKIP_DIRS:
        return None
    if "/" in name or "\\" in name or ".." in name:
        return None

    m = _BQB_DIR_RE.match(name)
    if m:
        code = m.group(1)
        tail = re.sub(r"BQB$", "", m.group(3), flags=re.IGNORECASE).strip("_- ")
        label = tail or m.group(2) or name
        tag_name = _strip_emoji(label).strip("_- ") or m.group(2) or label
        return BQBCategory(dir_name=name, code=code, label=label, tag_name=tag_name[:24])

    if "bqb" in name.lower():
        label = re.sub(r"BQB$", "", name, flags=re.IGNORECASE).strip("_- ") or name
        tag_name = _strip_emoji(label).strip("_- ") or label
        return BQBCategory(dir_name=name, code="", label=label, tag_name=tag_name[:24])

    return None


def extract_bqb_tags(filename: str, category_tag: str = "") -> str:
    """Derive clean Chinese emotion/meme tags from ChineseBQB filenames (no LLM vision call needed)."""
    stem = Path(filename or "").stem.strip()
    cat_clean = _strip_emoji(category_tag).strip("_- ")

    # Drop leading category prefix + serial number (e.g. '是喵星人啦00004-震惊猫')
    if cat_clean and stem.startswith(cat_clean):
        rest = stem[len(cat_clean) :].lstrip("0123456789-_ .")
        if rest:
            stem = rest
    stem = re.sub(r"^[^\u4e00-\u9fff]*?\d{3,}[-_ .]+", "", stem).strip()
    stem = re.sub(r"^\d{2,}[-_ .]+", "", stem).strip()
    stem = re.sub(r"[-_ .]*\d{4,}$", "", stem).strip()
    stem = _strip_emoji(stem).strip(_MEMECUB_PUNCT_STRIP)

    parts: list[str] = []
    if stem and not _HEX_OR_NUM_RE.match(stem):
        # Split long multi-part filenames if delimited by '-' or '_'
        sub_tokens = [s.strip(_MEMECUB_PUNCT_STRIP) for s in re.split(r"[-_—|]+", stem)]
        for tok in sub_tokens:
            if tok and not _HEX_OR_NUM_RE.match(tok):
                parts.append(tok[:24])
    if cat_clean and not _HEX_OR_NUM_RE.match(cat_clean):
        parts.append(cat_clean[:24])
    return normalize_meme_tags(", ".join(parts))


def extract_memecub_tags(title: str, query: str = "") -> str:
    """Derive clean comma-separated tags from MemeCub item title and search keyword."""
    parts: list[str] = []
    raw_title = (title or "").strip()
    if raw_title:
        # Extract parenthesized inner labels too, e.g. '。。。。（无语）' -> '无语'
        for piece in re.split(r"[()（）\[\]【】|/]+", raw_title):
            cleaned = piece.strip(_MEMECUB_PUNCT_STRIP)
            if cleaned and len(cleaned) >= 1:
                parts.append(cleaned[:24])
    for q_tok in re.split(r"[\s,，、]+", (query or "").strip()):
        qc = q_tok.strip(_MEMECUB_PUNCT_STRIP)
        if qc:
            parts.append(qc[:24])
    return normalize_meme_tags(", ".join(parts))


def _key_bucket(api_key: str) -> str:
    k = (api_key or "").strip()
    if not k:
        return "anon"
    return hashlib.sha256(k.encode("utf-8")).hexdigest()[:12]


def _safe_filename_from_url(url: str, fallback: str = "meme", ext: str = ".jpg") -> str:
    path_name = Path(urlparse(url).path).name
    candidate = (path_name or fallback or f"meme{ext}").strip()
    candidate = re.sub(r"[\x00-\x1f<>:\"/\\|?*]+", "_", candidate)[:120]
    if not candidate:
        return f"meme{ext}"
    if "." not in candidate:
        return f"{candidate}{ext}"
    return candidate


class RemoteMemeClient:
    """Async client for external meme libraries (MemeCub search API + ChineseBQB GitHub repo)."""

    def __init__(
        self,
        *,
        proxy: str = "",
        client: httpx.AsyncClient | None = None,
    ) -> None:
        self._owns_client = client is None
        self._client = client or httpx.AsyncClient(
            timeout=15.0,
            proxy=(proxy or None),
            follow_redirects=False,
            limits=httpx.Limits(max_connections=8, max_keepalive_connections=2, keepalive_expiry=15.0),
            headers={"User-Agent": "TinyRobots/0.2"},
        )
        self._approved_urls: OrderedDict[str, float] = OrderedDict()
        self._search_cache: OrderedDict[tuple[str, str, int, str], tuple[float, list[RemoteMemeItem], int]] = OrderedDict()
        self._bqb_cats_cache: tuple[float, list[BQBCategory]] | None = None
        self._bqb_items_cache: OrderedDict[str, tuple[float, list[RemoteMemeItem]]] = OrderedDict()
        self._memecub_cooldown: dict[str, float] = {}

    async def close(self) -> None:
        if self._owns_client:
            await self._client.aclose()

    def _approve_url(self, url: str) -> None:
        clean = (url or "").strip()
        if not clean.startswith("https://"):
            return
        now = time.monotonic()
        self._approved_urls[clean] = now + _APPROVED_URL_TTL
        self._approved_urls.move_to_end(clean)
        while len(self._approved_urls) > _APPROVED_URL_MAX:
            self._approved_urls.popitem(last=False)

    def _is_approved_url(self, url: str) -> bool:
        clean = (url or "").strip()
        parsed = urlparse(clean)
        if parsed.scheme.lower() != "https" or not parsed.hostname:
            return False
        if is_allowlisted_host(parsed.hostname):
            return True
        exp = self._approved_urls.get(clean)
        if exp is None:
            return False
        if time.monotonic() > exp:
            self._approved_urls.pop(clean, None)
            return False
        return True

    def get_memecub_cooldown_seconds(self, api_key: str = "") -> int:
        bucket = _key_bucket(api_key)
        until = self._memecub_cooldown.get(bucket, 0.0)
        rem = until - time.monotonic()
        if rem <= 0:
            self._memecub_cooldown.pop(bucket, None)
            return 0
        return int(rem)

    async def search_memecub(
        self,
        query: str,
        *,
        api_key: str = "",
        limit: int = 18,
        min_size: int = 120,
        kind: str = "",
        timeout_seconds: float = 12.0,
    ) -> tuple[list[RemoteMemeItem], int]:
        """Search MemeCub public HTTP API by Chinese/English emotion or character keyword."""
        q = " ".join((query or "").split()).strip()
        if not q:
            raise RemoteMemeError("请输入搜索关键词", status_code=400)
        q = q[:60]
        lim = max(1, min(36, int(limit)))
        clean_kind = (kind or "").strip().lower()
        if clean_kind not in ("", "gif", "meme", "emoji", "sticker"):
            clean_kind = ""

        key = (api_key or "").strip()
        bucket = _key_bucket(key)
        cache_key = (q.lower(), bucket, lim, clean_kind)
        now = time.monotonic()
        cached = self._search_cache.get(cache_key)
        if cached and (now - cached[0]) < _SEARCH_CACHE_TTL:
            self._search_cache.move_to_end(cache_key)
            for item in cached[1]:
                self._approve_url(item.url)
            return list(cached[1]), cached[2]

        cd = self.get_memecub_cooldown_seconds(key)
        if cd > 0:
            hint = "（可在控制台填入免费 MemeCub API Key 提升至 1000 次/月）" if not key else ""
            raise RemoteMemeError(f"MemeCub 搜索已触发限流，请约 {max(1, cd // 60)} 分钟后再试{hint}", status_code=429)

        params: dict[str, Any] = {
            "q": q,
            "limit": lim,
            "min_size": max(0, int(min_size)),
        }
        if clean_kind:
            params["kind"] = clean_kind
        headers = {"Accept": "application/json", "User-Agent": "TinyRobots/0.2"}
        if key:
            headers["Authorization"] = f"Bearer {key}"

        try:
            resp = await self._client.get(MEMECUB_SEARCH_URL, params=params, headers=headers, timeout=timeout_seconds)
        except httpx.TimeoutException as exc:
            raise RemoteMemeError("MemeCub 搜索超时，请稍后重试", status_code=504) from exc
        except httpx.HTTPError as exc:
            raise RemoteMemeError(f"MemeCub 网络请求失败：{type(exc).__name__}", status_code=502) from exc

        if resp.status_code == 429:
            self._memecub_cooldown[bucket] = time.monotonic() + _MEMECUB_429_COOLDOWN
            hint = "（免 Key 每日 20 次/IP，免费注册 API Key 可享 1000 次/月）" if not key else "（请检查 API Key 额度）"
            raise RemoteMemeError(f"MemeCub 触发今日/速率限额 (429){hint}", status_code=429)
        if resp.status_code == 401:
            raise RemoteMemeError("MemeCub API Key 无效或已过期 (401)", status_code=401)
        if resp.status_code >= 400:
            raise RemoteMemeError(f"MemeCub 接口返回错误 (HTTP {resp.status_code})", status_code=502)

        try:
            payload = resp.json()
        except ValueError as exc:
            raise RemoteMemeError("MemeCub 响应 JSON 解析失败", status_code=502) from exc

        raw_list = payload.get("data") if isinstance(payload, dict) else []
        total = int(payload.get("total") or 0) if isinstance(payload, dict) else 0
        items: list[RemoteMemeItem] = []
        seen_urls: set[str] = set()
        for row in raw_list if isinstance(raw_list, list) else []:
            if not isinstance(row, dict):
                continue
            url = str(row.get("url") or "").strip()
            if not url.startswith("https://") or url in seen_urls:
                continue
            seen_urls.add(url)
            rid = str(row.get("id") or hashlib.sha256(url.encode("utf-8")).hexdigest()[:12])
            title = str(row.get("title") or "").strip()[:100]
            item_kind = str(row.get("kind") or "").strip().lower()
            try:
                w = int(row.get("width") or 0)
                h = int(row.get("height") or 0)
            except (TypeError, ValueError):
                w, h = 0, 0
            lic = row.get("license") if isinstance(row.get("license"), dict) else {}
            comm = lic.get("commercial_use") if isinstance(lic.get("commercial_use"), bool) else None
            ext = Path(urlparse(url).path).suffix.lower()
            if ext not in _SUPPORTED_IMG_EXTS:
                ext = ".gif" if item_kind == "gif" else ".jpg"
            fname = _safe_filename_from_url(url, fallback=f"memecub-{rid}{ext}", ext=ext)
            tags = extract_memecub_tags(title, q)
            self._approve_url(url)
            items.append(
                RemoteMemeItem(
                    source="memecub",
                    remote_id=rid,
                    title=title or q,
                    url=url,
                    filename=fname,
                    tags=tags,
                    kind=item_kind or ext.lstrip("."),
                    width=w,
                    height=h,
                    commercial_use=comm,
                )
            )

        self._search_cache[cache_key] = (now, list(items), total or len(items))
        self._search_cache.move_to_end(cache_key)
        while len(self._search_cache) > _SEARCH_CACHE_MAX:
            self._search_cache.popitem(last=False)
        return items, (total or len(items))

    async def list_bqb_categories(
        self,
        *,
        force_refresh: bool = False,
        timeout_seconds: float = 15.0,
    ) -> list[BQBCategory]:
        """List categories in zhaoolee/ChineseBQB (cached 6h to stay well inside GitHub rate limits)."""
        now = time.monotonic()
        if not force_refresh and self._bqb_cats_cache and (now - self._bqb_cats_cache[0]) < _BQB_CATS_TTL:
            return list(self._bqb_cats_cache[1])

        headers = {"Accept": "application/vnd.github+json", "User-Agent": "TinyRobots/0.2"}
        try:
            resp = await self._client.get(CHINESEBQB_CONTENTS_URL, headers=headers, timeout=timeout_seconds)
        except httpx.TimeoutException as exc:
            raise RemoteMemeError("拉取 ChineseBQB 分类超时", status_code=504) from exc
        except httpx.HTTPError as exc:
            raise RemoteMemeError(f"拉取 ChineseBQB 分类失败：{type(exc).__name__}", status_code=502) from exc

        if resp.status_code == 403 and "rate limit" in resp.text.lower():
            if self._bqb_cats_cache:
                return list(self._bqb_cats_cache[1])
            raise RemoteMemeError("GitHub 匿名 API 触发每小时限额，请稍后再试", status_code=429)
        if resp.status_code >= 400:
            raise RemoteMemeError(f"GitHub 返回错误 (HTTP {resp.status_code})", status_code=502)

        try:
            data = resp.json()
        except ValueError as exc:
            raise RemoteMemeError("GitHub 分类响应解析失败", status_code=502) from exc

        cats: list[BQBCategory] = []
        for entry in data if isinstance(data, list) else []:
            if not isinstance(entry, dict) or entry.get("type") != "dir":
                continue
            parsed = parse_bqb_category(str(entry.get("name") or ""))
            if parsed is not None:
                cats.append(parsed)
        cats.sort(key=lambda c: (0 if c.code else 1, c.code, c.dir_name))
        self._bqb_cats_cache = (now, list(cats))
        return cats

    async def list_bqb_items(
        self,
        category_dir: str,
        *,
        query: str = "",
        limit: int = 24,
        offset: int = 0,
        shuffle: bool = False,
        force_refresh: bool = False,
        timeout_seconds: float = 15.0,
    ) -> tuple[list[RemoteMemeItem], int]:
        """List meme images inside a ChineseBQB category folder (cached 2h per category)."""
        cat_clean = (category_dir or "").strip()
        if not cat_clean or "/" in cat_clean or "\\" in cat_clean or ".." in cat_clean or any(ord(c) < 32 for c in cat_clean):
            raise RemoteMemeError("无效的 ChineseBQB 分类目录名", status_code=400)
        cat_meta = parse_bqb_category(cat_clean)
        cat_tag = cat_meta.tag_name if cat_meta else _strip_emoji(cat_clean)

        now = time.monotonic()
        cached = self._bqb_items_cache.get(cat_clean)
        if not force_refresh and cached and (now - cached[0]) < _BQB_ITEMS_TTL:
            self._bqb_items_cache.move_to_end(cat_clean)
            all_items = list(cached[1])
        else:
            url = f"{CHINESEBQB_CONTENTS_URL}/{quote(cat_clean, safe='')}"
            headers = {"Accept": "application/vnd.github+json", "User-Agent": "TinyRobots/0.2"}
            try:
                resp = await self._client.get(url, headers=headers, timeout=timeout_seconds)
            except httpx.TimeoutException as exc:
                raise RemoteMemeError("拉取 ChineseBQB 图片列表超时", status_code=504) from exc
            except httpx.HTTPError as exc:
                raise RemoteMemeError(f"拉取 ChineseBQB 图片列表失败：{type(exc).__name__}", status_code=502) from exc

            if resp.status_code == 404:
                raise RemoteMemeError("未找到该 ChineseBQB 分类", status_code=404)
            if resp.status_code == 403 and "rate limit" in resp.text.lower():
                if cached:
                    all_items = list(cached[1])
                else:
                    raise RemoteMemeError("GitHub 匿名 API 触发每小时限额，请稍后再试", status_code=429)
            elif resp.status_code >= 400:
                raise RemoteMemeError(f"GitHub 返回错误 (HTTP {resp.status_code})", status_code=502)
            else:
                try:
                    data = resp.json()
                except ValueError as exc:
                    raise RemoteMemeError("GitHub 目录响应解析失败", status_code=502) from exc

                all_items = []
                for entry in data if isinstance(data, list) else []:
                    if not isinstance(entry, dict) or entry.get("type") != "file":
                        continue
                    fname = str(entry.get("name") or "").strip()
                    ext = Path(fname).suffix.lower()
                    if ext not in _SUPPORTED_IMG_EXTS:
                        continue
                    try:
                        size = int(entry.get("size") or 0)
                    except (TypeError, ValueError):
                        size = 0
                    if size > MEME_MAX_FILE_BYTES:
                        continue
                    dl_url = str(entry.get("download_url") or "").strip()
                    if not dl_url.startswith("https://"):
                        dl_url = (
                            f"https://raw.githubusercontent.com/{CHINESEBQB_REPO}/master/"
                            f"{quote(cat_clean, safe='')}/{quote(fname, safe='')}"
                        )
                    tags = extract_bqb_tags(fname, cat_tag)
                    title = tags.split(",", 1)[0].strip() if tags else Path(fname).stem[:40]
                    sha = str(entry.get("sha") or hashlib.sha256(dl_url.encode("utf-8")).hexdigest()[:12])[:16]
                    all_items.append(
                        RemoteMemeItem(
                            source="chinesebqb",
                            remote_id=sha,
                            title=title,
                            url=dl_url,
                            filename=fname[:120],
                            tags=tags,
                            kind="gif" if ext == ".gif" else ext.lstrip("."),
                            size_bytes=size,
                            commercial_use=None,
                        )
                    )

                self._bqb_items_cache[cat_clean] = (now, list(all_items))
                self._bqb_items_cache.move_to_end(cat_clean)
                while len(self._bqb_items_cache) > _BQB_ITEMS_MAX_CATS:
                    self._bqb_items_cache.popitem(last=False)

        q = (query or "").strip().lower()
        if q:
            filtered = [
                it for it in all_items
                if q in it.tags.lower() or q in it.filename.lower() or q in it.title.lower()
            ]
        else:
            filtered = all_items

        total = len(filtered)
        lim = max(1, min(48, int(limit)))
        if shuffle:
            pool = list(filtered)
            random.shuffle(pool)
            page = pool[:lim]
        else:
            off = max(0, int(offset))
            page = filtered[off : off + lim]

        for it in page:
            self._approve_url(it.url)
        return page, total

    async def download_remote_image(
        self,
        url: str,
        *,
        filename: str = "",
        max_bytes: int = MEME_MAX_FILE_BYTES,
        timeout_seconds: float = 15.0,
    ) -> tuple[bytes, str, str]:
        """Download an approved HTTPS remote meme image with hop-by-hop SSRF and size checks."""
        cur_url = (url or "").strip()
        if not self._is_approved_url(cur_url):
            raise RemoteMemeError("拒绝访问未授权的外部图片域名", status_code=403)

        headers = {"User-Agent": "TinyRobots/0.2", "Accept": "image/*,*/*;q=0.8"}
        buf = bytearray()
        resp_mime = ""
        try:
            for hop in range(4):
                parsed = urlparse(cur_url)
                if parsed.scheme.lower() != "https" or not parsed.hostname:
                    raise RemoteMemeError("仅支持安全的 HTTPS 图片地址", status_code=400)
                if await asyncio.to_thread(_is_disallowed_ip_host, parsed.hostname):
                    raise RemoteMemeError("拒绝访问内网或本地图片地址", status_code=403)

                async with self._client.stream(
                    "GET",
                    cur_url,
                    headers=headers,
                    timeout=timeout_seconds,
                    follow_redirects=False,
                ) as resp:
                    if resp.status_code in (301, 302, 303, 307, 308):
                        loc = (resp.headers.get("location") or "").strip()
                        if not loc or hop >= 3:
                            raise RemoteMemeError("图片重定向次数过多或地址无效", status_code=502)
                        cur_url = urljoin(cur_url, loc)
                        continue
                    if resp.status_code >= 400:
                        raise RemoteMemeError(f"拉取远程图片失败 (HTTP {resp.status_code})", status_code=502)
                    cl = resp.headers.get("content-length")
                    if cl and cl.isdigit() and int(cl) > max_bytes:
                        raise RemoteMemeError(f"图片超过 {max_bytes // (1024 * 1024)}MB 限制", status_code=400)
                    resp_mime = resp.headers.get("content-type", "")
                    buf.clear()
                    async for chunk in resp.aiter_bytes(chunk_size=65536):
                        buf.extend(chunk)
                        if len(buf) > max_bytes:
                            raise RemoteMemeError(f"图片超过 {max_bytes // (1024 * 1024)}MB 限制", status_code=400)
                    break
        except RemoteMemeError:
            raise
        except httpx.TimeoutException as exc:
            raise RemoteMemeError("下载远程图片超时", status_code=504) from exc
        except httpx.HTTPError as exc:
            raise RemoteMemeError(f"下载远程图片失败：{type(exc).__name__}", status_code=502) from exc

        raw = bytes(buf)
        if not raw:
            raise RemoteMemeError("下载到的图片为空", status_code=502)

        mime = detect_image_mime(raw, declared_mime=resp_mime, filename=filename or cur_url)
        if mime not in _SUPPORTED_IMG_MIMES:
            raise RemoteMemeError(f"不支持的图片格式（{mime or resp_mime or 'unknown'}）", status_code=400)

        ext = _MIME_TO_EXT[mime]
        resolved_name = _safe_filename_from_url(cur_url, fallback=filename or f"meme{ext}", ext=ext)
        if filename.strip():
            base_fn = Path(filename.strip()).name[:120]
            if base_fn:
                resolved_name = base_fn if Path(base_fn).suffix.lower() in _SUPPORTED_IMG_EXTS else f"{base_fn}{ext}"
        return raw, mime, resolved_name

    async def fetch_online_meme_for_chat(
        self,
        query: str,
        *,
        api_key: str = "",
    ) -> tuple[bytes, str, str, str] | None:
        """Best-effort live MemeCub lookup for QQ chat. Returns (bytes, mime, filename, tags) or None."""
        q = " ".join((query or "").split()).strip()
        if not q:
            return None
        if self.get_memecub_cooldown_seconds(api_key) > 0:
            return None

        try:
            items, _ = await self.search_memecub(q, api_key=api_key, limit=8, min_size=120, timeout_seconds=8.0)
        except RemoteMemeError as exc:
            logger.info("Live MemeCub search skipped for %r: %s", q, exc)
            return None
        if not items:
            return None

        # Prefer QQ-native formats (GIF / JPG / PNG) before WEBP
        preferred = [
            it for it in items
            if Path(urlparse(it.url).path).suffix.lower() in _QQ_PREFERRED_EXTS or it.kind in ("gif", "meme")
        ]
        pool = (preferred or items)[:5]
        # Add mild randomness among top matches so repeated moods stay fresh
        top_slice = list(pool[:4])
        random.shuffle(top_slice)
        candidates = top_slice + pool[4:]

        for cand in candidates[:2]:
            try:
                raw, mime, fname = await self.download_remote_image(
                    cand.url,
                    filename=cand.filename,
                    max_bytes=MEME_MAX_FILE_BYTES,
                    timeout_seconds=8.0,
                )
            except RemoteMemeError as exc:
                logger.debug("Live meme download failed (%s): %s", cand.url, exc)
                continue
            tags = cand.tags or normalize_meme_tags(q)
            return raw, mime, fname, tags
        return None
