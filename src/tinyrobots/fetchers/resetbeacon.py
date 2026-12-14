from __future__ import annotations

from typing import Any
from urllib.parse import urljoin

import httpx

from ..matcher import clean_text, extract_tweet_id, normalize_url
from ..models import Confidence, ResetEvent
from .base import BaseFetcher, parse_timestamp

_SCOPE_LABELS = {
    "all": "全量额度",
    "model": "指定模型",
    "plan": "指定套餐",
    "partial": "部分用户",
}


class ResetBeaconFetcher(BaseFetcher):
    """Fetcher for https://resetbeacon.com/api/history (source-backed Codex reset history)."""

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        payload = response.json()
        rows: list[dict[str, Any]] = payload.get("items") or []
        notify_on_change = bool(self.source.options.get("notify_on_status_change", True))
        raw_kinds = self.source.options.get("include_event_kinds")
        allowed_kinds = {str(k).strip().lower() for k in raw_kinds} if isinstance(raw_kinds, list) and raw_kinds else None

        events: list[ResetEvent] = []
        base_site = "https://resetbeacon.com"

        for item in rows:
            if not isinstance(item, dict):
                continue
            item_id = str(item.get("id") or "").strip()
            if not item_id:
                continue

            event_kind = str(item.get("eventKind") or item.get("kind") or "announcement").strip().lower()
            if allowed_kinds is not None and event_kind not in allowed_kinds:
                continue

            status = str(item.get("status") or "").strip().lower()
            fulfilled_by = item.get("fulfilledBy")
            superseded_by = item.get("supersededBy")

            # Avoid firing a duplicate update when a scheduled item is marked completed
            # solely because a separate fulfilling completion item has been published.
            if notify_on_change and not fulfilled_by and not superseded_by:
                fingerprint = f"{self.source.name}:{item_id}:{event_kind}:{status}"
            else:
                fingerprint = f"{self.source.name}:{item_id}"

            summary_short = clean_text(
                item.get("operativeSentence") or item.get("summary") or "",
                max_len=200,
            )
            summary_full = clean_text(item.get("summaryFull") or item.get("summary") or "", max_len=450)
            public_note = clean_text(item.get("publicNote") or "", max_len=160)
            if public_note and public_note not in summary_full:
                summary_full = f"{summary_full}（备注：{public_note}）" if summary_full else public_note

            raw_scope = str(item.get("scope") or "").strip().lower()
            scope = _SCOPE_LABELS.get(raw_scope, raw_scope)
            raw_kind = str(item.get("kind") or "").strip().lower()
            if raw_kind == "banked":
                scope = f"{scope} / 可留存重置卡" if scope else "可留存重置卡"

            sources = item.get("sources") if isinstance(item.get("sources"), list) else []
            primary_source_url = ""
            if sources and isinstance(sources[0], dict):
                primary_source_url = str(sources[0].get("url") or "").strip()

            evidence_rel = str(item.get("evidenceUrl") or "").strip()
            evidence_url = urljoin(base_site, evidence_rel) if evidence_rel else ""
            link_url = primary_source_url or evidence_url
            tweet_id = extract_tweet_id(primary_source_url, str(item.get("contextUrl") or ""))
            if not tweet_id and item_id.isdigit() and len(item_id) >= 15:
                tweet_id = item_id

            author = ""
            if primary_source_url and "x.com/" in primary_source_url.lower():
                parts = primary_source_url.split("/")
                try:
                    x_idx = next(i for i, p in enumerate(parts) if p.lower() in ("x.com", "twitter.com"))
                    if x_idx + 1 < len(parts):
                        author = f"@{parts[x_idx + 1]}"
                except StopIteration:
                    pass

            published_at, is_fb = parse_timestamp(item.get("announcedAt") or item.get("date"))
            evidence_class = str(item.get("evidenceClass") or "").lower()
            confidence: Confidence = "high" if evidence_class in ("named_public_source", "official", "") else "medium"

            title = summary_short or f"Codex 重置事件 ({event_kind})"
            extra: dict[str, Any] = {
                "phase": item.get("phase"),
                "status": status,
                "kind": item.get("kind"),
                "target_at": item.get("targetAt"),
                "resolved_at": item.get("resolvedAt"),
            }

            events.append(
                ResetEvent(
                    fingerprint=fingerprint,
                    source_name=self.source.name,
                    source_label=self.source.label,
                    tier=self.source.tier,
                    product="codex",
                    title=title,
                    summary=summary_full,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=evidence_url or link_url,
                    original_url=primary_source_url or evidence_url,
                    canonical_url=normalize_url(primary_source_url or evidence_url),
                    tweet_id=tweet_id,
                    author=author,
                    event_kind=event_kind,
                    scope=scope,
                    confidence=confidence,
                    attribution="Reset Beacon",
                    match_reasons=["dedicated_tracker", f"kind:{event_kind}", f"status:{status or 'n/a'}"],
                    extra=extra,
                )
            )

        return events, len(rows)
