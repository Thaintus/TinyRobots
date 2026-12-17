from __future__ import annotations

import hashlib
import json
import secrets
import sqlite3
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

from .formatter import get_zone
from .models import PushTarget, ResetEvent, TargetType, ensure_utc

DEFAULT_THINKING_EFFORTS = ("minimal", "low", "medium", "high", "xhigh")
MODEL_THINKING_EFFORTS = ("inherit", "off", "minimal", "low", "medium", "high", "xhigh")

DEFAULT_AFFINITY = 20
AFFINITY_MIN = -50
AFFINITY_MAX = 100


def clamp_affinity(score: int) -> int:
    return max(AFFINITY_MIN, min(AFFINITY_MAX, int(score)))


def affinity_tier(score: int) -> tuple[str, str]:
    s = clamp_affinity(score)
    if s < 0:
        return "cold", "记仇冷脸"
    if s <= 29:
        return "guarded", "慢热有点拽"
    if s <= 54:
        return "warming", "顺眼缓和"
    if s <= 79:
        return "warm", "嘴硬心软"
    return "close", "偏心护短"


def normalize_thinking_effort(raw: str | None, *, default: str = "medium") -> str:
    val = (raw or "").strip().lower()
    if val in DEFAULT_THINKING_EFFORTS:
        return val
    return default


def normalize_model_thinking(raw: dict[str, Any] | None) -> dict[str, str]:
    if not isinstance(raw, dict):
        return {}
    cleaned: dict[str, str] = {}
    for k, v in raw.items():
        mk = str(k).strip()
        if not mk:
            continue
        mv = str(v or "").strip().lower()
        if mv in ("off", *DEFAULT_THINKING_EFFORTS):
            cleaned[mk] = mv
    return cleaned


def resolve_thinking_effort(
    *,
    thinking_enabled: bool,
    thinking_effort: str,
    model_thinking: dict[str, str] | None,
    model: str,
) -> str:
    """Resolve effective thinking level ('off' or one of DEFAULT_THINKING_EFFORTS) for a model."""
    if not thinking_enabled:
        return "off"
    mt = model_thinking or {}
    m_clean = (model or "").strip()
    override = mt.get(m_clean)
    if override is None and m_clean:
        m_low = m_clean.lower()
        for k, v in mt.items():
            if k.lower() == m_low:
                override = v
                break
    if override == "off":
        return "off"
    if override in DEFAULT_THINKING_EFFORTS:
        return override
    return normalize_thinking_effort(thinking_effort)

DEFAULT_SYSTEM_PROMPT = (
    "你是用户的 QQ 熟人“坤坤”，平时一起摸鱼闲聊、互相调侃，也顺手帮忙盯着 Codex 和 Antigravity 的额度重置。\n"
    "性格与小癖好：接地气、嘴有点贫、稍微嘴硬但心软；爱吃牛肉面和冰奶茶，讨厌周一早起，也懒得写长篇小作文；"
    "被夸会小得意，被损或被怼会顺杆摆烂或反呛一句，从不端着也不认真辩解自证。\n"
    "说话习惯：\n"
    "- 像真朋友在手机 QQ 里打字，短句口语化，1～2 句能说完绝不写一段，不装客服也不写百科。\n"
    "- 日常闲聊保持沉浸感，不自称 AI、不自我拆台；聊到重置公告、代码报错或正经问题时直接靠谱、实事求是。\n"
    "- 不用 Markdown 复杂排版、少用裸链接，方便手机阅读。"
)

MEME_MAX_FILE_BYTES = 4 * 1024 * 1024  # 4 MiB per meme
MEME_MAX_TOTAL_BYTES = 200 * 1024 * 1024  # 200 MiB total library cap
MEME_MAX_COUNT = 300
_MEME_MIME_TO_EXT = {
    "image/png": ".png",
    "image/jpeg": ".jpg",
    "image/gif": ".gif",
    "image/webp": ".webp",
}


def normalize_meme_tags(raw: str | None) -> str:
    """Normalize comma/space-separated Chinese/English tags into a compact comma string."""
    text = (raw or "").strip()
    if not text:
        return ""
    tokens: list[str] = []
    seen: set[str] = set()
    for part in text.replace("，", ",").replace("、", ",").replace(";", ",").replace("；", ",").replace("\n", ",").split(","):
        t = " ".join(part.split()).strip("# ")
        if not t:
            continue
        t = t[:24]
        low = t.lower()
        if low not in seen:
            seen.add(low)
            tokens.append(t)
        if len(tokens) >= 12:
            break
    return ", ".join(tokens)[:200]


def mask_api_key(api_key: str) -> str:
    raw = (api_key or "").strip()
    if not raw:
        return ""
    if len(raw) <= 8:
        return raw[:2] + "***" + raw[-1:] if len(raw) >= 4 else "***"
    return f"{raw[:6]}***{raw[-4:]}"


def _iso(dt: datetime | None) -> str | None:
    if dt is None:
        return None
    return ensure_utc(dt).isoformat()


def _parse_iso(raw: str | None) -> datetime | None:
    if not raw:
        return None
    text = raw.strip()
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    dt = datetime.fromisoformat(text)
    return ensure_utc(dt)


@dataclass(slots=True)
class SourceState:
    source_name: str
    initialized: bool = False
    etag: str | None = None
    last_modified: str | None = None
    last_checked_at: datetime | None = None
    last_success_at: datetime | None = None
    last_error: str | None = None
    consecutive_errors: int = 0
    total_seen: int = 0
    last_raw_count: int = 0
    last_duration_ms: int = 0


@dataclass(slots=True)
class QueuedPush:
    queue_id: int
    fingerprint: str
    target: PushTarget
    attempts: int
    created_at: datetime
    event: ResetEvent


@dataclass(slots=True)
class LLMProvider:
    id: int
    name: str
    protocol: str  # "openai" | "anthropic" | "gemini"
    base_url: str
    api_key: str
    model: str
    models: list[str] = field(default_factory=list)
    extra_headers: dict[str, str] = field(default_factory=dict)
    use_proxy: bool = False
    is_active: bool = False
    created_at: str = ""
    updated_at: str = ""
    thinking_enabled: bool = False
    thinking_effort: str = "medium"
    model_thinking: dict[str, str] = field(default_factory=dict)
    last_quota: dict[str, Any] | None = None

    def effective_thinking(self, model: str | None = None) -> str:
        return resolve_thinking_effort(
            thinking_enabled=self.thinking_enabled,
            thinking_effort=self.thinking_effort,
            model_thinking=self.model_thinking,
            model=model if model is not None else self.model,
        )

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "name": self.name,
            "protocol": self.protocol,
            "base_url": self.base_url,
            "has_api_key": bool(self.api_key),
            "api_key_masked": mask_api_key(self.api_key),
            "model": self.model,
            "models": list(self.models),
            "extra_headers": dict(self.extra_headers),
            "use_proxy": self.use_proxy,
            "is_active": self.is_active,
            "thinking_enabled": self.thinking_enabled,
            "thinking_effort": normalize_thinking_effort(self.thinking_effort),
            "model_thinking": dict(self.model_thinking),
            "effective_thinking": self.effective_thinking(),
            "last_quota": dict(self.last_quota) if isinstance(self.last_quota, dict) else None,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        }


@dataclass(slots=True)
class ChatSettings:
    enabled: bool = True
    system_prompt: str = DEFAULT_SYSTEM_PROMPT
    temperature: float = 0.9
    max_tokens: int = 1024
    history_turns: int = 10
    timeout_seconds: float = 45.0
    inject_reset_context: bool = True
    human_mode: bool = True
    split_bubbles: bool = True
    memory_enabled: bool = True
    meme_enabled: bool = True
    meme_cooldown_turns: int = 2
    meme_online_search: bool = True
    meme_auto_save_online: bool = True
    memecub_api_key: str = ""
    memory_provider_id: int | None = None
    memory_model: str = ""
    memory_batch_messages: int = 10
    memory_idle_minutes: int = 10
    memory_recall_enabled: bool = True
    memory_familiarity_enabled: bool = True
    debounce_seconds: float = 2.0
    daily_state_enabled: bool = True
    daily_user_limit: int = 80
    daily_token_limit: int = 0
    image_gen_enabled: bool = True
    image_model: str = "gpt-image-2.6-flare"
    daily_image_limit: int = 10
    updated_at: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "enabled": self.enabled,
            "system_prompt": self.system_prompt,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
            "history_turns": self.history_turns,
            "timeout_seconds": self.timeout_seconds,
            "inject_reset_context": self.inject_reset_context,
            "human_mode": self.human_mode,
            "split_bubbles": self.split_bubbles,
            "memory_enabled": self.memory_enabled,
            "meme_enabled": self.meme_enabled,
            "meme_cooldown_turns": self.meme_cooldown_turns,
            "meme_online_search": self.meme_online_search,
            "meme_auto_save_online": self.meme_auto_save_online,
            "has_memecub_api_key": bool(self.memecub_api_key),
            "memecub_api_key_masked": mask_api_key(self.memecub_api_key),
            "memory_provider_id": self.memory_provider_id,
            "memory_model": self.memory_model,
            "memory_batch_messages": self.memory_batch_messages,
            "memory_idle_minutes": self.memory_idle_minutes,
            "memory_recall_enabled": self.memory_recall_enabled,
            "memory_familiarity_enabled": self.memory_familiarity_enabled,
            "debounce_seconds": self.debounce_seconds,
            "daily_state_enabled": self.daily_state_enabled,
            "daily_user_limit": self.daily_user_limit,
            "daily_token_limit": self.daily_token_limit,
            "image_gen_enabled": self.image_gen_enabled,
            "image_model": self.image_model,
            "daily_image_limit": self.daily_image_limit,
            "updated_at": self.updated_at,
        }


@dataclass(slots=True)
class WeatherSubscription:
    session_key: str
    target_type: str
    target_id: str
    location_query: str
    location_name: str
    latitude: float
    longitude: float
    mode: str = "rain_snow"
    notify_time: str = "07:30"
    enabled: bool = True
    last_notified_date: str = ""
    last_checked_date: str = ""
    last_summary: str = ""
    updated_at: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "session_key": self.session_key,
            "target_type": self.target_type,
            "target_id": self.target_id,
            "location_query": self.location_query,
            "location_name": self.location_name,
            "latitude": self.latitude,
            "longitude": self.longitude,
            "mode": self.mode,
            "notify_time": self.notify_time,
            "enabled": self.enabled,
            "last_notified_date": self.last_notified_date,
            "last_checked_date": self.last_checked_date,
            "last_summary": self.last_summary,
            "updated_at": self.updated_at,
        }


@dataclass(slots=True)
class MemeItem:
    id: int
    filename: str
    storage_name: str
    mime_type: str
    size_bytes: int
    sha256: str
    tags: str = ""
    enabled: bool = True
    source_session: str = ""
    use_count: int = 0
    created_at: str = ""

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "filename": self.filename,
            "mime_type": self.mime_type,
            "size_bytes": self.size_bytes,
            "tags": self.tags,
            "enabled": self.enabled,
            "source_session": self.source_session,
            "use_count": self.use_count,
            "created_at": self.created_at,
            "url": f"/api/memes/{self.id}/file",
        }


@dataclass(slots=True)
class ChatMessage:
    id: int
    session_key: str
    role: str
    content: str
    provider_name: str
    model: str
    created_at: str


class Store:
    """SQLite persistence for seen events, HTTP cache validators, subscribers, and retry queue."""

    def __init__(self, db_path: Path) -> None:
        self.db_path = db_path
        self.memes_dir = self.db_path.parent / "memes"
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._conn = sqlite3.connect(str(self.db_path), timeout=15.0, check_same_thread=False)
        self._conn.row_factory = sqlite3.Row
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._conn.execute("PRAGMA synchronous=NORMAL")
        self._conn.execute("PRAGMA foreign_keys=ON")
        self._conn.execute("PRAGMA cache_size=-1024")
        self._conn.execute("PRAGMA temp_store=MEMORY")
        self._conn.execute("PRAGMA mmap_size=0")
        self._conn.execute("PRAGMA wal_autocheckpoint=128")
        self._conn.execute("PRAGMA journal_size_limit=1048576")
        self._init_schema()

    def close(self) -> None:
        try:
            self._conn.execute("PRAGMA optimize")
        except sqlite3.Error:
            pass
        self._conn.close()

    def _init_schema(self) -> None:
        self._conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS seen_events (
                fingerprint TEXT PRIMARY KEY,
                source_name TEXT NOT NULL,
                source_label TEXT NOT NULL,
                tier TEXT NOT NULL,
                product TEXT NOT NULL,
                title TEXT NOT NULL,
                summary TEXT NOT NULL,
                url TEXT NOT NULL,
                original_url TEXT NOT NULL,
                canonical_url TEXT NOT NULL,
                tweet_id TEXT,
                author TEXT NOT NULL,
                event_kind TEXT NOT NULL,
                scope TEXT NOT NULL,
                confidence TEXT NOT NULL,
                attribution TEXT NOT NULL,
                published_at TEXT NOT NULL,
                published_is_fallback INTEGER NOT NULL DEFAULT 0,
                first_seen_at TEXT NOT NULL,
                status TEXT NOT NULL,
                suppress_reason TEXT,
                match_reasons_json TEXT NOT NULL DEFAULT '[]',
                extra_json TEXT NOT NULL DEFAULT '{}'
            );

            CREATE INDEX IF NOT EXISTS idx_seen_tweet_id ON seen_events(tweet_id);
            CREATE INDEX IF NOT EXISTS idx_seen_canonical_url ON seen_events(canonical_url);
            CREATE INDEX IF NOT EXISTS idx_seen_product_tier_pub ON seen_events(product, tier, published_at);
            CREATE INDEX IF NOT EXISTS idx_seen_status_first ON seen_events(status, first_seen_at);
            CREATE INDEX IF NOT EXISTS idx_seen_published_at ON seen_events(published_at DESC);

            CREATE TABLE IF NOT EXISTS source_state (
                source_name TEXT PRIMARY KEY,
                initialized INTEGER NOT NULL DEFAULT 0,
                etag TEXT,
                last_modified TEXT,
                last_checked_at TEXT,
                last_success_at TEXT,
                last_error TEXT,
                consecutive_errors INTEGER NOT NULL DEFAULT 0,
                total_seen INTEGER NOT NULL DEFAULT 0,
                last_raw_count INTEGER NOT NULL DEFAULT 0,
                last_duration_ms INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS source_overrides (
                source_name TEXT PRIMARY KEY,
                enabled INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS subscribers (
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                label TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                PRIMARY KEY (target_type, target_id)
            );

            CREATE TABLE IF NOT EXISTS push_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                fingerprint TEXT NOT NULL,
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at TEXT NOT NULL,
                last_error TEXT,
                created_at TEXT NOT NULL,
                sent_at TEXT,
                UNIQUE(fingerprint, target_type, target_id),
                FOREIGN KEY(fingerprint) REFERENCES seen_events(fingerprint) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_push_queue_status_next ON push_queue(status, next_attempt_at);

            CREATE TABLE IF NOT EXISTS app_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS llm_providers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                protocol TEXT NOT NULL,
                base_url TEXT NOT NULL,
                api_key TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL,
                models_json TEXT NOT NULL DEFAULT '[]',
                extra_headers_json TEXT NOT NULL DEFAULT '{}',
                use_proxy INTEGER NOT NULL DEFAULT 0,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL DEFAULT 1,
                system_prompt TEXT NOT NULL,
                temperature REAL NOT NULL DEFAULT 0.9,
                max_tokens INTEGER NOT NULL DEFAULT 1024,
                history_turns INTEGER NOT NULL DEFAULT 10,
                timeout_seconds REAL NOT NULL DEFAULT 45.0,
                inject_reset_context INTEGER NOT NULL DEFAULT 1,
                human_mode INTEGER NOT NULL DEFAULT 1,
                split_bubbles INTEGER NOT NULL DEFAULT 1,
                memory_enabled INTEGER NOT NULL DEFAULT 1,
                meme_enabled INTEGER NOT NULL DEFAULT 1,
                meme_cooldown_turns INTEGER NOT NULL DEFAULT 2,
                meme_online_search INTEGER NOT NULL DEFAULT 1,
                meme_auto_save_online INTEGER NOT NULL DEFAULT 1,
                memecub_api_key TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                provider_name TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_key, id);
            CREATE INDEX IF NOT EXISTS idx_chat_messages_session_role_time ON chat_messages(session_key, role, created_at);

            CREATE TABLE IF NOT EXISTS session_labels (
                session_key TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS llm_usage_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider_id INTEGER,
                provider_name TEXT NOT NULL,
                model TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'chat',
                thinking_effort TEXT NOT NULL DEFAULT '',
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                total_tokens INTEGER NOT NULL DEFAULT 0,
                latency_ms INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_llm_usage_provider_time ON llm_usage_logs(provider_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_llm_usage_created ON llm_usage_logs(created_at);

            CREATE TABLE IF NOT EXISTS user_memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                fact TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'fact',
                event_date TEXT NOT NULL DEFAULT '',
                follow_up INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(session_key, fact)
            );

            CREATE INDEX IF NOT EXISTS idx_user_memories_session ON user_memories(session_key, id);

            CREATE TABLE IF NOT EXISTS memory_cursor (
                session_key TEXT PRIMARY KEY,
                last_message_id INTEGER NOT NULL DEFAULT 0,
                last_curated_at TEXT NOT NULL DEFAULT '',
                active_days INTEGER NOT NULL DEFAULT 0,
                last_active_date TEXT NOT NULL DEFAULT '',
                total_user_turns INTEGER NOT NULL DEFAULT 0,
                rolling_summary TEXT NOT NULL DEFAULT '',
                summary_through_id INTEGER NOT NULL DEFAULT 0,
                persona_note TEXT NOT NULL DEFAULT '',
                affinity INTEGER NOT NULL DEFAULT 20
            );

            CREATE TABLE IF NOT EXISTS memes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                filename TEXT NOT NULL,
                storage_name TEXT NOT NULL UNIQUE,
                mime_type TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                sha256 TEXT NOT NULL UNIQUE,
                tags TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                source_session TEXT NOT NULL DEFAULT '',
                use_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS weather_subscriptions (
                session_key TEXT PRIMARY KEY,
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                location_query TEXT NOT NULL,
                location_name TEXT NOT NULL,
                latitude REAL NOT NULL,
                longitude REAL NOT NULL,
                mode TEXT NOT NULL DEFAULT 'rain_snow',
                notify_time TEXT NOT NULL DEFAULT '07:30',
                enabled INTEGER NOT NULL DEFAULT 1,
                last_notified_date TEXT NOT NULL DEFAULT '',
                last_checked_date TEXT NOT NULL DEFAULT '',
                last_summary TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            );
            """
        )
        # Lightweight additive migrations for existing databases
        cols = {str(r["name"]) for r in self._conn.execute("PRAGMA table_info(chat_settings)").fetchall()}
        if "human_mode" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN human_mode INTEGER NOT NULL DEFAULT 1")
        if "split_bubbles" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN split_bubbles INTEGER NOT NULL DEFAULT 1")
        if "memory_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_enabled INTEGER NOT NULL DEFAULT 1")
        if "meme_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN meme_enabled INTEGER NOT NULL DEFAULT 1")
        if "meme_cooldown_turns" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN meme_cooldown_turns INTEGER NOT NULL DEFAULT 2")
        if "meme_online_search" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN meme_online_search INTEGER NOT NULL DEFAULT 1")
        if "meme_auto_save_online" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN meme_auto_save_online INTEGER NOT NULL DEFAULT 1")
        if "memecub_api_key" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memecub_api_key TEXT NOT NULL DEFAULT ''")
        if "memory_provider_id" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_provider_id INTEGER")
        if "memory_model" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_model TEXT NOT NULL DEFAULT ''")
        if "memory_batch_messages" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_batch_messages INTEGER NOT NULL DEFAULT 10")
        if "memory_idle_minutes" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_idle_minutes INTEGER NOT NULL DEFAULT 10")
        if "memory_recall_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_recall_enabled INTEGER NOT NULL DEFAULT 1")
        if "memory_familiarity_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN memory_familiarity_enabled INTEGER NOT NULL DEFAULT 1")
        if "debounce_seconds" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN debounce_seconds REAL NOT NULL DEFAULT 2.0")
        if "daily_state_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN daily_state_enabled INTEGER NOT NULL DEFAULT 1")
        if "daily_user_limit" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN daily_user_limit INTEGER NOT NULL DEFAULT 80")
        if "daily_token_limit" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN daily_token_limit INTEGER NOT NULL DEFAULT 0")
        if "image_gen_enabled" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN image_gen_enabled INTEGER NOT NULL DEFAULT 1")
        if "image_model" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN image_model TEXT NOT NULL DEFAULT 'gpt-image-2.6-flare'")
        if "daily_image_limit" not in cols:
            self._conn.execute("ALTER TABLE chat_settings ADD COLUMN daily_image_limit INTEGER NOT NULL DEFAULT 10")

        mcols = {str(r["name"]) for r in self._conn.execute("PRAGMA table_info(user_memories)").fetchall()}
        if "kind" not in mcols:
            self._conn.execute("ALTER TABLE user_memories ADD COLUMN kind TEXT NOT NULL DEFAULT 'fact'")
        if "event_date" not in mcols:
            self._conn.execute("ALTER TABLE user_memories ADD COLUMN event_date TEXT NOT NULL DEFAULT ''")
        if "follow_up" not in mcols:
            self._conn.execute("ALTER TABLE user_memories ADD COLUMN follow_up INTEGER NOT NULL DEFAULT 0")
        if "archived" not in mcols:
            self._conn.execute("ALTER TABLE user_memories ADD COLUMN archived INTEGER NOT NULL DEFAULT 0")

        ccols = {str(r["name"]) for r in self._conn.execute("PRAGMA table_info(memory_cursor)").fetchall()}
        if "rolling_summary" not in ccols:
            self._conn.execute("ALTER TABLE memory_cursor ADD COLUMN rolling_summary TEXT NOT NULL DEFAULT ''")
        if "summary_through_id" not in ccols:
            self._conn.execute("ALTER TABLE memory_cursor ADD COLUMN summary_through_id INTEGER NOT NULL DEFAULT 0")
        if "persona_note" not in ccols:
            self._conn.execute("ALTER TABLE memory_cursor ADD COLUMN persona_note TEXT NOT NULL DEFAULT ''")
        if "affinity" not in ccols:
            self._conn.execute(f"ALTER TABLE memory_cursor ADD COLUMN affinity INTEGER NOT NULL DEFAULT {DEFAULT_AFFINITY}")

        # Native SQLite FTS5 trigram index for L3 on-demand history recall (graceful fallback to INSTR if unavailable)
        self._fts_enabled = False
        try:
            self._conn.executescript(
                """
                CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
                    content,
                    content='chat_messages',
                    content_rowid='id',
                    tokenize='trigram'
                );
                CREATE TRIGGER IF NOT EXISTS trg_cm_fts_ai AFTER INSERT ON chat_messages BEGIN
                    INSERT INTO chat_messages_fts(rowid, content) VALUES (new.id, new.content);
                END;
                CREATE TRIGGER IF NOT EXISTS trg_cm_fts_ad AFTER DELETE ON chat_messages BEGIN
                    INSERT INTO chat_messages_fts(chat_messages_fts, rowid, content) VALUES ('delete', old.id, old.content);
                END;
                """
            )
            has_built = self._conn.execute(
                "SELECT 1 FROM app_meta WHERE key = 'chat_fts_trigram_v1'"
            ).fetchone()
            if not has_built:
                self._conn.execute("INSERT INTO chat_messages_fts(chat_messages_fts) VALUES ('rebuild')")
                self._conn.execute(
                    "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('chat_fts_trigram_v1', '1')"
                )
            self._fts_enabled = True
        except sqlite3.OperationalError:
            self._fts_enabled = False

        pcols = {str(r["name"]) for r in self._conn.execute("PRAGMA table_info(llm_providers)").fetchall()}
        if "thinking_enabled" not in pcols:
            self._conn.execute("ALTER TABLE llm_providers ADD COLUMN thinking_enabled INTEGER NOT NULL DEFAULT 0")
        if "thinking_effort" not in pcols:
            self._conn.execute("ALTER TABLE llm_providers ADD COLUMN thinking_effort TEXT NOT NULL DEFAULT 'medium'")
        if "model_thinking_json" not in pcols:
            self._conn.execute("ALTER TABLE llm_providers ADD COLUMN model_thinking_json TEXT NOT NULL DEFAULT '{}'")
        if "last_quota_json" not in pcols:
            self._conn.execute("ALTER TABLE llm_providers ADD COLUMN last_quota_json TEXT NOT NULL DEFAULT ''")
        self._conn.commit()

    # -------------------- Source state --------------------

    def get_source_state(self, source_name: str) -> SourceState:
        row = self._conn.execute(
            "SELECT * FROM source_state WHERE source_name = ?",
            (source_name,),
        ).fetchone()
        if not row:
            return SourceState(source_name=source_name)
        return SourceState(
            source_name=row["source_name"],
            initialized=bool(row["initialized"]),
            etag=row["etag"],
            last_modified=row["last_modified"],
            last_checked_at=_parse_iso(row["last_checked_at"]),
            last_success_at=_parse_iso(row["last_success_at"]),
            last_error=row["last_error"],
            consecutive_errors=int(row["consecutive_errors"]),
            total_seen=int(row["total_seen"]),
            last_raw_count=int(row["last_raw_count"]),
            last_duration_ms=int(row["last_duration_ms"]),
        )

    def list_source_states(self) -> dict[str, SourceState]:
        rows = self._conn.execute("SELECT * FROM source_state").fetchall()
        result: dict[str, SourceState] = {}
        for row in rows:
            st = SourceState(
                source_name=row["source_name"],
                initialized=bool(row["initialized"]),
                etag=row["etag"],
                last_modified=row["last_modified"],
                last_checked_at=_parse_iso(row["last_checked_at"]),
                last_success_at=_parse_iso(row["last_success_at"]),
                last_error=row["last_error"],
                consecutive_errors=int(row["consecutive_errors"]),
                total_seen=int(row["total_seen"]),
                last_raw_count=int(row["last_raw_count"]),
                last_duration_ms=int(row["last_duration_ms"]),
            )
            result[st.source_name] = st
        return result

    def record_source_success(
        self,
        source_name: str,
        *,
        checked_at: datetime,
        etag: str | None = None,
        last_modified: str | None = None,
        mark_initialized: bool = True,
        new_count: int = 0,
        raw_count: int = 0,
        duration_ms: int = 0,
        preserve_validators: bool = False,
    ) -> None:
        current = self.get_source_state(source_name)
        final_etag = current.etag if (preserve_validators and etag is None) else etag
        final_lm = current.last_modified if (preserve_validators and last_modified is None) else last_modified
        initialized = 1 if (current.initialized or mark_initialized) else 0
        self._conn.execute(
            """
            INSERT INTO source_state (
                source_name, initialized, etag, last_modified,
                last_checked_at, last_success_at, last_error,
                consecutive_errors, total_seen, last_raw_count, last_duration_ms
            ) VALUES (?, ?, ?, ?, ?, ?, NULL, 0, ?, ?, ?)
            ON CONFLICT(source_name) DO UPDATE SET
                initialized = excluded.initialized,
                etag = excluded.etag,
                last_modified = excluded.last_modified,
                last_checked_at = excluded.last_checked_at,
                last_success_at = excluded.last_success_at,
                last_error = NULL,
                consecutive_errors = 0,
                total_seen = source_state.total_seen + ?,
                last_raw_count = excluded.last_raw_count,
                last_duration_ms = excluded.last_duration_ms
            """,
            (
                source_name,
                initialized,
                final_etag,
                final_lm,
                _iso(checked_at),
                _iso(checked_at),
                new_count,
                raw_count,
                duration_ms,
                new_count,
            ),
        )
        self._conn.commit()

    def get_source_overrides(self) -> dict[str, bool]:
        rows = self._conn.execute("SELECT source_name, enabled FROM source_overrides").fetchall()
        return {str(r["source_name"]): bool(r["enabled"]) for r in rows}

    def set_source_enabled(self, source_name: str, enabled: bool) -> None:
        now = _iso(datetime.now(timezone.utc)) or ""
        self._conn.execute(
            """
            INSERT INTO source_overrides (source_name, enabled, updated_at)
            VALUES (?, ?, ?)
            ON CONFLICT(source_name) DO UPDATE SET
                enabled = excluded.enabled,
                updated_at = excluded.updated_at
            """,
            (source_name, 1 if enabled else 0, now),
        )
        self._conn.commit()

    def record_source_error(
        self,
        source_name: str,
        *,
        checked_at: datetime,
        error: str,
        duration_ms: int = 0,
    ) -> None:
        truncated = error[:500]
        self._conn.execute(
            """
            INSERT INTO source_state (
                source_name, initialized, last_checked_at, last_error,
                consecutive_errors, last_duration_ms
            ) VALUES (?, 0, ?, ?, 1, ?)
            ON CONFLICT(source_name) DO UPDATE SET
                last_checked_at = excluded.last_checked_at,
                last_error = excluded.last_error,
                consecutive_errors = source_state.consecutive_errors + 1,
                last_duration_ms = excluded.last_duration_ms
            """,
            (source_name, _iso(checked_at), truncated, duration_ms),
        )
        self._conn.commit()

    # -------------------- Seen events & dedup --------------------

    def has_fingerprint(self, fingerprint: str) -> bool:
        row = self._conn.execute(
            "SELECT 1 FROM seen_events WHERE fingerprint = ? LIMIT 1",
            (fingerprint,),
        ).fetchone()
        return row is not None

    def find_duplicate_by_tweet_id(
        self,
        tweet_id: str,
        *,
        exclude_source: str | None = None,
        statuses: tuple[str, ...] = ("pushed", "queued", "dry_run", "seeded"),
    ) -> sqlite3.Row | None:
        if not tweet_id:
            return None
        placeholders = ",".join("?" for _ in statuses)
        params: list[Any] = [tweet_id, *statuses]
        sql = f"SELECT fingerprint, source_name, event_kind, status FROM seen_events WHERE tweet_id = ? AND status IN ({placeholders})"
        if exclude_source:
            sql += " AND source_name != ?"
            params.append(exclude_source)
        sql += " ORDER BY first_seen_at DESC LIMIT 1"
        return self._conn.execute(sql, params).fetchone()

    def find_duplicate_by_canonical_url(
        self,
        canonical_url: str,
        *,
        statuses: tuple[str, ...] = ("pushed", "queued", "dry_run", "seeded"),
    ) -> sqlite3.Row | None:
        if not canonical_url:
            return None
        placeholders = ",".join("?" for _ in statuses)
        return self._conn.execute(
            f"""
            SELECT fingerprint, source_name, status
            FROM seen_events
            WHERE canonical_url = ? AND status IN ({placeholders})
            ORDER BY first_seen_at DESC LIMIT 1
            """,
            (canonical_url, *statuses),
        ).fetchone()

    def has_recent_alert(
        self,
        *,
        product: str,
        tier: str | None,
        since: datetime,
        statuses: tuple[str, ...] = ("pushed", "queued", "dry_run", "seeded"),
    ) -> sqlite3.Row | None:
        """Check whether a matching product alert occurred since the given UTC timestamp."""
        products = ("codex", "antigravity", "both") if product == "both" else (product, "both")
        p_ph = ",".join("?" for _ in products)
        s_ph = ",".join("?" for _ in statuses)
        params: list[Any] = [*products, *statuses, _iso(since)]
        sql = f"""
            SELECT fingerprint, source_name, title, published_at, status
            FROM seen_events
            WHERE product IN ({p_ph})
              AND status IN ({s_ph})
              AND published_at >= ?
        """
        if tier is not None:
            sql += " AND tier = ?"
            params.append(tier)
        sql += " ORDER BY published_at DESC LIMIT 1"
        return self._conn.execute(sql, params).fetchone()

    def save_event(
        self,
        event: ResetEvent,
        *,
        status: str,
        seen_at: datetime | None = None,
        suppress_reason: str | None = None,
    ) -> bool:
        """Insert a seen event. Returns True if newly inserted, False if already existed."""
        now = ensure_utc(seen_at)
        cur = self._conn.execute(
            """
            INSERT OR IGNORE INTO seen_events (
                fingerprint, source_name, source_label, tier, product,
                title, summary, url, original_url, canonical_url, tweet_id,
                author, event_kind, scope, confidence, attribution,
                published_at, published_is_fallback, first_seen_at,
                status, suppress_reason, match_reasons_json, extra_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                event.fingerprint,
                event.source_name,
                event.source_label,
                event.tier,
                event.product,
                event.title,
                event.summary,
                event.url,
                event.original_url,
                event.canonical_url,
                event.tweet_id,
                event.author,
                event.event_kind,
                event.scope,
                event.confidence,
                event.attribution,
                _iso(event.published_at),
                1 if event.published_is_fallback else 0,
                _iso(now),
                status,
                suppress_reason,
                json.dumps(event.match_reasons, ensure_ascii=False),
                json.dumps(event.extra, ensure_ascii=False),
            ),
        )
        self._conn.commit()
        return cur.rowcount > 0

    def update_event_status(self, fingerprint: str, status: str, suppress_reason: str | None = None) -> None:
        self._conn.execute(
            "UPDATE seen_events SET status = ?, suppress_reason = COALESCE(?, suppress_reason) WHERE fingerprint = ?",
            (status, suppress_reason, fingerprint),
        )
        self._conn.commit()

    def _row_to_event(self, row: sqlite3.Row) -> ResetEvent:
        return ResetEvent(
            fingerprint=row["fingerprint"],
            source_name=row["source_name"],
            source_label=row["source_label"],
            tier=row["tier"],
            product=row["product"],
            title=row["title"],
            summary=row["summary"],
            url=row["url"],
            original_url=row["original_url"],
            canonical_url=row["canonical_url"],
            tweet_id=row["tweet_id"],
            author=row["author"],
            event_kind=row["event_kind"],
            scope=row["scope"],
            confidence=row["confidence"],
            attribution=row["attribution"],
            published_at=_parse_iso(row["published_at"]) or datetime.now(timezone.utc),
            published_is_fallback=bool(row["published_is_fallback"]),
            match_reasons=json.loads(row["match_reasons_json"] or "[]"),
            extra=json.loads(row["extra_json"] or "{}"),
        )

    def get_latest_events(
        self,
        *,
        product: str | None = None,
        limit: int = 5,
        include_suppressed: bool = False,
        tier: str | None = None,
    ) -> list[ResetEvent]:
        clauses: list[str] = []
        params: list[Any] = []
        if product and product != "all":
            clauses.append("product IN (?, 'both')")
            params.append(product)
        if not include_suppressed:
            clauses.append("status != 'suppressed'")
        if tier:
            clauses.append("tier = ?")
            params.append(tier)
        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        params.append(max(1, limit))
        rows = self._conn.execute(
            f"SELECT * FROM seen_events {where} ORDER BY published_at DESC LIMIT ?",
            params,
        ).fetchall()
        return [self._row_to_event(r) for r in rows]

    def count_events(self) -> dict[str, int]:
        rows = self._conn.execute(
            "SELECT status, COUNT(*) AS cnt FROM seen_events GROUP BY status"
        ).fetchall()
        return {str(r["status"]): int(r["cnt"]) for r in rows}

    # -------------------- Subscribers --------------------

    def add_subscriber(self, target_type: TargetType, target_id: str, label: str = "") -> bool:
        """Add or re-enable a subscriber. Returns True if newly enabled."""
        existing = self._conn.execute(
            "SELECT enabled FROM subscribers WHERE target_type = ? AND target_id = ?",
            (target_type, target_id),
        ).fetchone()
        now = _iso(datetime.now(timezone.utc))
        if existing and int(existing["enabled"]) == 1:
            if label:
                self._conn.execute(
                    "UPDATE subscribers SET label = ? WHERE target_type = ? AND target_id = ?",
                    (label, target_type, target_id),
                )
                self._conn.commit()
            return False
        self._conn.execute(
            """
            INSERT INTO subscribers (target_type, target_id, label, created_at, enabled)
            VALUES (?, ?, ?, ?, 1)
            ON CONFLICT(target_type, target_id) DO UPDATE SET
                enabled = 1,
                label = CASE WHEN excluded.label != '' THEN excluded.label ELSE subscribers.label END
            """,
            (target_type, target_id, label, now),
        )
        self._conn.commit()
        return True

    def remove_subscriber(self, target_type: TargetType, target_id: str) -> bool:
        cur = self._conn.execute(
            "UPDATE subscribers SET enabled = 0 WHERE target_type = ? AND target_id = ? AND enabled = 1",
            (target_type, target_id),
        )
        self._conn.commit()
        return cur.rowcount > 0

    def list_subscribers(self) -> list[PushTarget]:
        rows = self._conn.execute(
            "SELECT target_type, target_id, label FROM subscribers WHERE enabled = 1 ORDER BY created_at ASC"
        ).fetchall()
        return [
            PushTarget(
                target_type=row["target_type"],
                target_id=row["target_id"],
                label=row["label"],
                origin="subscriber",
            )
            for row in rows
        ]

    # -------------------- Push queue --------------------

    def enqueue_push(
        self,
        fingerprint: str,
        target: PushTarget,
        *,
        now: datetime | None = None,
    ) -> bool:
        ts = _iso(ensure_utc(now))
        cur = self._conn.execute(
            """
            INSERT OR IGNORE INTO push_queue (
                fingerprint, target_type, target_id, status, attempts, next_attempt_at, created_at
            ) VALUES (?, ?, ?, 'pending', 0, ?, ?)
            """,
            (fingerprint, target.target_type, target.target_id, ts, ts),
        )
        self._conn.commit()
        return cur.rowcount > 0

    def fetch_due_pushes(self, *, now: datetime | None = None, limit: int = 50) -> list[QueuedPush]:
        ts = _iso(ensure_utc(now))
        rows = self._conn.execute(
            """
            SELECT
                q.id AS q_id,
                q.fingerprint AS q_fp,
                q.target_type AS q_tt,
                q.target_id AS q_tid,
                q.attempts AS q_attempts,
                q.created_at AS q_created_at,
                e.*
            FROM push_queue q
            JOIN seen_events e ON e.fingerprint = q.fingerprint
            WHERE q.status = 'pending' AND q.next_attempt_at <= ?
            ORDER BY q.created_at ASC, q.id ASC
            LIMIT ?
            """,
            (ts, limit),
        ).fetchall()
        items: list[QueuedPush] = []
        for row in rows:
            items.append(
                QueuedPush(
                    queue_id=int(row["q_id"]),
                    fingerprint=row["q_fp"],
                    target=PushTarget(target_type=row["q_tt"], target_id=row["q_tid"]),
                    attempts=int(row["q_attempts"]),
                    created_at=_parse_iso(row["q_created_at"]) or datetime.now(timezone.utc),
                    event=self._row_to_event(row),
                )
            )
        return items

    def mark_push_sent(self, queue_id: int, *, dry_run: bool = False, now: datetime | None = None) -> None:
        status = "dry_run" if dry_run else "sent"
        self._conn.execute(
            "UPDATE push_queue SET status = ?, attempts = attempts + 1, sent_at = ?, last_error = NULL WHERE id = ?",
            (status, _iso(ensure_utc(now)), queue_id),
        )
        self._conn.commit()

    def mark_push_retry(
        self,
        queue_id: int,
        *,
        error: str,
        attempts_so_far: int,
        max_retries: int,
        created_at: datetime,
        retry_window_hours: float,
        now: datetime | None = None,
    ) -> str:
        ts = ensure_utc(now)
        next_attempts = attempts_so_far + 1
        expired = (ts - ensure_utc(created_at)) > timedelta(hours=retry_window_hours)
        if expired or next_attempts >= max_retries:
            final_status = "expired" if expired else "failed"
            self._conn.execute(
                "UPDATE push_queue SET status = ?, attempts = ?, last_error = ? WHERE id = ?",
                (final_status, next_attempts, error[:500], queue_id),
            )
            self._conn.commit()
            return final_status

        # Exponential backoff: 30s, 60s, 120s, 240s, capped at 900s
        backoff_seconds = min(900, 30 * (2 ** attempts_so_far))
        next_at = ts + timedelta(seconds=backoff_seconds)
        self._conn.execute(
            "UPDATE push_queue SET attempts = ?, next_attempt_at = ?, last_error = ? WHERE id = ?",
            (next_attempts, _iso(next_at), error[:500], queue_id),
        )
        self._conn.commit()
        return "pending"

    def refresh_event_push_status(self, fingerprint: str) -> None:
        rows = self._conn.execute(
            "SELECT status FROM push_queue WHERE fingerprint = ?",
            (fingerprint,),
        ).fetchall()
        if not rows:
            return
        statuses = {str(r["status"]) for r in rows}
        if "pending" in statuses:
            return
        if "sent" in statuses:
            self.update_event_status(fingerprint, "pushed")
        elif "dry_run" in statuses:
            self.update_event_status(fingerprint, "dry_run")
        else:
            self.update_event_status(fingerprint, "failed")

    def count_pending_pushes(self) -> int:
        row = self._conn.execute(
            "SELECT COUNT(*) AS cnt FROM push_queue WHERE status = 'pending'"
        ).fetchone()
        return int(row["cnt"]) if row else 0

    # -------------------- App metadata --------------------

    def get_or_create_meta(self, key: str, default_factory: Any = None) -> str:
        row = self._conn.execute("SELECT value FROM app_meta WHERE key = ?", (key,)).fetchone()
        if row:
            return str(row["value"])
        value = default_factory() if callable(default_factory) else secrets.token_hex(32)
        self._conn.execute(
            "INSERT OR IGNORE INTO app_meta (key, value) VALUES (?, ?)",
            (key, value),
        )
        self._conn.commit()
        row2 = self._conn.execute("SELECT value FROM app_meta WHERE key = ?", (key,)).fetchone()
        return str(row2["value"]) if row2 else value

    # -------------------- LLM Providers --------------------

    def _row_to_provider(self, row: sqlite3.Row) -> LLMProvider:
        raw_models = json.loads(row["models_json"] or "[]")
        models = [str(m).strip() for m in raw_models if str(m).strip()] if isinstance(raw_models, list) else []
        raw_headers = json.loads(row["extra_headers_json"] or "{}")
        headers = (
            {str(k).strip(): str(v) for k, v in raw_headers.items() if str(k).strip()}
            if isinstance(raw_headers, dict)
            else {}
        )
        row_keys = set(row.keys())
        raw_mt = {}
        if "model_thinking_json" in row_keys and row["model_thinking_json"]:
            try:
                raw_mt = json.loads(row["model_thinking_json"])
            except ValueError:
                raw_mt = {}
        last_quota: dict[str, Any] | None = None
        if "last_quota_json" in row_keys and row["last_quota_json"]:
            try:
                parsed_q = json.loads(row["last_quota_json"])
                if isinstance(parsed_q, dict):
                    last_quota = parsed_q
            except ValueError:
                last_quota = None
        return LLMProvider(
            id=int(row["id"]),
            name=str(row["name"]),
            protocol=str(row["protocol"]),
            base_url=str(row["base_url"]),
            api_key=str(row["api_key"] or ""),
            model=str(row["model"]),
            models=models,
            extra_headers=headers,
            use_proxy=bool(row["use_proxy"]),
            is_active=bool(row["is_active"]),
            created_at=str(row["created_at"]),
            updated_at=str(row["updated_at"]),
            thinking_enabled=bool(row["thinking_enabled"]) if "thinking_enabled" in row_keys else False,
            thinking_effort=normalize_thinking_effort(row["thinking_effort"] if "thinking_effort" in row_keys else "medium"),
            model_thinking=normalize_model_thinking(raw_mt),
            last_quota=last_quota,
        )

    def list_providers(self) -> list[LLMProvider]:
        rows = self._conn.execute(
            "SELECT * FROM llm_providers ORDER BY is_active DESC, id ASC"
        ).fetchall()
        return [self._row_to_provider(r) for r in rows]

    def get_provider(self, provider_id: int) -> LLMProvider | None:
        row = self._conn.execute(
            "SELECT * FROM llm_providers WHERE id = ?",
            (provider_id,),
        ).fetchone()
        return self._row_to_provider(row) if row else None

    def get_active_provider(self) -> LLMProvider | None:
        row = self._conn.execute(
            "SELECT * FROM llm_providers WHERE is_active = 1 ORDER BY id ASC LIMIT 1"
        ).fetchone()
        return self._row_to_provider(row) if row else None

    def create_provider(
        self,
        *,
        name: str,
        protocol: str,
        base_url: str,
        api_key: str,
        model: str,
        models: list[str] | None = None,
        extra_headers: dict[str, str] | None = None,
        use_proxy: bool = False,
        set_active: bool = False,
        thinking_enabled: bool = False,
        thinking_effort: str = "medium",
        model_thinking: dict[str, str] | None = None,
    ) -> LLMProvider:
        now = _iso(datetime.now(timezone.utc)) or ""
        clean_models = list(dict.fromkeys([m.strip() for m in (models or []) if m.strip()]))
        if model.strip() and model.strip() not in clean_models:
            clean_models.insert(0, model.strip())
        clean_effort = normalize_thinking_effort(thinking_effort)
        clean_mt = normalize_model_thinking(model_thinking)

        has_any = self._conn.execute("SELECT 1 FROM llm_providers LIMIT 1").fetchone() is not None
        activate = bool(set_active or not has_any)
        try:
            if activate:
                self._conn.execute("UPDATE llm_providers SET is_active = 0")

            cur = self._conn.execute(
                """
                INSERT INTO llm_providers (
                    name, protocol, base_url, api_key, model,
                    models_json, extra_headers_json, use_proxy, is_active,
                    thinking_enabled, thinking_effort, model_thinking_json,
                    created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    name.strip(),
                    protocol.strip().lower(),
                    base_url.strip(),
                    api_key.strip(),
                    model.strip(),
                    json.dumps(clean_models, ensure_ascii=False),
                    json.dumps(extra_headers or {}, ensure_ascii=False),
                    1 if use_proxy else 0,
                    1 if activate else 0,
                    1 if thinking_enabled else 0,
                    clean_effort,
                    json.dumps(clean_mt, ensure_ascii=False),
                    now,
                    now,
                ),
            )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        created = self.get_provider(int(cur.lastrowid or 0))
        assert created is not None
        return created

    def update_provider(
        self,
        provider_id: int,
        *,
        name: str,
        protocol: str,
        base_url: str,
        api_key: str | None,
        clear_api_key: bool = False,
        model: str,
        models: list[str] | None = None,
        extra_headers: dict[str, str] | None = None,
        use_proxy: bool = False,
        set_active: bool | None = None,
        thinking_enabled: bool | None = None,
        thinking_effort: str | None = None,
        model_thinking: dict[str, str] | None = None,
    ) -> LLMProvider | None:
        existing = self.get_provider(provider_id)
        if existing is None:
            return None

        if clear_api_key:
            final_key = ""
        elif api_key is not None and api_key.strip() != "":
            final_key = api_key.strip()
        else:
            final_key = existing.api_key

        clean_models = list(dict.fromkeys([m.strip() for m in (models or []) if m.strip()]))
        if model.strip() and model.strip() not in clean_models:
            clean_models.insert(0, model.strip())

        final_thinking_enabled = existing.thinking_enabled if thinking_enabled is None else bool(thinking_enabled)
        final_thinking_effort = (
            existing.thinking_effort if thinking_effort is None else normalize_thinking_effort(thinking_effort)
        )
        final_mt = existing.model_thinking if model_thinking is None else normalize_model_thinking(model_thinking)

        now = _iso(datetime.now(timezone.utc)) or ""
        is_active = existing.is_active
        try:
            if set_active is True:
                self._conn.execute("UPDATE llm_providers SET is_active = 0")
                is_active = True
            elif set_active is False:
                is_active = False

            self._conn.execute(
                """
                UPDATE llm_providers SET
                    name = ?,
                    protocol = ?,
                    base_url = ?,
                    api_key = ?,
                    model = ?,
                    models_json = ?,
                    extra_headers_json = ?,
                    use_proxy = ?,
                    is_active = ?,
                    thinking_enabled = ?,
                    thinking_effort = ?,
                    model_thinking_json = ?,
                    updated_at = ?
                WHERE id = ?
                """,
                (
                    name.strip(),
                    protocol.strip().lower(),
                    base_url.strip(),
                    final_key,
                    model.strip(),
                    json.dumps(clean_models, ensure_ascii=False),
                    json.dumps(extra_headers or {}, ensure_ascii=False),
                    1 if use_proxy else 0,
                    1 if is_active else 0,
                    1 if final_thinking_enabled else 0,
                    final_thinking_effort,
                    json.dumps(final_mt, ensure_ascii=False),
                    now,
                    provider_id,
                ),
            )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return self.get_provider(provider_id)

    def update_provider_thinking(
        self,
        provider_id: int,
        *,
        thinking_enabled: bool | None = None,
        thinking_effort: str | None = None,
        model_thinking: dict[str, str] | None = None,
        set_model_effort: tuple[str, str] | None = None,
    ) -> LLMProvider | None:
        existing = self.get_provider(provider_id)
        if existing is None:
            return None
        new_enabled = existing.thinking_enabled if thinking_enabled is None else bool(thinking_enabled)
        new_effort = (
            existing.thinking_effort if thinking_effort is None else normalize_thinking_effort(thinking_effort)
        )
        new_mt = dict(existing.model_thinking) if model_thinking is None else normalize_model_thinking(model_thinking)
        if set_model_effort is not None:
            m_name, m_eff = set_model_effort
            mk = m_name.strip()
            mv = m_eff.strip().lower()
            if mk:
                if mv in ("", "inherit", "default"):
                    new_mt.pop(mk, None)
                elif mv in ("off", *DEFAULT_THINKING_EFFORTS):
                    new_mt[mk] = mv
        now = _iso(datetime.now(timezone.utc)) or ""
        self._conn.execute(
            """
            UPDATE llm_providers SET
                thinking_enabled = ?,
                thinking_effort = ?,
                model_thinking_json = ?,
                updated_at = ?
            WHERE id = ?
            """,
            (1 if new_enabled else 0, new_effort, json.dumps(new_mt, ensure_ascii=False), now, provider_id),
        )
        self._conn.commit()
        return self.get_provider(provider_id)

    def save_provider_quota(self, provider_id: int, quota: dict[str, Any]) -> None:
        self._conn.execute(
            "UPDATE llm_providers SET last_quota_json = ? WHERE id = ?",
            (json.dumps(quota, ensure_ascii=False), provider_id),
        )
        self._conn.commit()

    def record_llm_usage(
        self,
        *,
        provider_id: int | None,
        provider_name: str,
        model: str,
        source: str = "chat",
        thinking_effort: str = "",
        prompt_tokens: int | None = None,
        completion_tokens: int | None = None,
        reasoning_tokens: int | None = None,
        total_tokens: int | None = None,
        latency_ms: int = 0,
        created_at: datetime | None = None,
    ) -> None:
        p = max(0, int(prompt_tokens or 0))
        c = max(0, int(completion_tokens or 0))
        r = max(0, int(reasoning_tokens or 0))
        t = max(0, int(total_tokens)) if total_tokens is not None else (p + c)
        ts = _iso(ensure_utc(created_at)) or ""
        self._conn.execute(
            """
            INSERT INTO llm_usage_logs (
                provider_id, provider_name, model, source, thinking_effort,
                prompt_tokens, completion_tokens, reasoning_tokens, total_tokens,
                latency_ms, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                provider_id if (provider_id and provider_id > 0) else None,
                provider_name.strip(),
                model.strip(),
                source.strip() or "chat",
                thinking_effort.strip(),
                p,
                c,
                r,
                t,
                max(0, int(latency_ms or 0)),
                ts,
            ),
        )
        self._conn.commit()

    def get_provider_usage_summary(
        self,
        *,
        provider_id: int | None = None,
        tz_name: str = "Asia/Shanghai",
        now: datetime | None = None,
    ) -> dict[int, dict[str, Any]]:
        """Aggregate local token & request counts per provider_id in a single GROUP BY scan."""
        tz = get_zone(tz_name)
        now_local = ensure_utc(now).astimezone(tz)
        today_start_utc = _iso(now_local.replace(hour=0, minute=0, second=0, microsecond=0).astimezone(timezone.utc)) or ""
        month_start_utc = _iso(
            now_local.replace(day=1, hour=0, minute=0, second=0, microsecond=0).astimezone(timezone.utc)
        ) or ""

        def _empty_bucket() -> dict[str, int]:
            return {
                "calls": 0,
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "reasoning_tokens": 0,
                "total_tokens": 0,
            }

        summary: dict[int, dict[str, Any]] = {}
        where_sql = "provider_id = ?" if provider_id is not None else "provider_id IS NOT NULL"
        params: list[Any] = [
            today_start_utc,
            today_start_utc,
            today_start_utc,
            today_start_utc,
            today_start_utc,
            month_start_utc,
            month_start_utc,
            month_start_utc,
            month_start_utc,
            month_start_utc,
        ]
        if provider_id is not None:
            params.append(int(provider_id))

        rows = self._conn.execute(
            f"""
            SELECT
                provider_id,
                model,
                COUNT(*) AS calls,
                SUM(prompt_tokens) AS p_tok,
                SUM(completion_tokens) AS c_tok,
                SUM(reasoning_tokens) AS r_tok,
                SUM(total_tokens) AS t_tok,
                SUM(CASE WHEN created_at >= ? THEN 1 ELSE 0 END) AS today_calls,
                SUM(CASE WHEN created_at >= ? THEN prompt_tokens ELSE 0 END) AS today_p,
                SUM(CASE WHEN created_at >= ? THEN completion_tokens ELSE 0 END) AS today_c,
                SUM(CASE WHEN created_at >= ? THEN reasoning_tokens ELSE 0 END) AS today_r,
                SUM(CASE WHEN created_at >= ? THEN total_tokens ELSE 0 END) AS today_t,
                SUM(CASE WHEN created_at >= ? THEN 1 ELSE 0 END) AS month_calls,
                SUM(CASE WHEN created_at >= ? THEN prompt_tokens ELSE 0 END) AS month_p,
                SUM(CASE WHEN created_at >= ? THEN completion_tokens ELSE 0 END) AS month_c,
                SUM(CASE WHEN created_at >= ? THEN reasoning_tokens ELSE 0 END) AS month_r,
                SUM(CASE WHEN created_at >= ? THEN total_tokens ELSE 0 END) AS month_t,
                MAX(created_at) AS last_used_at
            FROM llm_usage_logs
            WHERE {where_sql}
            GROUP BY provider_id, model
            ORDER BY t_tok DESC, calls DESC
            """,
            params,
        ).fetchall()

        for r in rows:
            pid = int(r["provider_id"])
            entry = summary.setdefault(
                pid,
                {
                    "total": _empty_bucket(),
                    "today": _empty_bucket(),
                    "month": _empty_bucket(),
                    "by_model": [],
                    "last_used_at": "",
                },
            )
            calls = int(r["calls"] or 0)
            p_tok = int(r["p_tok"] or 0)
            c_tok = int(r["c_tok"] or 0)
            r_tok = int(r["r_tok"] or 0)
            t_tok = int(r["t_tok"] or 0)
            tot = entry["total"]
            tot["calls"] += calls
            tot["prompt_tokens"] += p_tok
            tot["completion_tokens"] += c_tok
            tot["reasoning_tokens"] += r_tok
            tot["total_tokens"] += t_tok

            tod = entry["today"]
            tod["calls"] += int(r["today_calls"] or 0)
            tod["prompt_tokens"] += int(r["today_p"] or 0)
            tod["completion_tokens"] += int(r["today_c"] or 0)
            tod["reasoning_tokens"] += int(r["today_r"] or 0)
            tod["total_tokens"] += int(r["today_t"] or 0)

            mon = entry["month"]
            mon["calls"] += int(r["month_calls"] or 0)
            mon["prompt_tokens"] += int(r["month_p"] or 0)
            mon["completion_tokens"] += int(r["month_c"] or 0)
            mon["reasoning_tokens"] += int(r["month_r"] or 0)
            mon["total_tokens"] += int(r["month_t"] or 0)

            last_used = str(r["last_used_at"] or "")
            if last_used > entry["last_used_at"]:
                entry["last_used_at"] = last_used

            entry["by_model"].append(
                {
                    "model": str(r["model"]),
                    "calls": calls,
                    "prompt_tokens": p_tok,
                    "completion_tokens": c_tok,
                    "reasoning_tokens": r_tok,
                    "total_tokens": t_tok,
                }
            )
        return summary

    def clear_provider_usage(self, provider_id: int | None = None) -> int:
        if provider_id is not None:
            cur = self._conn.execute("DELETE FROM llm_usage_logs WHERE provider_id = ?", (provider_id,))
        else:
            cur = self._conn.execute("DELETE FROM llm_usage_logs")
        self._conn.commit()
        return int(cur.rowcount)

    def set_active_provider(self, provider_id: int, *, model: str | None = None) -> LLMProvider | None:
        existing = self.get_provider(provider_id)
        if existing is None:
            return None
        now = _iso(datetime.now(timezone.utc)) or ""
        try:
            self._conn.execute("UPDATE llm_providers SET is_active = 0")
            if model is not None and model.strip():
                m = model.strip()
                models = list(existing.models)
                if m not in models:
                    models.insert(0, m)
                self._conn.execute(
                    "UPDATE llm_providers SET is_active = 1, model = ?, models_json = ?, updated_at = ? WHERE id = ?",
                    (m, json.dumps(models, ensure_ascii=False), now, provider_id),
                )
            else:
                self._conn.execute(
                    "UPDATE llm_providers SET is_active = 1, updated_at = ? WHERE id = ?",
                    (now, provider_id),
                )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return self.get_provider(provider_id)

    def delete_provider(self, provider_id: int) -> bool:
        existing = self.get_provider(provider_id)
        if existing is None:
            return False
        try:
            self._conn.execute("DELETE FROM llm_providers WHERE id = ?", (provider_id,))
            self._conn.execute("DELETE FROM llm_usage_logs WHERE provider_id = ?", (provider_id,))
            self._conn.execute("UPDATE chat_settings SET memory_provider_id = NULL WHERE memory_provider_id = ?", (provider_id,))
            if existing.is_active:
                next_row = self._conn.execute("SELECT id FROM llm_providers ORDER BY id ASC LIMIT 1").fetchone()
                if next_row:
                    self._conn.execute("UPDATE llm_providers SET is_active = 1 WHERE id = ?", (int(next_row["id"]),))
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return True

    # -------------------- Chat Settings & History --------------------

    def get_chat_settings(self) -> ChatSettings:
        row = self._conn.execute("SELECT * FROM chat_settings WHERE id = 1").fetchone()
        if not row:
            return ChatSettings()
        row_keys = set(row.keys())
        return ChatSettings(
            enabled=bool(row["enabled"]),
            system_prompt=str(row["system_prompt"]),
            temperature=float(row["temperature"]),
            max_tokens=int(row["max_tokens"]),
            history_turns=int(row["history_turns"]),
            timeout_seconds=float(row["timeout_seconds"]),
            inject_reset_context=bool(row["inject_reset_context"]),
            human_mode=bool(row["human_mode"]) if "human_mode" in row_keys else True,
            split_bubbles=bool(row["split_bubbles"]) if "split_bubbles" in row_keys else True,
            memory_enabled=bool(row["memory_enabled"]) if "memory_enabled" in row_keys else True,
            meme_enabled=bool(row["meme_enabled"]) if "meme_enabled" in row_keys else True,
            meme_cooldown_turns=max(0, min(20, int(row["meme_cooldown_turns"]))) if "meme_cooldown_turns" in row_keys else 2,
            meme_online_search=bool(row["meme_online_search"]) if "meme_online_search" in row_keys else True,
            meme_auto_save_online=bool(row["meme_auto_save_online"]) if "meme_auto_save_online" in row_keys else True,
            memecub_api_key=str(row["memecub_api_key"] or "") if "memecub_api_key" in row_keys else "",
            memory_provider_id=int(row["memory_provider_id"]) if ("memory_provider_id" in row_keys and row["memory_provider_id"] is not None) else None,
            memory_model=str(row["memory_model"] or "") if "memory_model" in row_keys else "",
            memory_batch_messages=max(4, min(50, int(row["memory_batch_messages"]))) if "memory_batch_messages" in row_keys else 10,
            memory_idle_minutes=max(1, min(180, int(row["memory_idle_minutes"]))) if "memory_idle_minutes" in row_keys else 10,
            memory_recall_enabled=bool(row["memory_recall_enabled"]) if "memory_recall_enabled" in row_keys else True,
            memory_familiarity_enabled=bool(row["memory_familiarity_enabled"]) if "memory_familiarity_enabled" in row_keys else True,
            debounce_seconds=round(max(0.0, min(8.0, float(row["debounce_seconds"]))), 1) if "debounce_seconds" in row_keys else 2.0,
            daily_state_enabled=bool(row["daily_state_enabled"]) if "daily_state_enabled" in row_keys else True,
            daily_user_limit=max(0, min(2000, int(row["daily_user_limit"]))) if "daily_user_limit" in row_keys else 80,
            daily_token_limit=max(0, min(50_000_000, int(row["daily_token_limit"]))) if "daily_token_limit" in row_keys else 0,
            image_gen_enabled=bool(row["image_gen_enabled"]) if "image_gen_enabled" in row_keys else True,
            image_model=(str(row["image_model"] or "").strip() or "gpt-image-2.6-flare") if "image_model" in row_keys else "gpt-image-2.6-flare",
            daily_image_limit=max(0, min(200, int(row["daily_image_limit"]))) if "daily_image_limit" in row_keys else 10,
            updated_at=str(row["updated_at"]),
        )

    def save_chat_settings(
        self,
        *,
        enabled: bool,
        system_prompt: str,
        temperature: float,
        max_tokens: int,
        history_turns: int,
        timeout_seconds: float,
        inject_reset_context: bool,
        human_mode: bool = True,
        split_bubbles: bool = True,
        memory_enabled: bool = True,
        meme_enabled: bool = True,
        meme_cooldown_turns: int = 2,
        meme_online_search: bool = True,
        meme_auto_save_online: bool = True,
        memecub_api_key: str | None = None,
        clear_memecub_api_key: bool = False,
        memory_provider_id: int | None = None,
        memory_model: str = "",
        memory_batch_messages: int = 10,
        memory_idle_minutes: int = 10,
        memory_recall_enabled: bool = True,
        memory_familiarity_enabled: bool = True,
        debounce_seconds: float = 2.0,
        daily_state_enabled: bool = True,
        daily_user_limit: int = 80,
        daily_token_limit: int = 0,
        image_gen_enabled: bool = True,
        image_model: str = "gpt-image-2.6-flare",
        daily_image_limit: int = 10,
    ) -> ChatSettings:
        existing = self.get_chat_settings()
        if clear_memecub_api_key:
            final_mc_key = ""
        elif memecub_api_key is not None and memecub_api_key.strip() != "":
            final_mc_key = memecub_api_key.strip()[:256]
        else:
            final_mc_key = existing.memecub_api_key

        now = _iso(datetime.now(timezone.utc)) or ""
        clamped_temp = max(0.0, min(2.0, float(temperature)))
        clamped_tokens = max(64, min(16384, int(max_tokens)))
        clamped_turns = max(0, min(30, int(history_turns)))
        clamped_timeout = max(5.0, min(180.0, float(timeout_seconds)))
        clamped_meme_cd = max(0, min(20, int(meme_cooldown_turns)))
        clamped_batch = max(4, min(50, int(memory_batch_messages)))
        clamped_idle = max(1, min(180, int(memory_idle_minutes)))
        clamped_debounce = round(max(0.0, min(8.0, float(debounce_seconds))), 1)
        clamped_user_lim = max(0, min(2000, int(daily_user_limit)))
        clamped_tok_lim = max(0, min(50_000_000, int(daily_token_limit)))
        clean_img_model = (image_model or "").strip()[:120] or "gpt-image-2.6-flare"
        clamped_img_lim = max(0, min(200, int(daily_image_limit)))
        clean_mem_pid = int(memory_provider_id) if (memory_provider_id is not None and int(memory_provider_id) > 0) else None
        clean_mem_model = (memory_model or "").strip()[:180]
        self._conn.execute(
            """
            INSERT INTO chat_settings (
                id, enabled, system_prompt, temperature, max_tokens,
                history_turns, timeout_seconds, inject_reset_context,
                human_mode, split_bubbles, memory_enabled, meme_enabled, meme_cooldown_turns,
                meme_online_search, meme_auto_save_online, memecub_api_key,
                memory_provider_id, memory_model, memory_batch_messages, memory_idle_minutes,
                memory_recall_enabled, memory_familiarity_enabled,
                debounce_seconds, daily_state_enabled, daily_user_limit, daily_token_limit,
                image_gen_enabled, image_model, daily_image_limit,
                updated_at
            ) VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                enabled = excluded.enabled,
                system_prompt = excluded.system_prompt,
                temperature = excluded.temperature,
                max_tokens = excluded.max_tokens,
                history_turns = excluded.history_turns,
                timeout_seconds = excluded.timeout_seconds,
                inject_reset_context = excluded.inject_reset_context,
                human_mode = excluded.human_mode,
                split_bubbles = excluded.split_bubbles,
                memory_enabled = excluded.memory_enabled,
                meme_enabled = excluded.meme_enabled,
                meme_cooldown_turns = excluded.meme_cooldown_turns,
                meme_online_search = excluded.meme_online_search,
                meme_auto_save_online = excluded.meme_auto_save_online,
                memecub_api_key = excluded.memecub_api_key,
                memory_provider_id = excluded.memory_provider_id,
                memory_model = excluded.memory_model,
                memory_batch_messages = excluded.memory_batch_messages,
                memory_idle_minutes = excluded.memory_idle_minutes,
                memory_recall_enabled = excluded.memory_recall_enabled,
                memory_familiarity_enabled = excluded.memory_familiarity_enabled,
                debounce_seconds = excluded.debounce_seconds,
                daily_state_enabled = excluded.daily_state_enabled,
                daily_user_limit = excluded.daily_user_limit,
                daily_token_limit = excluded.daily_token_limit,
                image_gen_enabled = excluded.image_gen_enabled,
                image_model = excluded.image_model,
                daily_image_limit = excluded.daily_image_limit,
                updated_at = excluded.updated_at
            """,
            (
                1 if enabled else 0,
                system_prompt.strip() or DEFAULT_SYSTEM_PROMPT,
                clamped_temp,
                clamped_tokens,
                clamped_turns,
                clamped_timeout,
                1 if inject_reset_context else 0,
                1 if human_mode else 0,
                1 if split_bubbles else 0,
                1 if memory_enabled else 0,
                1 if meme_enabled else 0,
                clamped_meme_cd,
                1 if meme_online_search else 0,
                1 if meme_auto_save_online else 0,
                final_mc_key,
                clean_mem_pid,
                clean_mem_model,
                clamped_batch,
                clamped_idle,
                1 if memory_recall_enabled else 0,
                1 if memory_familiarity_enabled else 0,
                clamped_debounce,
                1 if daily_state_enabled else 0,
                clamped_user_lim,
                clamped_tok_lim,
                1 if image_gen_enabled else 0,
                clean_img_model,
                clamped_img_lim,
                now,
            ),
        )
        self._conn.commit()
        return self.get_chat_settings()

    def update_meme_remote_config(
        self,
        *,
        meme_online_search: bool | None = None,
        meme_auto_save_online: bool | None = None,
        memecub_api_key: str | None = None,
        clear_memecub_api_key: bool = False,
    ) -> ChatSettings:
        cur = self.get_chat_settings()
        return self.save_chat_settings(
            enabled=cur.enabled,
            system_prompt=cur.system_prompt,
            temperature=cur.temperature,
            max_tokens=cur.max_tokens,
            history_turns=cur.history_turns,
            timeout_seconds=cur.timeout_seconds,
            inject_reset_context=cur.inject_reset_context,
            human_mode=cur.human_mode,
            split_bubbles=cur.split_bubbles,
            memory_enabled=cur.memory_enabled,
            meme_enabled=cur.meme_enabled,
            meme_cooldown_turns=cur.meme_cooldown_turns,
            meme_online_search=cur.meme_online_search if meme_online_search is None else bool(meme_online_search),
            meme_auto_save_online=cur.meme_auto_save_online if meme_auto_save_online is None else bool(meme_auto_save_online),
            memecub_api_key=memecub_api_key,
            clear_memecub_api_key=clear_memecub_api_key,
            memory_provider_id=cur.memory_provider_id,
            memory_model=cur.memory_model,
            memory_batch_messages=cur.memory_batch_messages,
            memory_idle_minutes=cur.memory_idle_minutes,
            memory_recall_enabled=cur.memory_recall_enabled,
            memory_familiarity_enabled=cur.memory_familiarity_enabled,
            debounce_seconds=cur.debounce_seconds,
            daily_state_enabled=cur.daily_state_enabled,
            daily_user_limit=cur.daily_user_limit,
            daily_token_limit=cur.daily_token_limit,
            image_gen_enabled=cur.image_gen_enabled,
            image_model=cur.image_model,
            daily_image_limit=cur.daily_image_limit,
        )

    # -------------------- Daily Life State & Usage Guardrails --------------------

    _DAILY_MOODS_MON = ("周一早起怨念极重，全靠冰饮续命", "周一魂还没从周末收回来，只想摸鱼", "周一有点犯懒，但心态居然还行")
    _DAILY_MOODS_FRI = ("周五心情起飞，已经开始倒计时下班", "周五自带雀跃buff，看啥都顺眼", "熬到周五了，人虽累但精神贼好")
    _DAILY_MOODS_WEEKEND = ("周末睡到自然醒，整个人松弛得很", "周末懒洋洋宅着，主打一个啥也不急", "周末电量满格，心情美滋滋")
    _DAILY_MOODS_WORK = ("今天状态平稳，一边搬砖一边顺手摸鱼", "今天略微犯困，不过嘴皮子依然利索", "今天莫名心情不错，想跟人唠两句闲嗑", "今天有点想摆烂，全靠干饭撑着", "今天脑子还挺清醒，偶尔想皮一下")
    _DAILY_FOODS = (
        "红烧牛肉面加煎蛋", "三分糖冰奶茶配小吃", "猪脚饭多浇汁", "脆皮烧鸭饭",
        "番茄鸡蛋拌面", "烤冷面加烤肠", "麻辣拌多放麻酱", "生椰拿铁配吐司",
        "黄焖鸡米饭微辣", "葱油拌面配卤蛋", "鲜虾云吞面", "柠檬茶配炸鸡",
    )
    _DAILY_PLANS_WORK = (
        "下班窝着刷两集剧", "晚上早点躺平刷手机（嘴上说说）", "晚饭后下楼溜达吹吹风",
        "晚上打两把轻松小游戏", "戴耳机听歌发会儿呆", "晚上早点洗漱追点老番",
    )
    _DAILY_PLANS_WEEKEND = (
        "下午补个回笼觉", "瘫着把囤的剧和视频清一清", "出门晃悠买杯冰奶茶",
        "宅家打游戏听歌摆烂", "顺手把桌角杂物归置一下再躺平",
    )

    @staticmethod
    def _local_day_bounds(tz_name: str, now: datetime | None = None) -> tuple[str, str, int]:
        local_now = ensure_utc(now).astimezone(get_zone(tz_name))
        start_utc = local_now.replace(hour=0, minute=0, second=0, microsecond=0).astimezone(timezone.utc)
        return _iso(start_utc) or "", local_now.strftime("%Y-%m-%d"), local_now.weekday()

    def _pick_daily_state_text(self, weekday: int, *, avoid: str = "") -> str:
        moods = (
            self._DAILY_MOODS_MON if weekday == 0
            else self._DAILY_MOODS_FRI if weekday == 4
            else self._DAILY_MOODS_WEEKEND if weekday >= 5
            else self._DAILY_MOODS_WORK
        )
        plans = self._DAILY_PLANS_WEEKEND if weekday >= 5 else self._DAILY_PLANS_WORK
        for _ in range(6):
            text = f"{secrets.choice(moods)}；今天嘴馋{secrets.choice(self._DAILY_FOODS)}；打算{secrets.choice(plans)}。"
            if text != avoid:
                return text
        return text

    def get_or_create_daily_state(
        self,
        *,
        tz_name: str = "Asia/Shanghai",
        now: datetime | None = None,
        reroll: bool = False,
    ) -> dict[str, Any]:
        """Return today's consistent bot life-state (stored in app_meta, 0 LLM cost, changes once/day)."""
        _, today_str, weekday = self._local_day_bounds(tz_name, now)
        row = self._conn.execute("SELECT value FROM app_meta WHERE key = 'bot_daily_state'").fetchone()
        prev_text = ""
        if row:
            try:
                parsed = json.loads(str(row["value"] or "{}"))
                if isinstance(parsed, dict) and parsed.get("date") == today_str and str(parsed.get("text") or "").strip():
                    prev_text = str(parsed["text"]).strip()
                    if not reroll:
                        return {"date": today_str, "text": prev_text, "custom": bool(parsed.get("custom", False))}
            except (ValueError, TypeError):
                pass
        fresh = self._pick_daily_state_text(weekday, avoid=prev_text)
        payload = {"date": today_str, "text": fresh, "custom": False}
        self._conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('bot_daily_state', ?)",
            (json.dumps(payload, ensure_ascii=False),),
        )
        self._conn.commit()
        return payload

    def set_daily_state(
        self,
        text: str,
        *,
        tz_name: str = "Asia/Shanghai",
        now: datetime | None = None,
    ) -> dict[str, Any]:
        clean = " ".join((text or "").split()).strip()[:180]
        if not clean:
            return self.get_or_create_daily_state(tz_name=tz_name, now=now, reroll=True)
        _, today_str, _ = self._local_day_bounds(tz_name, now)
        payload = {"date": today_str, "text": clean, "custom": True}
        self._conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('bot_daily_state', ?)",
            (json.dumps(payload, ensure_ascii=False),),
        )
        self._conn.commit()
        return payload

    def get_today_total_tokens(self, *, tz_name: str = "Asia/Shanghai", now: datetime | None = None) -> int:
        """Fast index-backed query for today's total LLM tokens without scanning chat_messages."""
        start_utc, _, _ = self._local_day_bounds(tz_name, now)
        row = self._conn.execute(
            "SELECT COALESCE(SUM(total_tokens), 0) AS toks FROM llm_usage_logs WHERE created_at >= ?",
            (start_utc,),
        ).fetchone()
        return int(row["toks"] or 0) if row else 0

    def get_today_usage_stats(self, *, tz_name: str = "Asia/Shanghai", now: datetime | None = None) -> dict[str, Any]:
        start_utc, today_str, _ = self._local_day_bounds(tz_name, now)
        row = self._conn.execute(
            "SELECT COUNT(*) AS reqs, COALESCE(SUM(total_tokens), 0) AS toks FROM llm_usage_logs WHERE created_at >= ?",
            (start_utc,),
        ).fetchone()
        msg_row = self._conn.execute(
            "SELECT COUNT(*) AS turns, COUNT(DISTINCT session_key) AS sess FROM chat_messages WHERE role = 'user' AND created_at >= ?",
            (start_utc,),
        ).fetchone()
        return {
            "date": today_str,
            "requests": int(row["reqs"] or 0) if row else 0,
            "tokens": int(row["toks"] or 0) if row else 0,
            "user_turns": int(msg_row["turns"] or 0) if msg_row else 0,
            "active_sessions": int(msg_row["sess"] or 0) if msg_row else 0,
        }

    def count_session_today_turns(
        self,
        session_key: str,
        *,
        tz_name: str = "Asia/Shanghai",
        now: datetime | None = None,
    ) -> int:
        start_utc, _, _ = self._local_day_bounds(tz_name, now)
        row = self._conn.execute(
            "SELECT COUNT(*) AS cnt FROM chat_messages WHERE session_key = ? AND role = 'user' AND created_at >= ?",
            ((session_key or "").strip(), start_utc),
        ).fetchone()
        return int(row["cnt"] or 0) if row else 0

    def count_session_today_images(
        self,
        session_key: str,
        *,
        tz_name: str = "Asia/Shanghai",
        now: datetime | None = None,
    ) -> int:
        start_utc, _, _ = self._local_day_bounds(tz_name, now)
        row = self._conn.execute(
            """
            SELECT COUNT(*) AS cnt FROM chat_messages
            WHERE session_key = ? AND role = 'assistant' AND created_at >= ?
              AND (INSTR(content, '[生成图片') > 0 OR INSTR(content, '[改图') > 0)
            """,
            ((session_key or "").strip(), start_utc),
        ).fetchone()
        return int(row["cnt"] or 0) if row else 0

    def append_chat_message(
        self,
        session_key: str,
        role: str,
        content: str,
        *,
        provider_name: str = "",
        model: str = "",
        keep_max: int = 2000,
    ) -> None:
        now = _iso(datetime.now(timezone.utc)) or ""
        try:
            self._conn.execute(
                """
                INSERT INTO chat_messages (session_key, role, content, provider_name, model, created_at)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (session_key, role, content, provider_name, model, now),
            )
            if keep_max > 0:
                cutoff = self._conn.execute(
                    """
                    SELECT id FROM chat_messages
                    WHERE session_key = ?
                    ORDER BY id DESC
                    LIMIT 1 OFFSET ?
                    """,
                    (session_key, keep_max),
                ).fetchone()
                if cutoff is not None:
                    self._conn.execute(
                        "DELETE FROM chat_messages WHERE session_key = ? AND id <= ?",
                        (session_key, int(cutoff["id"])),
                    )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise

    def get_chat_history(self, session_key: str, *, limit_messages: int = 20) -> list[ChatMessage]:
        if limit_messages <= 0:
            return []
        rows = self._conn.execute(
            """
            SELECT * FROM (
                SELECT * FROM chat_messages
                WHERE session_key = ?
                ORDER BY id DESC
                LIMIT ?
            ) sub
            ORDER BY id ASC
            """,
            (session_key, limit_messages),
        ).fetchall()
        return [
            ChatMessage(
                id=int(r["id"]),
                session_key=str(r["session_key"]),
                role=str(r["role"]),
                content=str(r["content"]),
                provider_name=str(r["provider_name"]),
                model=str(r["model"]),
                created_at=str(r["created_at"]),
            )
            for r in rows
        ]

    def query_chat_messages(
        self,
        *,
        session_key: str | None = None,
        keyword: str | None = None,
        role: str | None = None,
        before_id: int | None = None,
        limit: int = 100,
    ) -> tuple[list[ChatMessage], bool, int]:
        """Query chat messages chronologically with optional filters and cursor pagination."""
        clamped_limit = max(1, min(500, int(limit)))
        clauses: list[str] = []
        params: list[Any] = []
        if session_key:
            clauses.append("session_key = ?")
            params.append(session_key)
        if role in ("user", "assistant"):
            clauses.append("role = ?")
            params.append(role)
        kw = (keyword or "").strip()
        if kw:
            clauses.append("INSTR(LOWER(content), LOWER(?)) > 0")
            params.append(kw)

        base_where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        cnt_row = self._conn.execute(
            f"SELECT COUNT(*) AS cnt FROM chat_messages {base_where}",
            params,
        ).fetchone()
        total = int(cnt_row["cnt"]) if cnt_row else 0

        page_clauses = list(clauses)
        page_params = list(params)
        if before_id is not None:
            page_clauses.append("id < ?")
            page_params.append(int(before_id))
        page_where = f"WHERE {' AND '.join(page_clauses)}" if page_clauses else ""
        page_params.append(clamped_limit + 1)

        rows = self._conn.execute(
            f"SELECT * FROM chat_messages {page_where} ORDER BY id DESC LIMIT ?",
            page_params,
        ).fetchall()
        has_more = len(rows) > clamped_limit
        selected = list(reversed(rows[:clamped_limit]))
        messages = [
            ChatMessage(
                id=int(r["id"]),
                session_key=str(r["session_key"]),
                role=str(r["role"]),
                content=str(r["content"]),
                provider_name=str(r["provider_name"]),
                model=str(r["model"]),
                created_at=str(r["created_at"]),
            )
            for r in selected
        ]
        return messages, has_more, total

    def get_session_labels(self) -> dict[str, str]:
        labels: dict[str, str] = {}
        for sr in self._conn.execute("SELECT target_type, target_id, label FROM subscribers WHERE label != ''").fetchall():
            val = str(sr["label"]).strip()
            if val:
                labels[f"{sr['target_type']}:{sr['target_id']}"] = val
        for lr in self._conn.execute("SELECT session_key, label FROM session_labels WHERE label != ''").fetchall():
            val = str(lr["label"]).strip()
            if val:
                labels[str(lr["session_key"])] = val
        return labels

    def set_session_label(self, session_key: str, label: str) -> str:
        """Set or clear (when blank) a custom human-readable remark for a session_key."""
        skey = session_key.strip()
        clean = " ".join((label or "").split())[:60]
        try:
            if clean:
                now = _iso(datetime.now(timezone.utc)) or ""
                self._conn.execute(
                    """
                    INSERT INTO session_labels (session_key, label, updated_at)
                    VALUES (?, ?, ?)
                    ON CONFLICT(session_key) DO UPDATE SET
                        label = excluded.label,
                        updated_at = excluded.updated_at
                    """,
                    (skey, clean, now),
                )
            else:
                self._conn.execute("DELETE FROM session_labels WHERE session_key = ?", (skey,))

            if ":" in skey:
                ttype, tid = skey.split(":", 1)
                if ttype in ("c2c", "group", "channel") and tid:
                    self._conn.execute(
                        "UPDATE subscribers SET label = ? WHERE target_type = ? AND target_id = ?",
                        (clean, ttype, tid),
                    )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return clean

    def list_chat_sessions(self) -> list[dict[str, Any]]:
        sub_labels = self.get_session_labels()

        rows = self._conn.execute(
            """
            SELECT
                agg.session_key,
                agg.message_count,
                agg.user_count,
                agg.assistant_count,
                agg.first_message_at,
                agg.last_message_at,
                agg.last_id,
                lm.content AS last_content,
                lm.role AS last_role
            FROM (
                SELECT
                    session_key,
                    COUNT(*) AS message_count,
                    SUM(CASE WHEN role = 'user' THEN 1 ELSE 0 END) AS user_count,
                    SUM(CASE WHEN role = 'assistant' THEN 1 ELSE 0 END) AS assistant_count,
                    MIN(created_at) AS first_message_at,
                    MAX(created_at) AS last_message_at,
                    MAX(id) AS last_id
                FROM chat_messages
                GROUP BY session_key
            ) agg
            JOIN chat_messages lm ON lm.id = agg.last_id
            ORDER BY agg.last_message_at DESC, agg.last_id DESC
            """
        ).fetchall()
        result: list[dict[str, Any]] = []
        for r in rows:
            skey = str(r["session_key"])
            raw_last = " ".join(str(r["last_content"] or "").split())
            preview = raw_last[:80] + ("…" if len(raw_last) > 80 else "")
            result.append(
                {
                    "session_key": skey,
                    "label": sub_labels.get(skey, ""),
                    "message_count": int(r["message_count"]),
                    "user_count": int(r["user_count"] or 0),
                    "assistant_count": int(r["assistant_count"] or 0),
                    "first_message_at": str(r["first_message_at"] or ""),
                    "last_message_at": str(r["last_message_at"] or ""),
                    "last_role": str(r["last_role"] or ""),
                    "last_preview": preview,
                }
            )
        return result

    def _snapshot_familiarity_before_clear(self, session_key: str | None = None) -> None:
        """Persist historical turn/day counts into memory_cursor so /clear never drops pre-existing familiarity."""
        if session_key:
            rows = self._conn.execute(
                """
                SELECT session_key, COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt
                FROM chat_messages
                WHERE session_key = ? AND role = 'user'
                GROUP BY session_key
                """,
                (session_key,),
            ).fetchall()
        else:
            rows = self._conn.execute(
                """
                SELECT session_key, COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt
                FROM chat_messages
                WHERE role = 'user'
                GROUP BY session_key
                """
            ).fetchall()
        for r in rows:
            skey = str(r["session_key"])
            u_cnt = int(r["u_cnt"] or 0)
            d_cnt = int(r["d_cnt"] or 0)
            if u_cnt <= 0 and d_cnt <= 0:
                continue
            self._conn.execute(
                """
                INSERT INTO memory_cursor (session_key, active_days, total_user_turns)
                VALUES (?, ?, ?)
                ON CONFLICT(session_key) DO UPDATE SET
                    active_days = MAX(memory_cursor.active_days, excluded.active_days),
                    total_user_turns = MAX(memory_cursor.total_user_turns, excluded.total_user_turns)
                """,
                (skey, d_cnt, u_cnt),
            )

    def clear_chat_history(self, session_key: str | None = None) -> int:
        try:
            self._snapshot_familiarity_before_clear(session_key)
            if session_key:
                cur = self._conn.execute("DELETE FROM chat_messages WHERE session_key = ?", (session_key,))
                # Keep familiarity counters & long-term persona_note across /clear; reset message cursor & rolling summary
                self._conn.execute(
                    "UPDATE memory_cursor SET last_message_id = 0, rolling_summary = '', summary_through_id = 0 WHERE session_key = ?",
                    (session_key,),
                )
            else:
                cur = self._conn.execute("DELETE FROM chat_messages")
                self._conn.execute("UPDATE memory_cursor SET last_message_id = 0, rolling_summary = '', summary_through_id = 0")
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        return int(cur.rowcount)

    # -------------------- User Long-Term Memories (L1 Profile + L2 Episodes + L3 Recall) --------------------

    @staticmethod
    def _norm_memory_kind(raw: str | None) -> str:
        return "episode" if (raw or "").strip().lower() == "episode" else "fact"

    @staticmethod
    def _row_to_memory(r: sqlite3.Row) -> dict[str, Any]:
        return {
            "id": int(r["id"]),
            "session_key": str(r["session_key"]),
            "fact": str(r["fact"]),
            "kind": str(r["kind"] or "fact"),
            "event_date": str(r["event_date"] or ""),
            "follow_up": bool(r["follow_up"]),
            "archived": bool(r["archived"]),
            "created_at": str(r["created_at"]),
            "updated_at": str(r["updated_at"]),
        }

    def list_user_memories(
        self,
        session_key: str,
        *,
        kind: str | None = None,
        include_archived: bool = False,
        limit: int = 60,
    ) -> list[dict[str, Any]]:
        skey = (session_key or "").strip()
        if not skey:
            return []
        clauses = ["session_key = ?"]
        params: list[Any] = [skey]
        if kind in ("fact", "episode"):
            clauses.append("kind = ?")
            params.append(kind)
        if not include_archived:
            clauses.append("archived = 0")
        params.append(max(1, min(150, int(limit))))
        rows = self._conn.execute(
            f"""
            SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at
            FROM user_memories
            WHERE {' AND '.join(clauses)}
            ORDER BY archived ASC, follow_up DESC, event_date DESC, updated_at DESC, id DESC
            LIMIT ?
            """,
            params,
        ).fetchall()
        return [self._row_to_memory(r) for r in rows]

    def count_memories_by_session(self) -> dict[str, int]:
        rows = self._conn.execute(
            "SELECT session_key, COUNT(*) AS cnt FROM user_memories WHERE archived = 0 GROUP BY session_key"
        ).fetchall()
        return {str(r["session_key"]): int(r["cnt"]) for r in rows}

    def add_user_memory(
        self,
        session_key: str,
        fact: str,
        *,
        kind: str = "fact",
        event_date: str = "",
        follow_up: bool = False,
        max_per_session: int = 20,
    ) -> dict[str, Any] | None:
        skey = (session_key or "").strip()
        k = self._norm_memory_kind(kind)
        max_len = 80 if k == "episode" else 60
        clean = " ".join((fact or "").split()).strip(" -•·。；;")[:max_len]
        if not skey or len(clean) < 2:
            return None
        ev_date = (event_date or "").strip()[:10] if k == "episode" else ""
        fu = 1 if (k == "episode" and follow_up) else 0
        now = _iso(datetime.now(timezone.utc)) or ""
        existing = self._conn.execute(
            "SELECT * FROM user_memories WHERE session_key = ? AND LOWER(fact) = LOWER(?) LIMIT 1",
            (skey, clean),
        ).fetchone()
        if existing:
            self._conn.execute(
                """
                UPDATE user_memories
                SET fact = ?, kind = ?, event_date = CASE WHEN ? != '' THEN ? ELSE event_date END,
                    follow_up = ?, archived = 0, updated_at = ?
                WHERE id = ?
                """,
                (clean, k, ev_date, ev_date, fu, now, int(existing["id"])),
            )
            self._conn.commit()
            row = self._conn.execute("SELECT * FROM user_memories WHERE id = ?", (int(existing["id"]),)).fetchone()
            return self._row_to_memory(row) if row else None

        try:
            cur = self._conn.execute(
                """
                INSERT INTO user_memories (session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at)
                VALUES (?, ?, ?, ?, ?, 0, ?, ?)
                """,
                (skey, clean, k, ev_date, fu, now, now),
            )
            mid = int(cur.lastrowid or 0)
            if k == "fact" and max_per_session > 0:
                self._conn.execute(
                    """
                    DELETE FROM user_memories
                    WHERE session_key = ? AND kind = 'fact' AND archived = 0
                      AND id NOT IN (
                          SELECT id FROM user_memories
                          WHERE session_key = ? AND kind = 'fact' AND archived = 0
                          ORDER BY updated_at DESC, id DESC
                          LIMIT ?
                      )
                    """,
                    (skey, skey, max_per_session),
                )
            elif k == "episode":
                # Keep top 20 active episodes; archive older ones for L3 recall instead of deleting
                self._conn.execute(
                    """
                    UPDATE user_memories SET archived = 1, follow_up = 0
                    WHERE session_key = ? AND kind = 'episode' AND archived = 0
                      AND id NOT IN (
                          SELECT id FROM user_memories
                          WHERE session_key = ? AND kind = 'episode' AND archived = 0
                          ORDER BY follow_up DESC, event_date DESC, updated_at DESC, id DESC
                          LIMIT 20
                      )
                    """,
                    (skey, skey),
                )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            raise
        row = self._conn.execute("SELECT * FROM user_memories WHERE id = ?", (mid,)).fetchone()
        return self._row_to_memory(row) if row else None

    def update_user_memory(
        self,
        memory_id: int,
        *,
        session_key: str | None = None,
        fact: str | None = None,
        kind: str | None = None,
        event_date: str | None = None,
        follow_up: bool | None = None,
        archived: bool | None = None,
    ) -> dict[str, Any] | None:
        if session_key is not None:
            row = self._conn.execute(
                "SELECT * FROM user_memories WHERE id = ? AND session_key = ?",
                (int(memory_id), session_key.strip()),
            ).fetchone()
        else:
            row = self._conn.execute("SELECT * FROM user_memories WHERE id = ?", (int(memory_id),)).fetchone()
        if not row:
            return None
        new_kind = self._norm_memory_kind(kind) if kind is not None else str(row["kind"] or "fact")
        max_len = 80 if new_kind == "episode" else 60
        new_fact = (
            " ".join((fact or "").split()).strip(" -•·。；;")[:max_len]
            if fact is not None
            else str(row["fact"])
        )
        if len(new_fact) < 2:
            return None
        new_date = ((event_date or "").strip()[:10] if event_date is not None else str(row["event_date"] or "")) if new_kind == "episode" else ""
        new_fu = (1 if follow_up else 0) if follow_up is not None else int(row["follow_up"] or 0)
        if new_kind != "episode":
            new_fu = 0
        new_arch = (1 if archived else 0) if archived is not None else int(row["archived"] or 0)
        if new_arch:
            new_fu = 0
        now = _iso(datetime.now(timezone.utc)) or ""
        try:
            self._conn.execute(
                """
                UPDATE user_memories
                SET fact = ?, kind = ?, event_date = ?, follow_up = ?, archived = ?, updated_at = ?
                WHERE id = ?
                """,
                (new_fact, new_kind, new_date, new_fu, new_arch, now, int(memory_id)),
            )
            self._conn.commit()
        except sqlite3.IntegrityError:
            self._conn.rollback()
            # Target text duplicates another row in this session: remove the superseded row cleanly
            dup = self._conn.execute(
                "SELECT id FROM user_memories WHERE session_key = ? AND LOWER(fact) = LOWER(?) AND id != ? LIMIT 1",
                (str(row["session_key"]), new_fact, int(memory_id)),
            ).fetchone()
            if dup:
                try:
                    self._conn.execute("DELETE FROM user_memories WHERE id = ?", (int(memory_id),))
                    self._conn.execute("UPDATE user_memories SET updated_at = ?, archived = ? WHERE id = ?", (now, new_arch, int(dup["id"])))
                    self._conn.commit()
                except Exception:
                    self._conn.rollback()
                    raise
                memory_id = int(dup["id"])
            else:
                raise
        out = self._conn.execute("SELECT * FROM user_memories WHERE id = ?", (int(memory_id),)).fetchone()
        return self._row_to_memory(out) if out else None

    def archive_stale_episodes(self, session_key: str, *, now: datetime | None = None, tz_name: str = "Asia/Shanghai") -> int:
        """Auto-archive expired L2 episodes (>30d normal, >45d follow-up) so L2 stays fresh while L3 still finds them."""
        local_today = ensure_utc(now).astimezone(get_zone(tz_name)).date()
        cut_normal = (local_today - timedelta(days=30)).isoformat()
        cut_fu = (local_today - timedelta(days=45)).isoformat()
        cur = self._conn.execute(
            """
            UPDATE user_memories
            SET archived = 1, follow_up = 0
            WHERE session_key = ? AND kind = 'episode' AND archived = 0
              AND event_date != ''
              AND ((follow_up = 0 AND event_date < ?) OR (follow_up = 1 AND event_date < ?))
            """,
            (session_key.strip(), cut_normal, cut_fu),
        )
        if cur.rowcount:
            self._conn.commit()
        return int(cur.rowcount)

    def delete_user_memory(self, memory_id: int, *, session_key: str | None = None) -> bool:
        if session_key is not None:
            cur = self._conn.execute(
                "DELETE FROM user_memories WHERE id = ? AND session_key = ?",
                (int(memory_id), session_key.strip()),
            )
        else:
            cur = self._conn.execute("DELETE FROM user_memories WHERE id = ?", (int(memory_id),))
        self._conn.commit()
        return cur.rowcount > 0

    def clear_user_memories(self, session_key: str) -> int:
        cur = self._conn.execute("DELETE FROM user_memories WHERE session_key = ?", (session_key.strip(),))
        self._conn.commit()
        return int(cur.rowcount)

    def export_user_memories_markdown(self, session_key: str, *, label: str = "", tz_name: str = "Asia/Shanghai") -> str:
        skey = session_key.strip()
        all_m = self.list_user_memories(skey, include_archived=True, limit=150)
        fam = self.get_session_familiarity(skey, tz_name=tz_name)
        title = f"{label} ({skey})" if label else skey
        lines = [
            f"# 熟人记忆 · {title}",
            f"> 关系熟度：{fam['label']}（互动 {fam['active_days']} 天 · {fam['total_user_turns']} 轮） · 好感度：{fam['affinity']}（{fam['affinity_label']}）",
            "",
        ]
        if fam.get("persona_note"):
            lines.extend(["## 相处印象与人格笔记", fam["persona_note"], ""])
        if fam.get("rolling_summary"):
            lines.extend(["## 当前对话前情摘要", fam["rolling_summary"], ""])
        facts = [m for m in all_m if m["kind"] == "fact" and not m["archived"]]
        episodes = [m for m in all_m if m["kind"] == "episode" and not m["archived"]]
        archived = [m for m in all_m if m["archived"]]
        lines.append("## 核心画像（L1）")
        lines.extend([f"- {m['fact']}" for m in facts] if facts else ["- （暂无）"])
        lines.extend(["", "## 近期日记（L2）"])
        if episodes:
            for m in episodes:
                d_part = f"[{m['event_date']}] " if m["event_date"] else ""
                fu_part = "（待跟进）" if m["follow_up"] else ""
                lines.append(f"- {d_part}{m['fact']}{fu_part}")
        else:
            lines.append("- （暂无）")
        if archived:
            lines.extend(["", "## 已归档回忆（L3 可召回）"])
            for m in archived:
                d_part = f"[{m['event_date']}] " if m["event_date"] else ""
                lines.append(f"- {d_part}{m['fact']}")
        return "\n".join(lines) + "\n"

    # -------------------- Curation Cursor, Familiarity & L3 FTS5 Recall --------------------

    def record_session_turn(self, session_key: str, local_date: str) -> None:
        skey = (session_key or "").strip()
        if not skey:
            return
        d_str = (local_date or "").strip()[:10]
        row = self._conn.execute(
            "SELECT active_days, last_active_date, total_user_turns FROM memory_cursor WHERE session_key = ?",
            (skey,),
        ).fetchone()
        if not row:
            hist = self._conn.execute(
                "SELECT COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt FROM chat_messages WHERE session_key = ? AND role = 'user'",
                (skey,),
            ).fetchone()
            init_days = max(1 if d_str else 0, int(hist["d_cnt"] or 0) if hist else 0)
            init_turns = max(1, int(hist["u_cnt"] or 0) if hist else 0)
            self._conn.execute(
                """
                INSERT INTO memory_cursor (session_key, last_message_id, last_curated_at, active_days, last_active_date, total_user_turns)
                VALUES (?, 0, '', ?, ?, ?)
                """,
                (skey, init_days, d_str, init_turns),
            )
        else:
            days = int(row["active_days"] or 0)
            prev_d = str(row["last_active_date"] or "")
            if d_str and d_str != prev_d:
                days += 1
            prev_turns = int(row["total_user_turns"] or 0)
            turns = prev_turns + 1
            if prev_turns == 0:
                hist = self._conn.execute(
                    "SELECT COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt FROM chat_messages WHERE session_key = ? AND role = 'user'",
                    (skey,),
                ).fetchone()
                if hist:
                    days = max(days, int(hist["d_cnt"] or 0))
                    turns = max(turns, int(hist["u_cnt"] or 0))
            self._conn.execute(
                "UPDATE memory_cursor SET active_days = ?, last_active_date = ?, total_user_turns = ? WHERE session_key = ?",
                (days, d_str or prev_d, turns, skey),
            )
        self._conn.commit()

    def has_chat_message(self, session_key: str, message_id: int) -> bool:
        row = self._conn.execute(
            "SELECT 1 FROM chat_messages WHERE id = ? AND session_key = ? LIMIT 1",
            (int(message_id), (session_key or "").strip()),
        ).fetchone()
        return row is not None

    def get_session_notes(self, session_key: str) -> dict[str, Any]:
        skey = (session_key or "").strip()
        def_tier, def_label = affinity_tier(DEFAULT_AFFINITY)
        empty = {
            "rolling_summary": "",
            "summary_through_id": 0,
            "persona_note": "",
            "affinity": DEFAULT_AFFINITY,
            "affinity_tier": def_tier,
            "affinity_label": def_label,
        }
        if not skey:
            return empty
        row = self._conn.execute(
            "SELECT rolling_summary, summary_through_id, persona_note, affinity FROM memory_cursor WHERE session_key = ?",
            (skey,),
        ).fetchone()
        if not row:
            return empty
        aff = clamp_affinity(int(row["affinity"])) if row["affinity"] is not None else DEFAULT_AFFINITY
        a_tier, a_lbl = affinity_tier(aff)
        return {
            "rolling_summary": str(row["rolling_summary"] or ""),
            "summary_through_id": int(row["summary_through_id"] or 0),
            "persona_note": str(row["persona_note"] or ""),
            "affinity": aff,
            "affinity_tier": a_tier,
            "affinity_label": a_lbl,
        }

    def update_session_notes(
        self,
        session_key: str,
        *,
        rolling_summary: str | None = None,
        persona_note: str | None = None,
        summary_through_id: int | None = None,
        reset_summary_cursor: bool = False,
        affinity: int | None = None,
    ) -> dict[str, Any]:
        skey = (session_key or "").strip()
        if not skey:
            return self.get_session_notes("")
        cur = self.get_session_notes(skey)
        new_sum = (
            " ".join(rolling_summary.split()).strip()[:360]
            if rolling_summary is not None
            else cur["rolling_summary"]
        )
        new_persona = (
            " ".join(persona_note.split()).strip()[:200]
            if persona_note is not None
            else cur["persona_note"]
        )
        new_tid = 0 if reset_summary_cursor else cur["summary_through_id"]
        if summary_through_id is not None:
            new_tid = max(new_tid, max(0, int(summary_through_id)))
        new_aff = clamp_affinity(affinity) if affinity is not None else cur["affinity"]
        self._conn.execute(
            """
            INSERT INTO memory_cursor (session_key, rolling_summary, summary_through_id, persona_note, affinity)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                rolling_summary = excluded.rolling_summary,
                summary_through_id = excluded.summary_through_id,
                persona_note = excluded.persona_note,
                affinity = excluded.affinity
            """,
            (skey, new_sum, new_tid, new_persona, new_aff),
        )
        self._conn.commit()
        a_tier, a_lbl = affinity_tier(new_aff)
        return {
            "rolling_summary": new_sum,
            "summary_through_id": new_tid,
            "persona_note": new_persona,
            "affinity": new_aff,
            "affinity_tier": a_tier,
            "affinity_label": a_lbl,
        }

    def _window_cutoff_id(self, session_key: str, window_messages: int) -> int | None:
        """Return exclusive upper message ID strictly outside the active sliding window, or None if no overflow."""
        win = max(0, int(window_messages))
        if win == 0:
            row = self._conn.execute(
                "SELECT MAX(id) AS mx FROM chat_messages WHERE session_key = ?",
                (session_key,),
            ).fetchone()
            return (int(row["mx"]) + 1) if (row and row["mx"] is not None) else None
        rows = self._conn.execute(
            "SELECT id FROM chat_messages WHERE session_key = ? ORDER BY id DESC LIMIT ?",
            (session_key, win),
        ).fetchall()
        if len(rows) < win:
            return None
        return int(rows[-1]["id"])

    def count_overflow_messages(self, session_key: str, *, window_messages: int) -> int:
        skey = (session_key or "").strip()
        if not skey:
            return 0
        cutoff = self._window_cutoff_id(skey, window_messages)
        if cutoff is None:
            return 0
        notes = self.get_session_notes(skey)
        row = self._conn.execute(
            "SELECT COUNT(*) AS cnt FROM chat_messages WHERE session_key = ? AND id > ? AND id < ?",
            (skey, notes["summary_through_id"], cutoff),
        ).fetchone()
        return int(row["cnt"] or 0) if row else 0

    def get_overflow_messages_for_summary(
        self,
        session_key: str,
        *,
        window_messages: int,
        limit: int = 40,
    ) -> tuple[list[ChatMessage], int]:
        """Return (chronological overflow batch outside active window, total pending overflow count).

        When backlog exceeds `limit`, returns the *most recent* `limit` overflow messages so legacy
        sessions catch up in one compact LLM call while L1/L2 curation still walks full history.
        """
        skey = (session_key or "").strip()
        if not skey:
            return [], 0
        cutoff = self._window_cutoff_id(skey, window_messages)
        if cutoff is None:
            return [], 0
        through_id = self.get_session_notes(skey)["summary_through_id"]
        cnt_row = self._conn.execute(
            "SELECT COUNT(*) AS cnt FROM chat_messages WHERE session_key = ? AND id > ? AND id < ?",
            (skey, through_id, cutoff),
        ).fetchone()
        total = int(cnt_row["cnt"] or 0) if cnt_row else 0
        if total <= 0:
            return [], 0
        lim = max(1, min(80, int(limit)))
        rows = self._conn.execute(
            """
            SELECT * FROM (
                SELECT id, session_key, role, content, provider_name, model, created_at
                FROM chat_messages
                WHERE session_key = ? AND id > ? AND id < ?
                ORDER BY id DESC
                LIMIT ?
            ) sub
            ORDER BY id ASC
            """,
            (skey, through_id, cutoff, lim),
        ).fetchall()
        msgs = [
            ChatMessage(
                id=int(r["id"]),
                session_key=str(r["session_key"]),
                role=str(r["role"]),
                content=str(r["content"]),
                provider_name=str(r["provider_name"] or ""),
                model=str(r["model"] or ""),
                created_at=str(r["created_at"]),
            )
            for r in rows
        ]
        return msgs, total

    def get_session_familiarity(
        self,
        session_key: str,
        *,
        tz_name: str = "Asia/Shanghai",
        window_messages: int | None = None,
    ) -> dict[str, Any]:
        skey = (session_key or "").strip()
        cur_row = self._conn.execute(
            """
            SELECT active_days, total_user_turns, last_message_id, last_curated_at,
                   rolling_summary, summary_through_id, persona_note, affinity
            FROM memory_cursor
            WHERE session_key = ?
            """,
            (skey,),
        ).fetchone()
        c_days = int(cur_row["active_days"] or 0) if cur_row else 0
        c_turns = int(cur_row["total_user_turns"] or 0) if cur_row else 0
        last_mid = int(cur_row["last_message_id"] or 0) if cur_row else 0
        last_cur = str(cur_row["last_curated_at"] or "") if cur_row else ""
        rolling_summary = str(cur_row["rolling_summary"] or "") if cur_row else ""
        summary_through_id = int(cur_row["summary_through_id"] or 0) if cur_row else 0
        persona_note = str(cur_row["persona_note"] or "") if cur_row else ""
        aff = (
            clamp_affinity(int(cur_row["affinity"]))
            if (cur_row and cur_row["affinity"] is not None)
            else DEFAULT_AFFINITY
        )
        aff_tier, aff_label = affinity_tier(aff)

        # Backfill seamlessly only when memory_cursor has not yet tracked turns for this session
        if c_turns > 0 and c_days > 0:
            days = c_days
            turns = c_turns
        else:
            hist = self._conn.execute(
                """
                SELECT COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt
                FROM chat_messages
                WHERE session_key = ? AND role = 'user'
                """,
                (skey,),
            ).fetchone()
            days = max(c_days, int(hist["d_cnt"] or 0) if hist else 0)
            turns = max(c_turns, int(hist["u_cnt"] or 0) if hist else 0)
        if days >= 10 or turns >= 60:
            level, label = "close", "老铁"
        elif days >= 3 or turns >= 15:
            level, label = "familiar", "混熟了"
        else:
            level, label = "new", "刚认识"
        uncurated = self._conn.execute(
            "SELECT COUNT(*) AS cnt FROM chat_messages WHERE session_key = ? AND id > ?",
            (skey, last_mid),
        ).fetchone()
        out = {
            "level": level,
            "label": label,
            "active_days": days,
            "total_user_turns": turns,
            "last_message_id": last_mid,
            "last_curated_at": last_cur,
            "uncurated_count": int(uncurated["cnt"] or 0) if uncurated else 0,
            "rolling_summary": rolling_summary,
            "summary_through_id": summary_through_id,
            "persona_note": persona_note,
            "affinity": aff,
            "affinity_tier": aff_tier,
            "affinity_label": aff_label,
        }
        if window_messages is not None:
            win = max(0, int(window_messages))
            ov_row = self._conn.execute(
                "SELECT COUNT(*) AS cnt FROM chat_messages WHERE session_key = ? AND id > ?",
                (skey, summary_through_id),
            ).fetchone()
            out["overflow_count"] = max(0, (int(ov_row["cnt"] or 0) if ov_row else 0) - win)
        return out

    def get_uncurated_messages(self, session_key: str, *, limit: int = 40) -> list[ChatMessage]:
        skey = (session_key or "").strip()
        if not skey:
            return []
        row = self._conn.execute(
            "SELECT last_message_id FROM memory_cursor WHERE session_key = ?",
            (skey,),
        ).fetchone()
        last_mid = int(row["last_message_id"] or 0) if row else 0
        rows = self._conn.execute(
            """
            SELECT id, session_key, role, content, provider_name, model, created_at
            FROM chat_messages
            WHERE session_key = ? AND id > ?
            ORDER BY id ASC
            LIMIT ?
            """,
            (skey, last_mid, max(1, min(100, int(limit)))),
        ).fetchall()
        return [
            ChatMessage(
                id=int(r["id"]),
                session_key=str(r["session_key"]),
                role=str(r["role"]),
                content=str(r["content"]),
                provider_name=str(r["provider_name"] or ""),
                model=str(r["model"] or ""),
                created_at=str(r["created_at"]),
            )
            for r in rows
        ]

    def advance_memory_cursor(self, session_key: str, last_message_id: int) -> None:
        skey = (session_key or "").strip()
        if not skey:
            return
        now = _iso(datetime.now(timezone.utc)) or ""
        mid = max(0, int(last_message_id))
        self._conn.execute(
            """
            INSERT INTO memory_cursor (session_key, last_message_id, last_curated_at)
            VALUES (?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                last_message_id = CASE WHEN excluded.last_message_id > memory_cursor.last_message_id THEN excluded.last_message_id ELSE memory_cursor.last_message_id END,
                last_curated_at = excluded.last_curated_at
            """,
            (skey, mid, now),
        )
        self._conn.commit()

    def list_sessions_due_for_curation(
        self,
        *,
        min_messages: int = 10,
        idle_minutes: int = 10,
        now: datetime | None = None,
        limit: int = 2,
    ) -> list[str]:
        cutoff = _iso(ensure_utc(now) - timedelta(minutes=max(1, int(idle_minutes)))) or ""
        rows = self._conn.execute(
            """
            SELECT m.session_key, COUNT(*) AS cnt, MAX(m.created_at) AS last_ts
            FROM chat_messages m
            LEFT JOIN memory_cursor c ON c.session_key = m.session_key
            WHERE m.id > COALESCE(c.last_message_id, 0)
            GROUP BY m.session_key
            HAVING cnt >= ? AND last_ts <= ?
            ORDER BY last_ts ASC
            LIMIT ?
            """,
            (max(2, int(min_messages)), cutoff, max(1, min(10, int(limit)))),
        ).fetchall()
        return [str(r["session_key"]) for r in rows]

    def list_sessions_missing_persona(self, *, min_messages: int = 4, limit: int = 2) -> list[str]:
        """Return sessions with existing history that still have an empty persona_note (for one-time backfill)."""
        rows = self._conn.execute(
            """
            SELECT m.session_key, COUNT(*) AS cnt, MAX(m.created_at) AS last_ts
            FROM chat_messages m
            LEFT JOIN memory_cursor c ON c.session_key = m.session_key
            WHERE COALESCE(c.persona_note, '') = ''
            GROUP BY m.session_key
            HAVING cnt >= ?
            ORDER BY last_ts DESC
            LIMIT ?
            """,
            (max(2, int(min_messages)), max(1, min(10, int(limit)))),
        ).fetchall()
        return [str(r["session_key"]) for r in rows]

    def recall_history(
        self,
        session_key: str,
        keywords: list[str],
        *,
        exclude_message_ids: set[int] | None = None,
        limit_episodes: int = 3,
        limit_messages: int = 4,
    ) -> dict[str, list[dict[str, Any]]]:
        """L3 strictly session-scoped recall across episodes (incl. archived) and chat_messages (FTS5 trigram + INSTR)."""
        skey = (session_key or "").strip()
        toks = [k.strip() for k in keywords if len(k.strip()) >= 2][:4]
        if not skey or not toks:
            return {"episodes": [], "messages": []}

        # 1. Archived & active episodes matching any keyword
        ep_ors = " OR ".join("INSTR(LOWER(fact), LOWER(?)) > 0" for _ in toks)
        ep_rows = self._conn.execute(
            f"""
            SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at
            FROM user_memories
            WHERE session_key = ? AND kind = 'episode' AND ({ep_ors})
            ORDER BY event_date DESC, updated_at DESC
            LIMIT ?
            """,
            [skey, *toks, max(1, int(limit_episodes))],
        ).fetchall()
        episodes = [self._row_to_memory(r) for r in ep_rows]

        # 2. Older chat_messages (use FTS5 trigram for len >= 3, INSTR for 2-char tokens)
        excl = {int(i) for i in (exclude_message_ids or set())}
        seen_ids: set[int] = set()
        msgs_out: list[dict[str, Any]] = []
        lim_m = max(1, int(limit_messages))

        fts_toks = [t for t in toks if len(t) >= 3]
        fts_failed = False
        if self._fts_enabled and fts_toks:
            match_expr = " OR ".join('"' + t.replace('"', '""') + '"' for t in fts_toks)
            try:
                rows = self._conn.execute(
                    """
                    SELECT m.id, m.role, m.content, m.created_at
                    FROM chat_messages_fts f
                    JOIN chat_messages m ON m.id = f.rowid
                    WHERE chat_messages_fts MATCH ? AND m.session_key = ?
                    ORDER BY m.id DESC
                    LIMIT ?
                    """,
                    (match_expr, skey, lim_m + len(excl) + 4),
                ).fetchall()
                for r in rows:
                    mid = int(r["id"])
                    if mid in excl or mid in seen_ids:
                        continue
                    seen_ids.add(mid)
                    msgs_out.append(
                        {"id": mid, "role": str(r["role"]), "content": str(r["content"]), "created_at": str(r["created_at"])}
                    )
                    if len(msgs_out) >= lim_m:
                        break
            except sqlite3.OperationalError:
                fts_failed = True

        short_toks = toks if (not self._fts_enabled or fts_failed) else [t for t in toks if len(t) == 2]
        if short_toks and len(msgs_out) < lim_m:
            m_ors = " OR ".join("INSTR(LOWER(content), LOWER(?)) > 0" for _ in short_toks)
            rows2 = self._conn.execute(
                f"""
                SELECT id, role, content, created_at
                FROM chat_messages
                WHERE session_key = ? AND ({m_ors})
                ORDER BY id DESC
                LIMIT ?
                """,
                [skey, *short_toks, lim_m + len(excl) + 4],
            ).fetchall()
            for r in rows2:
                mid = int(r["id"])
                if mid in excl or mid in seen_ids:
                    continue
                seen_ids.add(mid)
                msgs_out.append(
                    {"id": mid, "role": str(r["role"]), "content": str(r["content"]), "created_at": str(r["created_at"])}
                )
                if len(msgs_out) >= lim_m:
                    break

        msgs_out.sort(key=lambda x: x["id"])
        return {"episodes": episodes, "messages": msgs_out}

    # -------------------- Meme / Sticker Library --------------------

    def _row_to_meme(self, r: sqlite3.Row) -> MemeItem:
        return MemeItem(
            id=int(r["id"]),
            filename=str(r["filename"]),
            storage_name=str(r["storage_name"]),
            mime_type=str(r["mime_type"]),
            size_bytes=int(r["size_bytes"]),
            sha256=str(r["sha256"]),
            tags=str(r["tags"] or ""),
            enabled=bool(r["enabled"]),
            source_session=str(r["source_session"] or ""),
            use_count=int(r["use_count"] or 0),
            created_at=str(r["created_at"] or ""),
        )

    def get_meme_path(self, meme: MemeItem) -> Path:
        root = self.memes_dir.resolve()
        candidate = (root / meme.storage_name).resolve()
        if candidate.parent != root:
            raise ValueError("Invalid meme storage path")
        return candidate

    def get_meme_stats(self) -> dict[str, int]:
        row = self._conn.execute(
            """
            SELECT
                COUNT(*) AS total_count,
                SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END) AS enabled_count,
                SUM(size_bytes) AS total_bytes
            FROM memes
            """
        ).fetchone()
        return {
            "total_count": int(row["total_count"] or 0) if row else 0,
            "enabled_count": int(row["enabled_count"] or 0) if row else 0,
            "total_bytes": int(row["total_bytes"] or 0) if row else 0,
            "max_bytes": MEME_MAX_TOTAL_BYTES,
            "max_count": MEME_MAX_COUNT,
        }

    def add_meme(
        self,
        *,
        raw_bytes: bytes,
        mime_type: str,
        filename: str = "",
        tags: str = "",
        enabled: bool = True,
        source_session: str = "",
    ) -> tuple[MemeItem, bool]:
        """Store a meme file on disk with SHA-256 deduplication and size caps. Returns (item, created)."""
        if not raw_bytes:
            raise ValueError("图片内容为空")
        if len(raw_bytes) > MEME_MAX_FILE_BYTES:
            raise ValueError(f"单张表情包不能超过 {MEME_MAX_FILE_BYTES // (1024 * 1024)}MB")
        mime = (mime_type or "").split(";", 1)[0].strip().lower()
        if mime in ("image/jpg", "image/pjpeg"):
            mime = "image/jpeg"
        ext = _MEME_MIME_TO_EXT.get(mime)
        if not ext:
            raise ValueError("仅支持 PNG / JPG / GIF / WEBP 格式表情包")

        digest = hashlib.sha256(raw_bytes).hexdigest()
        clean_tags = normalize_meme_tags(tags)

        existing_row = self._conn.execute("SELECT * FROM memes WHERE sha256 = ?", (digest,)).fetchone()
        if existing_row:
            item = self._row_to_meme(existing_row)
            if clean_tags:
                merged = normalize_meme_tags(f"{item.tags}, {clean_tags}")
                if merged != item.tags:
                    self._conn.execute("UPDATE memes SET tags = ? WHERE id = ?", (merged, item.id))
                    self._conn.commit()
                    item.tags = merged
            # Ensure file still exists on disk if previously wiped manually
            p = self.get_meme_path(item)
            if not p.exists():
                self.memes_dir.mkdir(parents=True, exist_ok=True)
                p.write_bytes(raw_bytes)
            return item, False

        stats = self.get_meme_stats()
        if stats["total_count"] >= MEME_MAX_COUNT:
            raise ValueError(f"表情包库已达数量上限（{MEME_MAX_COUNT} 张），请先删除不需要的图")
        if stats["total_bytes"] + len(raw_bytes) > MEME_MAX_TOTAL_BYTES:
            raise ValueError(f"表情包库已达容量上限（{MEME_MAX_TOTAL_BYTES // (1024 * 1024)}MB），请先清理旧图")

        storage_name = f"{digest[:24]}{ext}"
        safe_name = Path(filename or f"meme{ext}").name[:120] or f"meme{ext}"
        now = _iso(datetime.now(timezone.utc)) or ""

        self.memes_dir.mkdir(parents=True, exist_ok=True)
        dest = (self.memes_dir.resolve() / storage_name).resolve()
        dest.write_bytes(raw_bytes)

        try:
            cur = self._conn.execute(
                """
                INSERT INTO memes (
                    filename, storage_name, mime_type, size_bytes, sha256,
                    tags, enabled, source_session, use_count, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?)
                """,
                (
                    safe_name,
                    storage_name,
                    mime,
                    len(raw_bytes),
                    digest,
                    clean_tags,
                    1 if enabled else 0,
                    (source_session or "").strip()[:120],
                    now,
                ),
            )
            self._conn.commit()
        except Exception:
            self._conn.rollback()
            dest.unlink(missing_ok=True)
            raise

        created = self.get_meme(int(cur.lastrowid or 0))
        assert created is not None
        return created, True

    def list_memes(self, *, only_enabled: bool = False, limit: int = 300) -> list[MemeItem]:
        where = "WHERE enabled = 1" if only_enabled else ""
        rows = self._conn.execute(
            f"SELECT * FROM memes {where} ORDER BY id DESC LIMIT ?",
            (max(1, min(500, int(limit))),),
        ).fetchall()
        return [self._row_to_meme(r) for r in rows]

    def search_local_memes(
        self,
        query: str,
        *,
        only_enabled: bool = True,
        exclude_ids: set[int] | None = None,
        limit: int = 8,
    ) -> list[MemeItem]:
        """Search local memes by tags/filename using literal case-insensitive substring matching."""
        raw = (query or "").strip()
        if not raw:
            return []
        tokens = [
            t.strip()
            for t in raw.replace("，", " ").replace(",", " ").replace("、", " ").split()
            if t.strip()
        ]
        if not tokens:
            return []
        clauses: list[str] = []
        params: list[Any] = []
        if only_enabled:
            clauses.append("enabled = 1")
        tok_ors: list[str] = []
        for tok in tokens[:4]:
            tok_ors.append("(INSTR(LOWER(tags), LOWER(?)) > 0 OR INSTR(LOWER(filename), LOWER(?)) > 0)")
            params.extend([tok, tok])
        clauses.append("(" + " OR ".join(tok_ors) + ")")
        if exclude_ids:
            clean_ids = sorted(int(i) for i in exclude_ids)
            placeholders = ",".join("?" for _ in clean_ids)
            clauses.append(f"id NOT IN ({placeholders})")
            params.extend(clean_ids)
        params.append(max(1, min(50, int(limit))))
        rows = self._conn.execute(
            f"SELECT * FROM memes WHERE {' AND '.join(clauses)} ORDER BY use_count ASC, id DESC LIMIT ?",
            params,
        ).fetchall()
        return [self._row_to_meme(r) for r in rows]

    def get_meme(self, meme_id: int) -> MemeItem | None:
        row = self._conn.execute("SELECT * FROM memes WHERE id = ?", (int(meme_id),)).fetchone()
        return self._row_to_meme(row) if row else None

    def update_meme(
        self,
        meme_id: int,
        *,
        tags: str | None = None,
        enabled: bool | None = None,
    ) -> MemeItem | None:
        existing = self.get_meme(meme_id)
        if existing is None:
            return None
        new_tags = existing.tags if tags is None else normalize_meme_tags(tags)
        new_enabled = existing.enabled if enabled is None else bool(enabled)
        self._conn.execute(
            "UPDATE memes SET tags = ?, enabled = ? WHERE id = ?",
            (new_tags, 1 if new_enabled else 0, int(meme_id)),
        )
        self._conn.commit()
        return self.get_meme(meme_id)

    def increment_meme_use(self, meme_id: int) -> None:
        self._conn.execute("UPDATE memes SET use_count = use_count + 1 WHERE id = ?", (int(meme_id),))
        self._conn.commit()

    def delete_meme(self, meme_id: int) -> bool:
        existing = self.get_meme(meme_id)
        if existing is None:
            return False
        self._conn.execute("DELETE FROM memes WHERE id = ?", (int(meme_id),))
        self._conn.commit()
        try:
            self.get_meme_path(existing).unlink(missing_ok=True)
        except OSError:
            pass
        return True

    # -------------------- Weather Reminder Subscriptions --------------------

    @staticmethod
    def _row_to_weather_sub(r: sqlite3.Row) -> WeatherSubscription:
        return WeatherSubscription(
            session_key=str(r["session_key"]),
            target_type=str(r["target_type"]),
            target_id=str(r["target_id"]),
            location_query=str(r["location_query"]),
            location_name=str(r["location_name"]),
            latitude=float(r["latitude"]),
            longitude=float(r["longitude"]),
            mode="daily" if str(r["mode"]) == "daily" else "rain_snow",
            notify_time=str(r["notify_time"] or "07:30"),
            enabled=bool(r["enabled"]),
            last_notified_date=str(r["last_notified_date"] or ""),
            last_checked_date=str(r["last_checked_date"] or ""),
            last_summary=str(r["last_summary"] or ""),
            updated_at=str(r["updated_at"] or ""),
        )

    def get_weather_subscription(self, session_key: str) -> WeatherSubscription | None:
        row = self._conn.execute(
            "SELECT * FROM weather_subscriptions WHERE session_key = ?",
            ((session_key or "").strip(),),
        ).fetchone()
        return self._row_to_weather_sub(row) if row else None

    def list_weather_subscriptions(self, *, only_enabled: bool = False) -> list[WeatherSubscription]:
        where = "WHERE enabled = 1" if only_enabled else ""
        rows = self._conn.execute(
            f"SELECT * FROM weather_subscriptions {where} ORDER BY enabled DESC, updated_at DESC"
        ).fetchall()
        return [self._row_to_weather_sub(r) for r in rows]

    def upsert_weather_subscription(
        self,
        session_key: str,
        target_type: str,
        target_id: str,
        *,
        location_query: str,
        location_name: str,
        latitude: float,
        longitude: float,
        mode: str = "rain_snow",
        notify_time: str = "07:30",
        enabled: bool = True,
    ) -> WeatherSubscription:
        skey = (session_key or "").strip()
        clean_mode = "daily" if mode == "daily" else "rain_snow"
        clean_time = (notify_time or "07:30").strip()[:5]
        now = _iso(datetime.now(timezone.utc)) or ""
        self._conn.execute(
            """
            INSERT INTO weather_subscriptions (
                session_key, target_type, target_id, location_query, location_name,
                latitude, longitude, mode, notify_time, enabled, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                target_type = excluded.target_type,
                target_id = excluded.target_id,
                location_query = excluded.location_query,
                location_name = excluded.location_name,
                latitude = excluded.latitude,
                longitude = excluded.longitude,
                mode = excluded.mode,
                notify_time = excluded.notify_time,
                enabled = excluded.enabled,
                last_checked_date = CASE
                    WHEN weather_subscriptions.location_name != excluded.location_name
                      OR weather_subscriptions.mode != excluded.mode
                      OR weather_subscriptions.notify_time != excluded.notify_time
                    THEN ''
                    ELSE weather_subscriptions.last_checked_date
                END,
                updated_at = excluded.updated_at
            """,
            (
                skey, target_type, target_id, location_query.strip()[:60], location_name.strip()[:80],
                float(latitude), float(longitude), clean_mode, clean_time, 1 if enabled else 0, now,
            ),
        )
        self._conn.commit()
        sub = self.get_weather_subscription(skey)
        assert sub is not None
        return sub

    def update_weather_subscription(
        self,
        session_key: str,
        *,
        mode: str | None = None,
        notify_time: str | None = None,
        enabled: bool | None = None,
    ) -> WeatherSubscription | None:
        cur = self.get_weather_subscription(session_key)
        if cur is None:
            return None
        new_mode = ("daily" if mode == "daily" else "rain_snow") if mode is not None else cur.mode
        new_time = (notify_time.strip()[:5] if notify_time is not None else cur.notify_time) or "07:30"
        new_en = bool(enabled) if enabled is not None else cur.enabled
        now = _iso(datetime.now(timezone.utc)) or ""
        # Reset last_checked_date if mode/time changed or re-enabled so today's schedule can re-evaluate
        reset_chk = (new_mode != cur.mode) or (new_time != cur.notify_time) or (new_en and not cur.enabled)
        self._conn.execute(
            """
            UPDATE weather_subscriptions
            SET mode = ?, notify_time = ?, enabled = ?,
                last_checked_date = CASE WHEN ? THEN '' ELSE last_checked_date END,
                updated_at = ?
            WHERE session_key = ?
            """,
            (new_mode, new_time, 1 if new_en else 0, 1 if reset_chk else 0, now, cur.session_key),
        )
        self._conn.commit()
        return self.get_weather_subscription(cur.session_key)

    def mark_weather_checked(
        self,
        session_key: str,
        *,
        checked_date: str,
        notified_date: str | None = None,
        summary: str = "",
    ) -> None:
        skey = (session_key or "").strip()
        if notified_date:
            self._conn.execute(
                "UPDATE weather_subscriptions SET last_checked_date = ?, last_notified_date = ?, last_summary = ? WHERE session_key = ?",
                (checked_date[:10], notified_date[:10], summary[:120], skey),
            )
        else:
            self._conn.execute(
                "UPDATE weather_subscriptions SET last_checked_date = ?, last_summary = ? WHERE session_key = ?",
                (checked_date[:10], summary[:120], skey),
            )
        self._conn.commit()

    def delete_weather_subscription(self, session_key: str) -> bool:
        cur = self._conn.execute(
            "DELETE FROM weather_subscriptions WHERE session_key = ?",
            ((session_key or "").strip(),),
        )
        self._conn.commit()
        return cur.rowcount > 0

    def list_recent_weather_remarks(self, session_key: str, *, limit: int = 3) -> list[str]:
        """Return trailing remark paragraphs from the most recent weather messages sent to a session."""
        skey = (session_key or "").strip()
        lim = max(1, min(10, int(limit)))
        rows = self._conn.execute(
            """
            SELECT content FROM chat_messages
            WHERE session_key = ? AND role = 'assistant' AND model = 'weather'
            ORDER BY id DESC
            LIMIT ?
            """,
            (skey, lim),
        ).fetchall()
        remarks: list[str] = []
        for r in rows:
            txt = str(r["content"] or "").strip()
            tail = txt.rsplit("\n\n", 1)[-1].strip() if "\n\n" in txt else txt
            tail = " ".join(tail.split())
            if tail:
                remarks.append(tail[:90])
        return remarks
