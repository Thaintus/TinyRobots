from __future__ import annotations

import hashlib
from typing import Any

import httpx

from ..matcher import clean_text, extract_tweet_id, match_reset_announcement, normalize_url
from ..models import Confidence, Product, ResetEvent
from ..store import SourceState
from .base import BaseFetcher, parse_timestamp


def _dig(obj: Any, dotted_path: str) -> Any:
    if not dotted_path:
        return obj
    cur = obj
    for part in dotted_path.split("."):
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        elif isinstance(cur, list) and part.isdigit() and int(part) < len(cur):
            cur = cur[int(part)]
        else:
            return None
    return cur


class JsonApiFetcher(BaseFetcher):
    """Configurable generic JSON list API fetcher for custom/backup reset trackers."""

    def build_headers(self, state: SourceState | None) -> dict[str, str]:
        headers = super().build_headers(state)
        headers["Accept"] = "application/json"
        return headers

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        payload = response.json()
        items_path = str(self.source.options.get("items_path", "") or "").strip()
        rows = _dig(payload, items_path) if items_path else payload
        if not isinstance(rows, list):
            return [], 0

        id_field = str(self.source.options.get("id_field", "id"))
        title_field = str(self.source.options.get("title_field", "title"))
        summary_field = str(self.source.options.get("summary_field", "summary"))
        url_field = str(self.source.options.get("url_field", "url"))
        time_field = str(self.source.options.get("time_field", "timestamp"))
        author_field = str(self.source.options.get("author_field", "author"))
        kind_field = str(self.source.options.get("kind_field", "type"))

        skip_filter = bool(self.source.options.get("skip_keyword_filter", False))
        dp_raw = self.source.options.get("default_product")
        dp: Product | None = str(dp_raw).strip().lower() if dp_raw else None  # type: ignore[assignment]

        events: list[ResetEvent] = []
        for item in rows:
            if not isinstance(item, dict):
                continue
            title_val = _dig(item, title_field)
            summary_val = _dig(item, summary_field)
            if isinstance(summary_val, dict):
                summary_val = summary_val.get("zh-CN") or summary_val.get("en") or ""
            title = clean_text(str(title_val or ""), max_len=200)
            summary = clean_text(str(summary_val or ""), max_len=450)
            url = str(_dig(item, url_field) or "").strip()
            author = clean_text(str(_dig(item, author_field) or ""), max_len=80)
            raw_id = str(_dig(item, id_field) or url or title).strip()
            if not raw_id:
                continue
            if len(raw_id) > 120:
                raw_id = hashlib.sha256(raw_id.encode("utf-8")).hexdigest()[:24]

            if skip_filter:
                product: Product = dp or "unknown"
                confidence: Confidence = "high" if self.source.tier == "official" else "medium"
                reasons = ["skip_keyword_filter"]
            else:
                outcome = match_reset_announcement(
                    title=title,
                    summary=summary,
                    tier=self.source.tier,
                    default_product=dp,
                )
                if not outcome.matched:
                    continue
                product = outcome.product
                confidence = outcome.confidence
                reasons = outcome.reasons

            published_at, is_fb = parse_timestamp(_dig(item, time_field))
            event_kind = str(_dig(item, kind_field) or "announcement").strip().lower()

            events.append(
                ResetEvent(
                    fingerprint=f"{self.source.name}:{raw_id}",
                    source_name=self.source.name,
                    source_label=self.source.label,
                    tier=self.source.tier,
                    product=product,
                    title=title or summary[:120] or f"{product} 重置通知",
                    summary=summary,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=url,
                    original_url=url,
                    canonical_url=normalize_url(url),
                    tweet_id=extract_tweet_id(url, summary),
                    author=author,
                    event_kind=event_kind,
                    confidence=confidence,
                    match_reasons=reasons,
                )
            )

        return events, len(rows)
