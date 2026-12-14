from datetime import datetime, timedelta, timezone
from pathlib import Path

import httpx
import pytest

from tinyrobots.config import (
    AppSettings,
    BehaviorSettings,
    Config,
    QQSettings,
    SourceConfig,
)
from tinyrobots.models import PushTarget
from tinyrobots.qq.client import QQBotClient
from tinyrobots.qq.commands import CommandHandler
from tinyrobots.service import MonitorService, is_in_quiet_hours


def test_quiet_hours_overnight_and_daytime() -> None:
    # 2026-12-06 18:30 UTC == 2026-12-07 02:30 Asia/Shanghai
    beijing_0230 = datetime(2026, 12, 6, 18, 30, tzinfo=timezone.utc)
    # 2026-12-07 02:00 UTC == 2026-12-07 10:00 Asia/Shanghai
    beijing_1000 = datetime(2026, 12, 7, 2, 0, tzinfo=timezone.utc)

    beh_night = BehaviorSettings(quiet_hours="23:00-07:00")
    assert is_in_quiet_hours(beijing_0230, beh_night.quiet_window(), "Asia/Shanghai") is True
    assert is_in_quiet_hours(beijing_1000, beh_night.quiet_window(), "Asia/Shanghai") is False

    beh_day = BehaviorSettings(quiet_hours="09:00-11:00")
    assert is_in_quiet_hours(beijing_1000, beh_day.quiet_window(), "Asia/Shanghai") is True
    assert is_in_quiet_hours(beijing_0230, beh_day.quiet_window(), "Asia/Shanghai") is False


@pytest.mark.asyncio
async def test_first_run_seed_and_cross_source_dedup(tmp_path: Path) -> None:
    now = datetime(2026, 12, 7, 2, 0, tzinfo=timezone.utc)  # 10:00 Beijing
    round_num = 1

    def fetch_handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if "antigravity-resets" in url:
            resets = [
                {
                    "id": "x-100",
                    "tweetId": "100",
                    "timestamp": (now - timedelta(days=5)).isoformat(),
                    "type": "regular",
                    "authorHandle": "@_mohansolo",
                    "models": ["Gemini"],
                    "url": "https://x.com/_mohansolo/status/100",
                    "summary": {"zh-CN": "历史重置"},
                }
            ]
            if round_num >= 2:
                resets.insert(
                    0,
                    {
                        "id": "x-200",
                        "tweetId": "200",
                        "timestamp": (now - timedelta(minutes=2)).isoformat(),
                        "type": "regular",
                        "authorHandle": "@_mohansolo",
                        "models": ["Gemini"],
                        "url": "https://x.com/_mohansolo/status/200",
                        "summary": {"zh-CN": "全员重置 Gemini 配额"},
                    },
                )
            return httpx.Response(200, json={"resets": resets})

        if "aihot.news" in url:
            items = []
            if round_num >= 2:
                # Same event reported by Chinese media in the exact same polling round!
                items.append(
                    {
                        "id": "ah-200",
                        "title": "谷歌 Antigravity 宣布为所有用户重置 Gemini 额度",
                        "originalTitle": None,
                        "summary": "官方刚发推宣布重置",
                        "source": {"name": "IT之家"},
                        "links": {
                            "aihot": "https://aihot.news/items/ah-200",
                            "original": "https://www.ithome.com/news/200.htm",
                        },
                        "publishedAt": (now - timedelta(minutes=1)).isoformat(),
                        "discoveredAt": now.isoformat(),
                    }
                )
            return httpx.Response(200, json={"items": items})

        return httpx.Response(404)

    sent_messages: list[str] = []

    def qq_handler(request: httpx.Request) -> httpx.Response:
        if request.url.path == "/app/getAppAccessToken":
            return httpx.Response(200, json={"access_token": "tok", "expires_in": 7200})
        sent_messages.append(request.content.decode("utf-8"))
        return httpx.Response(200, json={"id": f"m-{len(sent_messages)}"})

    cfg = Config(
        app=AppSettings(db_path=tmp_path / "svc.db"),
        behavior=BehaviorSettings(seed_on_first_run=True, community_cooldown_hours=12.0),
        qq=QQSettings(
            app_id="1001",
            client_secret="sec",
            c2c_openids=["user-abc"],
            url_mode="omit",
        ),
        sources=[
            # Put community source BEFORE official in config to verify service prioritizes official!
            SourceConfig(
                name="aihot_ag",
                label="AIHOT",
                type="aihot",
                tier="community",
                interval_seconds=60,
                url="https://aihot.news/api/v1/items",
                options={"query": "antigravity"},
            ),
            SourceConfig(
                name="ag_resets",
                label="AG Resets",
                type="antigravity_resets",
                tier="official",
                interval_seconds=60,
                url="https://antigravity-resets.com/api/v1/resets",
            ),
        ],
        config_path=tmp_path / "config.yaml",
    )

    async with (
        httpx.AsyncClient(transport=httpx.MockTransport(fetch_handler)) as f_client,
        httpx.AsyncClient(transport=httpx.MockTransport(qq_handler)) as q_client,
    ):
        service = MonitorService(
            cfg,
            fetch_client=f_client,
            qq_client=QQBotClient(cfg.qq, client=q_client),
        )
        try:
            # Round 1: first-run seeding should NOT push historical reset x-100
            s1 = await service.poll_once(force_all=True, now=now - timedelta(minutes=10))
            assert s1.seeded == 1
            assert s1.sent == 0
            assert sent_messages == []

            # Round 2: both official x-200 and community ah-200 appear; ONLY official pushes!
            round_num = 2
            s2 = await service.poll_once(force_all=True, now=now)
            assert s2.new_events == 1
            assert s2.suppressed == 1
            assert s2.sent == 1
            assert len(sent_messages) == 1
            assert "AG Resets" in sent_messages[0]
            assert "https://" not in sent_messages[0]

            # Round 3: polling again pushes nothing
            s3 = await service.poll_once(force_all=True, now=now + timedelta(minutes=2))
            assert s3.new_events == 0
            assert s3.sent == 0
        finally:
            await service.close()


@pytest.mark.asyncio
async def test_interactive_commands_with_subscribe_token(tmp_path: Path) -> None:
    cfg = Config(
        app=AppSettings(db_path=tmp_path / "cmd.db"),
        behavior=BehaviorSettings(),
        qq=QQSettings(
            app_id="1001",
            client_secret="sec",
            dry_run=True,
            allow_self_subscribe=True,
            subscribe_token="my-pass",
        ),
        sources=[],
        config_path=tmp_path / "config.yaml",
    )
    service = MonitorService(cfg)
    handler = CommandHandler(service)
    target = PushTarget("c2c", "openid-999")
    try:
        assert "openid-999" in await handler.handle_command(target, "/id")
        # /subscribe does not require a token even when subscribe_token is configured
        assert "订阅成功" in await handler.handle_command(target, "/subscribe")
        assert len(service.store.list_subscribers()) == 1

        assert "无需重复订阅" in await handler.handle_command(target, "/subscribe")
        assert "需要口令" in await handler.handle_command(target, "/check")
        assert "手动检查完成" in await handler.handle_command(target, "/check my-pass")
        assert "需要口令" in await handler.handle_command(target, "/model gpt-5.4")
        assert "监控状态" in await handler.handle_command(target, "/status")
        assert "暂无已记录" in await handler.handle_command(target, "/latest")

        assert "已取消订阅" in await handler.handle_command(target, "/unsubscribe")
        assert service.store.list_subscribers() == []
    finally:
        await service.close()
