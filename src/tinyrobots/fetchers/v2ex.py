from __future__ import annotations

from typing import Any

import httpx

from ..matcher import clean_text, extract_tweet_id, match_reset_announcement, normalize_url
from ..models import Product, ResetEvent
from .base import BaseFetcher, parse_timestamp


class V2EXFetcher(BaseFetcher):
    """Fetcher for V2EX public latest topics JSON API."""

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        rows = response.json()
        if not isinstance(rows, list):
            return [], 0

        default_product = self.source.options.get("default_product")
        dp: Product | None = str(default_product).lower() if default_product else None  # type: ignore[assignment]
        events: list[ResetEvent] = []

        for item in rows:
            if not isinstance(item, dict):
                continue
            topic_id = str(item.get("id") or "").strip()
            if not topic_id:
                continue

            title = clean_text(item.get("title") or "", max_len=200)
            content = clean_text(item.get("content") or "", max_len=450)
            outcome = match_reset_announcement(
                title=title,
                summary=content,
                tier=self.source.tier,
                default_product=dp,
            )
            if not outcome.matched:
                continue

            url = str(item.get("url") or f"https://www.v2ex.com/t/{topic_id}").strip()
            member = item.get("member") if isinstance(item.get("member"), dict) else {}
            author = str(member.get("username") or "").strip()
            node = item.get("node") if isinstance(item.get("node"), dict) else {}
            node_title = str(node.get("title") or "").strip()
            published_at, is_fb = parse_timestamp(item.get("created"))

            events.append(
                ResetEvent(
                    fingerprint=f"{self.source.name}:{topic_id}",
                    source_name=self.source.name,
                    source_label=f"{self.source.label} ({node_title})" if node_title else self.source.label,
                    tier=self.source.tier,
                    product=outcome.product,
                    title=title,
                    summary=content,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=url,
                    original_url=url,
                    canonical_url=normalize_url(url),
                    tweet_id=extract_tweet_id(content, url),
                    author=author,
                    event_kind="announcement",
                    confidence=outcome.confidence,
                    match_reasons=outcome.reasons,
                )
            )

        return events, len(rows)
