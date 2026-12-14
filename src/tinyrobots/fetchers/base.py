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
            resp = await client.get(url, params=params, headers=headers, follow_redirects=True)
            elapsed_ms = int((time.perf_counter() - started) * 1000)

            if resp.status_code == 304:
                return FetchResult(
                    source_name=self.source.name,
                    not_modified=True,
                    etag=resp.headers.get("etag") or (state.etag if state else None),
                    last_modified=resp.headers.get("last-modified") or (state.last_modified if state else None),
                    duration_ms=elapsed_ms,
                )

            if resp.status_code >= 400:
                snippet = resp.text[:200].replace("\n", " ").strip()
                return FetchResult(
                    source_name=self.source.name,
                    error=f"HTTP {resp.status_code}: {snippet}" if snippet else f"HTTP {resp.status_code}",
                    duration_ms=elapsed_ms,
                )

            if len(resp.content) > MAX_RESPONSE_BYTES:
                return FetchResult(
                    source_name=self.source.name,
                    error=f"Response too large ({len(resp.content)} bytes > {MAX_RESPONSE_BYTES})",
                    duration_ms=elapsed_ms,
                )

            events, raw_count = self.parse_response(resp)
            return FetchResult(
                source_name=self.source.name,
                events=events,
                etag=resp.headers.get("etag"),
                last_modified=resp.headers.get("last-modified"),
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
