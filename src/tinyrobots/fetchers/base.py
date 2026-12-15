from __future__ import annotations

import time
from abc import ABC, abstractmethod
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from typing import Any

import httpx

from ..config import SourceConfig
from ..models import FetchResult, ResetEvent, ensure_utc
from ..store import SourceState

DEFAULT_USER_AGENT = "TinyRobots/0.2 (+https://github.com/Thaintus/TinyRobots)"
MAX_RESPONSE_BYTES = 5 * 1024 * 1024  # 5 MiB safety cap


def parse_timestamp(value: Any, *, fallback: datetime | None = None) -> tuple[datetime, bool]:
    """Parse ISO-8601, RFC-2822, or Unix epoch timestamp.

    Returns (utc_datetime, used_fallback).
    """
    if value is None or value == "":
        return ensure_utc(fallback), True

    if isinstance(value, (int, float)):
        ts = float(value)
        if ts > 1e12:  # milliseconds
            ts /= 1000.0
        try:
            return datetime.fromtimestamp(ts, tz=timezone.utc), False
        except (OSError, OverflowError, ValueError):
            return ensure_utc(fallback), True

    text = str(value).strip()
    if not text:
        return ensure_utc(fallback), True

    if text.isdigit():
        return parse_timestamp(int(text), fallback=fallback)

    # Try ISO 8601
    try:
        iso = text[:-1] + "+00:00" if text.endswith("Z") else text
        return ensure_utc(datetime.fromisoformat(iso)), False
    except ValueError:
        pass

    # Try RFC 2822 (RSS pubDate)
    try:
        return ensure_utc(parsedate_to_datetime(text)), False
    except (TypeError, ValueError, IndexError):
        pass

    return ensure_utc(fallback), True


class BaseFetcher(ABC):
    """Base HTTP fetcher with ETag / Last-Modified caching and isolated error handling."""

    def __init__(self, source: SourceConfig) -> None:
        self.source = source

    def build_request_url(self) -> str:
        return self.source.url

    def build_params(self) -> dict[str, Any] | None:
        return None

    def build_headers(self, state: SourceState | None) -> dict[str, str]:
        headers: dict[str, str] = {
            "User-Agent": str(self.source.options.get("user_agent") or DEFAULT_USER_AGENT),
            "Accept-Encoding": "gzip, deflate",
        }
        if state:
            if state.etag:
                headers["If-None-Match"] = state.etag
            if state.last_modified:
                headers["If-Modified-Since"] = state.last_modified
        extra_headers = self.source.options.get("headers")
        if isinstance(extra_headers, dict):
            for k, v in extra_headers.items():
                headers[str(k)] = str(v)
        return headers

    async def fetch(self, client: httpx.AsyncClient, state: SourceState | None = None) -> FetchResult:
        started = time.perf_counter()
        url = self.build_request_url()
        params = self.build_params()
        headers = self.build_headers(state)

        try:
            async with client.stream("GET", url, params=params, headers=headers, follow_redirects=True) as resp:
                if resp.status_code == 304:
                    elapsed_ms = int((time.perf_counter() - started) * 1000)
                    return FetchResult(
                        source_name=self.source.name,
                        not_modified=True,
                        etag=resp.headers.get("etag") or (state.etag if state else None),
                        last_modified=resp.headers.get("last-modified") or (state.last_modified if state else None),
                        duration_ms=elapsed_ms,
                    )

                if resp.status_code >= 400:
                    err_buf = bytearray()
                    async for chunk in resp.aiter_bytes(chunk_size=4096):
                        err_buf.extend(chunk)
                        if len(err_buf) >= 1024:
                            break
                    elapsed_ms = int((time.perf_counter() - started) * 1000)
                    snippet = err_buf[:512].decode("utf-8", errors="replace")[:200].replace("\n", " ").strip()
                    return FetchResult(
                        source_name=self.source.name,
                        error=f"HTTP {resp.status_code}: {snippet}" if snippet else f"HTTP {resp.status_code}",
                        duration_ms=elapsed_ms,
                    )

                cl = resp.headers.get("content-length")
                if cl and cl.isdigit() and int(cl) > MAX_RESPONSE_BYTES:
                    elapsed_ms = int((time.perf_counter() - started) * 1000)
                    return FetchResult(
                        source_name=self.source.name,
                        error=f"Response too large ({int(cl)} bytes > {MAX_RESPONSE_BYTES})",
                        duration_ms=elapsed_ms,
                    )

                buf = bytearray()
                async for chunk in resp.aiter_bytes(chunk_size=65536):
                    buf.extend(chunk)
                    if len(buf) > MAX_RESPONSE_BYTES:
                        elapsed_ms = int((time.perf_counter() - started) * 1000)
                        return FetchResult(
                            source_name=self.source.name,
                            error=f"Response too large (>{MAX_RESPONSE_BYTES} bytes)",
                            duration_ms=elapsed_ms,
                        )
                elapsed_ms = int((time.perf_counter() - started) * 1000)
                etag = resp.headers.get("etag")
                last_modified = resp.headers.get("last-modified")
                # aiter_bytes() already decoded gzip/deflate; omit content-encoding so Response doesn't double-decode
                clean_headers = [
                    (k, v)
                    for k, v in resp.headers.multi_items()
                    if k.lower() not in ("content-encoding", "content-length", "transfer-encoding")
                ]
                built_resp = httpx.Response(
                    status_code=resp.status_code,
                    headers=clean_headers,
                    content=bytes(buf),
                    request=resp.request,
                )
                buf.clear()

            events, raw_count = self.parse_response(built_resp)
            return FetchResult(
                source_name=self.source.name,
                events=events,
                etag=etag,
                last_modified=last_modified,
                raw_count=raw_count,
                duration_ms=elapsed_ms,
            )
        except httpx.HTTPError as exc:
            elapsed_ms = int((time.perf_counter() - started) * 1000)
            return FetchResult(
                source_name=self.source.name,
                error=f"{type(exc).__name__}: {exc}",
                duration_ms=elapsed_ms,
            )
        except Exception as exc:
            elapsed_ms = int((time.perf_counter() - started) * 1000)
            return FetchResult(
                source_name=self.source.name,
                error=f"Parse error ({type(exc).__name__}): {exc}",
                duration_ms=elapsed_ms,
            )

    @abstractmethod
    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        """Parse an HTTP 200 response into (matched_events, raw_item_count)."""
