from tinyrobots.matcher import (
    extract_tweet_id,
    match_reset_announcement,
    normalize_url,
)


def test_matches_antigravity_zh_announcement() -> None:
    res = match_reset_announcement(
        title="谷歌 Antigravity 周活跃用户突破 500 万，官方将为所有用户重置 Gemini 额度",
        summary="DeepMind 负责人宣布立即重置。",
        tier="community",
    )
    assert res.matched is True
    assert res.product == "antigravity"
    assert res.confidence == "high"


def test_matches_antigravity_en_with_default_product() -> None:
    res = match_reset_announcement(
        title="Resetting Gemini quota for everyone!",
        summary="Thank you all for being users.",
        tier="official",
        default_product="antigravity",
    )
    assert res.matched is True
    assert res.product == "antigravity"
    assert res.confidence == "high"


def test_matches_codex_en_announcement() -> None:
    res = match_reset_announcement(
        title="We have reset everyone's usage limits for gpt-5-codex",
        tier="official",
    )
    assert res.matched is True
    assert res.product == "codex"
    assert res.confidence == "high"


def test_matches_both_products() -> None:
    res = match_reset_announcement(
        title="Codex 和反重力今天居然双双全员重置额度了！",
        summary="实测两个都已经回满。",
        tier="community",
    )
    assert res.matched is True
    assert res.product == "both"
    assert res.confidence == "high"


def test_rejects_technical_false_positives() -> None:
    assert match_reset_announcement(
        title="Codex CLI bug: git reset --hard wipes untracked files",
        tier="community",
    ).matched is False

    assert match_reset_announcement(
        title="Antigravity 如何重置密码和重置配置？",
        tier="community",
    ).matched is False


def test_suppresses_community_question_posts() -> None:
    assert match_reset_announcement(
        title="请问 Codex 额度一般什么时候重置？",
        summary="我的周额度快用完了",
        tier="community",
    ).matched is False

    assert match_reset_announcement(
        title="When does my Antigravity weekly limit reset?",
        tier="community",
    ).matched is False


def test_keeps_confirmed_community_post_with_question_mark() -> None:
    res = match_reset_announcement(
        title="Codex 又重置了？实测额度已经回满了！",
        summary="Plus 账号刚刚看已到账",
        tier="community",
    )
    assert res.matched is True
    assert res.product == "codex"
    assert res.confidence in ("medium", "high")


def test_rejects_unrelated_product_news() -> None:
    assert match_reset_announcement(
        title="OpenAI 创意专家用 Codex 快速实现创意",
        summary="借助 Codex 构建滑雪游戏。",
        tier="community",
    ).matched is False


def test_rejects_api_relay_promo_and_personal_quota_rant() -> None:
    # Real V2EX false positive: third-party API relay promo listing Codex in body
    promo = match_reset_announcement(
        title="[本周福利] CCZZZ API：新用户先白嫖 ¥12，满血渠道，1:1 充值，先测再充",
        summary="注册赠送 ¥5 站内 API 使用额度，加官方 QQ 群领取。提供 GPT / Codex、Claude 等模型，按量计费。",
        tier="community",
    )
    assert promo.matched is False

    # Real NodeSeek false positive: personal weekly quota rant mentioning yesterday's reset in body across comma
    rant = match_reset_announcement(
        title="反重力的周限--不对劲！",
        summary="好像是昨天才重置的，昨天跑了两次5小时限额，现在就剩16%周限额量了",
        tier="community",
    )
    assert rant.matched is False

    # Title rant mentioning past reset
    rant2 = match_reset_announcement(
        title="昨天重置的反重力额度掉得太快，只剩10%了",
        tier="community",
    )
    assert rant2.matched is False

    rant3 = match_reset_announcement(
        title="昨天重置的 Codex 额度用光了",
        tier="community",
    )
    assert rant3.matched is False

    # Real community dark-reset posts MUST still match with high confidence
    real_dark = match_reset_announcement(
        title="反重力突然重置额度了，大家快看！",
        summary="刚看 Gemini 周限直接回满了",
        tier="community",
    )
    assert real_dark.matched is True
    assert real_dark.product == "antigravity"
    assert real_dark.confidence == "high"

    real_card = match_reset_announcement(
        title="Codex 发重置卡了，Plus 实测已到账",
        tier="community",
    )
    assert real_card.matched is True
    assert real_card.product == "codex"
    assert real_card.confidence == "high"


def test_tweet_id_and_url_normalization() -> None:
    assert extract_tweet_id("https://x.com/_mohansolo/status/2129336314948681895?s=20&t=abc") == "2129336314948681895"
    assert extract_tweet_id("https://mobile.twitter.com/thsottiaux/status/2128395632465576043") == "2128395632465576043"
    assert (
        normalize_url("https://www.twitter.com/thsottiaux/status/2128395632465576043/?utm_source=x&s=20")
        == "https://x.com/thsottiaux/status/2128395632465576043"
    )
