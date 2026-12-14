from __future__ import annotations

from typing import Any

import httpx

from ..matcher import clean_text, extract_tweet_id, normalize_url
from ..models import Confidence, ResetEvent
from .base import BaseFetcher, parse_timestamp


class AntigravityResetsFetcher(BaseFetcher):
    """Fetcher for https://antigravity-resets.com/api/v1/resets (keyless public JSON API)."""

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        payload = response.json()
        rows: list[dict[str, Any]] = payload.get("resets") or []
        only_verified = bool(self.source.options.get("only_verified", False))
        events: list[ResetEvent] = []

        for item in rows:
            if not isinstance(item, dict):
                continue
            item_id = str(item.get("id") or item.get("tweetId") or "").strip()
            if not item_id:
                continue

            judge = item.get("judgeSummary") if isinstance(item.get("judgeSummary"), dict) else {}
            consensus = str(judge.get("consensus") or "").lower()
            if only_verified and consensus not in ("unanimous", "verified", "manual"):
                continue

            summary_obj = item.get("summary") if isinstance(item.get("summary"), dict) else {}
            i18n_obj = item.get("textI18n") if isinstance(item.get("textI18n"), dict) else {}

            zh_summary = clean_text(summary_obj.get("zh-CN") or summary_obj.get("en") or "", max_len=240)
            zh_quote = clean_text(i18n_obj.get("zh-CN") or item.get("quoteText") or "", max_len=500)

            models = item.get("models")
            scope = " / ".join(str(m) for m in models) if isinstance(models, list) and models else ""
            title = zh_summary or (f"Antigravity {scope} 额度重置".strip() if scope else "Antigravity 全局额度重置")
            summary = zh_quote if zh_quote and zh_quote != title else zh_summary

            url = str(item.get("url") or "").strip()
            tweet_id = str(item.get("tweetId") or "").strip() or extract_tweet_id(url)
            author_handle = str(item.get("authorHandle") or "").strip()
            author_name = str(item.get("authorName") or "").strip()
            author = author_handle or author_name

            published_at, is_fb = parse_timestamp(item.get("timestamp"))
            event_kind = str(item.get("type") or "regular").strip().lower()
            confidence: Confidence = "high" if (not consensus or consensus in ("unanimous", "verified", "manual")) else "medium"

            events.append(
                ResetEvent(
                    fingerprint=f"{self.source.name}:{item_id}",
                    source_name=self.source.name,
                    source_label=self.source.label,
                    tier=self.source.tier,
                    product="antigravity",
                    title=title,
                    summary=summary,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=url,
                    original_url=url,
                    canonical_url=normalize_url(url),
                    tweet_id=tweet_id,
                    author=author,
                    event_kind=event_kind,
                    scope=scope,
                    confidence=confidence,
                    attribution="antigravity-resets",
                    match_reasons=["dedicated_tracker", f"consensus:{consensus or 'n/a'}"],
                    extra={"thanks_count": item.get("thanksCount")},
                )
            )

        return events, len(rows)
