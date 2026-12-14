import json
from datetime import datetime, timezone
from pathlib import Path

import httpx
import pytest
from fastapi.testclient import TestClient

from tinyrobots.config import AppSettings, BehaviorSettings, Config, QQSettings
from tinyrobots.models import PushTarget, ResetEvent
from tinyrobots.qq.auth import QQAuthError, TokenManager
from tinyrobots.qq.client import QQBotClient
from tinyrobots.qq.crypto import (
    derive_private_key,
    sign_webhook_validation,
    verify_webhook_signature,
)
from tinyrobots.qq.webhook_bot import create_webhook_app
from tinyrobots.service import MonitorService


def test_ed25519_validation_and_header_verification() -> None:
    secret = "short-secret-123"
    sig = sign_webhook_validation(secret, "1725442341", "Arq0D5A61EgUu4OxUvOp")
    assert len(bytes.fromhex(sig)) == 64

    # Verify op=13 signature manually via derived public key
    pub = derive_private_key(secret).public_key()
    pub.verify(bytes.fromhex(sig), b"1725442341Arq0D5A61EgUu4OxUvOp")

    # Verify webhook request header signature
    ts = "1725442350"
    raw_body = b'{"op":0,"t":"C2C_MESSAGE_CREATE","d":{"id":"m1","content":"/id"}}'
    req_sig = derive_private_key(secret).sign(ts.encode() + raw_body).hex()
    assert verify_webhook_signature(secret, req_sig, ts, raw_body) is True
    assert verify_webhook_signature(secret, req_sig, ts, raw_body + b" ") is False
    assert verify_webhook_signature(secret, "not-hex", ts, raw_body) is False
    assert verify_webhook_signature(secret, None, ts, raw_body) is False


@pytest.mark.asyncio
async def test_token_manager_caches_and_handles_biz_error() -> None:
    calls = 0

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal calls
        calls += 1
        if calls == 1:
            return httpx.Response(200, json={"access_token": "tok-1", "expires_in": 7200})
        return httpx.Response(200, json={"code": 100016, "message": "secret invalid"})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
        tm = TokenManager(app_id="1001", client_secret="sec", client=client)
        assert await tm.get_token() == "tok-1"
        assert await tm.get_token() == "tok-1"
        assert calls == 1

        with pytest.raises(QQAuthError, match="100016"):
            await tm.get_token(force_refresh=True)


@pytest.mark.asyncio
async def test_qq_client_endpoints_401_retry_and_url_fallback() -> None:
    requests_seen: list[tuple[str, str, dict]] = []
    token_num = 0
    sent_401 = False

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal token_num, sent_401
        if request.url.path == "/app/getAppAccessToken":
            token_num += 1
            return httpx.Response(200, json={"access_token": f"tok-{token_num}", "expires_in": 7200})

        body = json.loads(request.content.decode("utf-8")) if request.content else {}
        requests_seen.append((request.method, request.url.path, body))

        if not sent_401 and request.url.path == "/v2/users/u-1/messages":
            sent_401 = True
            return httpx.Response(401, json={"code": 11244, "message": "token expired"})

        if "https://" in body.get("content", ""):
            return httpx.Response(400, json={"code": 40034001, "message": "不允许发送 URL 链接"})

        return httpx.Response(200, json={"id": "msg-ok"})

    settings = QQSettings(
        enabled=True,
        dry_run=False,
        app_id="1001",
        client_secret="sec",
        url_mode="raw",
        fallback_without_url=True,
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
        bot = QQBotClient(settings, client=client)
        ev = ResetEvent(
            fingerprint="ag:1",
            source_name="ag",
            source_label="AG Resets",
            tier="official",
            product="antigravity",
            title="Resetting Gemini quota",
            summary="Done",
            published_at=datetime(2026, 12, 6, 1, 0, tzinfo=timezone.utc),
            url="https://x.com/_mohansolo/status/2129336314948681895",
            tweet_id="2129336314948681895",
        )
        resp = await bot.send_event(PushTarget("c2c", "u-1"), ev)
        assert resp["id"] == "msg-ok"
        assert token_num == 2  # refreshed once after 401
        # Final retried message had URLs stripped via omit mode
        assert "https://" not in requests_seen[-1][2]["content"]
        assert "2129336314948681895" in requests_seen[-1][2]["content"]

        # Verify group & channel routes
        await bot.send_text(PushTarget("group", "g-1"), "hello", msg_id="mid-1")
        assert requests_seen[-1][1] == "/v2/groups/g-1/messages"
        assert requests_seen[-1][2]["msg_seq"] == 1

        await bot.send_text(PushTarget("channel", "ch-1"), "hello")
        assert requests_seen[-1][1] == "/channels/ch-1/messages"


def test_webhook_op13_and_signature_guard(tmp_path: Path) -> None:
    cfg = Config(
        app=AppSettings(db_path=tmp_path / "wh.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1001", client_secret="webhook-secret-key", dry_run=True, mode="webhook"),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    service = MonitorService(cfg)
    app = create_webhook_app(service)
    try:
        tc = TestClient(app)
        assert tc.get("/health").status_code == 200

        # op=13 validation handshake
        val_resp = tc.post(
            "/qq/webhook",
            json={"op": 13, "d": {"plain_token": "hello-token", "event_ts": "1733500000"}},
        )
        assert val_resp.status_code == 200
        body = val_resp.json()
        assert body["plain_token"] == "hello-token"
        assert body["signature"] == sign_webhook_validation("webhook-secret-key", "1733500000", "hello-token")

        # Missing signature on op=0 rejected with 401
        raw_evt = json.dumps({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "m1", "content": "/id", "author": {"user_openid": "u1"}}}).encode()
        assert tc.post("/qq/webhook", content=raw_evt, headers={"Content-Type": "application/json"}).status_code == 401

        # Valid Ed25519 signature accepted
        ts = "1733500010"
        sig = derive_private_key("webhook-secret-key").sign(ts.encode() + raw_evt).hex()
        ok = tc.post(
            "/qq/webhook",
            content=raw_evt,
            headers={
                "Content-Type": "application/json",
                "X-Signature-Timestamp": ts,
                "X-Signature-Ed25519": sig,
            },
        )
        assert ok.status_code == 200
        assert ok.json()["op"] == 12
    finally:
        service.store.close()
