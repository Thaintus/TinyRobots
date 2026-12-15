from __future__ import annotations

import asyncio
import base64
import logging
import time
from collections import OrderedDict, deque
from typing import Any, Awaitable, Callable

import httpx

from ..config import QQSettings
from ..formatter import format_event_message
from ..models import PushTarget, ResetEvent
from .auth import TokenManager

logger = logging.getLogger(__name__)


class QQApiError(RuntimeError):
    """Raised when QQ OpenAPI returns an HTTP or business error."""

    def __init__(self, message: str, *, status_code: int = 0, code: int | None = None) -> None:
        super().__init__(message)
        self.status_code = status_code
        self.code = code

    @property
    def looks_like_url_rejection(self) -> bool:
        lower = str(self).lower()
        return ("url" in lower or "链接" in lower or "外链" in lower) and (
            "not allow" in lower or "不允许" in lower or "禁止" in lower or "拦截" in lower
        )


class _PerTargetRateLimiter:
    """Sliding 60-second per-target rate limiter to stay safely under QQ's 20/min cap."""

    def __init__(self, max_per_minute: int, *, max_targets: int = 2048) -> None:
        self.max_per_minute = max(1, max_per_minute)
        self._max_targets = max(64, max_targets)
        self._hits: OrderedDict[tuple[str, str], deque[float]] = OrderedDict()
        self._lock = asyncio.Lock()

    async def acquire(self, key: tuple[str, str]) -> None:
        while True:
            wait_seconds = 0.0
            async with self._lock:
                now = time.monotonic()
                bucket = self._hits.get(key)
                if bucket is None:
                    bucket = deque()
                    self._hits[key] = bucket
                else:
                    self._hits.move_to_end(key)
                while bucket and (now - bucket[0]) >= 60.0:
                    bucket.popleft()
                if len(bucket) < self.max_per_minute:
                    bucket.append(now)
                    # Periodically evict oldest idle targets to keep memory bounded
                    while len(self._hits) > self._max_targets:
                        self._hits.popitem(last=False)
                    return
                wait_seconds = max(0.1, 60.0 - (now - bucket[0]))
            await asyncio.sleep(wait_seconds)


class QQBotClient:
    """Official QQ Bot API v2 REST client for C2C, Group, and Guild Channel messaging."""

    def __init__(
        self,
        settings: QQSettings,
        *,
        client: httpx.AsyncClient | None = None,
        token_manager: TokenManager | None = None,
        tz_name: str = "Asia/Shanghai",
    ) -> None:
        self.settings = settings
        self.tz_name = tz_name
        self._client = client or httpx.AsyncClient(
            timeout=15.0,
            trust_env=False,
            limits=httpx.Limits(max_connections=8, max_keepalive_connections=2, keepalive_expiry=15.0),
        )
        self._owns_client = client is None
        self._tokens = token_manager or TokenManager(
            app_id=settings.app_id,
            client_secret=settings.client_secret,
            token_url=settings.token_url,
            client=self._client,
        )
        self._owns_tokens = token_manager is None
        self._limiter = _PerTargetRateLimiter(settings.max_messages_per_minute)
        self._msg_seq: OrderedDict[str, int] = OrderedDict()
        # Cache uploaded rich-media file_info per (target_type, target_id, cache_key) until TTL expires
        self._media_cache: OrderedDict[tuple[str, str, str], tuple[float, str]] = OrderedDict()

    async def close(self) -> None:
        if self._owns_tokens:
            await self._tokens.close()
        if self._owns_client:
            await self._client.aclose()

    def _next_msg_seq(self, msg_id: str) -> int:
        seq = self._msg_seq.get(msg_id, 0) + 1
        self._msg_seq[msg_id] = seq
        self._msg_seq.move_to_end(msg_id)
        while len(self._msg_seq) > 2000:
            self._msg_seq.popitem(last=False)
        return seq

    def _get_cached_media(self, target: PushTarget, cache_key: str) -> str | None:
        if not cache_key:
            return None
        ck = (target.target_type, target.target_id, cache_key)
        cached = self._media_cache.get(ck)
        if cached is None:
            return None
        if cached[0] > time.monotonic():
            self._media_cache.move_to_end(ck)
            return cached[1]
        self._media_cache.pop(ck, None)
        return None

    def has_fresh_media_cache(self, target: PushTarget, cache_key: str) -> bool:
        return self._get_cached_media(target, cache_key) is not None

    async def _request(
        self,
        method: str,
        path: str,
        *,
        json_body: dict[str, Any] | None = None,
        timeout: float | None = None,
    ) -> dict[str, Any]:
        url = f"{self.settings.api_base_url}{path}"
        last_resp: httpx.Response | None = None

        for attempt in range(2):
            token = await self._tokens.get_token(force_refresh=(attempt == 1))
            headers = {
                "Authorization": f"QQBot {token}",
                "Content-Type": "application/json",
            }
            try:
                req_kwargs: dict[str, Any] = {"json": json_body, "headers": headers}
                if timeout is not None:
                    req_kwargs["timeout"] = timeout
                resp = await self._client.request(method, url, **req_kwargs)
            except httpx.HTTPError as exc:
                raise QQApiError(f"HTTP request failed: {type(exc).__name__}: {exc}") from exc

            last_resp = resp
            if resp.status_code == 401 and attempt == 0:
                logger.warning("QQ API returned 401; invalidating token and retrying once")
                self._tokens.invalidate()
                continue
            break

        assert last_resp is not None
        data: dict[str, Any] = {}
        if last_resp.content:
            try:
                parsed = last_resp.json()
                if isinstance(parsed, dict):
                    data = parsed
            except ValueError:
                data = {}

        if last_resp.status_code >= 400:
            code = data.get("code")
            msg = data.get("message") or data.get("msg") or last_resp.text[:300]
            raise QQApiError(
                f"QQ API HTTP {last_resp.status_code} (code={code}): {msg}",
                status_code=last_resp.status_code,
                code=int(code) if isinstance(code, int) else None,
            )

        biz_code = data.get("code")
        if isinstance(biz_code, int) and biz_code != 0:
            msg = data.get("message") or data.get("msg") or "unknown error"
            raise QQApiError(
                f"QQ API error code={biz_code}: {msg}",
                status_code=last_resp.status_code,
                code=biz_code,
            )
        return data

    async def get_gateway_url(self) -> str:
        data = await self._request("GET", "/gateway")
        url = str(data.get("url") or "").strip()
        if not url:
            raise QQApiError("QQ /gateway response missing wss url")
        return url

    async def get_access_token(self, *, force_refresh: bool = False) -> str:
        return await self._tokens.get_token(force_refresh=force_refresh)

    def invalidate_token(self) -> None:
        self._tokens.invalidate()

    async def send_text(
        self,
        target: PushTarget,
        content: str,
        *,
        msg_id: str | None = None,
        event_id: str | None = None,
        dry_run_override: bool | None = None,
    ) -> dict[str, Any]:
        is_dry = self.settings.effective_dry_run if dry_run_override is None else dry_run_override
        if is_dry:
            logger.info("[DRY-RUN] -> %s:%s\n%s", target.target_type, target.target_id, content)
            return {"dry_run": True, "target": f"{target.target_type}:{target.target_id}"}

        await self._limiter.acquire(target.key)

        if target.target_type == "c2c":
            path = f"/v2/users/{target.target_id}/messages"
            payload: dict[str, Any] = {"content": content, "msg_type": 0}
            if msg_id:
                payload["msg_id"] = msg_id
                payload["msg_seq"] = self._next_msg_seq(msg_id)
            elif event_id:
                payload["event_id"] = event_id
            elif self.settings.use_wakeup_on_active_c2c:
                payload["is_wakeup"] = True
        elif target.target_type == "group":
            path = f"/v2/groups/{target.target_id}/messages"
            payload = {"content": content, "msg_type": 0}
            if msg_id:
                payload["msg_id"] = msg_id
                payload["msg_seq"] = self._next_msg_seq(msg_id)
            elif event_id:
                payload["event_id"] = event_id
        elif target.target_type == "channel":
            path = f"/channels/{target.target_id}/messages"
            payload = {"content": content}
            if msg_id:
                payload["msg_id"] = msg_id
            elif event_id:
                payload["event_id"] = event_id
        else:
            raise ValueError(f"Unsupported target_type: {target.target_type!r}")

        return await self._request("POST", path, json_body=payload)

    async def upload_image(
        self,
        target: PushTarget,
        image_bytes: bytes,
        *,
        cache_key: str = "",
        force_refresh: bool = False,
    ) -> str:
        """Upload an image/GIF via QQ API v2 base64 file_data (srv_send_msg=false) and return file_info."""
        if target.target_type == "c2c":
            upload_path = f"/v2/users/{target.target_id}/files"
        elif target.target_type == "group":
            upload_path = f"/v2/groups/{target.target_id}/files"
        else:
            raise QQApiError(f"当前会话类型 {target.target_type!r} 暂不支持富媒体表情包上传")

        ck = (target.target_type, target.target_id, cache_key) if cache_key else None
        now_m = time.monotonic()
        if ck and not force_refresh:
            cached = self._media_cache.get(ck)
            if cached and cached[0] > now_m:
                self._media_cache.move_to_end(ck)
                return cached[1]
            if cached:
                self._media_cache.pop(ck, None)

        payload = {
            "file_type": 1,
            "file_data": base64.b64encode(image_bytes).decode("ascii"),
            "srv_send_msg": False,
        }
        data = await self._request("POST", upload_path, json_body=payload, timeout=30.0)
        file_info = str(data.get("file_info") or "").strip()
        if not file_info:
            raise QQApiError("QQ 富媒体上传未返回 file_info")

        if ck:
            raw_ttl = data.get("ttl")
            try:
                ttl_s = int(raw_ttl) if raw_ttl is not None else 3600
            except (TypeError, ValueError):
                ttl_s = 3600
            usable_ttl = max(60, min(82800, ttl_s - 300))
            self._media_cache[ck] = (now_m + usable_ttl, file_info)
            self._media_cache.move_to_end(ck)
            while len(self._media_cache) > 256:
                self._media_cache.popitem(last=False)
        return file_info

    async def send_image(
        self,
        target: PushTarget,
        image_bytes: bytes | None = None,
        *,
        image_loader: Callable[[], Awaitable[bytes]] | None = None,
        cache_key: str = "",
        content: str = "",
        msg_id: str | None = None,
        event_id: str | None = None,
        dry_run_override: bool | None = None,
    ) -> dict[str, Any]:
        """Send an image/GIF message (msg_type=7) to a C2C user or group."""
        is_dry = self.settings.effective_dry_run if dry_run_override is None else dry_run_override
        if is_dry:
            n_bytes = len(image_bytes) if image_bytes is not None else 0
            logger.info("[DRY-RUN] -> %s:%s [IMAGE %dB] %s", target.target_type, target.target_id, n_bytes, content)
            return {"dry_run": True, "target": f"{target.target_type}:{target.target_id}", "bytes": n_bytes}

        if target.target_type == "c2c":
            msg_path = f"/v2/users/{target.target_id}/messages"
        elif target.target_type == "group":
            msg_path = f"/v2/groups/{target.target_id}/messages"
        else:
            raise QQApiError(f"当前会话类型 {target.target_type!r} 暂不支持发送表情包")

        await self._limiter.acquire(target.key)

        loaded_bytes = image_bytes
        for attempt in range(2):
            cached_info = self._get_cached_media(target, cache_key) if attempt == 0 else None
            used_cache = cached_info is not None
            if cached_info is not None:
                file_info = cached_info
            else:
                if loaded_bytes is None:
                    if image_loader is None:
                        raise QQApiError("图片内容缺失，无法上传")
                    loaded_bytes = await image_loader()
                if not loaded_bytes:
                    raise QQApiError("图片内容为空，无法上传")
                file_info = await self.upload_image(
                    target,
                    loaded_bytes,
                    cache_key=cache_key,
                    force_refresh=True,
                )
            payload: dict[str, Any] = {
                "msg_type": 7,
                "media": {"file_info": file_info},
            }
            if content.strip():
                payload["content"] = content.strip()
            if msg_id:
                payload["msg_id"] = msg_id
                payload["msg_seq"] = self._next_msg_seq(msg_id)
            elif event_id:
                payload["event_id"] = event_id
            elif target.target_type == "c2c" and self.settings.use_wakeup_on_active_c2c:
                payload["is_wakeup"] = True

            try:
                return await self._request("POST", msg_path, json_body=payload)
            except QQApiError:
                if attempt == 0 and used_cache and cache_key:
                    self._media_cache.pop((target.target_type, target.target_id, cache_key), None)
                    logger.info("Cached QQ file_info rejected; re-uploading media once")
                    continue
                raise
        raise QQApiError("Failed to send QQ image")

    async def send_event(
        self,
        target: PushTarget,
        event: ResetEvent,
        *,
        dry_run_override: bool | None = None,
    ) -> dict[str, Any]:
        mode = self.settings.url_mode
        content = format_event_message(event, tz_name=self.tz_name, url_mode=mode)
        try:
            return await self.send_text(target, content, dry_run_override=dry_run_override)
        except QQApiError as exc:
            if mode == "raw" and self.settings.fallback_without_url and exc.looks_like_url_rejection:
                logger.warning(
                    "QQ rejected message containing URL for %s:%s; retrying without URLs",
                    target.target_type,
                    target.target_id,
                )
                safe_content = format_event_message(event, tz_name=self.tz_name, url_mode="omit")
                return await self.send_text(target, safe_content, dry_run_override=dry_run_override)
            raise
