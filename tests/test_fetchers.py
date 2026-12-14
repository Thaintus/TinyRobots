import json

import httpx
import pytest

from tinyrobots.config import SourceConfig
from tinyrobots.fetchers import create_fetcher
from tinyrobots.store import SourceState


@pytest.mark.asyncio
async def test_antigravity_resets_fetcher_and_etag_304() -> None:
    seen_headers: list[dict[str, str]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen_headers.append(dict(request.headers))
        if request.headers.get("if-none-match") == '"v1"':
            return httpx.Response(304, headers={"ETag": '"v1"'})
        body = {
            "count": 1,
            "resets": [
                {
                    "id": "x-2129336314948681895",
                    "tweetId": "2129336314948681895",
                    "timestamp": "2026-12-05T22:05:13.000Z",
                    "type": "regular",
                    "authorHandle": "@_mohansolo",
                    "models": ["Gemini"],
                    "url": "https://x.com/_mohansolo/status/2129336314948681895",
                    "quoteText": "Resetting Gemini quota for everyone!",
                    "summary": {"zh-CN": "Varun Mohan 宣布为所有 Antigravity 用户立即重置 Gemini 配额。"},
                    "textI18n": {"zh-CN": "为所有人重置 Gemini 配额！"},
                    "judgeSummary": {"consensus": "unanimous"},
                }
            ],
        }
        return httpx.Response(200, json=body, headers={"ETag": '"v1"'})

    src = SourceConfig(
        name="antigravity_resets",
        type="antigravity_resets",
        tier="official",
        url="https://antigravity-resets.com/api/v1/resets",
    )
    fetcher = create_fetcher(src)
    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
        res1 = await fetcher.fetch(client)
        assert res1.error is None
        assert res1.etag == '"v1"'
        assert len(res1.events) == 1
        ev = res1.events[0]
        assert ev.product == "antigravity"
        assert ev.tweet_id == "2129336314948681895"
        assert ev.scope == "Gemini"
        assert "立即重置" in ev.title
        assert ev.confidence == "high"

        res2 = await fetcher.fetch(client, SourceState(source_name=src.name, etag='"v1"'))
        assert res2.not_modified is True
        assert res2.etag == '"v1"'


@pytest.mark.asyncio
async def test_resetbeacon_fetcher_tracks_state_and_avoids_fulfilled_double_fire() -> None:
    payload = {
        "items": [
            {
                "id": "2127987172976529572",
                "eventKind": "scheduled",
                "status": "pending",
                "scope": "all",
                "announcedAt": "2026-12-02T04:44:12.000Z",
                "targetAt": "2026-12-03T08:00:00.000Z",
                "fulfilledBy": None,
                "supersededBy": None,
                "operativeSentence": "Tomorrow, we reset again.",
                "summaryFull": "Tomorrow, we reset again.",
                "evidenceUrl": "/evidence/aaa/",
                "sources": [{"url": "https://x.com/thsottiaux/status/2127987172976529572"}],
            },
            {
                "id": "2127000000000000001",
                "eventKind": "scheduled",
                "status": "completed",
                "scope": "model",
                "announcedAt": "2026-12-01T04:00:00.000Z",
                "fulfilledBy": "2128395632465576043",
                "supersededBy": None,
                "summary": "Old scheduled reset",
                "sources": [{"url": "https://x.com/thsottiaux/status/2127000000000000001"}],
            },
        ]
    }

    src = SourceConfig(
        name="resetbeacon_codex",
        type="resetbeacon",
        tier="official",
        url="https://resetbeacon.com/api/history",
        options={"notify_on_status_change": True},
    )
    fetcher = create_fetcher(src)
    transport = httpx.MockTransport(lambda req: httpx.Response(200, json=payload))
    async with httpx.AsyncClient(transport=transport) as client:
        res = await fetcher.fetch(client)
        assert res.error is None
        assert len(res.events) == 2
        assert res.events[0].fingerprint == "resetbeacon_codex:2127987172976529572:scheduled:pending"
        assert res.events[0].author == "@thsottiaux"
        assert res.events[0].scope == "全量额度"
        # Fulfilled scheduled item drops status suffix to prevent duplicate alerts
        assert res.events[1].fingerprint == "resetbeacon_codex:2127000000000000001"


@pytest.mark.asyncio
async def test_aihot_fetcher_sends_gzip_and_handles_null_published_at() -> None:
    captured_accept_encoding = ""

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal captured_accept_encoding
        captured_accept_encoding = request.headers.get("accept-encoding", "")
        assert request.url.params.get("q") == "antigravity"
        body = {
            "schemaVersion": 1,
            "items": [
                {
                    "id": "item-1",
                    "title": "谷歌 Antigravity 宣布为所有用户重置 Gemini 额度",
                    "originalTitle": None,
                    "summary": "官方全员重置 Gemini 配额。",
                    "source": {"name": "IT之家"},
                    "links": {
                        "aihot": "https://aihot.news/items/item-1",
                        "original": "https://www.ithome.com/1/037/679.htm",
                    },
                    "publishedAt": None,
                    "discoveredAt": "2026-12-06T07:03:53.590Z",
                    "category": "industry",
                    "score": 50,
                    "selected": True,
                },
                {
                    "id": "item-2",
                    "title": "Antigravity 新增快捷键介绍",
                    "originalTitle": None,
                    "summary": "一篇普通使用技巧。",
                    "source": {"name": "某博客"},
                    "links": {"aihot": "https://aihot.news/items/item-2", "original": "https://example.com/2"},
                    "publishedAt": "2026-12-06T07:00:00Z",
                    "discoveredAt": "2026-12-06T07:01:00Z",
                    "category": "tip",
                    "score": 20,
                    "selected": False,
                },
            ],
        }
        return httpx.Response(200, content=json.dumps(body).encode("utf-8"), headers={"Content-Type": "application/json"})

    src = SourceConfig(
        name="aihot_ag",
        type="aihot",
        tier="community",
        interval_seconds=20,  # should be clamped to >= 60
        url="https://aihot.news/api/v1/items",
        options={"query": "antigravity", "mode": "all", "window": "24h"},
    )
    assert src.interval_seconds == 60
    fetcher = create_fetcher(src)
    async with httpx.AsyncClient(transport=httpx.MockTransport(handler)) as client:
        res = await fetcher.fetch(client)
        assert "gzip" in captured_accept_encoding
        assert res.raw_count == 2
        assert len(res.events) == 1
        ev = res.events[0]
        assert ev.published_is_fallback is True
        assert ev.attribution == "AIHOT"
        assert ev.url == "https://aihot.news/items/item-1"
        assert ev.original_url == "https://www.ithome.com/1/037/679.htm"


@pytest.mark.asyncio
async def test_rss_and_atom_parser_with_doctype_stripping() -> None:
    rss_xml = """<?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE rss [<!ENTITY xxe "ignored">]>
    <rss version="2.0">
      <channel>
        <title>NodeSeek</title>
        <item>
          <guid>ns-100</guid>
          <title><![CDATA[Codex 官方刚刚宣布全员重置周额度了]]></title>
          <link>https://www.nodeseek.com/post-100-1</link>
          <description><![CDATA[<p>实测 <b>Plus</b> 已回满</p>]]></description>
          <pubDate>Sun, 06 Dec 2026 08:00:00 GMT</pubDate>
        </item>
        <item>
          <guid>ns-101</guid>
          <title>出闲置 VPS 一台</title>
          <link>https://www.nodeseek.com/post-101-1</link>
          <pubDate>Sun, 06 Dec 2026 07:00:00 GMT</pubDate>
        </item>
      </channel>
    </rss>""".encode("utf-8")

    atom_xml = b"""<?xml version="1.0" encoding="UTF-8"?>
    <feed xmlns="http://www.w3.org/2005/Atom">
      <title>Codex Releases</title>
      <entry>
        <id>tag:github.com,2008:Repository/1/v2</id>
        <title>v2.0.0 - Bonus quota reset for all users</title>
        <link rel="alternate" href="https://github.com/openai/codex/releases/tag/v2.0.0"/>
        <updated>2026-12-06T09:00:00Z</updated>
        <author><name>openai</name></author>
        <content type="html">&lt;p&gt;We reset everyone's usage limits.&lt;/p&gt;</content>
      </entry>
    </feed>"""

    rss_src = SourceConfig(name="nodeseek", type="rss", tier="community", url="https://rss.nodeseek.com/")
    atom_src = SourceConfig(
        name="codex_rel",
        type="atom",
        tier="official",
        url="https://github.com/openai/codex/releases.atom",
        options={"default_product": "codex"},
    )

    async with httpx.AsyncClient(
        transport=httpx.MockTransport(
            lambda r: httpx.Response(200, content=rss_xml if "nodeseek" in str(r.url) else atom_xml)
        )
    ) as client:
        r1 = await create_fetcher(rss_src).fetch(client)
        assert r1.raw_count == 2
        assert len(r1.events) == 1
        assert r1.events[0].product == "codex"
        assert "实测 Plus 已回满" in r1.events[0].summary

        r2 = await create_fetcher(atom_src).fetch(client)
        assert r2.raw_count == 1
        assert len(r2.events) == 1
        assert r2.events[0].url == "https://github.com/openai/codex/releases/tag/v2.0.0"
        assert r2.events[0].author == "openai"


@pytest.mark.asyncio
async def test_v2ex_and_json_api_fetchers() -> None:
    v2ex_data = [
        {
            "id": 9991,
            "title": "Antigravity 又全员重置配额啦，Gemini 已回满",
            "content": "官方刚发推 https://x.com/_mohansolo/status/2129336314948681895",
            "url": "https://www.v2ex.com/t/9991",
            "created": 1796544000,
            "member": {"username": "alice"},
            "node": {"title": "程序员"},
        }
    ]
    json_data = {
        "resets": [
            {
                "id": "cr-1",
                "title": "Global Codex Reset",
                "summary": "All paid plans refreshed.",
                "url": "https://codexreset.in/r/cr-1",
                "timestamp": "2026-12-06T10:00:00Z",
            }
        ]
    }
    v2ex_src = SourceConfig(name="v2ex", type="v2ex", tier="community", url="https://www.v2ex.com/api/topics/latest.json")
    json_src = SourceConfig(
        name="backup",
        type="json_api",
        tier="official",
        url="https://codexreset.in/api/v1/resets",
        options={"default_product": "codex", "items_path": "resets", "skip_keyword_filter": True},
    )

    async with httpx.AsyncClient(
        transport=httpx.MockTransport(
            lambda r: httpx.Response(200, json=v2ex_data if "v2ex" in str(r.url) else json_data)
        )
    ) as client:
        rv = await create_fetcher(v2ex_src).fetch(client)
        assert len(rv.events) == 1
        assert rv.events[0].tweet_id == "2129336314948681895"
        assert rv.events[0].author == "alice"

        rj = await create_fetcher(json_src).fetch(client)
        assert len(rj.events) == 1
        assert rj.events[0].product == "codex"
        assert rj.events[0].confidence == "high"
