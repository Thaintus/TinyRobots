from __future__ import annotations

import asyncio
import logging
import time

import httpx

logger = logging.getLogger(__name__)


class QQAuthError(RuntimeError):
    """Raised when retrieving an AppAccessToken from QQ Open Platform fails."""


class TokenManager:
    """Caches and proactively refreshes QQ Bot AppAccessToken."""

    def __init__(
        self,
        *,
        app_id: str,
        client_secret: str,
        token_url: str = "https://api.bot.qq.com/app/getAppAccessToken",
        refresh_margin_seconds: int = 90,
        client: httpx.AsyncClient | None = None,
    ) -> None:
        self.app_id = app_id
        self.client_secret = client_secret
        self.token_url = token_url
        self.refresh_margin_seconds = refresh_margin_seconds
        self._client = client
        self._owns_client = client is None
        self._lock = asyncio.Lock()
        self._access_token: str | None = None
        self._expires_at: float = 0.0

    async def close(self) -> None:
        if self._owns_client and self._client is not None:
            await self._client.aclose()
            self._client = None

    def invalidate(self) -> None:
        self._access_token = None
        self._expires_at = 0.0

    async def get_token(self, *, force_refresh: bool = False) -> str:
        now = time.monotonic()
        if not force_refresh and self._access_token and now < self._expires_at:
            return self._access_token

        async with self._lock:
            now = time.monotonic()
            if not force_refresh and self._access_token and now < self._expires_at:
                return self._access_token

            if not self.app_id or not self.client_secret:
                raise QQAuthError("Missing QQ_APP_ID or QQ_CLIENT_SECRET")

            if self._client is None:
                self._client = httpx.AsyncClient(timeout=15.0)

            try:
                resp = await self._client.post(
                    self.token_url,
                    json={"appId": self.app_id, "clientSecret": self.client_secret},
                    headers={"Content-Type": "application/json"},
                )
            except httpx.HTTPError as exc:
                raise QQAuthError(f"Token request failed: {type(exc).__name__}: {exc}") from exc

            if resp.status_code >= 400:
                raise QQAuthError(f"Token endpoint HTTP {resp.status_code}: {resp.text[:200]}")

            try:
                data = resp.json()
            except ValueError as exc:
                raise QQAuthError(f"Invalid JSON from token endpoint: {resp.text[:200]}") from exc

            # QQ Open Platform may return HTTP 200 with a non-zero business error `code`
            biz_code = data.get("code")
            if biz_code not in (None, 0):
                msg = data.get("message") or data.get("msg") or "unknown error"
                raise QQAuthError(f"QQ token error code={biz_code}: {msg}")

            token = str(data.get("access_token") or "").strip()
            if not token:
                raise QQAuthError("QQ token response missing access_token")

            try:
                expires_in = int(data.get("expires_in", 7200))
            except (TypeError, ValueError):
                expires_in = 7200

            ttl = max(30, expires_in - self.refresh_margin_seconds)
            self._access_token = token
            self._expires_at = time.monotonic() + ttl
            logger.debug("Refreshed QQ access_token (expires_in=%ss, cache_ttl=%ss)", expires_in, ttl)
            return token
