import json
from datetime import datetime, timezone
from pathlib import Path

import httpx
import pytest
from fastapi.testclient import TestClient

from tinyrobots.config import AppSettings, BehaviorSettings, Config, QQSettings, WebSettings
from tinyrobots.llm import LLMClient, _anthropic_endpoint, _gemini_root, _openai_endpoint
from tinyrobots.models import PushTarget, ResetEvent
from tinyrobots.qq.client import QQBotClient
from tinyrobots.qq.commands import CommandHandler, split_qq_chunks
from tinyrobots.service import MonitorService
from tinyrobots.store import LLMProvider, mask_api_key
from tinyrobots.web.app import create_web_app


def test_endpoint_normalization_and_key_masking() -> None:
    assert _openai_endpoint("https://api.openai.com", "/chat/completions") == "https://api.openai.com/v1/chat/completions"
    assert _openai_endpoint("https://api.openai.com/v1/", "/chat/completions") == "https://api.openai.com/v1/chat/completions"
    assert _openai_endpoint("https://open.bigmodel.cn/api/paas/v4", "/chat/completions") == "https://open.bigmodel.cn/api/paas/v4/chat/completions"
    assert _openai_endpoint("https://relay.example.com/v1/chat/completions", "/models") == "https://relay.example.com/v1/models"

    assert _anthropic_endpoint("https://api.anthropic.com", "/messages") == "https://api.anthropic.com/v1/messages"
    assert _anthropic_endpoint("https://api.anthropic.com/v1", "/messages") == "https://api.anthropic.com/v1/messages"
    assert _gemini_root("https://generativelanguage.googleapis.com/v1beta/") == "https://generativelanguage.googleapis.com"

    assert mask_api_key("") == ""
    assert mask_api_key("sk-1234567890abcdef") == "sk-123***cdef"


@pytest.mark.asyncio
async def test_llm_client_three_protocols_chat_and_models() -> None:
    captured: list[tuple[str, str, dict[str, str], dict]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        hdrs = {k.lower(): v for k, v in request.headers.items()}
        body = json.loads(request.content.decode("utf-8")) if request.content else {}
        captured.append((request.method, url, hdrs, body))

        if "openai.test" in url:
            if request.url.path.endswith("/models"):
                return httpx.Response(200, json={"data": [{"id": "gpt-4.1"}, {"id": "gpt-4.1-mini"}]})
            return httpx.Response(
                200,
                json={
                    "model": "gpt-4.1-mini",
                    "choices": [{"message": {"role": "assistant", "content": "你好，我是 OpenAI"}}],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 8},
                },
            )

        if "anthropic.test" in url:
            if request.url.path.endswith("/models"):
                return httpx.Response(200, json={"data": [{"id": "claude-sonnet-4-5"}]})
            return httpx.Response(
                200,
                json={
                    "model": "claude-sonnet-4-5",
                    "content": [
                        {"type": "thinking", "thinking": "hidden thought"},
                        {"type": "text", "text": "你好，我是 Claude"},
                    ],
                    "usage": {"input_tokens": 15, "output_tokens": 9},
                },
            )

        if "gemini.test" in url:
            if request.url.path.endswith("/v1beta/models"):
                return httpx.Response(
                    200,
                    json={
                        "models": [
                            {"name": "models/gemini-2.5-flash", "supportedGenerationMethods": ["generateContent"]},
                            {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]},
                        ]
                    },
                )
            return httpx.Response(
                200,
                json={
                    "modelVersion": "gemini-2.5-flash",
                    "candidates": [
                        {
                            "content": {
                                "role": "model",
                                "parts": [
                                    {"text": "internal", "thought": True},
                                    {"text": "你好，我是 Gemini"},
                                ],
                            }
                        }
                    ],
                    "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 7},
                },
            )
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)

        p_oa = LLMProvider(1, "OA", "openai", "https://openai.test/v1", "sk-oa", "gpt-4.1-mini")
        r_oa = await llm.chat(p_oa, [{"role": "user", "content": "hi"}], system_prompt="sys")
        assert r_oa.text == "你好，我是 OpenAI"
        assert r_oa.prompt_tokens == 12
        assert await llm.list_models(p_oa) == ["gpt-4.1", "gpt-4.1-mini"]

        p_an = LLMProvider(2, "AN", "anthropic", "https://anthropic.test", "sk-ant", "claude-sonnet-4-5")
        r_an = await llm.chat(p_an, [{"role": "user", "content": "hi"}], system_prompt="sys")
        assert r_an.text == "你好，我是 Claude"
        assert "hidden thought" not in r_an.text
        assert await llm.list_models(p_an) == ["claude-sonnet-4-5"]

        p_gm = LLMProvider(3, "GM", "gemini", "https://gemini.test", "AIza-test", "gemini-2.5-flash")
        r_gm = await llm.chat(p_gm, [{"role": "user", "content": "hi"}], system_prompt="sys")
        assert r_gm.text == "你好，我是 Gemini"
        assert "internal" not in r_gm.text
        assert await llm.list_models(p_gm) == ["gemini-2.5-flash"]

    # Ensure Gemini key was passed via header, never query string
    gemini_calls = [c for c in captured if "gemini.test" in c[1]]
    assert len(gemini_calls) == 2
    for _, url, hdrs, _ in gemini_calls:
        assert "AIza-test" not in url
        assert hdrs.get("x-goog-api-key") == "AIza-test"


@pytest.mark.asyncio
async def test_openai_auto_adapts_max_completion_tokens_and_temperature_and_caches() -> None:
    seen_bodies: list[dict] = []

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_bodies.append(body)
        if "max_tokens" in body:
            return httpx.Response(
                400,
                json={
                    "error": {
                        "message": "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead."
                    }
                },
            )
        if "temperature" in body:
            return httpx.Response(
                400,
                json={
                    "error": {
                        "message": "Unsupported value: 'temperature' does not support 0.2 with this model. Only the default (1) value is supported."
                    }
                },
            )
        return httpx.Response(
            200,
            json={
                "model": body["model"],
                "choices": [{"message": {"role": "assistant", "content": "连接测试成功"}}],
            },
        )

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)
        # Custom alias not matching gpt-5/o3 prefix must still auto-adapt via 400 retry
        provider = LLMProvider(1, "Relay", "openai", "https://relay.test/v1", "sk-x", "my-custom-reasoning")
        r1 = await llm.chat(provider, [{"role": "user", "content": "hi"}], temperature=0.2, max_tokens=1024)
        assert r1.text == "连接测试成功"
        assert len(seen_bodies) == 3
        assert "max_tokens" in seen_bodies[0]
        assert "max_completion_tokens" in seen_bodies[1] and "max_tokens" not in seen_bodies[1]
        assert "max_completion_tokens" in seen_bodies[2] and "temperature" not in seen_bodies[2]

        # Second call reuses cached quirks (single request, no 400 retry!)
        r2 = await llm.chat(provider, [{"role": "user", "content": "again"}], temperature=0.2, max_tokens=512)
        assert r2.text == "连接测试成功"
        assert len(seen_bodies) == 4
        assert seen_bodies[3]["max_completion_tokens"] == 512
        assert "temperature" not in seen_bodies[3]

        # Known gpt-5 prefix uses max_completion_tokens right away (only drops temperature once)
        p_gpt5 = LLMProvider(2, "OpenAI", "openai", "https://relay.test/v1", "sk-x", "gpt-5.2")
        r3 = await llm.chat(p_gpt5, [{"role": "user", "content": "hi"}], temperature=0.2, max_tokens=1024)
        assert r3.text == "连接测试成功"
        assert "max_completion_tokens" in seen_bodies[4] and "max_tokens" not in seen_bodies[4]


@pytest.mark.asyncio
async def test_openai_relay_rejecting_max_completion_tokens_falls_back_to_max_tokens() -> None:
    seen_bodies: list[dict] = []

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_bodies.append(body)
        if "max_completion_tokens" in body:
            return httpx.Response(400, json={"error": {"message": "Unknown parameter: 'max_completion_tokens' is not supported"}})
        return httpx.Response(200, json={"choices": [{"message": {"content": "ok"}}]})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)
        p = LLMProvider(1, "OldRelay", "openai", "https://old.test/v1", "sk-x", "gpt-5-mini")
        res = await llm.chat(p, [{"role": "user", "content": "hi"}], max_tokens=512)
        assert res.text == "ok"
        assert "max_completion_tokens" in seen_bodies[0]
        assert seen_bodies[1]["max_tokens"] == 512


@pytest.mark.asyncio
async def test_openai_finish_reason_length_gives_clear_hint() -> None:
    from tinyrobots.llm import LLMError

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            json={"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": ""}}]},
        )

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)
        p = LLMProvider(1, "OA", "openai", "https://oa.test/v1", "sk-x", "o4-mini")
        with pytest.raises(LLMError, match="finish_reason=length"):
            await llm.chat(p, [{"role": "user", "content": "hi"}], max_tokens=64)


@pytest.mark.asyncio
async def test_bot_natural_chat_commands_and_context_injection(tmp_path: Path) -> None:
    seen_payloads: list[dict] = []

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_payloads.append(body)
        return httpx.Response(
            200,
            json={
                "model": body["model"],
                "choices": [{"message": {"role": "assistant", "content": f"收到({body['model']})：共{len(body['messages'])}条"}}],
            },
        )

    qq_sent: list[str] = []

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        body = json.loads(request.content.decode("utf-8"))
        content = body.get("content", "")
        if "https://" in content:
            return httpx.Response(400, json={"code": 40034001, "message": "不允许发送 URL"})
        qq_sent.append(content)
        return httpx.Response(200, json={"id": "ok"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "chat.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1", client_secret="sec", dry_run=False, fallback_without_url=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )

    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_hc,
    ):
        svc = MonitorService(
            cfg,
            llm_client=LLMClient(direct_client=l_hc),
            qq_client=QQBotClient(cfg.qq, client=q_hc),
        )
        try:
            handler = CommandHandler(svc)
            target = PushTarget("c2c", "u-chat")

            # No provider configured yet
            assert "还没配置 AI 聊天模型" in await handler.handle_command(target, "你好呀")
            # Unknown slash command should NOT call LLM
            assert "未识别的指令" in await handler.handle_command(target, "/unknowncmd")
            assert seen_payloads == []

            # Add seeded reset event to verify context injection
            svc.store.save_event(
                ResetEvent(
                    fingerprint="ag:latest",
                    source_name="antigravity_resets",
                    source_label="AG Resets",
                    tier="official",
                    product="antigravity",
                    title="Gemini 配额全员重置测试公告",
                    summary="reset",
                    published_at=datetime(2026, 12, 6, 6, 5, tzinfo=timezone.utc),
                    confidence="high",
                ),
                status="pushed",
            )

            svc.store.create_provider(
                name="DeepSeek",
                protocol="openai",
                base_url="https://api.deepseek.com/v1",
                api_key="sk-ds-secret",
                model="deepseek-chat",
                models=["deepseek-chat", "deepseek-reasoner"],
            )

            # Turn 1
            r1 = await handler.handle_command(target, "最近反重力重置了吗？")
            assert "收到(deepseek-chat)：共2条" in r1
            assert "Gemini 配额全员重置测试公告" in seen_payloads[0]["messages"][0]["content"]

            # Turn 2 includes history (system + user1 + assistant1 + user2 = 4)
            r2 = await handler.handle_command(target, "那继续聊聊")
            assert "共4条" in r2

            # Switch model via QQ command
            assert "deepseek-reasoner" in await handler.handle_command(target, "/model deepseek-reasoner")
            assert "DeepSeek" in await handler.handle_command(target, "/models")

            # Clear conversation
            assert "已清空" in await handler.handle_command(target, "/clear")
            r3 = await handler.handle_command(target, "重新开始")
            assert "收到(deepseek-reasoner)：共2条" in r3

            # URL rejection fallback during dispatch reply
            await handler._send_reply_safe(target, "参考 https://example.com/a 查看详情", msg_id="m-1")
            assert qq_sent[-1] == "参考 [链接已省略] 查看详情"
        finally:
            await svc.close()


def test_split_qq_chunks() -> None:
    short = split_qq_chunks("hello world")
    assert short == ["hello world"]

    long_text = ("这是一段测试文本。\n" * 260).strip()
    chunks = split_qq_chunks(long_text, max_len=400, max_chunks=3)
    assert len(chunks) == 3
    assert all(len(c) <= 400 for c in chunks)
    assert "已截断" in chunks[-1]


def test_web_admin_auth_crud_and_playground(tmp_path: Path) -> None:
    def llm_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/models"):
            return httpx.Response(200, json={"data": [{"id": "m-alpha"}, {"id": "m-beta"}]})
        return httpx.Response(
            200,
            json={
                "model": "m-alpha",
                "choices": [{"message": {"role": "assistant", "content": "连接测试成功"}}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 4},
            },
        )

    # 1. Locked when ADMIN_PASSWORD is empty
    cfg_locked = Config(
        app=AppSettings(db_path=tmp_path / "locked.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password=""),
    )
    svc_locked = MonitorService(cfg_locked)
    try:
        tc_locked = TestClient(create_web_app(svc_locked))
        assert tc_locked.get("/health").status_code == 200
        assert tc_locked.get("/api/providers").status_code == 503
    finally:
        svc_locked.store.close()

    # 2. Full authenticated workflow
    cfg = Config(
        app=AppSettings(db_path=tmp_path / "web.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="super-secret-pass"),
    )
    llm_hc = httpx.AsyncClient(transport=httpx.MockTransport(llm_handler))
    svc = MonitorService(cfg, llm_client=LLMClient(direct_client=llm_hc))
    try:
        tc = TestClient(create_web_app(svc))
        page = tc.get("/")
        assert page.status_code == 200
        assert "坤坤" in page.text
        assert 'if (e.target === $("providerModal")) closeModal()' not in page.text
        # Custom dropdown enhancer + polish layer shipped with the page
        assert "function csEnhance" in page.text and ".cs-pop" in page.text
        assert page.headers.get("x-frame-options") == "DENY"
        assert "content-security-policy" in page.headers

        # Unauthenticated blocked
        assert tc.get("/api/providers").status_code == 401

        # Wrong password -> 401
        assert tc.post("/api/auth/login", json={"password": "wrong"}).status_code == 401

        # Valid login -> cookie issued
        login_res = tc.post("/api/auth/login", json={"password": "super-secret-pass"})
        assert login_res.status_code == 200
        assert "rm_session=" in (login_res.headers.get("set-cookie") or "")
        assert "httponly" in (login_res.headers.get("set-cookie") or "").lower()

        # Create provider and confirm plaintext api_key is never returned
        cr = tc.post(
            "/api/providers",
            json={
                "name": "MyRelay",
                "protocol": "openai",
                "base_url": "https://relay.example.test/v1",
                "api_key": "sk-very-secret-9999",
                "model": "m-alpha",
                "set_active": True,
            },
        )
        assert cr.status_code == 200
        prov = cr.json()["provider"]
        assert "api_key" not in prov
        assert prov["has_api_key"] is True
        assert prov["api_key_masked"] == "sk-ver***9999"
        pid = prov["id"]

        # Update leaving api_key blank preserves stored key
        up = tc.put(
            f"/api/providers/{pid}",
            json={
                "name": "MyRelay",
                "protocol": "openai",
                "base_url": "https://relay.example.test/v1",
                "api_key": None,
                "model": "m-alpha",
                "models": ["m-alpha", "m-beta"],
            },
        )
        assert up.status_code == 200
        assert svc.store.get_provider(pid).api_key == "sk-very-secret-9999"  # type: ignore[union-attr]

        # Probe models & test saved provider without resending key
        mods = tc.post("/api/providers/models", json={"provider_id": pid})
        assert mods.status_code == 200
        assert mods.json()["models"] == ["m-alpha", "m-beta"]

        tst = tc.post("/api/providers/test", json={"provider_id": pid})
        assert tst.status_code == 200
        assert tst.json()["reply"] == "连接测试成功"

        # Update chat settings & test playground
        cs = tc.put(
            "/api/chat/settings",
            json={
                "enabled": True,
                "system_prompt": "你是测试助手",
                "temperature": 0.4,
                "max_tokens": 512,
                "history_turns": 6,
                "timeout_seconds": 30,
                "inject_reset_context": True,
            },
        )
        assert cs.status_code == 200
        assert cs.json()["settings"]["temperature"] == 0.4

        pg = tc.post("/api/chat/playground", json={"message": "测试一下"})
        assert pg.status_code == 200
        assert pg.json()["reply"] == "连接测试成功"
        assert len(tc.get("/api/chat/playground").json()["messages"]) == 2
        assert tc.delete("/api/chat/playground").status_code == 200
        assert tc.get("/api/chat/playground").json()["messages"] == []

        # Monitor overview
        ov = tc.get("/api/monitor/overview")
        assert ov.status_code == 200
        assert ov.json()["active_provider"]["name"] == "MyRelay"

        # Logout revokes cookie
        assert tc.post("/api/auth/logout").status_code == 200
        assert tc.get("/api/providers").status_code == 401
    finally:
        svc.store.close()


@pytest.mark.asyncio
async def test_multimodal_images_three_protocols_and_vision_error() -> None:
    import base64
    from tinyrobots.llm import ImageInput, LLMError, detect_image_mime

    png_bytes = b"\x89PNG\r\n\x1a\n" + b"\x00" * 16
    assert detect_image_mime(png_bytes, declared_mime="application/octet-stream") == "image/png"
    assert detect_image_mime(b"\xff\xd8\xff\xe0abc") == "image/jpeg"
    img = ImageInput(data_b64=base64.b64encode(png_bytes).decode(), mime_type="image/png", size_bytes=len(png_bytes))

    seen: dict[str, dict] = {}

    def handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        body = json.loads(request.content.decode("utf-8"))
        if "novision.test" in url:
            return httpx.Response(400, json={"error": {"message": "This model does not support image_url inputs"}})
        if "openai.test" in url:
            seen["openai"] = body
            return httpx.Response(200, json={"choices": [{"message": {"content": "看到一张PNG"}}]})
        if "anthropic.test" in url:
            seen["anthropic"] = body
            return httpx.Response(200, json={"content": [{"type": "text", "text": "Claude看到图"}]})
        if "gemini.test" in url:
            seen["gemini"] = body
            return httpx.Response(200, json={"candidates": [{"content": {"parts": [{"text": "Gemini看到图"}]}}]})
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)

        r_oa = await llm.chat(
            LLMProvider(1, "OA", "openai", "https://openai.test/v1", "k", "gpt-4.1-mini"),
            [{"role": "user", "content": "这是什么"}],
            images=[img],
        )
        assert r_oa.text == "看到一张PNG"
        oa_parts = seen["openai"]["messages"][0]["content"]
        assert isinstance(oa_parts, list)
        assert oa_parts[1]["type"] == "image_url"
        assert oa_parts[1]["image_url"]["url"].startswith("data:image/png;base64,")

        r_an = await llm.chat(
            LLMProvider(2, "AN", "anthropic", "https://anthropic.test", "k", "claude-sonnet-4-5"),
            [{"role": "user", "content": "看图"}],
            images=[img],
        )
        assert r_an.text == "Claude看到图"
        an_parts = seen["anthropic"]["messages"][0]["content"]
        assert an_parts[0]["type"] == "image"
        assert an_parts[0]["source"]["media_type"] == "image/png"

        r_gm = await llm.chat(
            LLMProvider(3, "GM", "gemini", "https://gemini.test", "k", "gemini-2.5-flash"),
            [{"role": "user", "content": "看图"}],
            images=[img],
        )
        assert r_gm.text == "Gemini看到图"
        gm_parts = seen["gemini"]["contents"][0]["parts"]
        assert gm_parts[0]["inlineData"]["mimeType"] == "image/png"

        with pytest.raises(LLMError, match="不支持图片识别"):
            await llm.chat(
                LLMProvider(4, "NV", "openai", "https://novision.test/v1", "k", "text-only"),
                [{"role": "user", "content": "看图"}],
                images=[img],
            )


@pytest.mark.asyncio
async def test_qq_c2c_image_attachment_dispatch_and_dedup(tmp_path: Path) -> None:
    png_bytes = b"\x89PNG\r\n\x1a\n" + b"\x01\x02\x03\x04"
    llm_bodies: list[dict] = []
    qq_replies: list[str] = []

    def media_handler(request: httpx.Request) -> httpx.Response:
        if "gchat.qpic.cn" in str(request.url):
            return httpx.Response(200, content=png_bytes, headers={"Content-Type": "application/octet-stream"})
        return httpx.Response(404)

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        llm_bodies.append(body)
        return httpx.Response(200, json={"choices": [{"message": {"content": "图里是一个测试 PNG"}}]})

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        qq_replies.append(json.loads(request.content.decode("utf-8"))["content"])
        return httpx.Response(200, json={"id": "ok"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "img.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1", client_secret="sec", dry_run=False),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )

    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(media_handler)) as m_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_hc,
    ):
        svc = MonitorService(
            cfg,
            llm_client=LLMClient(direct_client=l_hc),
            qq_client=QQBotClient(cfg.qq, client=q_hc),
        )
        try:
            svc.store.create_provider(
                name="OpenAI",
                protocol="openai",
                base_url="https://api.openai.com/v1",
                api_key="sk-x",
                model="gpt-4.1-mini",
            )
            handler = CommandHandler(svc, media_client=m_hc)

            # Pure image message (empty content, scheme-less QQ URL)
            payload = {
                "op": 0,
                "t": "C2C_MESSAGE_CREATE",
                "d": {
                    "id": "msg-img-1",
                    "content": "",
                    "author": {"user_openid": "u-img"},
                    "attachments": [
                        {
                            "url": "gchat.qpic.cn/qchatpic_new/0/test/0",
                            "filename": "shot.png",
                            "content_type": "image/png",
                            "size": len(png_bytes),
                        }
                    ],
                },
            }
            rep = await handler.handle_dispatch(payload)
            assert rep == "图里是一个测试 PNG"
            assert qq_replies == ["图里是一个测试 PNG"]
            user_content = llm_bodies[0]["messages"][-1]["content"]
            assert isinstance(user_content, list)
            assert user_content[1]["image_url"]["url"].startswith("data:image/png;base64,")

            # History stores compact placeholder, NOT raw base64
            hist = svc.store.get_chat_history("c2c:u-img")
            assert hist[0].content == "[图片×1]"
            assert "base64" not in hist[0].content

            # Duplicate msg_id is ignored
            assert await handler.handle_dispatch(payload) is None
            assert len(llm_bodies) == 1

            # Non-image attachment returns friendly notice
            audio_payload = {
                "op": 0,
                "t": "C2C_MESSAGE_CREATE",
                "d": {
                    "id": "msg-aud-1",
                    "content": "",
                    "author": {"user_openid": "u-img"},
                    "attachments": [{"url": "https://cdn.example.com/a.silk", "content_type": "audio/silk", "size": 500}],
                },
            }
            rep_aud = await handler.handle_dispatch(audio_payload)
            assert rep_aud is not None and "非图片附件" in rep_aud
        finally:
            await svc.close()


def test_playground_image_upload_and_ssrf_guard(tmp_path: Path) -> None:
    import base64
    from tinyrobots.llm import _is_disallowed_ip_host

    assert _is_disallowed_ip_host("127.0.0.1") is True
    assert _is_disallowed_ip_host("169.254.169.254") is True
    assert _is_disallowed_ip_host("10.0.0.1") is True
    assert _is_disallowed_ip_host("localhost") is True

    png_b64 = base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"\x00" * 12).decode()
    seen_body: dict = {}

    def llm_handler(request: httpx.Request) -> httpx.Response:
        seen_body.update(json.loads(request.content.decode("utf-8")))
        return httpx.Response(200, json={"choices": [{"message": {"content": "网页识图成功"}}]})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "pg_img.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    svc = MonitorService(cfg, llm_client=LLMClient(direct_client=httpx.AsyncClient(transport=httpx.MockTransport(llm_handler))))
    try:
        svc.store.create_provider(name="OA", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-4.1-mini")
        tc = TestClient(create_web_app(svc))
        assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
        res = tc.post(
            "/api/chat/playground",
            json={"message": "", "images": [{"data_url": f"data:image/png;base64,{png_b64}", "filename": "x.png"}]},
        )
        assert res.status_code == 200
        assert res.json()["reply"] == "网页识图成功"
        assert isinstance(seen_body["messages"][-1]["content"], list)
    finally:
        svc.store.close()


@pytest.mark.asyncio
async def test_image_intent_prompt_and_short_term_recall(tmp_path: Path) -> None:
    import base64
    from tinyrobots.llm import ImageInput

    captured_bodies: list[dict] = []

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        captured_bodies.append(body)
        return httpx.Response(200, json={"choices": [{"message": {"content": "早安呀！"}}]})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "recall.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=l_hc))
        try:
            svc.store.create_provider(name="OA", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-5.4")
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是坤坤",
                temperature=0.7,
                max_tokens=1024,
                history_turns=10,
                timeout_seconds=45,
                inject_reset_context=False,
            )
            img = ImageInput(
                data_b64=base64.b64encode(b"\x89PNG\r\n\x1a\n" + b"\x00" * 10).decode(),
                mime_type="image/png",
                size_bytes=18,
            )

            # 1. Pure image turn uses neutral cue + intent-first system rule + current time
            await svc.chat_service.reply("c2c:u1", "", images=[img])
            sys_1 = captured_bodies[0]["messages"][0]["content"]
            usr_1 = captured_bodies[0]["messages"][-1]["content"]
            assert "[当前时间：" in sys_1
            assert "[图片回应规则]" in sys_1
            assert isinstance(usr_1, list)
            assert usr_1[0]["text"] == "（发来一张图片）"
            assert "描述" not in usr_1[0]["text"]

            # 2. Unrelated text follow-up does NOT re-send image bytes
            await svc.chat_service.reply("c2c:u1", "今天中午吃什么好？")
            usr_2 = captured_bodies[1]["messages"][-1]["content"]
            assert isinstance(usr_2, str)
            assert "[图片回应规则]" not in captured_bodies[1]["messages"][0]["content"]

            # 3. Image-referencing follow-up automatically recalls cached image
            await svc.chat_service.reply("c2c:u1", "刚才那张图里写了啥？")
            usr_3 = captured_bodies[2]["messages"][-1]["content"]
            assert isinstance(usr_3, list)
            assert usr_3[1]["type"] == "image_url"
            assert "追问刚才发过的图片" in captured_bodies[2]["messages"][0]["content"]

            # 4. Clearing session drops cached image
            svc.chat_service.clear_recent_images("c2c:u1")
            await svc.chat_service.reply("c2c:u1", "图里写了啥？")
            assert isinstance(captured_bodies[3]["messages"][-1]["content"], str)
        finally:
            await svc.close()


def test_split_human_bubbles_and_legacy_db_migration(tmp_path: Path) -> None:
    import sqlite3
    from tinyrobots.llm import split_human_bubbles
    from tinyrobots.store import Store

    assert split_human_bubbles("牛肉面加卤蛋||你吃啥了") == ["牛肉面加卤蛋", "你吃啥了"]
    # Overflow > max_bubbles merges into the last bubble
    assert split_human_bubbles("一||二||三", max_bubbles=2) == ["一", "二\n三"]
    # Double newline no longer auto-splits into multiple bubbles
    assert split_human_bubbles("刚醒没多久\n\n你今天忙不忙") == ["刚醒没多久\n\n你今天忙不忙"]
    # Code blocks stay in a single message
    code = "示例：\n```python\na || b\n```"
    assert split_human_bubbles(code) == [code]
    # allow_split=False flattens || cleanly
    assert split_human_bubbles("牛肉面||你呢", allow_split=False) == ["牛肉面\n你呢"]

    # Legacy DB without human_mode / split_bubbles columns migrates cleanly
    db_file = tmp_path / "legacy.db"
    conn = sqlite3.connect(str(db_file))
    conn.execute(
        """
        CREATE TABLE chat_settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enabled INTEGER NOT NULL DEFAULT 1,
            system_prompt TEXT NOT NULL,
            temperature REAL NOT NULL DEFAULT 0.7,
            max_tokens INTEGER NOT NULL DEFAULT 1024,
            history_turns INTEGER NOT NULL DEFAULT 10,
            timeout_seconds REAL NOT NULL DEFAULT 45.0,
            inject_reset_context INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL
        )
        """
    )
    conn.execute(
        "INSERT INTO chat_settings VALUES (1, 1, '旧人设', 0.8, 512, 8, 30.0, 1, '2026-12-07T00:00:00+00:00')"
    )
    conn.commit()
    conn.close()

    st = Store(db_file)
    try:
        cs = st.get_chat_settings()
        assert cs.system_prompt == "旧人设"
        assert cs.human_mode is True
        assert cs.split_bubbles is True
    finally:
        st.close()


@pytest.mark.asyncio
async def test_qq_human_mode_sends_multiple_bubbles_with_seq(tmp_path: Path) -> None:
    qq_payloads: list[dict] = []
    seen_sys: list[str] = []

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_sys.append(body["messages"][0]["content"])
        return httpx.Response(
            200,
            json={"choices": [{"message": {"content": "昨晚懒得做饭点了碗牛肉面||你吃啥了"}}]},
        )

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        qq_payloads.append(json.loads(request.content.decode("utf-8")))
        return httpx.Response(200, json={"id": f"ok-{len(qq_payloads)}"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "bubble.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1", client_secret="sec", dry_run=False),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_hc,
    ):
        svc = MonitorService(
            cfg,
            llm_client=LLMClient(direct_client=l_hc),
            qq_client=QQBotClient(cfg.qq, client=q_hc),
        )
        try:
            svc.store.create_provider(name="OA", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-5.4")
            handler = CommandHandler(svc, bubble_delay=False)

            async def send(mid: str, text: str) -> list[dict]:
                qq_payloads.clear()
                await handler.handle_dispatch(
                    {"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": mid, "content": text, "author": {"user_openid": "u1"}}}
                )
                return list(qq_payloads)

            # Turn 1 starts single-bubble (warm-up)
            t1 = await send("m-1", "在吗")
            assert len(t1) == 1
            assert "||" not in t1[0]["content"]
            assert "[真人 QQ 聊天风格]" in seen_sys[-1]

            # Turn 2 allowed to split -> 2 bubbles with monotonic msg_seq
            t2 = await send("m-2", "昨天吃了什么")
            assert [p["content"] for p in t2] == ["昨晚懒得做饭点了碗牛肉面", "你吃啥了"]
            assert [p["msg_seq"] for p in t2] == [1, 2]
            hist = svc.store.get_chat_history("c2c:u1")
            assert "||" not in hist[-1].content
            assert hist[-1].content == "昨晚懒得做饭点了碗牛肉面\n你吃啥了"

            # Turns 3 & 4 suppressed by 2-turn cooldown (prevents consecutive double-pings)
            assert len(await send("m-3", "好吃吗")) == 1
            assert len(await send("m-4", "我也想吃")) == 1
            # Turn 5 eligible again
            assert len(await send("m-5", "走啊")) == 2

            # Decoupled toggle: human_mode=True + split_bubbles=False keeps human tone but always sends 1 bubble
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是坤坤",
                temperature=0.7,
                max_tokens=512,
                history_turns=5,
                timeout_seconds=30,
                inject_reset_context=False,
                human_mode=True,
                split_bubbles=False,
            )
            svc.chat_service._turns_since_split["c2c:u1"] = 99
            t6 = await send("m-6", "喝啥")
            assert "[真人 QQ 聊天风格]" in seen_sys[-1]
            assert len(t6) == 1
            assert "||" not in t6[0]["content"]

            # Disabling human_mode removes style prompt
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是助手",
                temperature=0.5,
                max_tokens=512,
                history_turns=5,
                timeout_seconds=30,
                inject_reset_context=False,
                human_mode=False,
                split_bubbles=False,
            )
            t7 = await send("m-7", "再说一遍")
            assert "[真人 QQ 聊天风格]" not in seen_sys[-1]
            assert len(t7) == 1
        finally:
            await svc.close()


def test_web_source_toggle_and_single_source_test(tmp_path: Path) -> None:
    from tinyrobots.config import SourceConfig

    def fetch_handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if "linux.do" in url:
            xml = """<?xml version="1.0" encoding="UTF-8"?>
            <rss version="2.0"><channel><title>LDO</title>
              <item>
                <guid>ldo-1</guid>
                <title>反重力突然重置额度了，大家快看！</title>
                <link>https://linux.do/t/1</link>
                <pubDate>Tue, 08 Dec 2026 02:00:00 GMT</pubDate>
              </item>
              <item>
                <guid>ldo-2</guid>
                <title>普通闲聊水帖</title>
                <link>https://linux.do/t/2</link>
                <pubDate>Tue, 08 Dec 2026 01:00:00 GMT</pubDate>
              </item>
            </channel></rss>""".encode("utf-8")
            return httpx.Response(200, content=xml, headers={"Content-Type": "application/rss+xml"})
        return httpx.Response(503, text="no available server")

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "src_ctrl.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[
            SourceConfig(name="linuxdo_rss", label="LINUX DO", type="rss", tier="community", enabled=False, url="https://linux.do/latest.rss"),
            SourceConfig(name="codexreset_in", label="Codex Backup", type="json_api", tier="official", enabled=False, url="https://codexreset.in/api/v1/resets"),
        ],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    svc = MonitorService(cfg, fetch_client=httpx.AsyncClient(transport=httpx.MockTransport(fetch_handler)))
    try:
        tc = TestClient(create_web_app(svc))
        assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200

        # Initially both disabled
        assert svc.get_enabled_sources() == []

        # Test a DISABLED source -> succeeds read-only without writing to seen_events or initializing state
        t_ok = tc.post("/api/monitor/sources/linuxdo_rss/test")
        assert t_ok.status_code == 200
        d_ok = t_ok.json()
        assert d_ok["ok"] is True
        assert d_ok["enabled"] is False
        assert d_ok["raw_count"] == 2
        assert d_ok["matched_count"] == 1
        assert len(d_ok["samples"]) == 1
        assert svc.store.count_events() == {}
        assert svc.store.get_source_state("linuxdo_rss").initialized is False

        # Test a failing source (503) -> returns ok=False with readable error
        t_err = tc.post("/api/monitor/sources/codexreset_in/test")
        assert t_err.status_code == 200
        assert t_err.json()["ok"] is False
        assert "503" in t_err.json()["error"]

        # Toggle linuxdo_rss ON -> persisted & reflected in overview + get_enabled_sources
        tog = tc.patch("/api/monitor/sources/linuxdo_rss", json={"enabled": True})
        assert tog.status_code == 200
        assert tog.json()["enabled"] is True
        assert tog.json()["overridden"] is True
        assert [s.name for s in svc.get_enabled_sources()] == ["linuxdo_rss"]

        ov = tc.get("/api/monitor/overview").json()
        ldo_row = next(s for s in ov["sources"] if s["name"] == "linuxdo_rss")
        assert ldo_row["enabled"] is True
        assert ldo_row["overridden"] is True

        # Toggle back OFF
        tog2 = tc.patch("/api/monitor/sources/linuxdo_rss", json={"enabled": False})
        assert tog2.status_code == 200
        assert tog2.json()["overridden"] is False
        assert svc.get_enabled_sources() == []

        # Unknown source -> 404
        assert tc.patch("/api/monitor/sources/nope", json={"enabled": True}).status_code == 404
        assert tc.post("/api/monitor/sources/nope/test").status_code == 404
    finally:
        svc.store.close()


def test_web_chat_history_sessions_search_and_pagination(tmp_path: Path) -> None:
    cfg = Config(
        app=AppSettings(db_path=tmp_path / "hist.db", timezone="Asia/Shanghai"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    svc = MonitorService(cfg)
    try:
        svc.store.add_subscriber("c2c", "USER_AAA_111", "小明")
        svc.store.append_chat_message("c2c:USER_AAA_111", "user", "早上好呀")
        svc.store.append_chat_message("c2c:USER_AAA_111", "assistant", "早安，今天吃啥", provider_name="OpenAI", model="gpt-5.4")
        svc.store.append_chat_message("group:GROUP_BBB_222", "user", "[图片×1] 帮看下 Codex 100% 报错")
        svc.store.append_chat_message("group:GROUP_BBB_222", "assistant", "这是限额提示", provider_name="OpenAI", model="gpt-5.4")
        svc.store.append_chat_message("c2c:USER_AAA_111", "user", "昨晚吃了牛肉面")

        tc = TestClient(create_web_app(svc))
        # HTML switched from 在线试聊 to 对话记录
        html = tc.get("/").text
        assert 'data-tab="history"' in html
        assert "对话记录" in html
        assert 'data-tab="playground"' not in html

        # Unauthenticated blocked
        assert tc.get("/api/chat/messages").status_code == 401
        assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200

        # Enriched session listing
        s_res = tc.get("/api/chat/sessions").json()
        assert s_res["total_messages"] == 5
        assert len(s_res["sessions"]) == 2
        s_u = next(s for s in s_res["sessions"] if s["session_key"] == "c2c:USER_AAA_111")
        assert s_u["session_type"] == "c2c"
        assert s_u["target_id"] == "USER_AAA_111"
        assert s_u["label"] == "小明"
        assert s_u["user_count"] == 2
        assert s_u["assistant_count"] == 1
        assert s_u["last_preview"] == "昨晚吃了牛肉面"
        assert s_u["last_message_local"]

        # All messages paginated (chronological ASC inside each page)
        p1 = tc.get("/api/chat/messages?limit=2").json()
        assert p1["total"] == 5
        assert p1["has_more"] is True
        assert [m["content"] for m in p1["messages"]] == ["这是限额提示", "昨晚吃了牛肉面"]
        p2 = tc.get(f"/api/chat/messages?limit=2&before_id={p1['next_before_id']}").json()
        assert p2["has_more"] is True
        assert [m["content"] for m in p2["messages"]] == ["早安，今天吃啥", "[图片×1] 帮看下 Codex 100% 报错"]
        p3 = tc.get(f"/api/chat/messages?limit=2&before_id={p2['next_before_id']}").json()
        assert p3["has_more"] is False
        assert [m["content"] for m in p3["messages"]] == ["早上好呀"]

        # Filter by session
        f_sess = tc.get("/api/chat/messages?session_key=group:GROUP_BBB_222").json()
        assert f_sess["total"] == 2
        assert all(m["session_key"] == "group:GROUP_BBB_222" for m in f_sess["messages"])

        # Case-insensitive keyword search with literal % (no SQL LIKE wildcard leak)
        f_kw = tc.get("/api/chat/messages", params={"q": "codex 100%"}).json()
        assert f_kw["total"] == 1
        assert "Codex 100%" in f_kw["messages"][0]["content"]

        # Filter by role & reject invalid role
        f_role = tc.get("/api/chat/messages?role=assistant").json()
        assert f_role["total"] == 2
        assert all(m["role"] == "assistant" for m in f_role["messages"])
        assert tc.get("/api/chat/messages?role=system").status_code == 400

        # Custom remarks: update subscribed C2C user & unsubscribed group, verify across endpoints
        r_upd = tc.patch("/api/chat/sessions/label", json={"session_key": "c2c:USER_AAA_111", "label": "  老板\n本人  "})
        assert r_upd.status_code == 200
        assert r_upd.json()["label"] == "老板 本人"

        r_grp = tc.patch("/api/chat/sessions/label", json={"session_key": "group:GROUP_BBB_222", "label": "摸鱼开发群"})
        assert r_grp.status_code == 200
        assert r_grp.json()["label"] == "摸鱼开发群"

        s_after = {s["session_key"]: s["label"] for s in tc.get("/api/chat/sessions").json()["sessions"]}
        assert s_after["c2c:USER_AAA_111"] == "老板 本人"
        assert s_after["group:GROUP_BBB_222"] == "摸鱼开发群"

        m_after = tc.get("/api/chat/messages?session_key=group:GROUP_BBB_222").json()["messages"]
        assert all(m["label"] == "摸鱼开发群" for m in m_after)

        ov_targets = tc.get("/api/monitor/overview").json()["targets"]
        assert ov_targets[0]["label"] == "老板 本人"

        # Clear remark -> clears both session_labels and synced subscribers.label
        r_clr = tc.patch("/api/chat/sessions/label", json={"session_key": "c2c:USER_AAA_111", "label": "   "})
        assert r_clr.status_code == 200
        assert r_clr.json()["label"] == ""
        s_cleared = {s["session_key"]: s["label"] for s in tc.get("/api/chat/sessions").json()["sessions"]}
        assert s_cleared["c2c:USER_AAA_111"] == ""

        # Reject invalid session_key
        assert tc.patch("/api/chat/sessions/label", json={"session_key": "   ", "label": "x"}).status_code == 400
    finally:
        svc.store.close()


@pytest.mark.asyncio
async def test_thinking_three_protocols_adaptation_and_temperature_interaction() -> None:
    seen: list[tuple[str, dict]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        body = json.loads(request.content.decode("utf-8"))
        seen.append((url, body))

        if "openai.test" in url:
            m = body["model"]
            eff = body.get("reasoning_effort")
            if m == "gpt-5.4" and eff not in (None, "none") and "temperature" in body:
                return httpx.Response(
                    400,
                    json={"error": {"message": "Unsupported parameter: 'temperature' is only supported when reasoning_effort is 'none'."}},
                )
            if m == "gpt-6-sol" and eff == "xhigh":
                return httpx.Response(
                    400,
                    json={"error": {"message": "Invalid value: 'xhigh' for reasoning_effort. Supported values: 'low', 'medium', 'high'."}},
                )
            return httpx.Response(
                200,
                json={
                    "model": m,
                    "choices": [{"message": {"content": f"ok:{m}:{eff}"}}],
                    "usage": {
                        "prompt_tokens": 20,
                        "completion_tokens": 50,
                        "total_tokens": 70,
                        "completion_tokens_details": {"reasoning_tokens": 30 if eff not in (None, "none") else 0},
                    },
                },
            )

        if "anthropic.test" in url:
            return httpx.Response(
                200,
                json={
                    "model": body["model"],
                    "content": [{"type": "thinking", "thinking": "..."}, {"type": "text", "text": "claude-ok"}],
                    "usage": {"input_tokens": 10, "output_tokens": 25},
                },
            )

        if "gemini.test" in url:
            return httpx.Response(
                200,
                json={
                    "modelVersion": "gemini-ok",
                    "candidates": [{"content": {"parts": [{"text": "gem-ok"}]}}],
                    "usageMetadata": {"promptTokenCount": 11, "candidatesTokenCount": 9, "thoughtsTokenCount": 14, "totalTokenCount": 34},
                },
            )
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        llm = LLMClient(direct_client=hc)

        # OpenAI gpt-5.4 with thinking HIGH: drops temperature WITHOUT dropping reasoning_effort!
        p_oa = LLMProvider(
            1, "OA", "openai", "https://openai.test/v1", "sk-k", "gpt-5.4",
            thinking_enabled=True,
            thinking_effort="medium",
            model_thinking={"gpt-5.4": "high", "gpt-6-sol": "xhigh", "gpt-5.6-sol": "off"},
        )
        r_hi = await llm.chat(p_oa, [{"role": "user", "content": "hi"}], temperature=0.7, max_tokens=1024)
        assert r_hi.text == "ok:gpt-5.4:high"
        assert r_hi.thinking_effort == "high"
        assert r_hi.reasoning_tokens == 30
        assert r_hi.total_tokens == 70
        assert "temperature" not in seen[-1][1]
        assert seen[-1][1]["reasoning_effort"] == "high"

        # Switching gpt-5.4 to OFF keeps temperature (separate quirk cache bucket!) and sends 'none'
        p_oa_off = LLMProvider(1, "OA", "openai", "https://openai.test/v1", "sk-k", "gpt-5.4", thinking_enabled=False)
        r_off = await llm.chat(p_oa_off, [{"role": "user", "content": "hi"}], temperature=0.7, max_tokens=1024)
        assert r_off.thinking_effort == "off"
        assert seen[-1][1]["reasoning_effort"] == "none"
        assert seen[-1][1]["temperature"] == 0.7

        # gpt-6-sol uses max_completion_tokens proactively and falls back xhigh -> high
        p_6 = LLMProvider(
            1, "OA", "openai", "https://openai.test/v1", "sk-k", "gpt-6-sol",
            thinking_enabled=True, thinking_effort="medium", model_thinking={"gpt-6-sol": "xhigh"},
        )
        r_6 = await llm.chat(p_6, [{"role": "user", "content": "hi"}], max_tokens=1024)
        assert r_6.thinking_effort == "high"
        assert "max_completion_tokens" in seen[-1][1]
        assert seen[-1][1]["reasoning_effort"] == "high"

        # Per-model 'off' overrides provider thinking_enabled=True
        p_56 = LLMProvider(
            1, "OA", "openai", "https://openai.test/v1", "sk-k", "gpt-5.6-sol",
            thinking_enabled=True, thinking_effort="high", model_thinking={"gpt-5.6-sol": "off"},
        )
        r_56 = await llm.chat(p_56, [{"role": "user", "content": "hi"}])
        assert r_56.thinking_effort == "off"
        assert seen[-1][1]["reasoning_effort"] == "none"

        # Anthropic extended thinking
        p_an = LLMProvider(
            2, "AN", "anthropic", "https://anthropic.test", "k", "claude-sonnet-4-5",
            thinking_enabled=True, thinking_effort="high",
        )
        r_an = await llm.chat(p_an, [{"role": "user", "content": "hi"}], temperature=0.6, max_tokens=1024)
        assert r_an.thinking_effort == "high"
        assert seen[-1][1]["thinking"] == {"type": "enabled", "budget_tokens": 4096}
        assert "temperature" not in seen[-1][1]
        assert seen[-1][1]["max_tokens"] >= 4608

        # Gemini 2.5 (thinkingBudget) and Gemini 3 (thinkingLevel)
        p_g25 = LLMProvider(
            3, "GM", "gemini", "https://gemini.test", "k", "gemini-2.5-flash",
            thinking_enabled=True, thinking_effort="low",
        )
        r_g25 = await llm.chat(p_g25, [{"role": "user", "content": "hi"}])
        assert seen[-1][1]["generationConfig"]["thinkingConfig"] == {"thinkingBudget": 1024}
        assert r_g25.reasoning_tokens == 14
        assert r_g25.total_tokens == 34

        p_g3 = LLMProvider(
            3, "GM", "gemini", "https://gemini.test", "k", "gemini-3-flash-preview",
            thinking_enabled=True, thinking_effort="high",
        )
        await llm.chat(p_g3, [{"role": "user", "content": "hi"}])
        assert seen[-1][1]["generationConfig"]["thinkingConfig"] == {"thinkingLevel": "high"}


def test_provider_usage_quota_thinking_api_and_legacy_migration(tmp_path: Path) -> None:
    import sqlite3
    from tinyrobots.store import Store

    # 1. Legacy llm_providers table migrates cleanly without losing rows
    leg = tmp_path / "leg_prov.db"
    c = sqlite3.connect(str(leg))
    c.execute(
        """
        CREATE TABLE llm_providers (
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
        )
        """
    )
    c.execute(
        "INSERT INTO llm_providers (name, protocol, base_url, api_key, model, is_active, created_at, updated_at) "
        "VALUES ('OpenAI', 'openai', 'https://api.openai.com/v1', 'sk-proj-abc', 'gpt-5.4', 1, '2026-12-07', '2026-12-07')"
    )
    c.commit()
    c.close()
    st_leg = Store(leg)
    try:
        p = st_leg.get_active_provider()
        assert p is not None and p.thinking_enabled is False and p.thinking_effort == "medium" and p.model_thinking == {}
    finally:
        st_leg.close()

    # 2. Full API test: thinking patch, usage tracking & reset, upstream quota probes
    def mock_handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if url.endswith("/chat/completions"):
            body = json.loads(request.content.decode("utf-8"))
            return httpx.Response(
                200,
                json={
                    "model": body["model"],
                    "choices": [{"message": {"content": "测试通过"}}],
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 60,
                        "total_tokens": 160,
                        "completion_tokens_details": {"reasoning_tokens": 25},
                    },
                },
            )
        if "api.openai.com/v1/organization/costs" in url:
            return httpx.Response(
                200,
                json={"data": [{"results": [{"amount": {"value": 3.25}}]}, {"results": [{"amount": {"value": 1.5}}]}]},
            )
        if "openrouter.ai/api/v1/credits" in url:
            return httpx.Response(200, json={"data": {"total_credits": 20.0, "total_usage": 4.5}})
        if "api.deepseek.com/user/balance" in url:
            return httpx.Response(200, json={"balance_infos": [{"currency": "CNY", "total_balance": "42.80"}]})
        if "relay.example.test/v1/dashboard/billing/subscription" in url:
            return httpx.Response(200, json={"hard_limit_usd": 10.0, "unlimited_quota": False})
        if "relay.example.test/v1/dashboard/billing/usage" in url:
            return httpx.Response(200, json={"total_usage": 250.0})  # 250 cents = $2.50
        return httpx.Response(404)

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "quota.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    svc = MonitorService(cfg, llm_client=LLMClient(direct_client=httpx.AsyncClient(transport=httpx.MockTransport(mock_handler))))
    try:
        p_oa_proj = svc.store.create_provider(
            name="OpenAI", protocol="openai", base_url="https://api.openai.com/v1",
            api_key="sk-proj-regular", model="gpt-5.4", models=["gpt-5.4", "gpt-6-sol"],
        )
        p_oa_adm = svc.store.create_provider(
            name="OpenAIAdmin", protocol="openai", base_url="https://api.openai.com/v1",
            api_key="sk-admin-xyz", model="gpt-5.4",
        )
        p_or = svc.store.create_provider(
            name="OpenRouter", protocol="openai", base_url="https://openrouter.ai/api/v1",
            api_key="sk-or-1", model="openai/gpt-5",
        )
        p_ds = svc.store.create_provider(
            name="DeepSeek", protocol="openai", base_url="https://api.deepseek.com/v1",
            api_key="sk-ds-1", model="deepseek-chat",
        )
        p_relay = svc.store.create_provider(
            name="MyRelay", protocol="openai", base_url="https://relay.example.test/v1",
            api_key="sk-rel-1", model="gpt-5.4",
        )

        tc = TestClient(create_web_app(svc))
        assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200

        # Toggle thinking + default effort + per-model effort
        r1 = tc.patch(f"/api/providers/{p_oa_proj.id}/thinking", json={"thinking_enabled": True, "thinking_effort": "low"})
        assert r1.status_code == 200
        assert r1.json()["provider"]["effective_thinking"] == "low"

        r2 = tc.patch(f"/api/providers/{p_oa_proj.id}/thinking", json={"model": "gpt-5.4", "effort": "high"})
        assert r2.status_code == 200
        assert r2.json()["provider"]["effective_thinking"] == "high"
        assert r2.json()["provider"]["model_thinking"] == {"gpt-5.4": "high"}

        # Reset single model back to inherit
        r3 = tc.patch(f"/api/providers/{p_oa_proj.id}/thinking", json={"model": "gpt-5.4", "effort": "inherit"})
        assert r3.status_code == 200
        assert r3.json()["provider"]["effective_thinking"] == "low"
        assert r3.json()["provider"]["model_thinking"] == {}

        # Invalid effort rejected
        assert tc.patch(f"/api/providers/{p_oa_proj.id}/thinking", json={"thinking_effort": "turbo"}).status_code == 400

        # Test probe records local token usage including reasoning_tokens
        tp = tc.post("/api/providers/test", json={"provider_id": p_oa_proj.id})
        assert tp.status_code == 200
        assert tp.json()["reasoning_tokens"] == 25
        assert tp.json()["thinking_effort"] == "low"

        plist = {p["id"]: p for p in tc.get("/api/providers").json()["providers"]}
        u = plist[p_oa_proj.id]["usage"]
        assert u["total"]["calls"] == 1
        assert u["total"]["total_tokens"] == 160
        assert u["total"]["reasoning_tokens"] == 25
        assert u["today"]["calls"] == 1
        assert u["month"]["calls"] == 1
        assert u["by_model"][0]["model"] == "gpt-5.4"

        # Clear usage
        assert tc.delete(f"/api/providers/{p_oa_proj.id}/usage").json()["deleted"] == 1
        plist2 = {p["id"]: p for p in tc.get("/api/providers").json()["providers"]}
        assert plist2[p_oa_proj.id]["usage"]["total"]["calls"] == 0

        # Upstream quota probes
        q_proj = tc.post(f"/api/providers/{p_oa_proj.id}/quota").json()["quota"]
        assert q_proj["supported"] is False and "sk-admin-" in q_proj["detail"]

        q_adm = tc.post(f"/api/providers/{p_oa_adm.id}/quota").json()["quota"]
        assert q_adm["supported"] is True and q_adm["used"] == 4.75

        q_or = tc.post(f"/api/providers/{p_or.id}/quota").json()["quota"]
        assert q_or["supported"] is True and q_or["used"] == 4.5 and q_or["total"] == 20.0 and q_or["remaining"] == 15.5

        q_ds = tc.post(f"/api/providers/{p_ds.id}/quota").json()["quota"]
        assert q_ds["supported"] is True and q_ds["remaining"] == 42.8 and q_ds["currency"] == "CNY"

        q_rel = tc.post(f"/api/providers/{p_relay.id}/quota").json()["quota"]
        assert q_rel["supported"] is True and q_rel["used"] == 2.5 and q_rel["total"] == 10.0 and q_rel["remaining"] == 7.5

        # Cached last_quota persists on GET /api/providers
        plist3 = {p["id"]: p for p in tc.get("/api/providers").json()["providers"]}
        assert plist3[p_relay.id]["last_quota"]["used"] == 2.5
    finally:
        svc.store.close()


@pytest.mark.asyncio
async def test_ondemand_reset_context_memories_and_meme_duel(tmp_path: Path) -> None:
    import base64
    from tinyrobots.llm import extract_meme_tag, should_extract_user_memory, should_inject_reset_context

    # 1. On-demand reset context helper
    assert should_inject_reset_context("昨天吃了什么") is False
    assert should_inject_reset_context("你拉完了没有价值") is False
    assert should_inject_reset_context("反重力最近重置了吗") is True
    assert should_inject_reset_context("那什么时候结束", ["Codex 额度重置了吗"]) is True

    # 2. Memory cue helper & meme tag stripping
    assert should_extract_user_memory("哈哈") is False
    assert should_extract_user_memory("我不喝咖啡，平时写Java后端") is True
    txt, mid = extract_meme_tag("行行行我原地退役 [MEME:3]", valid_ids={3, 7})
    assert txt == "行行行我原地退役" and mid == 3
    txt_bad, mid_bad = extract_meme_tag("你好 [MEME:999] [MEME:oops]", valid_ids={3})
    assert txt_bad == "你好" and mid_bad is None

    # 3. End-to-end QQ chat: on-demand reset ctx, memories, /save, meme upload cache & msg_type=7
    png_bytes = b"\x89PNG\r\n\x1a\n" + b"\x00\x01\x02\x03" * 4
    gif_bytes = b"GIF89a" + b"\x01\x00\x01\x00\x00\x00\x00;"
    seen_sys: list[str] = []
    qq_files_calls: list[dict] = []
    qq_msg_calls: list[dict] = []

    def media_handler(request: httpx.Request) -> httpx.Response:
        if "cat.gif" in str(request.url):
            return httpx.Response(200, content=gif_bytes, headers={"Content-Type": "image/gif"})
        return httpx.Response(200, content=png_bytes, headers={"Content-Type": "image/png"})

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        sys_txt = body["messages"][0]["content"] if body["messages"][0]["role"] == "system" else ""
        if "记忆提取器" in sys_txt:
            return httpx.Response(
                200,
                json={"choices": [{"message": {"content": '["不喜欢喝咖啡", "写Java后端"]'}}], "usage": {"prompt_tokens": 10, "completion_tokens": 8}},
            )
        if "表情包打标助手" in sys_txt:
            return httpx.Response(
                200,
                json={"choices": [{"message": {"content": "摆烂, 猫猫, 退役"}}], "usage": {"prompt_tokens": 12, "completion_tokens": 6}},
            )
        seen_sys.append(sys_txt)
        last_u = body["messages"][-1]["content"]
        u_str = last_u if isinstance(last_u, str) else str(last_u[0].get("text", ""))
        if "拉完了" in u_str:
            return httpx.Response(200, json={"choices": [{"message": {"content": "行行行我原地退役 [MEME:1]"}}]})
        return httpx.Response(200, json={"choices": [{"message": {"content": "嗯呐收到"}}]})

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        body = json.loads(request.content.decode("utf-8"))
        if request.url.path.endswith("/files"):
            qq_files_calls.append(body)
            return httpx.Response(200, json={"file_info": "cached-file-info-xyz", "ttl": 86400})
        qq_msg_calls.append(body)
        return httpx.Response(200, json={"id": f"m-{len(qq_msg_calls)}"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "lively.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1", client_secret="sec", dry_run=False),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(media_handler)) as m_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_hc,
    ):
        svc = MonitorService(
            cfg,
            llm_client=LLMClient(direct_client=l_hc),
            qq_client=QQBotClient(cfg.qq, client=q_hc),
        )
        try:
            # Default temperature raised to 0.9
            assert svc.store.get_chat_settings().temperature == 0.9
            svc.store.create_provider(name="OA", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-5.4")
            handler = CommandHandler(svc, media_client=m_hc, bubble_delay=False)

            # Casual chat does NOT inject reset monitor block; includes few-shot block
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "c1", "content": "中午吃啥呀", "author": {"user_openid": "u1"}}})
            assert "[实时监控参考数据]" not in seen_sys[-1]
            assert "[对话语气示范]" in seen_sys[-1]

            # Reset-related chat DOES inject reset monitor block
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "c2", "content": "codex重置了吗", "author": {"user_openid": "u1"}}})
            assert "[实时监控参考数据]" in seen_sys[-1]

            # /save with image attachment auto-tags and saves GIF meme #1
            save_reply = await handler.handle_dispatch({
                "op": 0, "t": "C2C_MESSAGE_CREATE",
                "d": {
                    "id": "c3", "content": "/save",
                    "author": {"user_openid": "u1"},
                    "attachments": [{"url": "https://gchat.qpic.cn/test/cat.gif", "content_type": "image/gif", "filename": "cat.gif", "size": len(gif_bytes)}],
                },
            })
            assert save_reply is not None and "#1" in save_reply and "摆烂" in save_reply

            # Chat reply triggers [MEME:1] -> sends text + msg_type=7 image with monotonic msg_seq
            qq_msg_calls.clear()
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "c4", "content": "你拉完了没价值", "author": {"user_openid": "u1"}}})
            assert "[可用表情包库]" in seen_sys[-1]
            assert len(qq_files_calls) == 1
            assert qq_files_calls[0]["file_type"] == 1 and qq_files_calls[0]["srv_send_msg"] is False
            assert len(qq_msg_calls) == 2
            assert qq_msg_calls[0]["msg_type"] == 0 and "[MEME" not in qq_msg_calls[0]["content"]
            assert qq_msg_calls[1]["msg_type"] == 7 and qq_msg_calls[1]["media"]["file_info"] == "cached-file-info-xyz"
            assert [m["msg_seq"] for m in qq_msg_calls] == [1, 2]
            assert svc.store.get_meme(1).use_count == 1  # type: ignore[union-attr]
            hist_last = svc.store.get_chat_history("c2c:u1")[-1].content
            assert "[表情包 #1:" in hist_last

            # Second meme send (bypassing cooldown via user image) reuses cached file_info!
            qq_msg_calls.clear()
            await handler.handle_dispatch({
                "op": 0, "t": "C2C_MESSAGE_CREATE",
                "d": {
                    "id": "c5", "content": "又拉完了",
                    "author": {"user_openid": "u1"},
                    "attachments": [{"url": "https://gchat.qpic.cn/test/p.png", "content_type": "image/png", "filename": "p.png", "size": len(png_bytes)}],
                },
            })
            assert len(qq_files_calls) == 1  # Reused 24h cache!
            assert any(m.get("msg_type") == 7 for m in qq_msg_calls)

            # /save without attachment collects the cached recent image (p.png -> #2)
            save2 = await handler.handle_command(PushTarget("c2c", "u1"), "/save 摸鱼, 开心")
            assert "#2" in save2 and "摸鱼" in save2

            # Background memory extraction & persistence across /clear
            prov = svc.store.get_active_provider()
            assert prov is not None
            saved_mems = await svc.chat_service.extract_and_save_memories("c2c:u1", "我不喝咖啡，平时写Java后端", "收到", prov)
            assert "不喜欢喝咖啡" in saved_mems and "写Java后端" in saved_mems
            await handler.handle_command(PushTarget("c2c", "u1"), "/clear")
            # Long-term memories survive /clear and get injected on next turn
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "c6", "content": "好困啊", "author": {"user_openid": "u1"}}})
            assert "不喜欢喝咖啡" in seen_sys[-1]

            # Web API for memories & memes (upload dedup, file fetch, patch, delete)
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            mems_api = tc.get("/api/chat/memories", params={"session_key": "c2c:u1"}).json()["memories"]
            assert len(mems_api) == 2
            add_m = tc.post("/api/chat/memories", json={"session_key": "c2c:u1", "fact": "爱吃牛肉面"}).json()
            assert add_m["ok"] is True
            assert tc.delete(f"/api/chat/memories/{add_m['memory']['id']}").status_code == 200

            b64_png = base64.b64encode(png_bytes).decode()
            up_dup = tc.post("/api/memes", json={"items": [{"data_url": f"data:image/png;base64,{b64_png}", "filename": "dup.png", "tags": "补充"}]}).json()
            assert up_dup["memes"][0]["created"] is False  # Deduplicated by SHA-256 against #2
            assert "补充" in up_dup["memes"][0]["tags"]

            f_resp = tc.get("/api/memes/1/file")
            assert f_resp.status_code == 200 and f_resp.headers["content-type"] == "image/gif"
            assert tc.patch("/api/memes/1", json={"tags": "新标签", "enabled": False}).json()["meme"]["enabled"] is False
            meme1_path = svc.store.get_meme_path(svc.store.get_meme(1))  # type: ignore[arg-type]
            assert meme1_path.exists()
            assert tc.delete("/api/memes/1").status_code == 200
            assert not meme1_path.exists()
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_remote_meme_libraries_and_live_online_search(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from tinyrobots.llm import extract_meme_directive
    from tinyrobots.meme_sources import (
        RemoteMemeClient,
        extract_bqb_tags,
        extract_memecub_tags,
        parse_bqb_category,
    )

    # Keep SSRF check deterministic regardless of local host proxy/fake-IP DNS
    monkeypatch.setattr(
        "tinyrobots.meme_sources._is_disallowed_ip_host",
        lambda host: host in ("127.0.0.1", "localhost", "::1") or host.startswith("10.") or host.startswith("192.168."),
    )

    # 1. Tag / category parsing helpers
    cat = parse_bqb_category("010Cat_是喵星人啦🐱BQB")
    assert cat is not None and cat.code == "010" and cat.label == "是喵星人啦🐱" and cat.tag_name == "是喵星人啦"
    assert parse_bqb_category(".github") is None
    assert parse_bqb_category("docs") is None
    assert extract_bqb_tags("是喵星人啦00004-震惊猫.gif", "是喵星人啦") == "震惊猫, 是喵星人啦"
    assert extract_bqb_tags("000000010.jpg", "是喵星人啦") == "是喵星人啦"
    assert extract_memecub_tags("。。。。（无语）", "无语") == "无语"
    assert "摆烂" in extract_memecub_tags("熊猫头摆烂喝奶茶", "摆烂")

    # 2. Directive parsing & strict stripping
    t1, mid1, sq1 = extract_meme_directive("好家伙 [MEME_SEARCH:无语]", valid_ids=set(), allow_search=True)
    assert t1 == "好家伙" and mid1 is None and sq1 == "无语"
    t2, mid2, sq2 = extract_meme_directive("笑死 [MEME:2] [MEME_SEARCH:猫猫]", valid_ids={2}, allow_search=True)
    assert t2 == "笑死" and mid2 == 2 and sq2 == ""
    t3, mid3, sq3 = extract_meme_directive("关掉在线搜 [MEME_SEARCH:无语]", valid_ids=set(), allow_search=False)
    assert t3 == "关掉在线搜" and mid3 is None and sq3 == ""

    gif_wuyu = b"GIF89a" + b"\x01\x00\x01\x00\x00\x00\x00!wuyu;"
    gif_ephem = b"GIF89a" + b"\x01\x00\x01\x00\x00\x00\x00!ephem;"
    jpg_bqb = b"\xff\xd8\xff\xe0" + b"\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9"
    mc_auth_headers: list[str] = []
    mc_calls = 0
    qq_files: list[dict] = []
    qq_msgs: list[dict] = []
    seen_sys: list[str] = []

    def remote_handler(request: httpx.Request) -> httpx.Response:
        nonlocal mc_calls
        url = str(request.url)
        if url.startswith("https://memecub.com/api/v1/search"):
            mc_calls += 1
            auth = request.headers.get("authorization", "")
            mc_auth_headers.append(auth)
            q = request.url.params.get("q", "")
            if q == "限流词" and not auth:
                return httpx.Response(429, json={"error": "rate limit"})
            if q == "摸鱼":
                return httpx.Response(
                    200,
                    json={
                        "total": 1,
                        "data": [
                            {
                                "id": "mc-ephem",
                                "title": "打工人摸鱼",
                                "url": "https://gpic.code-nav.cn/memecub/public/ephem.gif",
                                "width": 240,
                                "height": 240,
                                "kind": "gif",
                                "license": {"commercial_use": False},
                            }
                        ],
                    },
                )
            return httpx.Response(
                200,
                json={
                    "total": 5000,
                    "data": [
                        {
                            "id": "mc-1",
                            "title": "。。。。（无语）",
                            "url": "https://gpic.code-nav.cn/memecub/public/wuyu.gif",
                            "width": 300,
                            "height": 300,
                            "kind": "gif",
                            "license": {"commercial_use": False},
                        }
                    ],
                },
            )
        if url == "https://gpic.code-nav.cn/memecub/public/wuyu.gif":
            return httpx.Response(200, content=gif_wuyu, headers={"Content-Type": "image/gif"})
        if url == "https://gpic.code-nav.cn/memecub/public/ephem.gif":
            return httpx.Response(200, content=gif_ephem, headers={"Content-Type": "image/gif"})
        if url == "https://gpic.code-nav.cn/memecub/public/redir-local.gif":
            return httpx.Response(302, headers={"Location": "https://127.0.0.1/secret.gif"})
        if url == "https://api.github.com/repos/zhaoolee/ChineseBQB/contents":
            return httpx.Response(
                200,
                json=[
                    {"name": ".github", "type": "dir"},
                    {"name": "README.md", "type": "file"},
                    {"name": "010Cat_是喵星人啦🐱BQB", "type": "dir"},
                    {"name": "001Funny_滑稽大佬😏BQB", "type": "dir"},
                ],
            )
        if "/repos/zhaoolee/ChineseBQB/contents/010Cat_" in url:
            return httpx.Response(
                200,
                json=[
                    {
                        "name": "是喵星人啦00004-震惊猫.jpg",
                        "type": "file",
                        "size": len(jpg_bqb),
                        "sha": "abc1234567890",
                        "download_url": "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/010Cat/cat.jpg",
                    },
                    {"name": "note.txt", "type": "file", "size": 10},
                ],
            )
        if url == "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/010Cat/cat.jpg":
            return httpx.Response(200, content=jpg_bqb, headers={"Content-Type": "image/jpeg"})
        return httpx.Response(404)

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        sys_txt = body["messages"][0]["content"] if body["messages"][0]["role"] == "system" else ""
        seen_sys.append(sys_txt)
        last_u = str(body["messages"][-1]["content"])
        if "无语" in last_u:
            return httpx.Response(200, json={"choices": [{"message": {"content": "真服了你 [MEME_SEARCH:无语]"}}]})
        if "摸鱼" in last_u:
            return httpx.Response(200, json={"choices": [{"message": {"content": "我也想下班 [MEME_SEARCH:摸鱼]"}}]})
        return httpx.Response(200, json={"choices": [{"message": {"content": "收到"}}]})

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        body = json.loads(request.content.decode("utf-8"))
        if request.url.path.endswith("/files"):
            qq_files.append(body)
            return httpx.Response(200, json={"file_info": f"fi-{len(qq_files)}", "ttl": 86400})
        qq_msgs.append(body)
        return httpx.Response(200, json={"id": f"m-{len(qq_msgs)}"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "remote_memes.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(app_id="1", client_secret="sec", dry_run=False),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(remote_handler)) as r_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as l_hc,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_hc,
    ):
        rmc = RemoteMemeClient(client=r_hc)
        svc = MonitorService(
            cfg,
            llm_client=LLMClient(direct_client=l_hc),
            qq_client=QQBotClient(cfg.qq, client=q_hc),
            remote_memes=rmc,
        )
        try:
            svc.store.create_provider(name="OA", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-5.4")
            handler = CommandHandler(svc, bubble_delay=False)

            # 3. Mode B (auto-save ON, local library initially empty): [MEME_SEARCH:无语] fetches, saves #1, sends msg_type=7
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "rm1", "content": "太无语了", "author": {"user_openid": "u1"}}})
            assert "[在线表情包斗图]" in seen_sys[-1]
            assert len(qq_msgs) == 2
            assert qq_msgs[0]["content"] == "真服了你" and "[MEME" not in qq_msgs[0]["content"]
            assert qq_msgs[1]["msg_type"] == 7
            m1 = svc.store.get_meme(1)
            assert m1 is not None and m1.source_session == "remote:memecub" and "无语" in m1.tags and m1.use_count == 1
            assert "[表情包 #1:" in svc.store.get_chat_history("c2c:u1")[-1].content

            # 4. Mode B (auto-save OFF, cooldown=0): sends ephemeral image bytes without inserting a new DB row
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="hi",
                temperature=0.9,
                max_tokens=512,
                history_turns=5,
                timeout_seconds=30,
                inject_reset_context=False,
                meme_enabled=True,
                meme_cooldown_turns=0,
                meme_online_search=True,
                meme_auto_save_online=False,
            )
            qq_msgs.clear()
            await handler.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "rm2", "content": "下午摸鱼", "author": {"user_openid": "u1"}}})
            assert "[MEME_SEARCH:情绪词]" in seen_sys[-1]
            assert len(qq_msgs) == 2 and qq_msgs[1]["msg_type"] == 7
            assert svc.store.get_meme_stats()["total_count"] == 1  # Not persisted!
            assert "[在线表情包:" in svc.store.get_chat_history("c2c:u1")[-1].content

            # 5. Web API (Mode A): search, BQB browse, preview proxy + SSRF protection, batch import + dedup, API key masking
            tc = TestClient(create_web_app(svc))
            assert tc.get("/api/memes/remote/bqb/categories").status_code == 401
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200

            # HTML markers check
            html = tc.get("/").text
            assert 'data-meme-mode="memecub"' in html and 'data-meme-mode="bqb"' in html
            assert "chatMemeOnlineSearch" in html and "chatMemecubKey" in html

            # 429 cooldown for anon bucket, cleared immediately once user saves an API key
            assert tc.get("/api/memes/remote/memecub/search", params={"q": "限流词"}).status_code == 429
            cfg_res = tc.put("/api/memes/remote/config", json={"memecub_api_key": "mc_live_secret_9876"}).json()
            assert cfg_res["settings"]["has_memecub_api_key"] is True
            assert "mc_live_secret_9876" not in json.dumps(cfg_res)
            assert cfg_res["settings"]["memecub_api_key_masked"] == "mc_liv***9876"
            assert cfg_res["cooldown_seconds"] == 0

            # Search with API key succeeds & sends Bearer header
            sr = tc.get("/api/memes/remote/memecub/search", params={"q": "限流词"}).json()
            assert len(sr["items"]) == 1 and sr["has_api_key"] is True
            assert mc_auth_headers[-1] == "Bearer mc_live_secret_9876"

            # Blank key on PUT /api/chat/settings preserves saved key; clear flag wipes it
            s_keep = tc.put("/api/chat/settings", json={"enabled": True, "system_prompt": "hi"}).json()["settings"]
            assert s_keep["has_memecub_api_key"] is True
            s_clr = tc.put("/api/chat/settings", json={"enabled": True, "system_prompt": "hi", "clear_memecub_api_key": True}).json()["settings"]
            assert s_clr["has_memecub_api_key"] is False

            # ChineseBQB categories & items
            cats_res = tc.get("/api/memes/remote/bqb/categories").json()
            assert cats_res["count"] == 2
            assert cats_res["categories"][0]["code"] == "001"
            bqb_items = tc.get("/api/memes/remote/bqb/items", params={"category": "010Cat_是喵星人啦🐱BQB"}).json()
            assert bqb_items["total"] == 1
            assert bqb_items["items"][0]["tags"] == "震惊猫, 是喵星人啦"

            # Preview proxy: allows approved URL, blocks untrusted host, HTTP, and redirect to 127.0.0.1
            pv_ok = tc.get("/api/memes/remote/preview", params={"url": "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/010Cat/cat.jpg"})
            assert pv_ok.status_code == 200 and pv_ok.headers["content-type"] == "image/jpeg"
            assert tc.get("/api/memes/remote/preview", params={"url": "https://evil.invalid/x.jpg"}).status_code == 403
            assert tc.get("/api/memes/remote/preview", params={"url": "http://gpic.code-nav.cn/x.gif"}).status_code == 403
            assert tc.get("/api/memes/remote/preview", params={"url": "https://gpic.code-nav.cn/memecub/public/redir-local.gif"}).status_code == 403

            # Batch import: 1 duplicate (wuyu.gif already saved as #1) + 1 new (ChineseBQB cat.jpg -> #2)
            imp = tc.post(
                "/api/memes/remote/import",
                json={
                    "items": [
                        {"url": "https://gpic.code-nav.cn/memecub/public/wuyu.gif", "filename": "wuyu.gif", "tags": "无语, 补标", "source": "memecub"},
                        {"url": "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/010Cat/cat.jpg", "filename": "震惊猫.jpg", "tags": "震惊猫, 是喵星人啦", "source": "chinesebqb"},
                    ]
                },
            ).json()
            assert imp["created_count"] == 1 and imp["duplicate_count"] == 1 and imp["failed"] == []
            assert imp["stats"]["total_count"] == 2
            listed = tc.get("/api/memes").json()["memes"]
            src_labels = {m["id"]: m["source_label"] for m in listed}
            assert src_labels[1] == "MemeCub" and src_labels[2] == "ChineseBQB"
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_long_term_memory_phase1_and_phase2(tmp_path: Path) -> None:
    import re
    from datetime import timedelta
    from tinyrobots.llm import extract_recall_keywords, should_recall_history

    # 1. Recall cue & keyword extraction (both 3+ char trigram and 2-char Chinese words)
    assert should_recall_history("中午吃啥") is False
    assert should_recall_history("上次我跟你说过的那家重庆牛肉面叫啥来着") is True
    kws = extract_recall_keywords("上次我跟你说过的那家重庆牛肉面叫啥来着")
    assert any("牛肉面" in k for k in kws)
    assert "橘猫" in extract_recall_keywords("之前说的橘猫好点没")

    curation_calls: list[tuple[str, str, str]] = []  # (url, model, prompt)
    chat_sys: list[str] = []
    curate_step = 0

    def llm_handler(request: httpx.Request) -> httpx.Response:
        nonlocal curate_step
        body = json.loads(request.content.decode("utf-8"))
        sys_txt = body["messages"][0]["content"] if body["messages"][0]["role"] == "system" else ""
        if "记忆策展器" in sys_txt:
            curate_step += 1
            prompt_txt = str(body["messages"][-1]["content"])
            curation_calls.append((str(request.url), body["model"], prompt_txt))
            if curate_step == 1:
                payload = {
                    "add_facts": ["爱喝冰美式"],
                    "update_facts": [{"id": 1, "fact": "搬到杭州上班"}],
                    "delete_ids": [2, 999],  # 999 is foreign/nonexistent -> ignored
                    "add_episodes": [{"fact": "周五要上线有点慌", "date": "2026-12-09", "follow_up": True}],
                    "resolve_ids": [],
                }
            else:
                payload = {
                    "add_facts": [],
                    "update_facts": [],
                    "delete_ids": [],
                    "add_episodes": [],
                    "resolve_ids": [4],
                }
            return httpx.Response(200, json={"choices": [{"message": {"content": json.dumps(payload, ensure_ascii=False)}}], "usage": {"prompt_tokens": 50, "completion_tokens": 30}})
        chat_sys.append(sys_txt)
        return httpx.Response(200, json={"choices": [{"message": {"content": "收到啦"}}]})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "mem_v2.db", timezone="Asia/Shanghai"),
        behavior=BehaviorSettings(),
        qq=QQSettings(dry_run=True),
        sources=[],
        config_path=tmp_path / "config.yaml",
        web=WebSettings(admin_password="pw"),
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            p_main = svc.store.create_provider(name="Main", protocol="openai", base_url="https://main.test/v1", api_key="k1", model="gpt-5.4", set_active=True)
            p_cheap = svc.store.create_provider(name="Cheap", protocol="openai", base_url="https://cheap.test/v1", api_key="k2", model="deepseek-chat")
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是坤坤",
                temperature=0.9,
                max_tokens=512,
                history_turns=1,  # Keep window tiny (2 msgs) so older msgs rely on L3 FTS5 recall!
                timeout_seconds=30,
                inject_reset_context=False,
                memory_enabled=True,
                memory_provider_id=p_cheap.id,
                memory_model="deepseek-v3-mini",
                memory_batch_messages=4,
                memory_idle_minutes=10,
                memory_recall_enabled=True,
                memory_familiarity_enabled=True,
            )

            # Seed L1 facts for u1 (#1, #2) and a foreign session u2 (#3)
            f1 = svc.store.add_user_memory("c2c:u1", "在深圳上班", kind="fact")
            f2 = svc.store.add_user_memory("c2c:u1", "过时的误记", kind="fact")
            f_other = svc.store.add_user_memory("c2c:u2", "同事B的隐私秘密", kind="fact")
            assert f1 and f2 and f_other and f1["id"] == 1 and f2["id"] == 2

            # Seed older messages (including cross-session u2 msg that MUST NEVER leak to u1!)
            svc.store.append_chat_message("c2c:u1", "user", "今天去吃了一家重庆牛肉面超级辣")
            svc.store.append_chat_message("c2c:u1", "assistant", "听着就香")
            svc.store.append_chat_message("c2c:u1", "user", "我搬到杭州上班了，而且周五要上线有点慌")
            svc.store.append_chat_message("c2c:u1", "assistant", "祝上线顺利")
            svc.store.append_chat_message("c2c:u2", "user", "同事B也去了重庆牛肉面秘密聚会")
            # Push u1 messages further back so 重庆牛肉面 is outside history_turns=1 window
            svc.store.append_chat_message("c2c:u1", "user", "橘猫今天去打疫苗了")
            svc.store.append_chat_message("c2c:u1", "assistant", "乖不乖")

            # Due-for-curation idle check
            future = datetime.now(timezone.utc) + timedelta(minutes=15)
            assert svc.store.list_sessions_due_for_curation(min_messages=4, idle_minutes=10) == []
            assert "c2c:u1" in svc.store.list_sessions_due_for_curation(min_messages=4, idle_minutes=10, now=future)

            # Cross-session delete/update guard
            assert svc.store.delete_user_memory(f_other["id"], session_key="c2c:u1") is False

            # Run batch curation #1 -> must route to Cheap provider + model override
            res1 = await svc.chat_service.curate_session_memories("c2c:u1")
            assert res1["ok"] is True and res1["skipped"] is False
            assert res1["added_facts"] == 1 and res1["updated_facts"] == 1 and res1["deleted"] == 1 and res1["added_episodes"] == 1
            assert "cheap.test" in curation_calls[0][0] and curation_calls[0][1] == "deepseek-v3-mini"

            u1_mems = svc.store.list_user_memories("c2c:u1")
            u1_facts = {m["fact"] for m in u1_mems if m["kind"] == "fact"}
            assert "搬到杭州上班" in u1_facts and "在深圳上班" not in u1_facts and "过时的误记" not in u1_facts and "爱喝冰美式" in u1_facts
            assert svc.store.list_user_memories("c2c:u2")[0]["fact"] == "同事B的隐私秘密"
            ep_row = next(m for m in u1_mems if m["kind"] == "episode")
            assert ep_row["follow_up"] is True and ep_row["event_date"] == "2026-12-09"

            # Add an archived old episode for L3 recall
            old_ep = svc.store.add_user_memory("c2c:u1", "去重庆旅游吃了老火锅", kind="episode", event_date="2025-01-10")
            assert old_ep is not None
            assert svc.store.archive_stale_episodes("c2c:u1") >= 1

            # Chat turn with recall cue -> verifies Prompt Cache order (static -> L1 -> L2 -> L3 -> minute timestamp at tail)
            # AND verifies FTS5 trigram recall + zero cross-session leak!
            await svc.chat_service.reply("c2c:u1", "上次说的重庆牛肉面和橘猫你还记得吗")
            sys_prompt = chat_sys[-1]
            assert sys_prompt.index("[真人 QQ 聊天风格]") < sys_prompt.index("[相处阶段]")
            assert sys_prompt.index("[相处阶段]") < sys_prompt.index("[核心熟人画像")
            assert sys_prompt.index("[核心熟人画像") < sys_prompt.index("[近期发生的事")
            assert sys_prompt.index("[近期发生的事") < sys_prompt.index("[按需检索到的过往聊天片段")
            assert sys_prompt.index("[按需检索到的过往聊天片段") < sys_prompt.index("[当前时间：")
            assert "重庆牛肉面超级辣" in sys_prompt
            assert "同事B" not in sys_prompt
            # Tail timestamp is minute-precision (HH:MM, not HH:MM:SS)
            tail_ts = sys_prompt.splitlines()[-1]
            assert re.search(r"\[当前时间：\d{4}-\d{2}-\d{2} \d{2}:\d{2} 周[一二三四五六日]", tail_ts)
            assert not re.search(r"\d{2}:\d{2}:\d{2}", tail_ts)

            # Familiarity survives /clear and deleting referenced provider clears memory_provider_id
            for d in range(1, 11):
                svc.store.record_session_turn("c2c:u1", f"2026-11-{d:02d}")
            svc.store.clear_chat_history("c2c:u1")
            fam_after = svc.store.get_session_familiarity("c2c:u1")
            assert fam_after["level"] == "close" and fam_after["label"] == "老铁"

            # Group chat curation uses shared-only privacy instruction
            svc.store.append_chat_message("group:g1", "user", "周五一起聚餐")
            await svc.chat_service.curate_session_memories("group:g1")
            assert "群聊" in curation_calls[-1][2] and "严禁" in curation_calls[-1][2]

            # Web API checks (list + familiarity, create episode, patch follow_up/fact/archive, export MD)
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            html = tc.get("/").text
            assert "historyCurateBtn" in html and "chatMemoryProvider" in html and "chatMemoryRecall" in html

            gm = tc.get("/api/chat/memories", params={"session_key": "c2c:u1", "include_archived": 1}).json()
            assert gm["familiarity"]["label"] == "老铁"
            assert any(m["archived"] for m in gm["memories"])

            ce = tc.post("/api/chat/memories", json={"session_key": "c2c:u1", "fact": "买了新键盘", "kind": "episode", "follow_up": True}).json()
            assert ce["ok"] is True and ce["memory"]["kind"] == "episode" and ce["memory"]["follow_up"] is True
            pm = tc.patch(f"/api/chat/memories/{ce['memory']['id']}", json={"fact": "买了机械键盘", "follow_up": False}).json()
            assert pm["memory"]["fact"] == "买了机械键盘" and pm["memory"]["follow_up"] is False

            md = tc.get("/api/chat/memories/export", params={"session_key": "c2c:u1"}).json()["markdown"]
            assert "## 核心画像（L1）" in md and "搬到杭州上班" in md and "## 近期日记（L2）" in md

            # Deleting dedicated memory provider automatically resets memory_provider_id to None
            assert svc.store.delete_provider(p_cheap.id) is True
            assert svc.store.get_chat_settings().memory_provider_id is None
            assert p_main.id > 0
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_rolling_compaction_and_persona_note(tmp_path: Path) -> None:
    import asyncio
    from tinyrobots.llm import _trim_old_history_message

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "compact.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18099, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )

    chat_payloads: list[dict] = []
    compact_prompts: list[str] = []
    curate_prompts: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        msgs = body.get("messages") or []
        sys_txt = str(msgs[0]["content"]) if msgs and msgs[0].get("role") == "system" else ""
        user_txt = str(msgs[-1]["content"]) if msgs else ""
        if "脑内前情小本本" in user_txt:
            compact_prompts.append(user_txt)
            return httpx.Response(
                200,
                json={
                    "model": "gpt-mini",
                    "choices": [{"message": {"role": "assistant", "content": "刚才跟TA吐槽了一通周一早会，我还嘴硬吹牛说今晚十一点前必睡，TA笑我不信，赌了杯冰奶茶。"}}],
                    "usage": {"prompt_tokens": 80, "completion_tokens": 35, "total_tokens": 115},
                },
            )
        if "熟人记忆策展器" in sys_txt:
            curate_prompts.append(user_txt)
            return httpx.Response(
                200,
                json={
                    "model": "gpt-mini",
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": json.dumps({
                                "add_facts": [],
                                "update_facts": [],
                                "delete_ids": [],
                                "add_episodes": [],
                                "resolve_ids": [],
                                "persona_note": "这家伙嘴上爱怼我其实挺熟络，平时爱跟我打赌冰奶茶，直接顺杆互怼接梗就行。",
                            }, ensure_ascii=False),
                        }
                    }],
                    "usage": {"prompt_tokens": 90, "completion_tokens": 40, "total_tokens": 130},
                },
            )
        chat_payloads.append(body)
        return httpx.Response(
            200,
            json={
                "model": "gpt-main",
                "choices": [{"message": {"role": "assistant", "content": "那杯冰奶茶我赢定了好吧"}}],
                "usage": {"prompt_tokens": 120, "completion_tokens": 12, "total_tokens": 132},
            },
        )

    transport = httpx.MockTransport(handler)
    async with httpx.AsyncClient(transport=transport) as client:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=client))
        try:
            p_main = svc.store.create_provider(
                name="Main", protocol="openai", base_url="https://main.test/v1", api_key="k1", model="gpt-main", set_active=True
            )
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是熟人坤坤。",
                temperature=0.9,
                max_tokens=512,
                history_turns=3,  # Active window = 6 messages
                timeout_seconds=30,
                inject_reset_context=False,
                memory_enabled=True,
            )

            # 1. Pre-existing session familiarity survives /clear even when memory_cursor started at 0 turns
            for i in range(16):
                svc.store.append_chat_message("c2c:legacy", "user", f"老消息{i}")
            svc.store.advance_memory_cursor("c2c:legacy", 16)
            svc.store.clear_chat_history("c2c:legacy")
            assert svc.store.get_session_familiarity("c2c:legacy")["total_user_turns"] == 16
            assert svc.store.get_session_familiarity("c2c:legacy")["label"] == "混熟了"

            # 2. Seed 14 messages in c2c:buddy (window=6 -> 8 overflow messages!)
            svc.store.add_user_memory("c2c:buddy", "爱喝三分糖冰奶茶", kind="fact")
            svc.store.add_user_memory("c2c:buddy", "周五上线", kind="episode", event_date="2026-12-11", follow_up=True)
            long_old = "A" * 1200 + "TAIL_MARKER"
            for i in range(4):
                svc.store.append_chat_message("c2c:buddy", "user", f"早会吐槽第{i}轮")
                svc.store.append_chat_message("c2c:buddy", "assistant", f"我十一点前必睡第{i}轮")
            # Now add 6 messages that sit inside the active window (first 2 are older than last 2 turns -> trimmed!)
            svc.store.append_chat_message("c2c:buddy", "user", long_old)
            svc.store.append_chat_message("c2c:buddy", "assistant", "收到长日志")
            svc.store.append_chat_message("c2c:buddy", "user", "B" * 1100 + "RECENT_KEEP")
            svc.store.append_chat_message("c2c:buddy", "assistant", "嗯嗯")
            svc.store.append_chat_message("c2c:buddy", "user", "还赌不赌")
            svc.store.append_chat_message("c2c:buddy", "assistant", "赌")

            assert svc.store.count_overflow_messages("c2c:buddy", window_messages=6) == 8
            # Mark all curated first to test refresh_persona_if_empty fallback on manual curate!
            max_id = svc.store.get_chat_history("c2c:buddy", limit_messages=1)[0].id
            svc.store.advance_memory_cursor("c2c:buddy", max_id)
            cur_res = await svc.chat_service.curate_session_memories("c2c:buddy", refresh_persona_if_empty=True)
            assert cur_res["ok"] is True and cur_res["skipped"] is False and cur_res["persona_updated"] is True
            assert "冰奶茶" in svc.store.get_session_notes("c2c:buddy")["persona_note"]

            # 3. Manual compact_session_summary -> verifies first-person anti-robotic prompt & cursor advance
            cmp_res = await svc.chat_service.compact_session_summary("c2c:buddy", min_messages=1)
            assert cmp_res["ok"] is True and cmp_res["skipped"] is False and cmp_res["processed_messages"] == 8
            assert "第一人称" in compact_prompts[-1] and "绝对禁用" in compact_prompts[-1]
            assert svc.store.count_overflow_messages("c2c:buddy", window_messages=6) == 0

            # 4. reply() injects persona_note & rolling_summary in Prompt-Cache-safe order + trims only older long msg
            await svc.chat_service.reply("c2c:buddy", "今晚看你睡不睡")
            sent_msgs = chat_payloads[-1]["messages"]
            sys_p = sent_msgs[0]["content"]
            assert sys_p.index("[真人 QQ 聊天风格]") < sys_p.index("[相处阶段]")
            assert sys_p.index("[相处阶段]") < sys_p.index("[你对这段关系的私房印象")
            assert sys_p.index("[你对这段关系的私房印象") < sys_p.index("[核心熟人画像")
            assert sys_p.index("[核心熟人画像") < sys_p.index("[近期发生的事")
            assert sys_p.index("[近期发生的事") < sys_p.index("[刚才聊到哪了")
            assert sys_p.index("[刚才聊到哪了") < sys_p.index("[当前时间：")
            assert "较早长消息已省略" in sent_msgs[1]["content"] and "TAIL_MARKER" in sent_msgs[1]["content"]
            assert "RECENT_KEEP" in sent_msgs[3]["content"] and "较早长消息已省略" not in sent_msgs[3]["content"]
            assert _trim_old_history_message("短消息") == "短消息"

            # 5. Auto background compaction triggers on reply() when overflow hits >= 8
            for i in range(3):
                svc.store.append_chat_message("c2c:buddy", "user", f"继续聊{i}")
                svc.store.append_chat_message("c2c:buddy", "assistant", f"继续接{i}")
            prev_cmp_cnt = len(compact_prompts)
            await svc.chat_service.reply("c2c:buddy", "再来一句触发自动压缩")
            if svc.chat_service._bg_tasks:
                await asyncio.gather(*list(svc.chat_service._bg_tasks), return_exceptions=True)
            assert len(compact_prompts) == prev_cmp_cnt + 1

            # 6. Web API checks + Markdown export
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            html = tc.get("/").text
            assert "historyCompactBtn" in html and "historyMemoryNotes" in html
            gm = tc.get("/api/chat/memories", params={"session_key": "c2c:buddy"}).json()
            assert "冰奶茶" in gm["familiarity"]["persona_note"]
            assert "十一点前必睡" in gm["familiarity"]["rolling_summary"]
            assert gm["familiarity"]["overflow_count"] == 0
            md = tc.get("/api/chat/memories/export", params={"session_key": "c2c:buddy"}).json()["markdown"]
            assert "## 相处印象与人格笔记" in md and "## 当前对话前情摘要" in md

            up = tc.put(
                "/api/chat/memories/notes",
                json={"session_key": "c2c:buddy", "persona_note": "手写私房印象", "rolling_summary": "手写前情"},
            ).json()
            assert up["ok"] is True and up["notes"]["persona_note"] == "手写私房印象"

            # 7. /clear clears rolling_summary & cursor, but KEEPS persona_note!
            svc.store.clear_chat_history("c2c:buddy")
            after_clear = svc.store.get_session_notes("c2c:buddy")
            assert after_clear["rolling_summary"] == "" and after_clear["summary_through_id"] == 0
            assert after_clear["persona_note"] == "手写私房印象"
            assert p_main.id > 0
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_debounce_qq_faces_daily_state_and_limits(tmp_path: Path) -> None:
    import asyncio
    import base64
    from tinyrobots.qq.commands import _decode_qq_faces, parse_incoming_message

    ext_ok = base64.b64encode(json.dumps({"text": "/偷笑"}, ensure_ascii=False).encode("utf-8")).decode("ascii")
    assert _decode_qq_faces(f'哈哈<faceType=1,faceId="20",ext="{ext_ok}">笑死') == "哈哈[表情:偷笑]笑死"
    assert _decode_qq_faces('<faceType=1,faceId="99",ext="not_b64!!!">') == "[QQ表情]"
    parsed_face = parse_incoming_message({
        "op": 0, "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {"id": "gf1", "group_openid": "g1", "content": f'<@!bot> <faceType=1,faceId="20",ext="{ext_ok}">'},
    })
    assert parsed_face is not None and parsed_face.text == "[表情:偷笑]"

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "yangyu.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18098, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )

    llm_calls: list[dict] = []
    sent_qq: list[tuple[str, str | None]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        sys_txt = str((body.get("messages") or [{}])[0].get("content") or "")
        if "熟人记忆策展器" not in sys_txt:
            llm_calls.append(body)
        return httpx.Response(
            200,
            json={
                "model": "gpt-main",
                "choices": [{"message": {"role": "assistant", "content": "哈哈收到啦"}}],
                "usage": {"prompt_tokens": 60, "completion_tokens": 15, "total_tokens": 75},
            },
        )

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            async def fake_send_text(target, text, *, msg_id=None, **_kw):
                sent_qq.append((text, msg_id))

            svc.qq_client.send_text = fake_send_text  # type: ignore[method-assign]
            svc.store.create_provider(
                name="Main", protocol="openai", base_url="https://main.test/v1", api_key="k1", model="gpt-main", set_active=True
            )
            svc.store.save_chat_settings(
                enabled=True,
                system_prompt="你是熟人坤坤。",
                temperature=0.9,
                max_tokens=512,
                history_turns=6,
                timeout_seconds=30,
                inject_reset_context=False,
                human_mode=True,
                debounce_seconds=0.2,
                daily_state_enabled=True,
                daily_user_limit=2,
                daily_token_limit=0,
            )

            cmd_h = CommandHandler(svc, bubble_delay=False, debounce_enabled=True)

            # 1. Bare empty ping uses natural reply in human_mode
            bare = await cmd_h.handle_command(PushTarget("c2c", "u_bare"), "   ")
            assert "找我啥事" in bare

            # 2. Rapid 3-message burst coalesces into 1 LLM call replying to m3
            async def _delayed(delay: float, mid: str, txt: str):
                await asyncio.sleep(delay)
                return await cmd_h.handle_dispatch({
                    "op": 0, "t": "C2C_MESSAGE_CREATE",
                    "d": {"id": mid, "content": txt, "author": {"user_openid": "u1"}},
                })

            results = await asyncio.gather(
                _delayed(0.0, "m1", "卧槽"),
                _delayed(0.05, "m2", "刚看到"),
                _delayed(0.10, "m3", "老板又画饼了"),
            )
            assert sum(1 for r in results if r is not None) == 1
            assert len(llm_calls) == 1
            assert llm_calls[0]["messages"][-1]["content"] == "卧槽\n刚看到\n老板又画饼了"
            assert sent_qq[-1][1] == "m3"

            # Verify daily state consistency + Prompt Cache order + circadian above tail timestamp
            sys_p = llm_calls[0]["messages"][0]["content"]
            assert sys_p.index("[真人 QQ 聊天风格]") < sys_p.index("[今日小状态")
            assert sys_p.index("[今日小状态") < sys_p.index("[相处阶段]")
            assert sys_p.index("[此刻作息：") < sys_p.index("[当前时间：")
            assert sys_p.splitlines()[-1].startswith("[当前时间：")

            # 3. /clear cancels pending buffered message immediately
            t_stale = asyncio.create_task(_delayed(0.0, "m_stale", "不该发出去的半句话"))
            await asyncio.sleep(0.04)
            clr_res = await cmd_h.handle_dispatch({
                "op": 0, "t": "C2C_MESSAGE_CREATE",
                "d": {"id": "m_clr", "content": "/clear", "author": {"user_openid": "u1"}},
            })
            assert clr_res and "已清空" in clr_res
            assert await t_stale is None
            assert len(llm_calls) == 1

            # 4. Per-session daily_user_limit=2 triggers friendly reply on 3rd turn while /latest still works
            svc.store.append_chat_message("c2c:u_lim", "user", "第1句")
            svc.store.append_chat_message("c2c:u_lim", "user", "第2句")
            lim_rep = await cmd_h.handle_command(PushTarget("c2c", "u_lim"), "第3句")
            assert "磨秃" in lim_rep
            latest_rep = await cmd_h.handle_command(PushTarget("c2c", "u_lim"), "/latest")
            assert "磨秃" not in latest_rep

            # 5. Global daily_token_limit fuse blocks chat & idle curation (75 tokens already logged above!)
            svc.store.save_chat_settings(
                enabled=True, system_prompt="你是熟人坤坤。", temperature=0.9, max_tokens=512,
                history_turns=6, timeout_seconds=30, inject_reset_context=False,
                debounce_seconds=0.0, daily_state_enabled=True, daily_user_limit=80, daily_token_limit=50,
            )
            tok_rep = await cmd_h.handle_command(PushTarget("c2c", "u_other"), "你好呀")
            assert "电量耗光" in tok_rep
            assert svc.chat_service.schedule_idle_curation(check_interval_seconds=0.0) == 0

            # 6. Web API daily-state reroll / custom edit & settings persistence
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            html = tc.get("/").text
            assert "chatDebounceSeconds" in html and "dailyStateRerollBtn" in html and "chatDailyTokenLimit" in html
            gs = tc.get("/api/chat/settings").json()
            assert gs["today_usage"]["tokens"] >= 75
            d1 = gs["daily_state"]["text"]
            d2 = tc.post("/api/chat/daily-state", json={"reroll": True}).json()["daily_state"]["text"]
            assert d2 and d2 != d1
            d3 = tc.post("/api/chat/daily-state", json={"text": "今天特别想喝生椰拿铁"}).json()["daily_state"]
            assert d3["text"] == "今天特别想喝生椰拿铁" and d3["custom"] is True
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_affinity_curve_damping_and_guardrails(tmp_path: Path) -> None:
    import asyncio
    from tinyrobots.store import affinity_tier

    assert affinity_tier(-10) == ("cold", "记仇冷脸")
    assert affinity_tier(0) == ("guarded", "慢热有点拽")
    assert affinity_tier(20) == ("guarded", "慢热有点拽")
    assert affinity_tier(40) == ("warming", "顺眼缓和")
    assert affinity_tier(65) == ("warm", "嘴硬心软")
    assert affinity_tier(90) == ("close", "偏心护短")

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "aff.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18097, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )

    queued_curations: list[dict] = [
        {"persona_note": "跟TA聊得来，平时互怼挺开心。", "affinity_delta": 99},   # normal clamp -> +8
        {"affinity_delta": -99},                                                   # normal clamp -> -12
        {"affinity_delta": True},                                                  # bool ignored -> 0
        {"persona_note": "老熟人了，说话很客气暖心。", "affinity_delta": 35},      # legacy backfill -> +35
        {"persona_note": "", "affinity_delta": 0},                                 # trivial idle backfill (no retry loop)
    ]
    seen_sys: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        sys_txt = str((body.get("messages") or [{}])[0].get("content") or "")
        if "熟人记忆策展器" in sys_txt:
            payload = {
                "add_facts": [], "update_facts": [], "delete_ids": [],
                "add_episodes": [], "resolve_ids": [],
                **(queued_curations.pop(0) if queued_curations else {}),
            }
            return httpx.Response(200, json={"model": "m", "choices": [{"message": {"role": "assistant", "content": json.dumps(payload, ensure_ascii=False)}}]})
        seen_sys.append(sys_txt)
        return httpx.Response(200, json={"model": "m", "choices": [{"message": {"role": "assistant", "content": "行吧"}}]})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            svc.store.create_provider(name="Main", protocol="openai", base_url="https://m.test/v1", api_key="k", model="m", set_active=True)
            svc.store.save_chat_settings(
                enabled=True, system_prompt="你是熟人坤坤。", temperature=0.9, max_tokens=256,
                history_turns=4, timeout_seconds=30, inject_reset_context=False, human_mode=True, memory_enabled=True,
            )

            # Default starts at 20 (慢热有点拽); 0 does NOT fall back to 20
            assert svc.store.get_session_notes("c2c:newbie")["affinity"] == 20
            svc.store.update_session_notes("c2c:zero", affinity=0)
            assert svc.store.get_session_notes("c2c:zero")["affinity"] == 0
            assert svc.store.get_session_familiarity("c2c:zero")["affinity"] == 0

            # Prompt injects guarded attitude & guardrail for new user
            await svc.chat_service.reply("c2c:newbie", "嗨")
            assert "[对TA的当下态度：慢热有点拽（好感 20/100）]" in seen_sys[-1]
            assert "严禁人身攻击" in seen_sys[-1] and "准确靠谱" in seen_sys[-1]

            # Damped normal curation (+99 -> +8 => 28, then -99 -> -12 => 16, then bool True -> 0 => 16)
            r1 = await svc.chat_service.curate_session_memories("c2c:newbie")
            assert r1["affinity_delta"] == 8 and r1["affinity"] == 28
            svc.store.append_chat_message("c2c:newbie", "user", "你真烦")
            r2 = await svc.chat_service.curate_session_memories("c2c:newbie")
            assert r2["affinity_delta"] == -12 and r2["affinity"] == 16
            svc.store.append_chat_message("c2c:newbie", "user", "嗯")
            r3 = await svc.chat_service.curate_session_memories("c2c:newbie")
            assert r3["affinity_delta"] == 0 and r3["affinity"] == 16

            # Legacy backfill allows initial calibration up to +40 (20 + 35 = 55 -> 嘴硬心软)
            for i in range(4):
                svc.store.append_chat_message("c2c:old_friend", "user", f"聊得很开心{i}")
            max_id = svc.store.get_chat_history("c2c:old_friend", limit_messages=1)[0].id
            svc.store.advance_memory_cursor("c2c:old_friend", max_id)
            r4 = await svc.chat_service.curate_session_memories("c2c:old_friend", refresh_persona_if_empty=True)
            assert r4["affinity_delta"] == 35 and r4["affinity"] == 55
            # Independent across sessions and survives /clear
            assert svc.store.get_session_notes("c2c:newbie")["affinity"] == 16
            svc.store.clear_chat_history("c2c:old_friend")
            assert svc.store.get_session_notes("c2c:old_friend")["affinity"] == 55

            # Idle missing-persona backfill attempts trivial session only once (no 60s retry loop)
            for i in range(4):
                svc.store.append_chat_message("c2c:triv", "user", f"在吗{i}")
            assert svc.chat_service.schedule_idle_curation(check_interval_seconds=0.0) == 1
            await asyncio.gather(*list(svc.chat_service._bg_tasks), return_exceptions=True)
            assert svc.chat_service.schedule_idle_curation(check_interval_seconds=0.0) == 0

            # Web API manual edit, range guard, markdown export & UI badge
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            assert "historyAffinityBadge" in tc.get("/").text
            assert tc.put("/api/chat/memories/notes", json={"session_key": "c2c:old_friend", "affinity": 150}).status_code == 422
            up = tc.put("/api/chat/memories/notes", json={"session_key": "c2c:old_friend", "affinity": 85}).json()
            assert up["notes"]["affinity"] == 85 and up["notes"]["affinity_label"] == "偏心护短"
            md = tc.get("/api/chat/memories/export", params={"session_key": "c2c:old_friend"}).json()["markdown"]
            assert "好感度：85（偏心护短）" in md
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_image_generation_editing_and_chat_trigger(tmp_path: Path) -> None:
    import base64
    from tinyrobots.llm import extract_draw_directive

    c1, p1, e1 = extract_draw_directive("画好啦 [DRAW:戴墨镜的橘猫]", allow_draw=True)
    assert c1 == "画好啦" and p1 == "戴墨镜的橘猫" and e1 is False
    c2, p2, e2 = extract_draw_directive("改好啦 [DRAW_EDIT:把墨镜换成草帽]", allow_draw=True)
    assert c2 == "改好啦" and p2 == "把墨镜换成草帽" and e2 is True
    c3, p3, e3 = extract_draw_directive("不给画 [DRAW:秘密]", allow_draw=False)
    assert c3 == "不给画" and p3 == "" and e3 is False

    fake_jpg = b"\xff\xd8\xff\xe0" + b"\x00" * 64 + b"\xff\xd9"
    fake_jpg_b64 = base64.b64encode(fake_jpg).decode("ascii")
    gen_calls: list[dict] = []
    edit_calls: list[bytes] = []
    sent_imgs: list[tuple[bytes, str]] = []
    chat_replies = [
        "行吧给你整一张 [DRAW:工位上摸鱼的柴犬]",
        "加好了拿去 [DRAW_EDIT:在柴犬旁边加一杯冰奶茶]",
    ]

    def handler(request: httpx.Request) -> httpx.Response:
        path = request.url.path
        if path.endswith("/images/generations"):
            gen_calls.append(json.loads(request.content.decode("utf-8")))
            return httpx.Response(200, json={"data": [{"b64_json": fake_jpg_b64}], "usage": {"input_tokens": 12, "output_tokens": 100, "total_tokens": 112}})
        if path.endswith("/images/edits"):
            edit_calls.append(request.content)
            return httpx.Response(200, json={"data": [{"b64_json": fake_jpg_b64}], "usage": {"input_tokens": 20, "output_tokens": 100, "total_tokens": 120}})
        txt = chat_replies.pop(0) if chat_replies else "嗯"
        return httpx.Response(200, json={"model": "gpt-main", "choices": [{"message": {"role": "assistant", "content": txt}}]})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "draw.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18096, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            async def fake_send_text(_t, _txt, **_kw):
                return None

            async def fake_send_image(_t, data, *, cache_key="", **_kw):
                sent_imgs.append((data, cache_key))

            svc.qq_client.send_text = fake_send_text  # type: ignore[method-assign]
            svc.qq_client.send_image = fake_send_image  # type: ignore[method-assign]
            svc.store.create_provider(name="OpenAI", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-main", set_active=True)
            svc.store.save_chat_settings(
                enabled=True, system_prompt="你是坤坤", temperature=0.9, max_tokens=256,
                history_turns=6, timeout_seconds=30, inject_reset_context=False,
                image_gen_enabled=True, image_model="gpt-image-2.6-flare", daily_image_limit=4,
            )
            cmd_h = CommandHandler(svc, bubble_delay=False)

            # /edit with no prior image gives helpful prompt
            no_img = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/edit 换背景")
            assert "带着原图" in no_img

            # 1. Explicit /draw -> /images/generations (jpeg, ephemeral cache_key="")
            r_draw = await cmd_h.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "d1", "content": "/draw 戴墨镜的橘猫", "author": {"user_openid": "u1"}}})
            assert r_draw and "画好" in r_draw
            assert gen_calls[-1]["model"] == "gpt-image-2.6-flare" and gen_calls[-1]["output_format"] == "jpeg"
            assert sent_imgs[-1] == (fake_jpg, "")

            # 2. Iterative /edit without re-attaching -> edits just-generated cached image via image[]
            r_edit = await cmd_h.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "d2", "content": "/edit 把墨镜换成草帽", "author": {"user_openid": "u1"}}})
            assert r_edit and "改好" in r_edit
            assert len(edit_calls) == 1 and b'name="image[]"' in edit_calls[0]

            # 3. /save right after /edit stores the generated image in local meme library
            r_save = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/save 草帽橘猫")
            assert "已收进" in r_save and len(svc.store.list_memes()) == 1

            # 4. Natural chat [DRAW:...] and follow-up [DRAW_EDIT:...]
            r_nat1 = await cmd_h.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "d3", "content": "帮我画只摸鱼的柴犬", "author": {"user_openid": "u1"}}})
            assert r_nat1 == "行吧给你整一张" and len(gen_calls) == 2 and len(sent_imgs) == 3
            r_nat2 = await cmd_h.handle_dispatch({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {"id": "d4", "content": "给它加个冰奶茶", "author": {"user_openid": "u1"}}})
            assert r_nat2 == "加好了拿去" and len(edit_calls) == 2 and len(sent_imgs) == 4

            # 5. Daily image limit (4 reached) blocks 5th draw cleanly
            assert svc.store.count_session_today_images("c2c:u1") == 4
            r_lim = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/draw 再画一张")
            assert "手都画酸" in r_lim

            # 6. UI markers
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            html = tc.get("/").text
            assert "chatImageGenEnabled" in html and "chatImageModel" in html and "chatDailyImageLimit" in html
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_stepped_meme_nudge_and_local_emotion_fallback(tmp_path: Path) -> None:
    from tinyrobots.llm import _pick_emotion_fallback_meme

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "meme_nudge.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18095, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    seen_sys: list[str] = []
    replies = ["普通一句", "还是普通", "继续普通", "真无语了我服了"]

    def handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_sys.append(str(body["messages"][0]["content"]))
        return httpx.Response(200, json={"model": "gpt-4o", "choices": [{"message": {"role": "assistant", "content": replies.pop(0)}}]})

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            svc.store.create_provider(name="OpenAI", protocol="openai", base_url="https://oa.test/v1", api_key="k", model="gpt-4o", set_active=True)
            svc.store.save_chat_settings(
                enabled=True, system_prompt="你是坤坤", temperature=0.9, max_tokens=256,
                history_turns=6, timeout_seconds=30, inject_reset_context=False,
                human_mode=True, meme_enabled=True, meme_cooldown_turns=1, meme_online_search=False,
            )
            m_item, _ = svc.store.add_meme(
                raw_bytes=b"\xff\xd8\xff\xe0" + b"\x00" * 32, mime_type="image/jpeg",
                filename="wuyu.jpg", tags="无语, 翻白眼", enabled=True, source_session="web:admin",
            )
            # Technical replies never trigger fallback
            assert _pick_emotion_fallback_meme("真无语，这行 SQL 报错了", "帮看下", [m_item]) is None
            # Unmatched emotion returns None (never picks random unrelated sticker)
            assert _pick_emotion_fallback_meme("今天天气挺好的", "嗯", [m_item]) is None

            # Turns 1..3 stay text-only; turn 3 (turns_since=3 >= cd+2) upgrades prompt to strong nudge
            r1 = await svc.chat_service.reply("c2c:u1", "在吗")
            assert r1.meme_id is None and f"[MEME:{m_item.id}]" in seen_sys[-1] and "不要每轮都发" not in seen_sys[-1]
            r2 = await svc.chat_service.reply("c2c:u1", "唠两句")
            assert r2.meme_id is None
            r3 = await svc.chat_service.reply("c2c:u1", "然后呢")
            assert r3.meme_id is None and "已经连续好几轮纯文字了" in seen_sys[-1]
            # Turn 4 (turns_since=4 >= cd+3) matches local "无语" meme with zero extra LLM call and resets counter
            r4 = await svc.chat_service.reply("c2c:u1", "他又甩锅")
            assert r4.meme_id == m_item.id and svc.chat_service._turns_since_meme["c2c:u1"] == 0
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_weather_reminder_commands_scheduler_and_web(tmp_path: Path) -> None:
    from tinyrobots.weather import normalize_notify_time, normalize_weather_mode

    assert normalize_notify_time("7:30") == "07:30"
    assert normalize_notify_time("8点半") == "08:30"
    assert normalize_notify_time("25:00") is None
    assert normalize_weather_mode("每天") == "daily"
    assert normalize_weather_mode("仅雨雪") == "rain_snow"

    weather_state = {"code": 0, "prob": 10, "mm": 0.0}  # Start clear, later flip to rainy

    def fetch_handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if "geocoding-api.open-meteo.com" in url:
            q = request.url.params.get("name", "")
            if "不存在" in q:
                return httpx.Response(200, json={})
            return httpx.Response(
                200,
                json={
                    "results": [
                        {"name": "深圳", "admin1": "广东", "country_code": "CN", "latitude": 22.546, "longitude": 114.068},
                    ]
                },
            )
        if "api.open-meteo.com" in url:
            return httpx.Response(
                200,
                json={
                    "current": {"temperature_2m": 20.5, "apparent_temperature": 19.8, "relative_humidity_2m": 72, "weather_code": weather_state["code"], "wind_speed_10m": 12.0},
                    "daily": {
                        "time": ["2026-12-10", "2026-12-11"],
                        "weather_code": [weather_state["code"], 61],
                        "temperature_2m_max": [24.0, 18.0],
                        "temperature_2m_min": [13.0, 12.0],
                        "precipitation_probability_max": [weather_state["prob"], 80],
                        "precipitation_sum": [weather_state["mm"], 8.5],
                        "wind_speed_10m_max": [15.0, 20.0],
                    },
                },
            )
        return httpx.Response(404)

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "weather.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18094, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    pushed: list[tuple[str, str]] = []
    async with httpx.AsyncClient(transport=httpx.MockTransport(fetch_handler)) as fc:
        svc = MonitorService(cfg, fetch_client=fc)
        try:
            async def fake_send_text(target, text, **_kw):
                pushed.append((f"{target.target_type}:{target.target_id}", text))

            svc.qq_client.send_text = fake_send_text  # type: ignore[method-assign]
            cmd_h = CommandHandler(svc, bubble_delay=False)

            # 1. /weather+深圳 activates rain_snow default & shows live weather
            r1 = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/weather+深圳")
            assert "广东·深圳" in r1 and "仅雨雪提醒" in r1 and "07:30" in r1
            sub = svc.store.get_weather_subscription("c2c:u1")
            assert sub is not None and sub.mode == "rain_snow" and sub.enabled is True

            # Reset checked_date to simulate fresh next morning 08:00 Beijing time (00:00 UTC)
            morning_utc = datetime(2026, 12, 10, 0, 0, tzinfo=timezone.utc)
            svc.store.mark_weather_checked("c2c:u1", checked_date="")
            # Clear day in rain_snow mode -> skipped, no QQ push, marked checked
            st1 = await svc.check_weather_reminders(now=morning_utc, force=True)
            assert st1["checked"] == 1 and st1["skipped"] == 1 and st1["sent"] == 0 and len(pushed) == 0

            # Flip to rainy day and re-check -> pushes umbrella alert!
            weather_state.update({"code": 63, "prob": 85, "mm": 12.4})
            svc.store.mark_weather_checked("c2c:u1", checked_date="")
            st2 = await svc.check_weather_reminders(now=morning_utc, force=True)
            assert st2["sent"] == 1 and len(pushed) == 1 and "带伞" in pushed[-1][1]

            # Switch to daily mode + 08:30 via QQ command -> clear day ALSO pushes!
            r_mode = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/weather 每天 08:30")
            assert "每天提醒" in r_mode and "08:30" in r_mode
            weather_state.update({"code": 0, "prob": 5, "mm": 0.0})
            svc.store.mark_weather_checked("c2c:u1", checked_date="")
            st3 = await svc.check_weather_reminders(now=datetime(2026, 12, 10, 0, 45, tzinfo=timezone.utc), force=True)
            assert st3["sent"] == 1 and len(pushed) == 2

            # Close via QQ command
            r_off = await cmd_h.handle_command(PushTarget("c2c", "u1"), "/weather 关闭")
            assert "已关闭" in r_off
            assert svc.store.get_weather_subscription("c2c:u1").enabled is False  # type: ignore[union-attr]

            # Web API checks (overview, PUT mode/time/enabled, test push, DELETE)
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            assert "weatherSubsBody" in tc.get("/").text
            ov = tc.get("/api/monitor/overview").json()
            assert len(ov["weather_subscriptions"]) == 1
            up = tc.put("/api/weather/subscriptions", json={"session_key": "c2c:u1", "mode": "rain_snow", "notify_time": "07:45", "enabled": True}).json()
            assert up["subscription"]["mode"] == "rain_snow" and up["subscription"]["notify_time"] == "07:45" and up["subscription"]["enabled"] is True
            tp = tc.post("/api/weather/subscriptions/test", json={"session_key": "c2c:u1", "send": True}).json()
            assert tp["ok"] is True and len(pushed) == 3
            assert tc.delete("/api/weather/subscriptions", params={"session_key": "c2c:u1"}).status_code == 200
            assert svc.store.get_weather_subscription("c2c:u1") is None
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_weather_district_nominatim_geocoding() -> None:
    from tinyrobots.weather import geocode_location

    def handler(request: httpx.Request) -> httpx.Response:
        if "nominatim.openstreetmap.org" in str(request.url):
            q = request.url.params.get("q", "")
            cc = request.url.params.get("countrycodes", "")
            if q == "深圳南山":
                return httpx.Response(
                    200,
                    json=[
                        {"name": "南山隧道", "class": "highway", "addresstype": "road", "lat": "22.520", "lon": "113.910", "address": {"city": "深圳市", "city_district": "南山区", "country_code": "cn"}},
                        {"name": "南山区", "class": "boundary", "addresstype": "city_district", "lat": "22.533", "lon": "113.930", "address": {"province": "广东省", "city": "深圳市", "city_district": "南山区", "country_code": "cn"}},
                    ],
                )
            if q == "东京":
                if cc == "cn":
                    return httpx.Response(200, json=[])
                return httpx.Response(
                    200,
                    json=[{"name": "东京都", "class": "boundary", "addresstype": "city", "lat": "35.689", "lon": "139.692", "address": {"city": "东京都", "country_code": "jp"}}],
                )
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as c:
        g1 = await geocode_location(c, "深圳南山")
        assert g1.display_name == "深圳市·南山区" and abs(g1.latitude - 22.533) < 0.001
        g2 = await geocode_location(c, "东京")
        assert g2.display_name == "东京都" and g2.country_code == "JP"


@pytest.mark.asyncio
async def test_oversized_gif_first_frame_and_human_image_fallback(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    from tinyrobots.llm import download_image_as_input, extract_gif_first_frame
    from tinyrobots.qq.commands import AttachmentInfo

    # Valid minimal 1x1 animated 2-frame GIF89a (with GCE extension) padded past max_bytes
    frame1_prefix = (
        b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff"
        b"\x21\xf9\x04\x04\x0a\x00\x00\x00"
        b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00"
    )
    frame2_tail = b"\x21\xf9\x04\x04\x0a\x00\x00\x00" + b"\x2c" + (b"\x00" * 5000) + b"\x3b"
    big_gif = frame1_prefix + frame2_tail
    extracted = extract_gif_first_frame(big_gif)
    assert extracted == frame1_prefix + b"\x3b"
    assert extract_gif_first_frame(frame1_prefix[:18]) is None
    assert extract_gif_first_frame(b"\xff\xd8\xff" + b"\x00" * 50) is None

    monkeypatch.setattr("tinyrobots.llm._is_disallowed_ip_host", lambda _h: False)

    def media_handler(request: httpx.Request) -> httpx.Response:
        if "big.gif" in str(request.url):
            return httpx.Response(200, content=big_gif, headers={"content-type": "image/gif", "content-length": str(len(big_gif))})
        return httpx.Response(200, content=b"", headers={"content-type": "image/jpeg", "content-length": str(12 * 1024 * 1024)})

    seen_user: list[str] = []

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_user.append(str(body["messages"][-1]["content"]))
        return httpx.Response(200, json={"model": "m", "choices": [{"message": {"role": "assistant", "content": "图太大没刷出来，不过啥事你说"}}]})

    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(media_handler)) as mc,
        httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as lc,
    ):
        img = await download_image_as_input(mc, "https://gchat.qpic.cn/big.gif", declared_mime="image/gif", filename="doro.jpg", max_bytes=1024)
        assert img.mime_type == "image/gif" and img.size_bytes == len(frame1_prefix) + 1

        cfg = Config(
            app=AppSettings(db_path=tmp_path / "imgfb.db", timezone="Asia/Shanghai"),
            qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
            web=WebSettings(enabled=True, host="127.0.0.1", port=18096, admin_password="pw", session_secret="s" * 32),
            behavior=BehaviorSettings(),
            sources=[],
            config_path=tmp_path / "config.yaml",
        )
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=lc))
        try:
            svc.store.create_provider(name="Main", protocol="openai", base_url="https://m.test/v1", api_key="k", model="m", set_active=True)
            h = CommandHandler(svc, media_client=mc, bubble_delay=False)
            big_jpg = [AttachmentInfo(url="https://gchat.qpic.cn/huge.jpg", content_type="image/jpeg", filename="huge.jpg")]
            # Image-only oversized static JPEG -> natural buddy wording (no robotic system prefix)
            r_only = await h.handle_command(PushTarget("c2c", "u1"), "", attachments=big_jpg)
            assert "图片下载失败" not in r_only and "8MB" in r_only
            # Text + oversized static JPEG -> preserves text and hands off to LLM in-character
            r_both = await h.handle_command(PushTarget("c2c", "u1"), "快看这只doro", attachments=big_jpg)
            assert "图片下载失败" not in r_both and seen_user and "快看这只doro" in seen_user[-1]
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_weather_friend_phrasing_and_negative_zero(tmp_path: Path) -> None:
    from tinyrobots.weather import DayForecast, WeatherReport, format_weather_reply, summarize_day

    today = DayForecast("2026-12-10", 3, "阴", "☁️", 2.0, -0.2, 10, 0.0, 14.0)
    tmr = DayForecast("2026-12-11", 3, "阴", "☁️", -0.1, -1.2, 10, 0.0, 12.0)
    rep = WeatherReport("山东省·莱山区", 1.4, -4.6, 66, "阴", "☁️", today, tmr)
    assert "-0" not in summarize_day(today) and "0~2°C" in summarize_day(today)
    assert "-0" not in summarize_day(tmr) and "-1~0°C" in summarize_day(tmr)
    fb = format_weather_reply(rep, mode="daily", notify_time="07:00", enabled=True, header="行，山东省·莱山区 记下了～")
    assert "-0" not in fb and "• " not in fb

    llm_calls: list[dict] = []
    fail_mode = {"fail": False}

    def llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        llm_calls.append(body)
        if fail_mode["fail"]:
            return httpx.Response(500, text="upstream boom")
        return httpx.Response(
            200,
            json={
                "model": "gpt-4o",
                "choices": [{"message": {"role": "assistant", "content": "行，莱山区每天七点叫你哈～今天阴天0到2度，体感都零下四度多了，出门裹厚点别冻着！[MEME:1]"}}],
                "usage": {"prompt_tokens": 90, "completion_tokens": 35},
            },
        )

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "wchat.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18097, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(llm_handler)) as lc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=lc))
        try:
            svc.store.create_provider(name="OpenAI", protocol="openai", base_url="https://m.test/v1", api_key="k", model="gpt-4o", set_active=True)
            svc.store.update_session_notes("c2c:u1", persona_note="老哥平时爱喝冰美式，嘴上说不冷")
            out = await svc.chat_service.compose_weather_message(
                "c2c:u1", rep, scene="setup", mode="daily", notify_time="07:00", enabled=True, fallback=fb
            )
            assert "☁️ 山东省·莱山区（每天提醒 · 07:00）" in out
            assert "实况：阴 1.4°C" in out and "今天：☁️阴 0~2°C" in out and "明天：☁️阴 -1~0°C" in out
            assert "\n\n" in out and "[MEME:" not in out and len(llm_calls) == 1
            sys_txt = str(llm_calls[0]["messages"][0]["content"])
            usr_txt = str(llm_calls[0]["messages"][1]["content"])
            assert "冰美式" in sys_txt and "-4.6°C" in usr_txt and "0~2°C" in usr_txt

            fail_mode["fail"] = True
            out_fb = await svc.chat_service.compose_weather_message(
                "c2c:u1", rep, scene="push", mode="daily", notify_time="07:00", enabled=True, fallback=fb
            )
            assert out_fb == fb
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_openai_responses_protocol_and_web_ui(tmp_path: Path) -> None:
    from tinyrobots.llm import ImageInput, validate_protocol

    assert validate_protocol("openai_responses") == "openai_responses"
    assert validate_protocol("responses") == "openai_responses"
    assert validate_protocol("openai-responses") == "openai_responses"
    assert _openai_endpoint("https://api.openai.com", "/responses") == "https://api.openai.com/v1/responses"
    assert _openai_endpoint("https://relay.test/v1/responses", "/models") == "https://relay.test/v1/models"
    assert _openai_endpoint("https://relay.test/v1/chat/completions", "/responses") == "https://relay.test/v1/responses"

    captured: list[tuple[str, dict]] = []
    attempt = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        path = request.url.path
        body = json.loads(request.content.decode("utf-8")) if request.content else {}
        captured.append((path, body))
        if path.endswith("/models"):
            return httpx.Response(200, json={"data": [{"id": "gpt-5.4"}, {"id": "chat-latest"}]})
        if path.endswith("/responses"):
            attempt["n"] += 1
            # First call simulates reasoning model rejecting temperature
            if attempt["n"] == 1 and "temperature" in body:
                return httpx.Response(400, json={"error": {"message": "Unsupported parameter: 'temperature' is not supported with this model"}})
            return httpx.Response(
                200,
                json={
                    "model": "gpt-5.4",
                    "output": [
                        {"type": "reasoning", "summary": []},
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "Responses 协议正常回复"}],
                        },
                    ],
                    "usage": {
                        "input_tokens": 25,
                        "output_tokens": 14,
                        "output_tokens_details": {"reasoning_tokens": 6},
                        "total_tokens": 39,
                    },
                },
            )
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as c:
        llm = LLMClient(direct_client=c)
        prov = LLMProvider(
            id=1,
            name="OpenAI Responses",
            protocol="openai_responses",
            base_url="https://api.openai.com/v1",
            api_key="sk-test",
            model="gpt-5.4",
            thinking_enabled=True,
            thinking_effort="high",
        )
        models = await llm.list_models(prov)
        assert models == ["chat-latest", "gpt-5.4"]

        img = ImageInput(data_b64="AAAA", mime_type="image/png", filename="a.png", size_bytes=3)
        reply = await llm.chat(
            prov,
            [{"role": "user", "content": "看图说话"}],
            images=[img],
            system_prompt="你是坤坤",
            temperature=0.8,
            max_tokens=300,
        )
        assert reply.text == "Responses 协议正常回复"
        assert reply.prompt_tokens == 25 and reply.completion_tokens == 14 and reply.reasoning_tokens == 6 and reply.total_tokens == 39
        assert reply.thinking_effort == "high"
        # Second attempt dropped temperature and sent instructions + input_image + reasoning.effort
        last_path, last_body = captured[-1]
        assert last_path.endswith("/v1/responses")
        assert "temperature" not in last_body
        assert last_body["instructions"] == "你是坤坤"
        assert last_body["reasoning"] == {"effort": "high"}
        assert last_body["max_output_tokens"] == 300
        parts = last_body["input"][-1]["content"]
        assert any(p.get("type") == "input_image" and p.get("image_url", "").startswith("data:image/png;base64,") for p in parts)

        # Verify Web API accepts openai_responses preset + CRUD + UI renders option
        cfg = Config(
            app=AppSettings(db_path=tmp_path / "resp_web.db", timezone="Asia/Shanghai"),
            qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
            web=WebSettings(enabled=True, host="127.0.0.1", port=18098, admin_password="pw", session_secret="s" * 32),
            behavior=BehaviorSettings(),
            sources=[],
            config_path=tmp_path / "config.yaml",
        )
        svc = MonitorService(cfg, llm_client=llm)
        try:
            tc = TestClient(create_web_app(svc))
            assert tc.post("/api/auth/login", json={"password": "pw"}).status_code == 200
            html = tc.get("/").text
            assert 'value="openai_responses"' in html and "historyMemoryFoldBtn" in html
            presets = tc.get("/api/presets").json()["presets"]
            assert any(p["protocol"] == "openai_responses" for p in presets)
            cr = tc.post(
                "/api/providers",
                json={
                    "name": "OpenAI Responses",
                    "protocol": "openai_responses",
                    "base_url": "https://api.openai.com/v1",
                    "api_key": "sk-test",
                    "model": "gpt-5.4",
                    "set_active": True,
                },
            )
            assert cr.status_code == 200 and cr.json()["provider"]["protocol"] == "openai_responses"
        finally:
            await svc.close()


@pytest.mark.asyncio
async def test_ponytail_perf_memory_and_safety_regressions(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    import asyncio
    import gzip
    import sqlite3
    from tinyrobots.config import SourceConfig
    from tinyrobots.fetchers import create_fetcher
    from tinyrobots.fetchers.base import MAX_RESPONSE_BYTES
    from tinyrobots.llm import LLMError, download_image_as_input
    from tinyrobots.weather import DayForecast, WeatherReport, fetch_weather
    from tinyrobots.web.auth import LoginRateLimiter

    # 1. LoginRateLimiter never allocates on read and caps tracked IPs
    lim = LoginRateLimiter(max_failures=3, window_seconds=60, max_ips=64)
    for i in range(100):
        assert lim.retry_after_seconds(f"10.0.0.{i}", now=100.0) == 0
    assert len(lim._failures) == 0
    for i in range(120):
        lim.record_failure(f"192.0.2.{i}", now=100.0)
    assert len(lim._failures) <= 64
    assert lim.retry_after_seconds("192.0.2.119", now=200.0) == 0
    assert "192.0.2.119" not in lim._failures

    # 2. Store rollback on IntegrityError keeps existing active provider intact
    cfg = Config(
        app=AppSettings(db_path=tmp_path / "pony.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18099, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    seen_sys: list[str] = []

    def mock_llm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_sys.append(str(body["messages"][0]["content"]))
        return httpx.Response(200, json={"model": "gpt-4o", "choices": [{"message": {"role": "assistant", "content": "冷飕飕的，多穿点！"}}]})

    async with httpx.AsyncClient(transport=httpx.MockTransport(mock_llm_handler)) as mock_lc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=mock_lc))
        try:
            p1 = svc.store.create_provider(name="Main", protocol="openai", base_url="https://m.test/v1", api_key="k", model="gpt-4o", set_active=True)
            with pytest.raises(sqlite3.IntegrityError):
                svc.store.create_provider(name="Main", protocol="openai", base_url="https://other.test/v1", api_key="k2", model="gpt-4o", set_active=True)
            # Unrelated commit must NOT commit a dangling is_active=0
            svc.store.append_chat_message("c2c:u1", "user", "hi")
            active = svc.store.get_active_provider()
            assert active is not None and active.id == p1.id and active.is_active is True

            # 3. Single-scan usage summary & fast get_today_total_tokens
            svc.store.record_llm_usage(provider_id=p1.id, provider_name="Main", model="gpt-4o", prompt_tokens=10, completion_tokens=5, total_tokens=15)
            assert svc.store.get_today_total_tokens() == 15
            u_one = svc.store.get_provider_usage_summary(provider_id=p1.id)
            assert u_one[p1.id]["total"]["total_tokens"] == 15 and u_one[p1.id]["by_model"][0]["model"] == "gpt-4o"

            # 4. Web GZipMiddleware, ETag 304 revalidation & Cache-Control: no-cache
            tc = TestClient(create_web_app(svc))
            r_idx = tc.get("/", headers={"Accept-Encoding": "gzip"})
            assert r_idx.status_code == 200 and r_idx.headers.get("cache-control") == "no-cache"
            assert r_idx.headers.get("content-encoding") == "gzip"
            etag = r_idx.headers.get("etag")
            assert etag
            r_304 = tc.get("/", headers={"If-None-Match": etag})
            assert r_304.status_code == 304

            # 4b. get_session_familiarity(window_messages=0) matches count_overflow_messages
            assert (
                svc.store.get_session_familiarity("c2c:u1", window_messages=0)["overflow_count"]
                == svc.store.count_overflow_messages("c2c:u1", window_messages=0)
                == 1
            )

            # 5. compose_weather_message with empty system_prompt (DEFAULT_SYSTEM_PROMPT import fix)
            cs = svc.store.get_chat_settings()
            svc.store.save_chat_settings(
                enabled=cs.enabled,
                system_prompt="   ",
                temperature=cs.temperature,
                max_tokens=cs.max_tokens,
                history_turns=cs.history_turns,
                timeout_seconds=cs.timeout_seconds,
                inject_reset_context=cs.inject_reset_context,
            )
            rep = WeatherReport("测试区", 5.0, 0.0, 50, "晴", "☀️", DayForecast("2026-12-15", 0, "晴", "☀️", 8.0, 0.0, 0, 0.0, 5.0))
            fb_txt = await svc.chat_service.compose_weather_message(
                "c2c:u1", rep, scene="query", mode="daily", notify_time="07:00", enabled=True, fallback="FB"
            )
            assert "冷飕飕的" in fb_txt and seen_sys and "坤坤" in seen_sys[-1]
        finally:
            await svc.close()

    # 6. download_image_as_input blocks SSRF redirect to 127.0.0.1
    def _mock_disallowed(host: str) -> bool:
        return host in ("127.0.0.1", "localhost")

    monkeypatch.setattr("tinyrobots.llm._is_disallowed_ip_host", _mock_disallowed)

    def ssrf_handler(request: httpx.Request) -> httpx.Response:
        if request.url.host == "cdn.example.com":
            return httpx.Response(302, headers={"Location": "http://127.0.0.1/secret.png"})
        return httpx.Response(200, content=b"\x89PNG\r\n\x1a\n" + b"\x00" * 32)

    async with httpx.AsyncClient(transport=httpx.MockTransport(ssrf_handler)) as c:
        with pytest.raises(LLMError, match="内网|本地"):
            await download_image_as_input(c, "https://cdn.example.com/pic.png")
    monkeypatch.undo()

    # 7. BaseFetcher streaming cap & gzip response handling + weather 0.0°C apparent temp
    gz_payload = gzip.compress(b'[{"id": 1, "title": "hello", "content": "world", "url": "https://v2ex.com/t/1", "created": 1700000000}]')

    def stream_handler(request: httpx.Request) -> httpx.Response:
        if "gzip" in str(request.url):
            return httpx.Response(200, content=gz_payload, headers={"Content-Encoding": "gzip", "Content-Type": "application/json"})
        if "huge" in str(request.url):
            return httpx.Response(200, content=b"x" * 16, headers={"Content-Length": str(MAX_RESPONSE_BYTES + 10)})
        if "api.open-meteo.com" in str(request.url):
            return httpx.Response(
                200,
                json={
                    "current": {"temperature_2m": 3.5, "apparent_temperature": 0.0, "relative_humidity_2m": 40, "weather_code": 0},
                    "daily": {
                        "time": ["2026-12-15", "2026-12-16"],
                        "weather_code": [0],  # intentionally shorter than dates to verify bounds check
                        "temperature_2m_max": [5.0],
                        "temperature_2m_min": [0.0],
                        "precipitation_probability_max": [0],
                        "precipitation_sum": [0.0],
                        "wind_speed_10m_max": [5.0],
                    },
                },
            )
        return httpx.Response(404)

    async with httpx.AsyncClient(transport=httpx.MockTransport(stream_handler)) as fc:
        f_gz = create_fetcher(SourceConfig(name="v_gz", label="v", type="v2ex", tier="community", url="https://t.test/gzip"))
        res_gz = await f_gz.fetch(fc)
        assert res_gz.error is None and res_gz.raw_count == 1
        f_big = create_fetcher(SourceConfig(name="v_big", label="v", type="v2ex", tier="community", url="https://t.test/huge"))
        res_big = await f_big.fetch(fc)
        assert res_big.error is not None and "too large" in res_big.error

        wrep = await fetch_weather(fc, 39.9, 116.4, location_name="测试")
        assert wrep.current_temp == 3.5 and wrep.apparent_temp == 0.0 and wrep.tomorrow is None

    # 8. WeakKeyDictionary geocode cache does not leak across GC'd clients, and _is_disallowed_ip_host blocks CGNAT
    import gc
    from tinyrobots.llm import _is_disallowed_ip_host
    from tinyrobots.weather import _GEOCODE_CACHE, geocode_location

    assert _is_disallowed_ip_host("100.64.0.1") is True

    def geo_h(label: str):
        def _h(request: httpx.Request) -> httpx.Response:
            return httpx.Response(200, json={"results": [{"name": label, "admin1": "", "country_code": "CN", "latitude": 1.0, "longitude": 2.0}]})
        return _h

    gc.collect()
    base_geo_clients = len(_GEOCODE_CACHE)
    c_temp = httpx.AsyncClient(transport=httpx.MockTransport(geo_h("Alpha")))
    g_a = await geocode_location(c_temp, "TestCity")
    assert g_a.name == "Alpha"
    assert len(_GEOCODE_CACHE) == base_geo_clients + 1
    await c_temp.aclose()
    del c_temp
    gc.collect()
    assert len(_GEOCODE_CACHE) == base_geo_clients
    async with httpx.AsyncClient(transport=httpx.MockTransport(geo_h("Beta"))) as c_new:
        g_b = await geocode_location(c_new, "TestCity")
        assert g_b.name == "Beta"
    del c_new
    gc.collect()
    assert len(_GEOCODE_CACHE) == base_geo_clients

    # 9. _no_thinking_models is scoped by desired_effort and only caches after retry succeeds
    gem_calls: list[dict] = []

    def gem_h(request: httpx.Request) -> httpx.Response:
        b = json.loads(request.content.decode("utf-8"))
        gem_calls.append(b)
        tcfg = (b.get("generationConfig") or {}).get("thinkingConfig")
        if tcfg == {"thinkingBudget": 0}:
            return httpx.Response(400, json={"error": {"message": "thinkingBudget 0 unsupported"}})
        return httpx.Response(200, json={"candidates": [{"content": {"parts": [{"text": "ok"}]}}]})

    async with httpx.AsyncClient(transport=httpx.MockTransport(gem_h)) as gc_client:
        g_llm = LLMClient(direct_client=gc_client)
        g_off = LLMProvider(id=1, name="G", protocol="gemini", base_url="https://g.test", api_key="k", model="gemini-2.5-pro", thinking_enabled=False)
        g_med = LLMProvider(id=1, name="G", protocol="gemini", base_url="https://g.test", api_key="k", model="gemini-2.5-pro", thinking_enabled=True, thinking_effort="medium")
        await g_llm.chat(g_off, [{"role": "user", "content": "hi"}])
        await g_llm.chat(g_med, [{"role": "user", "content": "hi"}])
        # Second call (medium) MUST still include thinkingConfig despite 'off' failing earlier!
        assert "thinkingConfig" in gem_calls[-1]["generationConfig"]

    # 10. Debounce preserves external task cancellation (does not swallow CancelledError)
    cfg2 = Config(
        app=AppSettings(db_path=tmp_path / "deb.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=False, host="127.0.0.1", port=18099, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    svc2 = MonitorService(cfg2)
    try:
        ch = CommandHandler(svc2, bubble_delay=False, debounce_enabled=True)
        payload = {"t": "C2C_MESSAGE_CREATE", "d": {"id": "m1", "content": "hello", "author": {"user_openid": "u1"}}}
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(ch.handle_dispatch(payload), timeout=0.05)
        await ch.close()
    finally:
        await svc2.close()

    # 11. QQBotClient.send_image skips image_loader on valid cache hit, and invokes loader on stale cache rejection
    loader_calls = 0
    sent_infos: list[str] = []

    def qq_img_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/getAppAccessToken"):
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        if request.url.path.endswith("/files"):
            body = json.loads(request.content.decode("utf-8"))
            assert body.get("file_data")  # must not upload empty bytes
            return httpx.Response(200, json={"file_info": "fresh_fi", "ttl": 3600})
        if request.url.path.endswith("/messages"):
            body = json.loads(request.content.decode("utf-8"))
            fi = body["media"]["file_info"]
            sent_infos.append(fi)
            if fi == "stale_fi":
                return httpx.Response(400, json={"code": 40001, "message": "expired file_info"})
            return httpx.Response(200, json={"id": "msg_ok"})
        return httpx.Response(404)

    async def _load_img() -> bytes:
        nonlocal loader_calls
        loader_calls += 1
        return b"\x89PNG\r\n\x1a\n" + b"\x00" * 16

    async with httpx.AsyncClient(transport=httpx.MockTransport(qq_img_handler)) as qq_hc:
        qc = QQBotClient(QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=False), client=qq_hc)
        tgt = PushTarget("c2c", "u1")
        # Seed warm cache -> loader must NOT be called
        qc._media_cache[("c2c", "u1", "k1")] = (1e18, "good_fi")
        await qc.send_image(tgt, image_loader=_load_img, cache_key="k1")
        assert loader_calls == 0 and sent_infos == ["good_fi"]
        # Seed stale cache -> first send fails, retries by invoking loader and uploading real bytes
        qc._media_cache[("c2c", "u1", "k2")] = (1e18, "stale_fi")
        await qc.send_image(tgt, image_loader=_load_img, cache_key="k2")
        assert loader_calls == 1 and sent_infos == ["good_fi", "stale_fi", "fresh_fi"]


@pytest.mark.asyncio
async def test_always_thinking_glm_adaptation_and_weather_remark_variety(tmp_path: Path) -> None:
    from tinyrobots.weather import DayForecast, WeatherReport, default_weather_remark

    # 1. Fallback remarks vary across consecutive cold days and distinguish sunny vs gloomy freeze
    sunny_remarks = set()
    gloomy_remarks = set()
    for day_num in range(10, 17):
        d = DayForecast(f"2026-12-{day_num}", 3, "阴", "☁️", 4.0, -3.0, 5, 0.0, 14.0)
        tmr = DayForecast(f"2026-12-{day_num + 1}", 3, "阴", "☁️", 2.0, -2.0, 5, 0.0, 12.0)
        r_sun = WeatherReport("山东省·莱山区", -2.6, -7.6, 66, "晴", "☀️", d, tmr)
        r_阴 = WeatherReport("山东省·莱山区", -2.6, -7.6, 66, "阴", "☁️", d, tmr)
        s_txt = default_weather_remark(r_sun, scene="push")
        g_txt = default_weather_remark(r_阴, scene="push")
        assert "别硬扛" not in s_txt and "别硬扛" not in g_txt
        sunny_remarks.add(s_txt)
        gloomy_remarks.add(g_txt)
    assert len(sunny_remarks) >= 3 and len(gloomy_remarks) >= 3
    assert sunny_remarks.isdisjoint(gloomy_remarks)

    # 2. Always-thinking model (e.g. Zhipu glm-5.4) rejecting 'none' in Chinese adapts to 'low' and caches it
    seen_bodies: list[dict] = []

    def glm_handler(request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content.decode("utf-8"))
        seen_bodies.append(body)
        eff = body.get("reasoning_effort")
        if eff == "none":
            return httpx.Response(
                400,
                json={"error": {"code": "1210", "message": "该模型始终思考，不支持关闭思考；请使用 low、high 或 max。"}},
            )
        return httpx.Response(
            200,
            json={
                "model": "glm-5.4",
                "choices": [{"message": {"role": "assistant", "content": "太阳看着挺亮堂，体感零下七度多风一吹直往领口钻，围巾手套别忘了。"}}],
                "usage": {"prompt_tokens": 120, "completion_tokens": 35, "completion_tokens_details": {"reasoning_tokens": 1}},
            },
        )

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "glm_w.db", timezone="Asia/Shanghai"),
        qq=QQSettings(mode="websocket", app_id="1001", client_secret="sec", dry_run=True),
        web=WebSettings(enabled=True, host="127.0.0.1", port=18099, admin_password="pw", session_secret="s" * 32),
        behavior=BehaviorSettings(),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    async with httpx.AsyncClient(transport=httpx.MockTransport(glm_handler)) as hc:
        svc = MonitorService(cfg, llm_client=LLMClient(direct_client=hc))
        try:
            svc.store.create_provider(
                name="zhipu",
                protocol="openai",
                base_url="https://open.bigmodel.cn/api/coding/paas/v4",
                api_key="k",
                model="glm-5.4",
                thinking_enabled=False,
                set_active=True,
            )
            svc.store.append_chat_message(
                "c2c:u1",
                "assistant",
                "☁️ 山东省·莱山区\n实况：晴 -2.6°C\n\n昨天刚说过的旧天气感想示例。",
                provider_name="天气提醒",
                model="weather",
            )
            d0 = DayForecast("2026-12-17", 3, "阴", "☁️", 4.0, -3.0, 0, 0.0, 12.0)
            rep = WeatherReport("山东省·莱山区", -2.6, -7.6, 66, "晴", "☀️", d0, None)
            out1 = await svc.chat_service.compose_weather_message(
                "c2c:u1", rep, scene="push", mode="daily", notify_time="07:00", enabled=True, fallback="FB"
            )
            assert "太阳看着挺亮堂" in out1 and out1 != "FB"
            # First call tried 'none' -> 400 -> adapted to 'low' with max_tokens >= 512
            assert seen_bodies[0].get("reasoning_effort") == "none"
            assert seen_bodies[1].get("reasoning_effort") == "low"
            assert seen_bodies[1].get("max_tokens", 0) >= 512
            # Anti-repetition history injected into user prompt
            usr_prompt = str(seen_bodies[1]["messages"][1]["content"])
            assert "昨天刚说过的旧天气感想示例" in usr_prompt
            # Second call hits cached always_thinking quirk and immediately sends 'low' with 0 retries
            out2 = await svc.chat_service.compose_weather_message(
                "c2c:u1", rep, scene="push", mode="daily", notify_time="07:00", enabled=True, fallback="FB"
            )
            assert "太阳看着挺亮堂" in out2 and len(seen_bodies) == 3
            assert seen_bodies[2].get("reasoning_effort") == "low"
        finally:
            await svc.close()
