from __future__ import annotations

import re
from datetime import datetime, timedelta, timezone, tzinfo
from functools import lru_cache
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from .models import EVENT_KIND_LABELS, PRODUCT_LABELS, ResetEvent

_URL_RE = re.compile(r"https?://\S+", re.IGNORECASE)
_MAX_QQ_TEXT_LEN = 1200


@lru_cache(maxsize=16)
def get_zone(tz_name: str) -> tzinfo:
    try:
        return ZoneInfo(tz_name)
    except ZoneInfoNotFoundError:
        if tz_name in ("Asia/Shanghai", "Asia/Chongqing", "Asia/Hong_Kong", "Asia/Taipei", "PRC"):
            return timezone(timedelta(hours=8))
        return timezone.utc


def format_local_time(dt: datetime, tz_name: str = "Asia/Shanghai") -> str:
    tz = get_zone(tz_name)
    local_dt = dt.astimezone(tz)
    label = "北京时间" if tz_name == "Asia/Shanghai" else tz_name
    return f"{local_dt.strftime('%Y-%m-%d %H:%M')} ({label})"


def _strip_urls(text: str) -> str:
    cleaned = _URL_RE.sub("", text)
    return re.sub(r"[ \t]{2,}", " ", cleaned).strip()


def format_event_message(
    event: ResetEvent,
    *,
    tz_name: str = "Asia/Shanghai",
    url_mode: str = "omit",
) -> str:
    """Render a concise, readable Chinese notification message for QQ Bot."""
    product_label = PRODUCT_LABELS.get(event.product, event.product)
    tier_tag = "权威" if event.tier == "official" else "社区"
    kind_label = EVENT_KIND_LABELS.get(event.event_kind, event.event_kind or "重置动态")

    lines: list[str] = [f"【{product_label} 额度重置 · {tier_tag}】"]

    meta_parts = [f"状态：{kind_label}"]
    if event.scope:
        meta_parts.append(f"范围：{event.scope}")
    lines.append(" | ".join(meta_parts))

    time_label = "收录时间" if event.published_is_fallback else "时间"
    lines.append(f"{time_label}：{format_local_time(event.published_at, tz_name)}")

    target_at = event.extra.get("target_at")
    if isinstance(target_at, str) and target_at:
        try:
            iso = target_at[:-1] + "+00:00" if target_at.endswith("Z") else target_at
            tdt = datetime.fromisoformat(iso)
            lines.append(f"预计：{format_local_time(tdt, tz_name)}")
        except ValueError:
            pass

    title = event.title.strip()
    summary = event.summary.strip()
    if url_mode == "omit":
        title = _strip_urls(title)
        summary = _strip_urls(summary)

    if title:
        lines.append(f"标题：{title[:180]}")
    if summary and summary != title:
        lines.append(f"摘要：{summary[:420]}")

    source_text = event.source_label
    if event.author and event.author not in source_text:
        source_text = f"{source_text} ({event.author})"
    if event.attribution and event.attribution.lower() not in source_text.lower():
        source_text = f"{source_text} · via {event.attribution}"
    lines.append(f"来源：{source_text}")

    if url_mode == "raw":
        primary_url = event.url or event.original_url
        if primary_url:
            if event.attribution == "AIHOT":
                lines.append(f"AIHOT：{primary_url}")
            else:
                lines.append(f"链接：{primary_url}")
        if event.original_url and event.original_url != primary_url:
            lines.append(f"原文：{event.original_url}")
    else:
        refs: list[str] = []
        if event.tweet_id:
            refs.append(f"X 推文 ID {event.tweet_id}")
        if event.attribution == "AIHOT":
            refs.append("可在 AIHOT 站内检索标题查看原文")
        if refs:
            lines.append(f"参考：{'；'.join(refs)}")

    text = "\n".join(lines)
    if len(text) > _MAX_QQ_TEXT_LEN:
        text = text[: _MAX_QQ_TEXT_LEN - 1].rstrip() + "…"
    return text


def format_latest_digest(
    events: list[ResetEvent],
    *,
    tz_name: str = "Asia/Shanghai",
    url_mode: str = "omit",
) -> str:
    if not events:
        return "暂无已记录的 Codex / Antigravity 重置消息。"
    lines = [f"最近 {len(events)} 条重置记录："]
    for idx, ev in enumerate(events, start=1):
        product_label = PRODUCT_LABELS.get(ev.product, ev.product)
        kind_label = EVENT_KIND_LABELS.get(ev.event_kind, ev.event_kind or "动态")
        tier_tag = "权威" if ev.tier == "official" else "社区"
        title = _strip_urls(ev.title) if url_mode == "omit" else ev.title
        t_str = format_local_time(ev.published_at, tz_name)
        line = f"{idx}. [{product_label}·{tier_tag}·{kind_label}] {title[:90]}\n   {t_str} · {ev.source_label}"
        if url_mode == "raw" and (ev.url or ev.original_url):
            line += f"\n   {ev.url or ev.original_url}"
        elif ev.tweet_id:
            line += f" (推文 {ev.tweet_id})"
        lines.append(line)
    text = "\n".join(lines)
    if len(text) > _MAX_QQ_TEXT_LEN:
        text = text[: _MAX_QQ_TEXT_LEN - 1].rstrip() + "…"
    return text
