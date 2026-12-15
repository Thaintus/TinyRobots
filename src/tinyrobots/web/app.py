from __future__ import annotations

import asyncio
import base64
import logging
import sqlite3
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING, Any

from fastapi import Depends, FastAPI, HTTPException, Query, Request, Response
from fastapi.middleware.gzip import GZipMiddleware
from fastapi.responses import FileResponse, JSONResponse
from pydantic import BaseModel, Field

from ..formatter import format_local_time, get_zone
from ..llm import (
    MAX_IMAGES_PER_MESSAGE,
    PROVIDER_PRESETS,
    ImageInput,
    LLMError,
    parse_data_url_image,
    validate_base_url,
    validate_protocol,
)
from ..meme_sources import RemoteMemeError
from ..models import EVENT_KIND_LABELS, PRODUCT_LABELS, PushTarget
from ..weather import (
    WeatherError,
    fetch_weather,
    format_weather_push,
    geocode_location,
    normalize_notify_time,
    normalize_weather_mode,
)
from ..store import (
    DEFAULT_THINKING_EFFORTS,
    MEME_MAX_FILE_BYTES,
    MODEL_THINKING_EFFORTS,
    LLMProvider,
)
from .auth import (
    SESSION_COOKIE_NAME,
    LoginRateLimiter,
    check_password,
    create_session_token,
    verify_session_token,
)

if TYPE_CHECKING:
    from ..service import MonitorService

logger = logging.getLogger(__name__)

_STATIC_INDEX = Path(__file__).parent / "static" / "index.html"
PLAYGROUND_SESSION_KEY = "web:playground"


class LoginRequest(BaseModel):
    password: str = Field(..., min_length=1, max_length=256)


class ProviderWriteRequest(BaseModel):
    name: str = Field(..., min_length=1, max_length=80)
    protocol: str = Field("openai")
    base_url: str = Field(..., min_length=1, max_length=500)
    api_key: str | None = Field(None, max_length=512)
    clear_api_key: bool = False
    model: str = Field(..., min_length=1, max_length=180)
    models: list[str] = Field(default_factory=list)
    extra_headers: dict[str, str] = Field(default_factory=dict)
    use_proxy: bool = False
    set_active: bool | None = None
    thinking_enabled: bool | None = None
    thinking_effort: str | None = Field(None, max_length=20)
    model_thinking: dict[str, str] | None = None


class ProviderThinkingWriteRequest(BaseModel):
    thinking_enabled: bool | None = None
    thinking_effort: str | None = Field(None, max_length=20)
    model_thinking: dict[str, str] | None = None
    model: str | None = Field(None, max_length=180)
    effort: str | None = Field(None, max_length=20)


class ProviderActivateRequest(BaseModel):
    model: str | None = Field(None, max_length=180)


class ProviderProbeRequest(BaseModel):
    provider_id: int | None = None
    name: str = "测试供应商"
    protocol: str | None = None
    base_url: str | None = None
    api_key: str | None = None
    model: str | None = None
    extra_headers: dict[str, str] | None = None
    use_proxy: bool | None = None
    thinking_enabled: bool | None = None
    thinking_effort: str | None = Field(None, max_length=20)
    model_thinking: dict[str, str] | None = None
    prompt: str = Field("你好，请用一句话简短回复“连接测试成功”。", max_length=400)


class ChatSettingsWriteRequest(BaseModel):
    enabled: bool = True
    system_prompt: str = Field("", max_length=4000)
    temperature: float = Field(0.9, ge=0.0, le=2.0)
    max_tokens: int = Field(1024, ge=64, le=16384)
    history_turns: int = Field(10, ge=0, le=30)
    timeout_seconds: float = Field(45.0, ge=5.0, le=180.0)
    inject_reset_context: bool = True
    human_mode: bool = True
    split_bubbles: bool = True
    memory_enabled: bool = True
    meme_enabled: bool = True
    meme_cooldown_turns: int = Field(2, ge=0, le=20)
    meme_online_search: bool = True
    meme_auto_save_online: bool = True
    memecub_api_key: str | None = Field(None, max_length=256)
    clear_memecub_api_key: bool = False
    memory_provider_id: int | None = None
    memory_model: str = Field("", max_length=180)
    memory_batch_messages: int = Field(10, ge=4, le=50)
    memory_idle_minutes: int = Field(10, ge=1, le=180)
    memory_recall_enabled: bool = True
    memory_familiarity_enabled: bool = True
    debounce_seconds: float = Field(2.0, ge=0.0, le=8.0)
    daily_state_enabled: bool = True
    daily_user_limit: int = Field(80, ge=0, le=2000)
    daily_token_limit: int = Field(0, ge=0, le=50_000_000)
    image_gen_enabled: bool = True
    image_model: str = Field("gpt-image-2.6-flare", max_length=120)
    daily_image_limit: int = Field(10, ge=0, le=200)


class DailyStateWriteRequest(BaseModel):
    text: str | None = Field(None, max_length=180)
    reroll: bool = False


class MemeRemoteConfigWriteRequest(BaseModel):
    meme_online_search: bool | None = None
    meme_auto_save_online: bool | None = None
    memecub_api_key: str | None = Field(None, max_length=256)
    clear_memecub_api_key: bool = False


class RemoteMemeImportItem(BaseModel):
    url: str = Field(..., min_length=12, max_length=1200)
    filename: str = Field("", max_length=120)
    tags: str = Field("", max_length=200)
    source: str = Field("memecub", max_length=32)


class RemoteMemeImportRequest(BaseModel):
    items: list[RemoteMemeImportItem] = Field(..., min_length=1, max_length=20)


class UserMemoryWriteRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)
    fact: str = Field(..., min_length=2, max_length=80)
    kind: str = Field("fact", max_length=16)
    event_date: str = Field("", max_length=20)
    follow_up: bool = False


class UserMemoryPatchRequest(BaseModel):
    fact: str | None = Field(None, min_length=2, max_length=80)
    kind: str | None = Field(None, max_length=16)
    event_date: str | None = Field(None, max_length=20)
    follow_up: bool | None = None
    archived: bool | None = None


class UserMemoryCurateRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)


class SessionNotesWriteRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)
    persona_note: str | None = Field(None, max_length=200)
    rolling_summary: str | None = Field(None, max_length=360)
    reset_summary_cursor: bool = False
    affinity: int | None = Field(None, ge=-50, le=100)


class MemeUploadItem(BaseModel):
    data_url: str = Field(..., min_length=20, max_length=7_000_000)
    filename: str = Field("", max_length=120)
    tags: str = Field("", max_length=200)
    auto_tag: bool = False


class MemeUploadRequest(BaseModel):
    items: list[MemeUploadItem] = Field(..., min_length=1, max_length=10)


class MemePatchRequest(BaseModel):
    tags: str | None = Field(None, max_length=200)
    enabled: bool | None = None


class PlaygroundImageItem(BaseModel):
    data_url: str = Field(..., min_length=20, max_length=12_000_000)
    filename: str = Field("", max_length=120)


class PlaygroundMessageRequest(BaseModel):
    message: str = Field("", max_length=2000)
    images: list[PlaygroundImageItem] = Field(default_factory=list, max_length=MAX_IMAGES_PER_MESSAGE)


class TestPushRequest(BaseModel):
    message: str | None = Field(None, max_length=600)


class SourceToggleRequest(BaseModel):
    enabled: bool


class WeatherSubWriteRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)
    mode: str | None = Field(None, max_length=24)
    notify_time: str | None = Field(None, max_length=16)
    enabled: bool | None = None
    location_query: str | None = Field(None, max_length=60)


class WeatherSubTestRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)
    send: bool = True


class SessionLabelWriteRequest(BaseModel):
    session_key: str = Field(..., min_length=1, max_length=200)
    label: str = Field("", max_length=60)


def _split_session_key(session_key: str) -> tuple[str, str]:
    raw = str(session_key or "").strip()
    if ":" in raw:
        prefix, rest = raw.split(":", 1)
        p = prefix.lower()
        if p in ("c2c", "group", "channel", "web"):
            return p, rest
    return "other", raw


def _format_iso_local_parts(iso_raw: str, tz_name: str) -> tuple[str, str, str]:
    """Return (YYYY-MM-DD HH:MM:SS, YYYY-MM-DD, HH:MM:SS) in target timezone."""
    text = (iso_raw or "").strip()
    if not text:
        return "", "", ""
    try:
        if text.endswith("Z"):
            text = text[:-1] + "+00:00"
        dt = datetime.fromisoformat(text)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        local_dt = dt.astimezone(get_zone(tz_name))
        return (
            local_dt.strftime("%Y-%m-%d %H:%M:%S"),
            local_dt.strftime("%Y-%m-%d"),
            local_dt.strftime("%H:%M:%S"),
        )
    except ValueError:
        cleaned = text[:19].replace("T", " ")
        return cleaned, cleaned[:10], cleaned[11:19]


def _client_ip(request: Request) -> str:
    if request.client and request.client.host:
        return request.client.host
    return "unknown"


def _clean_headers(raw: dict[str, str] | None) -> dict[str, str]:
    if not raw:
        return {}
    cleaned: dict[str, str] = {}
    for k, v in raw.items():
        key = str(k).strip()
        if not key:
            continue
        if len(key) > 100 or len(str(v)) > 1000:
            raise HTTPException(status_code=400, detail=f"自定义 Header 过长: {key[:40]}")
        cleaned[key] = str(v)
    return cleaned


def _validate_default_effort(raw: str | None, *, fallback: str = "medium") -> str:
    if raw is None or not raw.strip():
        return fallback
    val = raw.strip().lower()
    if val not in DEFAULT_THINKING_EFFORTS:
        raise HTTPException(
            status_code=400,
            detail=f"无效的默认思考强度: {raw!r}（支持: {', '.join(DEFAULT_THINKING_EFFORTS)}）",
        )
    return val


def _validate_model_thinking_map(raw: dict[str, str] | None) -> dict[str, str]:
    if not raw:
        return {}
    cleaned: dict[str, str] = {}
    for k, v in raw.items():
        mk = str(k).strip()
        if not mk:
            continue
        if len(mk) > 180:
            raise HTTPException(status_code=400, detail=f"模型名称过长: {mk[:40]}")
        mv = str(v or "").strip().lower()
        if mv in ("", "inherit", "default"):
            continue
        if mv not in ("off", *DEFAULT_THINKING_EFFORTS):
            raise HTTPException(
                status_code=400,
                detail=f"模型 {mk} 的思考强度无效: {v!r}（支持: {', '.join(MODEL_THINKING_EFFORTS)}）",
            )
        cleaned[mk] = mv
    return cleaned


def _empty_usage_dict() -> dict[str, Any]:
    zero = {"calls": 0, "prompt_tokens": 0, "completion_tokens": 0, "reasoning_tokens": 0, "total_tokens": 0}
    return {
        "total": dict(zero),
        "today": dict(zero),
        "month": dict(zero),
        "by_model": [],
        "last_used_at": "",
        "last_used_local": "",
    }


def _provider_with_usage(prov: LLMProvider, usage_map: dict[int, dict[str, Any]], tz_name: str) -> dict[str, Any]:
    out = prov.to_public_dict()
    u = usage_map.get(prov.id)
    if u:
        last_local, _, _ = _format_iso_local_parts(str(u.get("last_used_at") or ""), tz_name)
        out["usage"] = {**u, "last_used_local": last_local}
    else:
        out["usage"] = _empty_usage_dict()
    return out


def _resolve_probe_provider(service: MonitorService, body: ProviderProbeRequest, *, require_model: bool) -> LLMProvider:
    stored = service.store.get_provider(body.provider_id) if body.provider_id is not None else None
    if body.provider_id is not None and stored is None:
        raise HTTPException(status_code=404, detail="指定的供应商不存在")

    protocol_raw = body.protocol if body.protocol is not None else (stored.protocol if stored else "openai")
    base_url_raw = body.base_url if body.base_url is not None else (stored.base_url if stored else "")
    model_raw = body.model if body.model is not None else (stored.model if stored else "")
    if body.api_key is not None and body.api_key.strip() != "":
        api_key = body.api_key.strip()
    elif stored is not None:
        api_key = stored.api_key
    else:
        api_key = ""

    extra_headers = _clean_headers(
        body.extra_headers if body.extra_headers is not None else (stored.extra_headers if stored else {})
    )
    use_proxy = body.use_proxy if body.use_proxy is not None else (stored.use_proxy if stored else False)
    name = (body.name or (stored.name if stored else "测试供应商")).strip()

    try:
        protocol = validate_protocol(protocol_raw)
        base_url = validate_base_url(base_url_raw)
    except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc

    if require_model and not model_raw.strip():
        raise HTTPException(status_code=400, detail="请先填写或选择一个模型名称")

    thinking_enabled = (
        body.thinking_enabled
        if body.thinking_enabled is not None
        else (stored.thinking_enabled if stored else False)
    )
    thinking_effort = (
        _validate_default_effort(body.thinking_effort)
        if body.thinking_effort is not None
        else (stored.thinking_effort if stored else "medium")
    )
    model_thinking = (
        _validate_model_thinking_map(body.model_thinking)
        if body.model_thinking is not None
        else (dict(stored.model_thinking) if stored else {})
    )

    return LLMProvider(
        id=stored.id if stored else 0,
        name=name,
        protocol=protocol,
        base_url=base_url,
        api_key=api_key,
        model=model_raw.strip(),
        extra_headers=extra_headers,
        use_proxy=use_proxy,
        thinking_enabled=thinking_enabled,
        thinking_effort=thinking_effort,
        model_thinking=model_thinking,
    )


def create_web_app(service: MonitorService, *, include_webhook: bool = False) -> FastAPI:
    """Create FastAPI app hosting the password-protected Web Admin UI and optional QQ Webhook."""
    app = FastAPI(title="TinyRobots Console", docs_url=None, redoc_url=None, openapi_url=None)
    app.add_middleware(GZipMiddleware, minimum_size=1024, compresslevel=5)
    limiter = LoginRateLimiter(max_failures=8, window_seconds=300)
    preview_sem = asyncio.Semaphore(3)
    index_etag_cache: dict[str, Any] = {"sig": None, "etag": ""}
    install_secret = service.config.web.session_secret or service.store.get_or_create_meta("web_session_secret")

    if include_webhook:
        from ..qq.webhook_bot import register_webhook_routes

        register_webhook_routes(app, service)

    @app.middleware("http")
    async def security_headers(request: Request, call_next: Any) -> Response:
        response = await call_next(request)
        response.headers.setdefault("X-Content-Type-Options", "nosniff")
        response.headers.setdefault("X-Frame-Options", "DENY")
        response.headers.setdefault("Referrer-Policy", "no-referrer")
        response.headers.setdefault(
            "Content-Security-Policy",
            "default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'",
        )
        return response

    def _is_authenticated(request: Request) -> bool:
        expected = service.config.web.admin_password
        if not expected:
            return False
        auth_header = request.headers.get("authorization") or ""
        if auth_header.lower().startswith("bearer "):
            bearer = auth_header[7:].strip()
            if check_password(expected, bearer):
                return True
        cookie_val = request.cookies.get(SESSION_COOKIE_NAME)
        return verify_session_token(
            cookie_val,
            admin_password=expected,
            install_secret=install_secret,
        )

    def require_auth(request: Request) -> None:
        if not service.config.web.has_password:
            raise HTTPException(
                status_code=503,
                detail="管理控制台未设置 ADMIN_PASSWORD，已在服务端安全锁定。请在 .env 配置 ADMIN_PASSWORD 后重启。",
            )
        if not _is_authenticated(request):
            raise HTTPException(status_code=401, detail="请先登录管理控制台")

    def _is_https(request: Request) -> bool:
        if service.config.web.has_tls:
            return True
        if request.url.scheme == "https":
            return True
        return (request.headers.get("x-forwarded-proto") or "").lower() == "https"

    @app.get("/health")
    async def health() -> dict[str, str]:
        return {"status": "ok"}

    @app.get("/")
    async def index(request: Request) -> Response:
        st = _STATIC_INDEX.stat()
        sig = (st.st_mtime_ns, st.st_size)
        if index_etag_cache["sig"] != sig:
            index_etag_cache["sig"] = sig
            index_etag_cache["etag"] = f'W/"{st.st_size:x}-{st.st_mtime_ns:x}"'
        etag = str(index_etag_cache["etag"])
        inm = (request.headers.get("if-none-match") or "").strip()
        if inm and (inm == "*" or etag in [t.strip() for t in inm.split(",")]):
            return Response(status_code=304, headers={"ETag": etag, "Cache-Control": "no-cache"})
        return FileResponse(
            _STATIC_INDEX,
            media_type="text/html; charset=utf-8",
            headers={"Cache-Control": "no-cache", "ETag": etag},
        )

    # -------------------- Auth --------------------

    @app.get("/api/auth/me")
    async def auth_me(request: Request) -> dict[str, Any]:
        return {
            "configured": service.config.web.has_password,
            "authenticated": _is_authenticated(request),
            "tls": _is_https(request),
        }

    @app.post("/api/auth/login")
    async def auth_login(body: LoginRequest, request: Request) -> JSONResponse:
        if not service.config.web.has_password:
            raise HTTPException(
                status_code=503,
                detail="未配置 ADMIN_PASSWORD，无法登录。请在服务器 .env 中设置 ADMIN_PASSWORD 后重启。",
            )
        ip = _client_ip(request)
        wait = limiter.retry_after_seconds(ip)
        if wait > 0:
            raise HTTPException(status_code=429, detail=f"登录失败次数过多，请 {wait} 秒后再试")

        if not check_password(service.config.web.admin_password, body.password):
            limiter.record_failure(ip)
            logger.warning("Failed web admin login attempt from %s", ip)
            raise HTTPException(status_code=401, detail="密码错误")

        limiter.reset(ip)
        ttl_seconds = service.config.web.session_ttl_hours * 3600
        token = create_session_token(
            admin_password=service.config.web.admin_password,
            install_secret=install_secret,
            ttl_seconds=ttl_seconds,
        )
        resp = JSONResponse({"ok": True})
        resp.set_cookie(
            key=SESSION_COOKIE_NAME,
            value=token,
            max_age=ttl_seconds,
            httponly=True,
            samesite="lax",
            secure=_is_https(request),
            path="/",
        )
        logger.info("Web admin login succeeded from %s", ip)
        return resp

    @app.post("/api/auth/logout")
    async def auth_logout() -> JSONResponse:
        resp = JSONResponse({"ok": True})
        resp.delete_cookie(SESSION_COOKIE_NAME, path="/")
        return resp

    # -------------------- Presets & Providers --------------------

    @app.get("/api/presets", dependencies=[Depends(require_auth)])
    async def get_presets() -> dict[str, Any]:
        return {"presets": PROVIDER_PRESETS}

    @app.get("/api/providers", dependencies=[Depends(require_auth)])
    async def list_providers() -> dict[str, Any]:
        tz = service.config.app.timezone
        usage_map = service.store.get_provider_usage_summary(tz_name=tz)
        items = [_provider_with_usage(p, usage_map, tz) for p in service.store.list_providers()]
        return {"providers": items, "proxy_configured": bool(service.config.app.proxy)}

    @app.post("/api/providers", dependencies=[Depends(require_auth)])
    async def create_provider(body: ProviderWriteRequest) -> dict[str, Any]:
        try:
            protocol = validate_protocol(body.protocol)
            base_url = validate_base_url(body.base_url)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        headers = _clean_headers(body.extra_headers)
        t_effort = _validate_default_effort(body.thinking_effort, fallback="medium")
        m_thinking = _validate_model_thinking_map(body.model_thinking)
        try:
            created = service.store.create_provider(
                name=body.name.strip(),
                protocol=protocol,
                base_url=base_url,
                api_key=(body.api_key or "").strip(),
                model=body.model.strip(),
                models=body.models,
                extra_headers=headers,
                use_proxy=body.use_proxy,
                set_active=bool(body.set_active),
                thinking_enabled=bool(body.thinking_enabled),
                thinking_effort=t_effort,
                model_thinking=m_thinking,
            )
        except sqlite3.IntegrityError as exc:
            raise HTTPException(status_code=409, detail=f"供应商名称 “{body.name.strip()}” 已存在") from exc
        logger.info("Created LLM provider id=%d name=%s protocol=%s model=%s", created.id, created.name, created.protocol, created.model)
        tz = service.config.app.timezone
        return {"provider": _provider_with_usage(created, {}, tz)}

    @app.put("/api/providers/{provider_id}", dependencies=[Depends(require_auth)])
    async def update_provider(provider_id: int, body: ProviderWriteRequest) -> dict[str, Any]:
        try:
            protocol = validate_protocol(body.protocol)
            base_url = validate_base_url(body.base_url)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc
        headers = _clean_headers(body.extra_headers)
        t_effort = _validate_default_effort(body.thinking_effort) if body.thinking_effort is not None else None
        m_thinking = _validate_model_thinking_map(body.model_thinking) if body.model_thinking is not None else None
        try:
            updated = service.store.update_provider(
                provider_id,
                name=body.name.strip(),
                protocol=protocol,
                base_url=base_url,
                api_key=body.api_key,
                clear_api_key=body.clear_api_key,
                model=body.model.strip(),
                models=body.models,
                extra_headers=headers,
                use_proxy=body.use_proxy,
                set_active=body.set_active,
                thinking_enabled=body.thinking_enabled,
                thinking_effort=t_effort,
                model_thinking=m_thinking,
            )
        except sqlite3.IntegrityError as exc:
            raise HTTPException(status_code=409, detail=f"供应商名称 “{body.name.strip()}” 已存在") from exc
        if updated is None:
            raise HTTPException(status_code=404, detail="供应商不存在")
        logger.info("Updated LLM provider id=%d name=%s model=%s active=%s", updated.id, updated.name, updated.model, updated.is_active)
        tz = service.config.app.timezone
        usage_map = service.store.get_provider_usage_summary(provider_id=updated.id, tz_name=tz)
        return {"provider": _provider_with_usage(updated, usage_map, tz)}

    @app.patch("/api/providers/{provider_id}/thinking", dependencies=[Depends(require_auth)])
    async def patch_provider_thinking(provider_id: int, body: ProviderThinkingWriteRequest) -> dict[str, Any]:
        t_effort = _validate_default_effort(body.thinking_effort) if body.thinking_effort is not None else None
        m_thinking = _validate_model_thinking_map(body.model_thinking) if body.model_thinking is not None else None
        single_pair: tuple[str, str] | None = None
        if body.model is not None:
            mk = body.model.strip()
            if not mk:
                raise HTTPException(status_code=400, detail="模型名称不能为空")
            mv = (body.effort or "inherit").strip().lower()
            if mv not in ("", "default", *MODEL_THINKING_EFFORTS):
                raise HTTPException(
                    status_code=400,
                    detail=f"无效的模型思考强度: {body.effort!r}（支持: {', '.join(MODEL_THINKING_EFFORTS)}）",
                )
            single_pair = (mk, mv)
        updated = service.store.update_provider_thinking(
            provider_id,
            thinking_enabled=body.thinking_enabled,
            thinking_effort=t_effort,
            model_thinking=m_thinking,
            set_model_effort=single_pair,
        )
        if updated is None:
            raise HTTPException(status_code=404, detail="供应商不存在")
        logger.info(
            "Updated thinking config for provider id=%d enabled=%s default=%s effective(%s)=%s",
            updated.id,
            updated.thinking_enabled,
            updated.thinking_effort,
            updated.model,
            updated.effective_thinking(),
        )
        tz = service.config.app.timezone
        usage_map = service.store.get_provider_usage_summary(provider_id=updated.id, tz_name=tz)
        return {"provider": _provider_with_usage(updated, usage_map, tz)}

    @app.post("/api/providers/{provider_id}/quota", dependencies=[Depends(require_auth)])
    async def fetch_provider_quota(provider_id: int) -> dict[str, Any]:
        provider = service.store.get_provider(provider_id)
        if provider is None:
            raise HTTPException(status_code=404, detail="供应商不存在")
        tz = service.config.app.timezone
        quota = await service.llm_client.fetch_quota(provider, tz_name=tz, timeout_seconds=12.0)
        service.store.save_provider_quota(provider.id, quota)
        return {"ok": True, "provider_id": provider.id, "quota": quota}

    @app.delete("/api/providers/{provider_id}/usage", dependencies=[Depends(require_auth)])
    async def clear_provider_usage(provider_id: int) -> dict[str, Any]:
        provider = service.store.get_provider(provider_id)
        if provider is None:
            raise HTTPException(status_code=404, detail="供应商不存在")
        deleted = service.store.clear_provider_usage(provider_id)
        return {"ok": True, "provider_id": provider_id, "deleted": deleted}

    @app.post("/api/providers/{provider_id}/activate", dependencies=[Depends(require_auth)])
    async def activate_provider(provider_id: int, body: ProviderActivateRequest | None = None) -> dict[str, Any]:
        model_override = body.model if body else None
        updated = service.store.set_active_provider(provider_id, model=model_override)
        if updated is None:
            raise HTTPException(status_code=404, detail="供应商不存在")
        logger.info("Activated LLM provider id=%d name=%s model=%s", updated.id, updated.name, updated.model)
        return {"provider": updated.to_public_dict()}

    @app.delete("/api/providers/{provider_id}", dependencies=[Depends(require_auth)])
    async def delete_provider(provider_id: int) -> dict[str, Any]:
        ok = service.store.delete_provider(provider_id)
        if not ok:
            raise HTTPException(status_code=404, detail="供应商不存在")
        logger.info("Deleted LLM provider id=%d", provider_id)
        return {"ok": True}

    @app.post("/api/providers/models", dependencies=[Depends(require_auth)])
    async def fetch_provider_models(body: ProviderProbeRequest) -> dict[str, Any]:
        provider = _resolve_probe_provider(service, body, require_model=False)
        try:
            models = await service.llm_client.list_models(provider, timeout_seconds=18.0)
        except LLMError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        return {"models": models, "count": len(models)}

    @app.post("/api/providers/test", dependencies=[Depends(require_auth)])
    async def test_provider(body: ProviderProbeRequest) -> dict[str, Any]:
        provider = _resolve_probe_provider(service, body, require_model=True)
        has_thinking = provider.effective_thinking() != "off"
        try:
            reply = await service.llm_client.chat(
                provider,
                [{"role": "user", "content": body.prompt}],
                system_prompt="你正在进行连通性测试，请简短回复。",
                temperature=0.2,
                max_tokens=2048 if has_thinking else 1024,
                timeout_seconds=60.0 if has_thinking else 45.0,
            )
        except LLMError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        if provider.id > 0:
            service.store.record_llm_usage(
                provider_id=provider.id,
                provider_name=provider.name,
                model=reply.model or provider.model,
                source="test",
                thinking_effort=reply.thinking_effort,
                prompt_tokens=reply.prompt_tokens,
                completion_tokens=reply.completion_tokens,
                reasoning_tokens=reply.reasoning_tokens,
                total_tokens=reply.total_tokens,
                latency_ms=reply.latency_ms,
            )
        return {
            "ok": True,
            "reply": reply.text,
            "model": reply.model,
            "latency_ms": reply.latency_ms,
            "prompt_tokens": reply.prompt_tokens,
            "completion_tokens": reply.completion_tokens,
            "reasoning_tokens": reply.reasoning_tokens,
            "total_tokens": reply.total_tokens,
            "thinking_effort": reply.thinking_effort,
        }

    # -------------------- Chat Settings, Sessions & Playground --------------------

    @app.get("/api/chat/settings", dependencies=[Depends(require_auth)])
    async def get_chat_settings() -> dict[str, Any]:
        tz = service.config.app.timezone
        return {
            "settings": service.store.get_chat_settings().to_dict(),
            "daily_state": service.store.get_or_create_daily_state(tz_name=tz),
            "today_usage": service.store.get_today_usage_stats(tz_name=tz),
        }

    @app.put("/api/chat/settings", dependencies=[Depends(require_auth)])
    async def put_chat_settings(body: ChatSettingsWriteRequest) -> dict[str, Any]:
        tz = service.config.app.timezone
        saved = service.store.save_chat_settings(
            enabled=body.enabled,
            system_prompt=body.system_prompt,
            temperature=body.temperature,
            max_tokens=body.max_tokens,
            history_turns=body.history_turns,
            timeout_seconds=body.timeout_seconds,
            inject_reset_context=body.inject_reset_context,
            human_mode=body.human_mode,
            split_bubbles=body.split_bubbles,
            memory_enabled=body.memory_enabled,
            meme_enabled=body.meme_enabled,
            meme_cooldown_turns=body.meme_cooldown_turns,
            meme_online_search=body.meme_online_search,
            meme_auto_save_online=body.meme_auto_save_online,
            memecub_api_key=body.memecub_api_key,
            clear_memecub_api_key=body.clear_memecub_api_key,
            memory_provider_id=body.memory_provider_id,
            memory_model=body.memory_model,
            memory_batch_messages=body.memory_batch_messages,
            memory_idle_minutes=body.memory_idle_minutes,
            memory_recall_enabled=body.memory_recall_enabled,
            memory_familiarity_enabled=body.memory_familiarity_enabled,
            debounce_seconds=body.debounce_seconds,
            daily_state_enabled=body.daily_state_enabled,
            daily_user_limit=body.daily_user_limit,
            daily_token_limit=body.daily_token_limit,
            image_gen_enabled=body.image_gen_enabled,
            image_model=body.image_model,
            daily_image_limit=body.daily_image_limit,
        )
        return {
            "settings": saved.to_dict(),
            "daily_state": service.store.get_or_create_daily_state(tz_name=tz),
            "today_usage": service.store.get_today_usage_stats(tz_name=tz),
        }

    @app.post("/api/chat/daily-state", dependencies=[Depends(require_auth)])
    async def update_chat_daily_state(body: DailyStateWriteRequest) -> dict[str, Any]:
        tz = service.config.app.timezone
        if body.reroll or body.text is None:
            ds = service.store.get_or_create_daily_state(tz_name=tz, reroll=True)
        else:
            ds = service.store.set_daily_state(body.text, tz_name=tz)
        return {"ok": True, "daily_state": ds}

    @app.get("/api/chat/sessions", dependencies=[Depends(require_auth)])
    async def list_chat_sessions() -> dict[str, Any]:
        tz = service.config.app.timezone
        raw_sessions = service.store.list_chat_sessions()
        mem_counts = service.store.count_memories_by_session()
        sessions_out: list[dict[str, Any]] = []
        total_messages = 0
        for row in raw_sessions:
            skey = str(row["session_key"])
            stype, target_id = _split_session_key(skey)
            first_local, _, _ = _format_iso_local_parts(str(row.get("first_message_at") or ""), tz)
            last_local, _, _ = _format_iso_local_parts(str(row.get("last_message_at") or ""), tz)
            cnt = int(row["message_count"])
            total_messages += cnt
            sessions_out.append(
                {
                    **row,
                    "session_type": stype,
                    "target_id": target_id,
                    "memory_count": mem_counts.get(skey, 0),
                    "first_message_local": first_local,
                    "last_message_local": last_local,
                }
            )
        return {"sessions": sessions_out, "total_messages": total_messages, "timezone": tz}

    # -------------------- User Long-Term Memories --------------------

    @app.get("/api/chat/memories", dependencies=[Depends(require_auth)])
    async def get_chat_memories(
        session_key: str = Query(..., min_length=1, max_length=200),
        include_archived: bool = Query(False),
    ) -> dict[str, Any]:
        tz = service.config.app.timezone
        skey = session_key.strip()
        rows = service.store.list_user_memories(skey, include_archived=include_archived, limit=100)
        for r in rows:
            r["updated_local"], _, _ = _format_iso_local_parts(r["updated_at"], tz)
        win_msgs = service.store.get_chat_settings().history_turns * 2
        fam = service.store.get_session_familiarity(skey, tz_name=tz, window_messages=win_msgs)
        last_cur_local, _, _ = _format_iso_local_parts(str(fam.get("last_curated_at") or ""), tz)
        fam["last_curated_local"] = last_cur_local
        return {
            "session_key": skey,
            "memories": rows,
            "familiarity": fam,
        }

    @app.get("/api/chat/memories/export", dependencies=[Depends(require_auth)])
    async def export_chat_memories(session_key: str = Query(..., min_length=1, max_length=200)) -> dict[str, Any]:
        skey = session_key.strip()
        labels = service.store.get_session_labels()
        md = service.store.export_user_memories_markdown(
            skey,
            label=labels.get(skey, ""),
            tz_name=service.config.app.timezone,
        )
        return {"session_key": skey, "markdown": md}

    @app.post("/api/chat/memories/curate", dependencies=[Depends(require_auth)])
    async def curate_chat_memories(body: UserMemoryCurateRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        if not skey or any(ord(ch) < 32 for ch in skey):
            raise HTTPException(status_code=400, detail="无效的会话标识")
        try:
            result = await service.chat_service.curate_session_memories(
                skey,
                min_messages=1,
                raise_on_error=True,
                refresh_persona_if_empty=True,
            )
        except LLMError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        return result

    @app.post("/api/chat/memories/compact", dependencies=[Depends(require_auth)])
    async def compact_chat_memories(body: UserMemoryCurateRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        if not skey or any(ord(ch) < 32 for ch in skey):
            raise HTTPException(status_code=400, detail="无效的会话标识")
        try:
            result = await service.chat_service.compact_session_summary(
                skey,
                min_messages=1,
                raise_on_error=True,
            )
        except LLMError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        return result

    @app.put("/api/chat/memories/notes", dependencies=[Depends(require_auth)])
    async def put_chat_memory_notes(body: SessionNotesWriteRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        if not skey or any(ord(ch) < 32 for ch in skey):
            raise HTTPException(status_code=400, detail="无效的会话标识")
        notes = service.store.update_session_notes(
            skey,
            persona_note=body.persona_note,
            rolling_summary=body.rolling_summary,
            reset_summary_cursor=body.reset_summary_cursor,
            affinity=body.affinity,
        )
        return {"ok": True, "notes": notes}

    @app.post("/api/chat/memories", dependencies=[Depends(require_auth)])
    async def create_chat_memory(body: UserMemoryWriteRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        if not skey or any(ord(ch) < 32 for ch in skey):
            raise HTTPException(status_code=400, detail="无效的会话标识")
        kind = "episode" if body.kind.strip().lower() == "episode" else "fact"
        tz = service.config.app.timezone
        ev_date = body.event_date.strip()
        if kind == "episode" and not ev_date:
            ev_date = datetime.now(timezone.utc).astimezone(get_zone(tz)).strftime("%Y-%m-%d")
        saved = service.store.add_user_memory(
            skey,
            body.fact,
            kind=kind,
            event_date=ev_date,
            follow_up=body.follow_up,
            max_per_session=20,
        )
        if saved is None:
            raise HTTPException(status_code=400, detail="记忆内容过短（至少 2 个字）")
        saved["updated_local"], _, _ = _format_iso_local_parts(saved["updated_at"], tz)
        return {"ok": True, "memory": saved}

    @app.patch("/api/chat/memories/{memory_id}", dependencies=[Depends(require_auth)])
    async def patch_chat_memory(memory_id: int, body: UserMemoryPatchRequest) -> dict[str, Any]:
        updated = service.store.update_user_memory(
            memory_id,
            fact=body.fact,
            kind=body.kind,
            event_date=body.event_date,
            follow_up=body.follow_up,
            archived=body.archived,
        )
        if updated is None:
            raise HTTPException(status_code=404, detail="记忆条目不存在或内容过短")
        tz = service.config.app.timezone
        updated["updated_local"], _, _ = _format_iso_local_parts(updated["updated_at"], tz)
        return {"ok": True, "memory": updated}

    @app.delete("/api/chat/memories/{memory_id}", dependencies=[Depends(require_auth)])
    async def remove_chat_memory(memory_id: int) -> dict[str, Any]:
        ok = service.store.delete_user_memory(memory_id)
        if not ok:
            raise HTTPException(status_code=404, detail="记忆条目不存在")
        return {"ok": True}

    @app.delete("/api/chat/memories", dependencies=[Depends(require_auth)])
    async def clear_chat_memories(session_key: str = Query(..., min_length=1, max_length=200)) -> dict[str, Any]:
        deleted = service.store.clear_user_memories(session_key.strip())
        return {"ok": True, "deleted": deleted}

    # -------------------- Meme / Sticker Library --------------------

    _MEME_SOURCE_NAMES = {
        "web:admin": "网页",
        "remote:memecub": "MemeCub",
        "remote:chinesebqb": "ChineseBQB",
    }

    def _meme_dict(
        item: Any,
        *,
        tz: str,
        labels: dict[str, str] | None = None,
        created: bool | None = None,
    ) -> dict[str, Any]:
        d = item.to_public_dict()
        d["created_local"], _, _ = _format_iso_local_parts(item.created_at, tz)
        if labels is not None:
            s = (item.source_session or "").strip()
            d["source_label"] = _MEME_SOURCE_NAMES.get(s, labels.get(s, "")) if s else ""
        if created is not None:
            d["created"] = created
        return d

    @app.get("/api/memes", dependencies=[Depends(require_auth)])
    async def list_memes() -> dict[str, Any]:
        tz = service.config.app.timezone
        labels = service.store.get_session_labels()
        items = [_meme_dict(m, tz=tz, labels=labels) for m in service.store.list_memes(limit=300)]
        return {"memes": items, "stats": service.store.get_meme_stats()}

    @app.put("/api/memes/remote/config", dependencies=[Depends(require_auth)])
    async def put_meme_remote_config(body: MemeRemoteConfigWriteRequest) -> dict[str, Any]:
        saved = service.store.update_meme_remote_config(
            meme_online_search=body.meme_online_search,
            meme_auto_save_online=body.meme_auto_save_online,
            memecub_api_key=body.memecub_api_key,
            clear_memecub_api_key=body.clear_memecub_api_key,
        )
        return {
            "ok": True,
            "settings": saved.to_dict(),
            "cooldown_seconds": service.remote_memes.get_memecub_cooldown_seconds(saved.memecub_api_key),
        }

    @app.get("/api/memes/remote/memecub/search", dependencies=[Depends(require_auth)])
    async def search_remote_memecub(
        q: str = Query(..., min_length=1, max_length=60),
        limit: int = Query(18, ge=1, le=36),
        kind: str = Query("", max_length=20),
    ) -> dict[str, Any]:
        cfg_s = service.store.get_chat_settings()
        try:
            items, total = await service.remote_memes.search_memecub(
                q,
                api_key=cfg_s.memecub_api_key,
                limit=limit,
                kind=kind,
            )
        except RemoteMemeError as exc:
            raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
        return {
            "items": [it.to_public_dict() for it in items],
            "total": total,
            "has_api_key": bool(cfg_s.memecub_api_key),
            "cooldown_seconds": service.remote_memes.get_memecub_cooldown_seconds(cfg_s.memecub_api_key),
        }

    @app.get("/api/memes/remote/bqb/categories", dependencies=[Depends(require_auth)])
    async def list_remote_bqb_categories(refresh: bool = Query(False)) -> dict[str, Any]:
        try:
            cats = await service.remote_memes.list_bqb_categories(force_refresh=refresh)
        except RemoteMemeError as exc:
            raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
        return {"categories": [c.to_public_dict() for c in cats], "count": len(cats)}

    @app.get("/api/memes/remote/bqb/items", dependencies=[Depends(require_auth)])
    async def list_remote_bqb_items(
        category: str = Query(..., min_length=1, max_length=180),
        q: str = Query("", max_length=60),
        limit: int = Query(24, ge=1, le=48),
        offset: int = Query(0, ge=0, le=5000),
        shuffle: bool = Query(False),
        refresh: bool = Query(False),
    ) -> dict[str, Any]:
        try:
            items, total = await service.remote_memes.list_bqb_items(
                category,
                query=q,
                limit=limit,
                offset=offset,
                shuffle=shuffle,
                force_refresh=refresh,
            )
        except RemoteMemeError as exc:
            raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
        return {
            "category": category,
            "items": [it.to_public_dict() for it in items],
            "total": total,
            "offset": offset,
            "limit": limit,
        }

    @app.get("/api/memes/remote/preview", dependencies=[Depends(require_auth)])
    async def preview_remote_meme(url: str = Query(..., min_length=12, max_length=1200)) -> Response:
        try:
            async with preview_sem:
                raw, mime, _ = await service.remote_memes.download_remote_image(
                    url,
                    max_bytes=MEME_MAX_FILE_BYTES,
                    timeout_seconds=12.0,
                )
        except RemoteMemeError as exc:
            raise HTTPException(status_code=exc.status_code, detail=str(exc)) from exc
        return Response(
            content=raw,
            media_type=mime,
            headers={
                "Cache-Control": "private, max-age=3600",
                "X-Content-Type-Options": "nosniff",
            },
        )

    @app.post("/api/memes/remote/import", dependencies=[Depends(require_auth)])
    async def import_remote_memes(body: RemoteMemeImportRequest) -> dict[str, Any]:
        tz = service.config.app.timezone
        labels = service.store.get_session_labels()
        # ponytail: Semaphore(2) + immediate write caps peak RAM at ~8MB instead of 20×4MB=80MB
        sem = asyncio.Semaphore(2)
        batch = body.items[:20]

        async def _import_one(entry: RemoteMemeImportItem) -> tuple[dict[str, Any] | None, bool, str]:
            async with sem:
                try:
                    raw_bytes, mime, fname = await service.remote_memes.download_remote_image(
                        entry.url,
                        filename=entry.filename,
                        max_bytes=MEME_MAX_FILE_BYTES,
                        timeout_seconds=15.0,
                    )
                except RemoteMemeError as exc:
                    return None, False, f"{entry.filename or '图片'}: {exc}"
                src_norm = (entry.source or "").strip().lower()
                src_session = "remote:chinesebqb" if src_norm == "chinesebqb" else "remote:memecub"
                try:
                    item, created = service.store.add_meme(
                        raw_bytes=raw_bytes,
                        mime_type=mime,
                        filename=fname,
                        tags=entry.tags,
                        enabled=True,
                        source_session=src_session,
                    )
                except ValueError as exc:
                    return None, False, f"{fname}: {exc}"
                return _meme_dict(item, tz=tz, labels=labels, created=created), created, ""

        imported: list[dict[str, Any]] = []
        failed: list[str] = []
        created_count = 0
        duplicate_count = 0
        for row_dict, created, err in await asyncio.gather(*(_import_one(e) for e in batch)):
            if row_dict is None:
                failed.append(err)
                continue
            if created:
                created_count += 1
            else:
                duplicate_count += 1
            imported.append(row_dict)

        return {
            "imported": imported,
            "created_count": created_count,
            "duplicate_count": duplicate_count,
            "failed": failed,
            "stats": service.store.get_meme_stats(),
        }

    @app.post("/api/memes", dependencies=[Depends(require_auth)])
    async def upload_memes(body: MemeUploadRequest) -> dict[str, Any]:
        tz = service.config.app.timezone
        results: list[dict[str, Any]] = []
        warnings: list[str] = []
        for entry in body.items[:10]:
            try:
                parsed = parse_data_url_image(
                    entry.data_url,
                    filename=entry.filename,
                    max_bytes=MEME_MAX_FILE_BYTES,
                )
                raw_bytes = base64.b64decode(parsed.data_b64)
            except ValueError as exc:
                raise HTTPException(status_code=400, detail=f"{entry.filename or '图片'}: {exc}") from exc

            tags = (entry.tags or "").strip()
            if entry.auto_tag and not tags:
                try:
                    tags = await service.chat_service.tag_meme_image(parsed)
                except Exception as exc:
                    warnings.append(f"{entry.filename or '图片'} 自动打标跳过：{str(exc)[:80]}")
                    tags = ""
            try:
                item, created = service.store.add_meme(
                    raw_bytes=raw_bytes,
                    mime_type=parsed.mime_type,
                    filename=entry.filename or "meme",
                    tags=tags,
                    enabled=True,
                    source_session="web:admin",
                )
            except ValueError as exc:
                raise HTTPException(status_code=400, detail=str(exc)) from exc
            results.append(_meme_dict(item, tz=tz, created=created))
        return {"memes": results, "warnings": warnings, "stats": service.store.get_meme_stats()}

    @app.get("/api/memes/{meme_id}/file", dependencies=[Depends(require_auth)])
    async def get_meme_file(meme_id: int) -> FileResponse:
        item = service.store.get_meme(meme_id)
        if item is None:
            raise HTTPException(status_code=404, detail="表情包不存在")
        path = service.store.get_meme_path(item)
        if not path.is_file():
            raise HTTPException(status_code=404, detail="表情包文件已丢失")
        return FileResponse(
            path,
            media_type=item.mime_type,
            headers={
                "Cache-Control": "private, max-age=86400",
                "X-Content-Type-Options": "nosniff",
            },
        )

    @app.patch("/api/memes/{meme_id}", dependencies=[Depends(require_auth)])
    async def patch_meme(meme_id: int, body: MemePatchRequest) -> dict[str, Any]:
        updated = service.store.update_meme(meme_id, tags=body.tags, enabled=body.enabled)
        if updated is None:
            raise HTTPException(status_code=404, detail="表情包不存在")
        return {"meme": _meme_dict(updated, tz=service.config.app.timezone), "stats": service.store.get_meme_stats()}

    @app.post("/api/memes/{meme_id}/auto-tag", dependencies=[Depends(require_auth)])
    async def auto_tag_meme(meme_id: int) -> dict[str, Any]:
        item = service.store.get_meme(meme_id)
        if item is None:
            raise HTTPException(status_code=404, detail="表情包不存在")
        path = service.store.get_meme_path(item)
        if not path.is_file():
            raise HTTPException(status_code=404, detail="表情包文件已丢失")
        raw = await asyncio.to_thread(path.read_bytes)
        img = ImageInput(
            data_b64=base64.b64encode(raw).decode("ascii"),
            mime_type=item.mime_type,
            filename=item.filename,
            size_bytes=len(raw),
        )
        del raw
        try:
            tags = await service.chat_service.tag_meme_image(img)
        except LLMError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        updated = service.store.update_meme(meme_id, tags=tags)
        assert updated is not None
        return {"meme": _meme_dict(updated, tz=service.config.app.timezone)}

    @app.delete("/api/memes/{meme_id}", dependencies=[Depends(require_auth)])
    async def remove_meme(meme_id: int) -> dict[str, Any]:
        ok = service.store.delete_meme(meme_id)
        if not ok:
            raise HTTPException(status_code=404, detail="表情包不存在")
        return {"ok": True, "stats": service.store.get_meme_stats()}

    @app.patch("/api/chat/sessions/label", dependencies=[Depends(require_auth)])
    async def update_session_label(body: SessionLabelWriteRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        if not skey or any(ord(ch) < 32 for ch in skey):
            raise HTTPException(status_code=400, detail="无效的会话标识")
        saved = service.store.set_session_label(skey, body.label)
        logger.info("Updated session remark for %s (has_label=%s)", skey, bool(saved))
        return {"ok": True, "session_key": skey, "label": saved}

    @app.get("/api/chat/messages", dependencies=[Depends(require_auth)])
    async def list_chat_messages(
        session_key: str | None = Query(None, max_length=200),
        q: str | None = Query(None, max_length=200),
        role: str | None = Query(None, max_length=20),
        before_id: int | None = Query(None, ge=1),
        limit: int = Query(100, ge=1, le=500),
    ) -> dict[str, Any]:
        clean_role = (role or "").strip().lower() or None
        if clean_role is not None and clean_role not in ("user", "assistant"):
            raise HTTPException(status_code=400, detail="role 仅支持 user 或 assistant")
        clean_session = (session_key or "").strip() or None
        msgs, has_more, total = service.store.query_chat_messages(
            session_key=clean_session,
            keyword=q,
            role=clean_role,
            before_id=before_id,
            limit=limit,
        )
        tz = service.config.app.timezone
        sub_labels = service.store.get_session_labels()
        items: list[dict[str, Any]] = []
        for m in msgs:
            stype, target_id = _split_session_key(m.session_key)
            full_local, date_local, time_local = _format_iso_local_parts(m.created_at, tz)
            items.append(
                {
                    "id": m.id,
                    "session_key": m.session_key,
                    "session_type": stype,
                    "target_id": target_id,
                    "label": sub_labels.get(m.session_key, ""),
                    "role": m.role,
                    "content": m.content,
                    "provider_name": m.provider_name,
                    "model": m.model,
                    "created_at": m.created_at,
                    "created_local": full_local,
                    "date_local": date_local,
                    "time_local": time_local,
                }
            )
        next_before_id = items[0]["id"] if (has_more and items) else None
        return {
            "messages": items,
            "total": total,
            "has_more": has_more,
            "next_before_id": next_before_id,
            "timezone": tz,
        }

    @app.delete("/api/chat/sessions", dependencies=[Depends(require_auth)])
    async def clear_chat_sessions(session_key: str | None = Query(None)) -> dict[str, Any]:
        deleted = service.store.clear_chat_history(session_key)
        service.chat_service.clear_recent_images(session_key)
        return {"ok": True, "deleted": deleted}

    @app.get("/api/chat/playground", dependencies=[Depends(require_auth)])
    async def get_playground_history() -> dict[str, Any]:
        msgs = service.store.get_chat_history(PLAYGROUND_SESSION_KEY, limit_messages=40)
        return {
            "messages": [
                {
                    "id": m.id,
                    "role": m.role,
                    "content": m.content,
                    "provider_name": m.provider_name,
                    "model": m.model,
                    "created_at": m.created_at,
                }
                for m in msgs
            ]
        }

    @app.post("/api/chat/playground", dependencies=[Depends(require_auth)])
    async def send_playground_message(body: PlaygroundMessageRequest) -> dict[str, Any]:
        parsed_images: list[ImageInput] = []
        for item in body.images[:MAX_IMAGES_PER_MESSAGE]:
            try:
                parsed_images.append(
                    parse_data_url_image(item.data_url, filename=item.filename, max_bytes=6 * 1024 * 1024)
                )
            except ValueError as exc:
                raise HTTPException(status_code=400, detail=str(exc)) from exc

        if not body.message.strip() and not parsed_images:
            raise HTTPException(status_code=400, detail="请输入消息或选择至少一张图片")

        try:
            reply = await service.chat_service.reply(
                PLAYGROUND_SESSION_KEY,
                body.message,
                images=parsed_images,
            )
        except LLMError as exc:
            code = str(exc)
            if code == "CHAT_DISABLED":
                raise HTTPException(status_code=400, detail="聊天总开关已关闭，请先在“聊天设置”中开启。") from exc
            if code == "NO_PROVIDER":
                raise HTTPException(status_code=400, detail="尚未启用任何模型供应商，请先添加并启用。") from exc
            raise HTTPException(status_code=502, detail=code) from exc
        return {
            "reply": reply.text,
            "bubbles": reply.bubbles or [reply.text],
            "provider_name": reply.provider_name,
            "model": reply.model,
            "latency_ms": reply.latency_ms,
            "prompt_tokens": reply.prompt_tokens,
            "completion_tokens": reply.completion_tokens,
        }

    @app.delete("/api/chat/playground", dependencies=[Depends(require_auth)])
    async def clear_playground_history() -> dict[str, Any]:
        deleted = service.store.clear_chat_history(PLAYGROUND_SESSION_KEY)
        service.chat_service.clear_recent_images(PLAYGROUND_SESSION_KEY)
        return {"ok": True, "deleted": deleted}

    # -------------------- Monitor Overview --------------------

    @app.get("/api/monitor/overview", dependencies=[Depends(require_auth)])
    async def monitor_overview() -> dict[str, Any]:
        tz = service.config.app.timezone
        states = service.store.list_source_states()
        targets = service.get_push_targets()
        active_provider = service.store.get_active_provider()
        chat_settings = service.store.get_chat_settings()

        overrides = service.store.get_source_overrides()
        sources_out: list[dict[str, Any]] = []
        for src in service.config.sources:
            st = states.get(src.name)
            eff_enabled = service.is_source_enabled(src, overrides)
            sources_out.append(
                {
                    "name": src.name,
                    "label": src.label,
                    "type": src.type,
                    "tier": src.tier,
                    "url": src.url,
                    "enabled": eff_enabled,
                    "default_enabled": src.enabled,
                    "overridden": src.name in overrides and overrides[src.name] != src.enabled,
                    "interval_seconds": src.interval_seconds,
                    "last_checked_at": format_local_time(st.last_checked_at, tz) if (st and st.last_checked_at) else None,
                    "last_error": st.last_error if st else None,
                    "consecutive_errors": st.consecutive_errors if st else 0,
                    "total_seen": st.total_seen if st else 0,
                    "last_raw_count": st.last_raw_count if st else 0,
                    "last_duration_ms": st.last_duration_ms if st else 0,
                }
            )

        events_out: list[dict[str, Any]] = []
        for ev in service.store.get_latest_events(limit=12):
            events_out.append(
                {
                    "fingerprint": ev.fingerprint,
                    "product": ev.product,
                    "product_label": PRODUCT_LABELS.get(ev.product, ev.product),
                    "tier": ev.tier,
                    "event_kind": ev.event_kind,
                    "kind_label": EVENT_KIND_LABELS.get(ev.event_kind, ev.event_kind or "动态"),
                    "scope": ev.scope,
                    "title": ev.title,
                    "summary": ev.summary,
                    "source_label": ev.source_label,
                    "author": ev.author,
                    "published_at": format_local_time(ev.published_at, tz),
                    "url": ev.url or ev.original_url,
                    "tweet_id": ev.tweet_id,
                }
            )

        session_labels = service.store.get_session_labels()
        return {
            "qq_mode": service.config.qq.mode,
            "qq_dry_run": service.config.qq.effective_dry_run,
            "qq_has_credentials": service.config.qq.has_credentials,
            "targets": [
                {
                    "target_type": t.target_type,
                    "target_id": t.target_id,
                    "origin": t.origin,
                    "label": session_labels.get(f"{t.target_type}:{t.target_id}", t.label),
                }
                for t in targets
            ],
            "pending_pushes": service.store.count_pending_pushes(),
            "event_counts": service.store.count_events(),
            "chat_enabled": chat_settings.enabled,
            "active_provider": active_provider.to_public_dict() if active_provider else None,
            "sources": sources_out,
            "latest_events": events_out,
            "weather_subscriptions": [
                {**w.to_dict(), "label": session_labels.get(w.session_key, "")}
                for w in service.store.list_weather_subscriptions()
            ],
        }

    @app.patch("/api/monitor/sources/{source_name}", dependencies=[Depends(require_auth)])
    async def toggle_monitor_source(source_name: str, body: SourceToggleRequest) -> dict[str, Any]:
        src = service.get_source(source_name)
        if src is None:
            raise HTTPException(status_code=404, detail=f"数据源不存在: {source_name}")
        service.store.set_source_enabled(src.name, body.enabled)
        logger.info("Toggled source [%s] enabled=%s via web console", src.name, body.enabled)
        return {
            "ok": True,
            "name": src.name,
            "label": src.label,
            "enabled": body.enabled,
            "default_enabled": src.enabled,
            "overridden": body.enabled != src.enabled,
        }

    @app.post("/api/monitor/sources/{source_name}/test", dependencies=[Depends(require_auth)])
    async def test_monitor_source(source_name: str) -> dict[str, Any]:
        try:
            src, res = await service.test_single_source(source_name)
        except KeyError as exc:
            raise HTTPException(status_code=404, detail=f"数据源不存在: {source_name}") from exc

        tz = service.config.app.timezone
        recent = sorted(res.events, key=lambda e: e.published_at, reverse=True)[:3]
        samples = [
            {
                "product": ev.product,
                "product_label": PRODUCT_LABELS.get(ev.product, ev.product),
                "confidence": ev.confidence,
                "kind_label": EVENT_KIND_LABELS.get(ev.event_kind, ev.event_kind or "动态"),
                "published_at": format_local_time(ev.published_at, tz),
                "title": ev.title,
            }
            for ev in recent
        ]
        return {
            "ok": res.error is None,
            "name": src.name,
            "label": src.label,
            "url": src.url,
            "enabled": service.is_source_enabled(src),
            "duration_ms": res.duration_ms,
            "raw_count": res.raw_count,
            "matched_count": len(res.events),
            "error": res.error,
            "samples": samples,
        }

    @app.post("/api/monitor/check", dependencies=[Depends(require_auth)])
    async def monitor_check() -> dict[str, Any]:
        summary = await service.poll_once(force_all=True)
        return {
            "sources_checked": summary.sources_checked,
            "sources_not_modified": summary.sources_not_modified,
            "sources_failed": summary.sources_failed,
            "seeded": summary.seeded,
            "new_events": summary.new_events,
            "suppressed": summary.suppressed,
            "sent": summary.sent,
            "failed_pushes": summary.failed_pushes,
        }

    @app.post("/api/monitor/test-push", dependencies=[Depends(require_auth)])
    async def monitor_test_push(body: TestPushRequest | None = None) -> dict[str, Any]:
        targets = service.get_push_targets()
        if not targets:
            raise HTTPException(status_code=400, detail="当前没有已订阅的 QQ 推送目标，请先在 QQ 给机器人发送 /subscribe")
        now_str = format_local_time(datetime.now(timezone.utc), service.config.app.timezone)
        text = (body.message.strip() if (body and body.message and body.message.strip()) else None) or (
            f"【测试通知】来自 Web 控制台的连接测试。\n时间：{now_str}"
        )
        results: list[dict[str, Any]] = []
        for t in targets:
            try:
                await service.qq_client.send_text(t, text)
                results.append({"target": f"{t.target_type}:{t.target_id}", "ok": True})
            except Exception as exc:
                results.append({"target": f"{t.target_type}:{t.target_id}", "ok": False, "error": str(exc)})
        return {"results": results}

    # -------------------- Weather Reminder Subscriptions --------------------

    @app.get("/api/weather/subscriptions", dependencies=[Depends(require_auth)])
    async def list_weather_subs() -> dict[str, Any]:
        labels = service.store.get_session_labels()
        subs = [
            {**w.to_dict(), "label": labels.get(w.session_key, "")}
            for w in service.store.list_weather_subscriptions()
        ]
        return {"subscriptions": subs}

    @app.put("/api/weather/subscriptions", dependencies=[Depends(require_auth)])
    async def put_weather_sub(body: WeatherSubWriteRequest) -> dict[str, Any]:
        skey = body.session_key.strip()
        existing = service.store.get_weather_subscription(skey)
        if existing is None:
            raise HTTPException(status_code=404, detail="未找到该会话的天气订阅")
        clean_mode = normalize_weather_mode(body.mode) if body.mode is not None else None
        if body.mode is not None and clean_mode is None:
            raise HTTPException(status_code=400, detail="提醒模式仅支持 daily（每天）或 rain_snow（仅雨雪）")
        clean_time = normalize_notify_time(body.notify_time) if body.notify_time is not None else None
        if body.notify_time is not None and clean_time is None:
            raise HTTPException(status_code=400, detail="推送时间格式应为 HH:MM（如 07:30）")

        if body.location_query is not None and body.location_query.strip():
            q = body.location_query.strip()
            try:
                geo = await geocode_location(service.fetch_client, q)
            except WeatherError as exc:
                raise HTTPException(status_code=400, detail=str(exc)) from exc
            updated = service.store.upsert_weather_subscription(
                skey,
                existing.target_type,
                existing.target_id,
                location_query=q,
                location_name=geo.display_name,
                latitude=geo.latitude,
                longitude=geo.longitude,
                mode=clean_mode or existing.mode,
                notify_time=clean_time or existing.notify_time,
                enabled=existing.enabled if body.enabled is None else bool(body.enabled),
            )
        else:
            updated = service.store.update_weather_subscription(
                skey,
                mode=clean_mode,
                notify_time=clean_time,
                enabled=body.enabled,
            )
            assert updated is not None
        labels = service.store.get_session_labels()
        return {"ok": True, "subscription": {**updated.to_dict(), "label": labels.get(skey, "")}}

    @app.delete("/api/weather/subscriptions", dependencies=[Depends(require_auth)])
    async def delete_weather_sub(session_key: str = Query(..., min_length=1, max_length=200)) -> dict[str, Any]:
        ok = service.store.delete_weather_subscription(session_key.strip())
        if not ok:
            raise HTTPException(status_code=404, detail="天气订阅不存在")
        return {"ok": True}

    @app.post("/api/weather/subscriptions/test", dependencies=[Depends(require_auth)])
    async def test_weather_sub(body: WeatherSubTestRequest) -> dict[str, Any]:
        sub = service.store.get_weather_subscription(body.session_key.strip())
        if sub is None:
            raise HTTPException(status_code=404, detail="未找到该会话的天气订阅")
        try:
            report = await fetch_weather(
                service.fetch_client,
                sub.latitude,
                sub.longitude,
                location_name=sub.location_name,
                tz_name=service.config.app.timezone,
            )
        except WeatherError as exc:
            raise HTTPException(status_code=502, detail=str(exc)) from exc
        fallback_msg = format_weather_push(report, mode=sub.mode)
        msg = await service.chat_service.compose_weather_message(
            sub.session_key,
            report,
            scene="push",
            mode=sub.mode,
            notify_time=sub.notify_time,
            enabled=sub.enabled,
            fallback=fallback_msg,
        )
        if body.send:
            target = PushTarget(sub.target_type, sub.target_id, origin="subscriber")
            try:
                await service.qq_client.send_text(target, msg)
            except Exception as exc:
                raise HTTPException(status_code=502, detail=f"QQ 推送失败：{exc}") from exc
            service.store.append_chat_message(
                sub.session_key,
                "assistant",
                msg,
                provider_name="天气提醒",
                model="weather",
            )
        return {"ok": True, "sent": body.send, "is_rain_or_snow": report.today.is_rain_or_snow, "message": msg}

    return app
