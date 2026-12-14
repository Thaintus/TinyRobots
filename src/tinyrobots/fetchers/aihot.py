from __future__ import annotations

from typing import Any

import httpx

from ..matcher import clean_text, extract_tweet_id, match_reset_announcement, normalize_url
from ..models import Product, ResetEvent
from ..store import SourceState
from .base import BaseFetcher, parse_timestamp


class AIHotFetcher(BaseFetcher):
    """Fetcher for AIHOT public read-only v1 API (gzip required, supports ETag)."""

    def build_params(self) -> dict[str, Any]:
        params: dict[str, Any] = {
            "mode": str(self.source.options.get("mode", "all")),
            "window": str(self.source.options.get("window", "24h")),
            "by": str(self.source.options.get("by", "timeline")),
            "limit": int(self.source.options.get("limit", 20)),
        }
        query = str(self.source.options.get("query", "") or "").strip()
        if query:
            params["q"] = query
        category = str(self.source.options.get("category", "") or "").strip()
        if category:
            params["category"] = category
        return params

    def build_headers(self, state: SourceState | None) -> dict[str, str]:
        headers = super().build_headers(state)
        headers["Accept"] = "application/json"
        # AIHOT requires Accept-Encoding: gzip or br (otherwise returns HTTP 406)
        headers["Accept-Encoding"] = "gzip, deflate"
        return headers

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        payload = response.json()
        rows: list[dict[str, Any]] = payload.get("items") or []
        default_product = self.source.options.get("default_product")
        dp: Product | None = str(default_product).lower() if default_product else None  # type: ignore[assignment]
        skip_filter = bool(self.source.options.get("skip_keyword_filter", False))

        events: list[ResetEvent] = []
        for item in rows:
            if not isinstance(item, dict):
                continue
            item_id = str(item.get("id") or "").strip()
            if not item_id:
                continue

            title = clean_text(item.get("title") or "", max_len=200)
            original_title = clean_text(item.get("originalTitle") or "", max_len=200)
            summary = clean_text(item.get("summary") or "", max_len=450)
            match_body = f"{original_title}\n{summary}".strip()

            if skip_filter:
                product: Product = dp or "unknown"
                confidence = "medium"
                reasons = ["skip_keyword_filter"]
            else:
                match_title = (
                    f"{title} {original_title}".strip()
                    if (original_title and original_title not in title)
                    else (title or original_title)
                )
                outcome = match_reset_announcement(
                    title=match_title,
                    summary=summary,
                    tier=self.source.tier,
                    default_product=dp,
                )
                if not outcome.matched:
                    continue
                product = outcome.product
                confidence = outcome.confidence
                reasons = outcome.reasons

            links = item.get("links") if isinstance(item.get("links"), dict) else {}
            aihot_url = str(links.get("aihot") or "").strip()
            original_url = str(links.get("original") or "").strip()
            source_obj = item.get("source") if isinstance(item.get("source"), dict) else {}
            origin_name = clean_text(source_obj.get("name") or "", max_len=80)

            pub_raw = item.get("publishedAt")
            disc_raw = item.get("discoveredAt")
            if pub_raw:
                published_at, is_fb = parse_timestamp(pub_raw)
            else:
                published_at, _ = parse_timestamp(disc_raw)
                is_fb = True

            tweet_id = extract_tweet_id(original_url, aihot_url)
            canonical = normalize_url(original_url or aihot_url)

            events.append(
                ResetEvent(
                    fingerprint=f"{self.source.name}:{item_id}",
                    source_name=self.source.name,
                    source_label=f"{self.source.label} / {origin_name}" if origin_name else self.source.label,
                    tier=self.source.tier,
                    product=product,
                    title=title or original_title,
                    summary=summary,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=aihot_url or original_url,
                    original_url=original_url,
                    canonical_url=canonical,
                    tweet_id=tweet_id,
                    author=origin_name,
                    event_kind="announcement",
                    confidence=confidence,  # type: ignore[arg-type]
                    attribution="AIHOT",
                    match_reasons=reasons,
                    extra={"score": item.get("score"), "selected": item.get("selected"), "category": item.get("category")},
                )
            )

        return events, len(rows)
