from __future__ import annotations

import os
import re
from dataclasses import dataclass, field
from datetime import time
from pathlib import Path
from typing import Any

import yaml

from .models import Confidence, PushTarget, Tier

_ENV_PATTERN = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-(.*?))?\}")
_QUIET_HOURS_PATTERN = re.compile(r"^(\d{1,2}):(\d{2})\s*-\s*(\d{1,2}):(\d{2})$")


def load_dotenv(env_path: Path) -> None:
    """Load KEY=VALUE pairs from a .env file without overriding existing env vars."""
    if not env_path.is_file():
        return
    for raw_line in env_path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export "):
            line = line[7:].strip()
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        if not key or key in os.environ:
            continue
        value = value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
            value = value[1:-1]
        os.environ[key] = value


def _expand_env(value: Any) -> Any:
    if isinstance(value, str):
        def _repl(match: re.Match[str]) -> str:
            var_name = match.group(1)
            default = match.group(2) if match.group(2) is not None else ""
            env_val = os.environ.get(var_name)
            return env_val if env_val is not None else default

        return _ENV_PATTERN.sub(_repl, value)
    if isinstance(value, list):
        return [_expand_env(item) for item in value]
    if isinstance(value, dict):
        return {k: _expand_env(v) for k, v in value.items()}
    return value


def _to_bool(value: Any, default: bool = False) -> bool:
    if isinstance(value, bool):
        return value
    if value is None:
        return default
    text = str(value).strip().lower()
    if text in ("true", "1", "yes", "on"):
        return True
    if text in ("false", "0", "no", "off", ""):
        return False
    return default


def _to_str_list(value: Any) -> list[str]:
    if value is None:
        return []
    if isinstance(value, list):
        return [str(v).strip() for v in value if str(v).strip()]
    return [part.strip() for part in str(value).split(",") if part.strip()]


def parse_quiet_hours(raw: str) -> tuple[time, time] | None:
    text = raw.strip()
    if not text:
        return None
    m = _QUIET_HOURS_PATTERN.match(text)
    if not m:
        raise ValueError(f"Invalid quiet_hours format: {raw!r} (expected HH:MM-HH:MM)")
    h1, m1, h2, m2 = (int(m.group(i)) for i in range(1, 5))
    return time(h1, m1), time(h2, m2)


@dataclass(slots=True)
class AppSettings:
    db_path: Path = Path("data/tinyrobots.db")
    log_level: str = "INFO"
    timezone: str = "Asia/Shanghai"
    tick_seconds: int = 15
    max_concurrency: int = 6
    http_timeout_seconds: float = 15.0
    proxy: str = ""


@dataclass(slots=True)
class BehaviorSettings:
    seed_on_first_run: bool = True
    max_event_age_hours: float = 72.0
    min_confidence: Confidence = "medium"
    community_cooldown_hours: float = 12.0
    community_self_cooldown_hours: float = 3.0
    quiet_hours: str = ""
    max_push_retries: int = 5
    retry_window_hours: float = 24.0

    def quiet_window(self) -> tuple[time, time] | None:
        return parse_quiet_hours(self.quiet_hours)


@dataclass(slots=True)
class WebhookSettings:
    host: str = "0.0.0.0"
    port: int = 8080
    path: str = "/qq/webhook"


@dataclass(slots=True)
class WebSettings:
    enabled: bool = True
    host: str = "0.0.0.0"
    port: int = 8080
    admin_password: str = ""
    session_secret: str = ""
    ssl_certfile: str = ""
    ssl_keyfile: str = ""
    session_ttl_hours: int = 168

    @property
    def has_tls(self) -> bool:
        return bool(self.ssl_certfile and self.ssl_keyfile)

    @property
    def has_password(self) -> bool:
        return bool(self.admin_password.strip())


@dataclass(slots=True)
class QQSettings:
    enabled: bool = True
    dry_run: bool = False
    app_id: str = ""
    client_secret: str = ""
    sandbox: bool = False
    token_url: str = "https://api.bot.qq.com/app/getAppAccessToken"
    mode: str = "websocket"  # websocket | webhook | push_only
    c2c_openids: list[str] = field(default_factory=list)
    group_openids: list[str] = field(default_factory=list)
    channel_ids: list[str] = field(default_factory=list)
    allow_self_subscribe: bool = True
    subscribe_token: str = ""
    url_mode: str = "omit"  # omit | raw
    fallback_without_url: bool = True
    use_wakeup_on_active_c2c: bool = False
    max_messages_per_minute: int = 15
    webhook: WebhookSettings = field(default_factory=WebhookSettings)

    @property
    def api_base_url(self) -> str:
        if self.sandbox:
            return "https://sandbox.api.sgroup.qq.com"
        return "https://api.bot.qq.com"

    @property
    def has_credentials(self) -> bool:
        return bool(self.app_id.strip() and self.client_secret.strip())

    @property
    def effective_dry_run(self) -> bool:
        return (not self.enabled) or self.dry_run or (not self.has_credentials)

    def static_targets(self) -> list[PushTarget]:
        targets: list[PushTarget] = []
        for oid in self.c2c_openids:
            targets.append(PushTarget("c2c", oid, origin="config"))
        for gid in self.group_openids:
            targets.append(PushTarget("group", gid, origin="config"))
        for cid in self.channel_ids:
            targets.append(PushTarget("channel", cid, origin="config"))
        return targets


@dataclass(slots=True)
class SourceConfig:
    name: str
    type: str
    url: str
    label: str = ""
    tier: Tier = "community"
    enabled: bool = True
    interval_seconds: int = 180
    options: dict[str, Any] = field(default_factory=dict)

    def __post_init__(self) -> None:
        if not self.label:
            self.label = self.name
        if self.interval_seconds < 15:
            self.interval_seconds = 15
        # Respect AIHOT public API minimum 60s polling interval
        if self.type == "aihot" and self.interval_seconds < 60:
            self.interval_seconds = 60


@dataclass(slots=True)
class Config:
    app: AppSettings
    behavior: BehaviorSettings
    qq: QQSettings
    sources: list[SourceConfig]
    config_path: Path
    web: WebSettings = field(default_factory=WebSettings)

    @property
    def enabled_sources(self) -> list[SourceConfig]:
        return [s for s in self.sources if s.enabled]


def load_config(config_path: str | Path) -> Config:
    path = Path(config_path).resolve()
    if not path.is_file():
        raise FileNotFoundError(f"Config file not found: {path}")

    # Load .env next to config file first, then current working directory
    load_dotenv(path.parent / ".env")
    load_dotenv(Path.cwd() / ".env")

    raw = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
    data = _expand_env(raw)

    app_raw = data.get("app") or {}
    db_path_raw = Path(str(app_raw.get("db_path", "data/tinyrobots.db")))
    if not db_path_raw.is_absolute():
        db_path = (path.parent / db_path_raw).resolve()
    else:
        db_path = db_path_raw

    proxy = str(app_raw.get("proxy", "") or "").strip()
    if not proxy:
        proxy = (
            os.environ.get("HTTPS_PROXY")
            or os.environ.get("https_proxy")
            or os.environ.get("HTTP_PROXY")
            or os.environ.get("http_proxy")
            or ""
        ).strip()

    app = AppSettings(
        db_path=db_path,
        log_level=str(app_raw.get("log_level", "INFO")).upper(),
        timezone=str(app_raw.get("timezone", "Asia/Shanghai")),
        tick_seconds=max(5, int(app_raw.get("tick_seconds", 15))),
        max_concurrency=max(1, int(app_raw.get("max_concurrency", 6))),
        http_timeout_seconds=max(3.0, float(app_raw.get("http_timeout_seconds", 15.0))),
        proxy=proxy,
    )

    beh_raw = data.get("behavior") or {}
    min_conf = str(beh_raw.get("min_confidence", "medium")).lower()
    if min_conf not in ("high", "medium", "low"):
        raise ValueError(f"Invalid behavior.min_confidence: {min_conf!r}")
    quiet_hours = str(beh_raw.get("quiet_hours", "") or "").strip()
    parse_quiet_hours(quiet_hours)  # validate early

    behavior = BehaviorSettings(
        seed_on_first_run=_to_bool(beh_raw.get("seed_on_first_run", True), True),
        max_event_age_hours=max(1.0, float(beh_raw.get("max_event_age_hours", 72.0))),
        min_confidence=min_conf,  # type: ignore[arg-type]
        community_cooldown_hours=max(0.0, float(beh_raw.get("community_cooldown_hours", 12.0))),
        community_self_cooldown_hours=max(0.0, float(beh_raw.get("community_self_cooldown_hours", 3.0))),
        quiet_hours=quiet_hours,
        max_push_retries=max(1, int(beh_raw.get("max_push_retries", 5))),
        retry_window_hours=max(1.0, float(beh_raw.get("retry_window_hours", 24.0))),
    )

    qq_raw = data.get("qq") or {}
    wh_raw = qq_raw.get("webhook") or {}
    qq_mode = str(qq_raw.get("mode", "websocket")).strip().lower()
    if qq_mode not in ("websocket", "webhook", "push_only"):
        raise ValueError(f"Invalid qq.mode: {qq_mode!r} (expected websocket, webhook, or push_only)")
    url_mode = str(qq_raw.get("url_mode", "omit")).strip().lower()
    if url_mode not in ("omit", "raw"):
        raise ValueError(f"Invalid qq.url_mode: {url_mode!r} (expected omit or raw)")

    webhook_path = str(wh_raw.get("path", "/qq/webhook") or "/qq/webhook").strip()
    if not webhook_path.startswith("/"):
        webhook_path = "/" + webhook_path

    qq = QQSettings(
        enabled=_to_bool(qq_raw.get("enabled", True), True),
        dry_run=_to_bool(qq_raw.get("dry_run", False), False),
        app_id=str(qq_raw.get("app_id", "") or "").strip(),
        client_secret=str(qq_raw.get("client_secret", "") or "").strip(),
        sandbox=_to_bool(qq_raw.get("sandbox", False), False),
        token_url=str(qq_raw.get("token_url", "https://api.bot.qq.com/app/getAppAccessToken")).strip(),
        mode=qq_mode,
        c2c_openids=_to_str_list(qq_raw.get("c2c_openids")),
        group_openids=_to_str_list(qq_raw.get("group_openids")),
        channel_ids=_to_str_list(qq_raw.get("channel_ids")),
        allow_self_subscribe=_to_bool(qq_raw.get("allow_self_subscribe", True), True),
        subscribe_token=str(qq_raw.get("subscribe_token", "") or "").strip(),
        url_mode=url_mode,
        fallback_without_url=_to_bool(qq_raw.get("fallback_without_url", True), True),
        use_wakeup_on_active_c2c=_to_bool(qq_raw.get("use_wakeup_on_active_c2c", False), False),
        max_messages_per_minute=max(1, min(20, int(qq_raw.get("max_messages_per_minute", 15)))),
        webhook=WebhookSettings(
            host=str(wh_raw.get("host", "0.0.0.0") or "0.0.0.0").strip(),
            port=int(wh_raw.get("port", 8080)),
            path=webhook_path,
        ),
    )

    known_source_keys = {"name", "label", "type", "tier", "enabled", "interval_seconds", "url"}
    sources: list[SourceConfig] = []
    seen_names: set[str] = set()
    for entry in data.get("sources") or []:
        if not isinstance(entry, dict):
            continue
        name = str(entry["name"]).strip()
        if name in seen_names:
            raise ValueError(f"Duplicate source name: {name!r}")
        seen_names.add(name)
        tier = str(entry.get("tier", "community")).strip().lower()
        if tier not in ("official", "community"):
            raise ValueError(f"Invalid tier for source {name!r}: {tier!r}")
        opts = {k: v for k, v in entry.items() if k not in known_source_keys}
        sources.append(
            SourceConfig(
                name=name,
                label=str(entry.get("label", name)).strip(),
                type=str(entry["type"]).strip().lower(),
                tier=tier,  # type: ignore[arg-type]
                enabled=_to_bool(entry.get("enabled", True), True),
                interval_seconds=int(entry.get("interval_seconds", 180)),
                url=str(entry["url"]).strip(),
                options=opts,
            )
        )

    web_raw = data.get("web") or {}
    web = WebSettings(
        enabled=_to_bool(web_raw.get("enabled", True), True),
        host=str(web_raw.get("host", "0.0.0.0") or "0.0.0.0").strip(),
        port=int(web_raw.get("port", 8080) or 8080),
        admin_password=str(
            web_raw.get("admin_password")
            if web_raw.get("admin_password") not in (None, "")
            else os.environ.get("ADMIN_PASSWORD", "")
        ).strip(),
        session_secret=str(
            web_raw.get("session_secret")
            if web_raw.get("session_secret") not in (None, "")
            else os.environ.get("WEB_SESSION_SECRET", "")
        ).strip(),
        ssl_certfile=str(
            web_raw.get("ssl_certfile")
            if web_raw.get("ssl_certfile") not in (None, "")
            else os.environ.get("WEB_SSL_CERTFILE", "")
        ).strip(),
        ssl_keyfile=str(
            web_raw.get("ssl_keyfile")
            if web_raw.get("ssl_keyfile") not in (None, "")
            else os.environ.get("WEB_SSL_KEYFILE", "")
        ).strip(),
        session_ttl_hours=max(1, int(web_raw.get("session_ttl_hours", 168) or 168)),
    )

    return Config(
        app=app,
        behavior=behavior,
        qq=qq,
        sources=sources,
        config_path=path,
        web=web,
    )
