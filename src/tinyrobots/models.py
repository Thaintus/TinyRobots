from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any, Literal

Product = Literal["codex", "antigravity", "both", "unknown"]
Tier = Literal["official", "community"]
Confidence = Literal["high", "medium", "low"]
TargetType = Literal["c2c", "group", "channel"]

CONFIDENCE_RANK: dict[str, int] = {
    "low": 1,
    "medium": 2,
    "high": 3,
}

PRODUCT_LABELS: dict[str, str] = {
    "codex": "Codex",
    "antigravity": "Antigravity",
    "both": "Codex & Antigravity",
    "unknown": "AI 工具",
}

EVENT_KIND_LABELS: dict[str, str] = {
    "intent": "官方意向/预告",
    "scheduled": "计划重置",
    "announced": "官方预告",
    "started": "开始重置",
    "rolling_out": "分批推送中",
    "in_progress": "进行中",
    "completed": "已完成重置",
    "policy_change": "额度政策变更",
    "regular": "全员重置",
    "special_global": "全局临时重置",
    "banked": "可留存重置卡",
    "credit_granted": "发放重置额度/卡",
    "cancelled": "已取消",
    "announcement": "重置动态",
}


def ensure_utc(dt: datetime | None) -> datetime:
    """Return a timezone-aware UTC datetime (defaults to current UTC time)."""
    if dt is None:
        return datetime.now(timezone.utc)
    if dt.tzinfo is None:
        return dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def confidence_meets(actual: str, minimum: str) -> bool:
    return CONFIDENCE_RANK.get(actual, 0) >= CONFIDENCE_RANK.get(minimum, 2)


@dataclass(slots=True, frozen=True)
class PushTarget:
    target_type: TargetType
    target_id: str
    label: str = ""
    origin: str = "config"  # "config" or "subscriber"

    @property
    def key(self) -> tuple[str, str]:
        return (self.target_type, self.target_id)


@dataclass(slots=True)
class ResetEvent:
    fingerprint: str
    source_name: str
    source_label: str
    tier: Tier
    product: Product
    title: str
    summary: str
    published_at: datetime
    url: str = ""
    original_url: str = ""
    canonical_url: str = ""
    tweet_id: str | None = None
    author: str = ""
    event_kind: str = "announcement"
    scope: str = ""
    confidence: Confidence = "medium"
    attribution: str = ""
    published_is_fallback: bool = False
    match_reasons: list[str] = field(default_factory=list)
    extra: dict[str, Any] = field(default_factory=dict)

    def __post_init__(self) -> None:
        self.published_at = ensure_utc(self.published_at)


@dataclass(slots=True)
class FetchResult:
    source_name: str
    events: list[ResetEvent] = field(default_factory=list)
    not_modified: bool = False
    etag: str | None = None
    last_modified: str | None = None
    error: str | None = None
    raw_count: int = 0
    duration_ms: int = 0


@dataclass(slots=True)
class PollSummary:
    sources_checked: int = 0
    sources_failed: int = 0
    sources_not_modified: int = 0
    seeded: int = 0
    new_events: int = 0
    suppressed: int = 0
    queued: int = 0
    sent: int = 0
    dry_run_sent: int = 0
    failed_pushes: int = 0
    matched_events: list[ResetEvent] = field(default_factory=list)
