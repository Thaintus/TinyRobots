from __future__ import annotations

import html
import re
from dataclasses import dataclass, field
from urllib.parse import parse_qsl, urlencode, urlparse, urlunparse

from .models import Confidence, Product, Tier

_TAG_RE = re.compile(r"<[^>]+>")
_WS_RE = re.compile(r"\s+")
_CTRL_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
_TWEET_ID_RE = re.compile(
    r"(?:https?://)?(?:www\.|mobile\.)?(?:x\.com|twitter\.com|fxtwitter\.com|vxtwitter\.com|nitter\.[^/]+)/[^/\s]+/status/(\d+)",
    re.IGNORECASE,
)

_TRACKING_QUERY_PREFIXES = ("utm_", "fbclid", "gclid", "ref", "s", "t", "si")

_CODEX_RE = re.compile(
    r"(?:\bcodex\b|gpt-[\d.]+-codex|@thsottiaux\b|thsottiaux)",
    re.IGNORECASE,
)
_ANTIGRAVITY_RE = re.compile(
    r"(?:\bantigravity\b|google\s+antigravity|反重力|@_mohansolo\b|_mohansolo)",
    re.IGNORECASE,
)

_CLAUSE = r"[^，。！？；,.\n]"

# Strong direct reset-event phrases (action + intent bundled together; Chinese patterns stay within one clause)
_STRONG_RESET_PHRASES: list[tuple[str, re.Pattern[str]]] = [
    ("en_reset_everyone", re.compile(r"\breset(?:ting|s)?\b[^.!?\n]{0,45}\b(?:everyone|all\s+users|all\s+paid|global(?:ly)?|weekly\s+limit|usage\s+limit|rate\s+limit|quota|credit|gemini\s+quota|codex)\b", re.IGNORECASE)),
    ("en_quota_reset", re.compile(r"\b(?:quota|usage\s+limit(?:s)?|rate\s+limit(?:s)?|weekly\s+limit(?:s)?|cap(?:s)?)\b[^.!?\n]{0,30}\b(?:has\s+been\s+|is\s+|was\s+|were\s+|will\s+be\s+)?(?:reset(?:ting)?|refreshed|cleared|wiped|restored|lifted)\b", re.IGNORECASE)),
    ("en_banked_reset", re.compile(r"\b(?:banked\s+(?:quota\s+)?reset(?:s)?|reset\s+credit(?:s)?|bonus\s+(?:quota|credit(?:s)?)|extra\s+reset)\b", re.IGNORECASE)),
    ("en_reset_again", re.compile(r"\b(?:reset(?:ting)?\s+again|reset\s+is\s+(?:done|complete|live|rolling\s+out))\b", re.IGNORECASE)),
    ("zh_global_reset", re.compile(rf"(?:全员|全体|所有人|所有用户|全部用户|全局|统一|官方){_CLAUSE}{{0,16}}(?:重置|回满|清零|刷新|补偿){_CLAUSE}{{0,10}}(?:额度|配额|限额|用量|次数|gemini|codex)?", re.IGNORECASE)),
    ("zh_quota_reset", re.compile(rf"(?:额度|配额|限额|用量|周额度|周限|gemini\s*额度|codex\s*额度){_CLAUSE}{{0,8}}(?:已|已经|即将|将|再次|又|突然|提前|全面|全额|立即|好像)?(?:重置|回满|清零|恢复|刷新|双倍|翻倍)", re.IGNORECASE)),
    ("zh_reset_quota", re.compile(rf"(?:重置|清零|回满|刷新|补偿){_CLAUSE}{{0,10}}(?:gemini\s*|codex\s*)?(?:额度|配额|限额|用量|周额度|周限|重置卡)", re.IGNORECASE)),
    ("zh_reset_card", re.compile(r"(?:额度重置卡|重置卡|重置额度)")),
    ("zh_reset_done", re.compile(rf"(?:codex|antigravity|反重力){_CLAUSE}{{0,10}}(?:又|已经|刚|刚刚|突然|提前|全面|全员|再次)重置(?:了|啦|！|!)?", re.IGNORECASE)),
]

_GENERIC_RESET_ACTION_RE = re.compile(
    r"(?:\breset(?:ting|s)?\b|\brefresh(?:ed|ing)?\b|\brefill(?:ed|ing)?\b|重置|清零|回满|补偿|翻倍|双倍)",
    re.IGNORECASE,
)

_QUOTA_CONTEXT_RE = re.compile(
    r"(?:\bquota(?:s)?\b|\brate[- ]?limit(?:s)?\b|\busage\s+limit(?:s)?\b|\bweekly\s+limit(?:s)?\b|\blimit(?:s)?\b|\bcredit(?:s)?\b|\bcap(?:s)?\b|额度|配额|限额|用量|周额度|周限|次数|积分)",
    re.IGNORECASE,
)

_GLOBAL_SIGNAL_RE = re.compile(
    r"(?:\beveryone\b|\ball\s+users\b|\ball\s+paid\b|\bglobal(?:ly)?\b|\bofficial(?:ly)?\b|\bannounced?\b|\brolling\s+out\b|\bplus\b|\bpro\b|\bultra\b|\bteam\b|\benterprise\b|全员|全体|所有人|所有用户|全部用户|全局|统一|官方|宣布|公告|全额|立即|提前|已到账|已生效|实测|大家|全站)",
    re.IGNORECASE,
)

# Clear technical false positives unrelated to quota resets
_NEGATIVE_TECH_RE = re.compile(
    r"(?:\bgit\s+reset\b|\bhard\s+reset\b|\bsoft\s+reset\b|\bfactory\s+reset\b|\bpassword\s+reset\b|\breset\s+(?:your\s+)?password\b|\bcss\s+reset\b|\breset\s+branch\b|\breset\s+config\b|\breset\s+settings?\b|\breset\s+session\b|\breset\s+state\b|\breset\s+button\b|\breset\s+cache\b|重置密码|重置配置|重置设置|重置系统|重置环境|重置网络|重置缓存|重置会话|重置\s*api\s*key|恢复出厂)",
    re.IGNORECASE,
)

# Third-party API relay ads, giveaways, group buys, and account trading on community forums
_NEGATIVE_PROMO_RE = re.compile(
    r"(?:中转站|自建站|公益站|api\s*站|我是.{0,12}站长|1\s*[:：]\s*1\s*充|按量计费|首次?充值|先测再充|先白嫖|注册送|注册赠送|"
    r"邀请码|优惠码|兑换码|拼车|合租|发卡|代充|出号|收号|卖号|出闲置|抽奖|联系客服|核对即到|"
    r"加.{0,6}(?:qq|微信|tg|电报)\s*群|\baff\b|[¥￥]\s*\d+|\d+\s*刀\s*(?:额度|余额)|"
    r"分组齐全|模型广场|多路上游|单线路|满血渠道|本周福利)",
    re.IGNORECASE,
)

# Personal quota-burn complaints / past-tense references without fresh global reset confirmation
_NEGATIVE_RANT_RE = re.compile(
    r"(?:不对劲|用完了|用光了|耗尽|掉得(?:太|好)快|扣得(?:太|好)快|缩水|降智|被限额|只剩\s*\d+%|就剩\s*\d+%|还剩\s*\d+%)",
    re.IGNORECASE,
)

# Help-seeking / routine personal timer questions (suppressed unless strong confirmation exists)
_QUESTION_RE = re.compile(
    r"(?:什么时候重置|几点重置|多久重置|怎么重置|如何重置|为啥没重置|为什么没重置|求问.*重置|请问.*重置|\bwhen\s+does\s+(?:my|the)\b.{0,50}\breset\b|\bhow\s+(?:do\s+i|to|often\s+does)\b.{0,50}\breset\b|\bwhy\s+didn'?t\s+my\b.{0,50}\breset\b)",
    re.IGNORECASE,
)

_CONFIRMATION_RE = re.compile(
    r"(?:宣布|公告|已重置|已经重置|刚重置|刚刚重置|突然重置|又重置|再次重置|重置(?:gemini|codex|额度|配额|限额|周限|周额度|\s){0,10}(?:了|啦)|"
    r"回满了|已回满|发重置卡|领重置卡|已到账|已生效|"
    r"is\s+done|has\s+been\s+reset|resetting\s+.{0,20}\bfor\s+everyone\b|reset\s+complete|we\s+have\s+reset)",
    re.IGNORECASE,
)


def strip_html(raw: str | None) -> str:
    if not raw:
        return ""
    text = html.unescape(raw)
    text = _TAG_RE.sub(" ", text)
    return clean_text(text)


def clean_text(raw: str | None, max_len: int = 0) -> str:
    if not raw:
        return ""
    text = _CTRL_RE.sub("", raw)
    text = _WS_RE.sub(" ", text).strip()
    if max_len > 0 and len(text) > max_len:
        return text[: max_len - 1].rstrip() + "…"
    return text


def extract_tweet_id(*texts: str | None) -> str | None:
    for raw in texts:
        if not raw:
            continue
        m = _TWEET_ID_RE.search(raw)
        if m:
            return m.group(1)
    return None


def normalize_url(url: str | None) -> str:
    if not url:
        return ""
    raw = url.strip()
    if not raw:
        return ""
    try:
        parsed = urlparse(raw)
    except ValueError:
        return raw
    if not parsed.scheme or not parsed.netloc:
        return raw
    host = parsed.netloc.lower()
    if host.startswith("www."):
        host = host[4:]
    if host in ("twitter.com", "mobile.twitter.com", "mobile.x.com", "fxtwitter.com", "vxtwitter.com"):
        host = "x.com"
    path = parsed.path.rstrip("/") or "/"
    filtered_q = [
        (k, v)
        for k, v in parse_qsl(parsed.query, keep_blank_values=False)
        if not any(k.lower() == p or k.lower().startswith(p) for p in _TRACKING_QUERY_PREFIXES)
    ]
    query = urlencode(sorted(filtered_q))
    return urlunparse((parsed.scheme.lower(), host, path, "", query, ""))


def detect_product(text: str, default_product: Product | None = None) -> Product:
    has_codex = bool(_CODEX_RE.search(text))
    has_ag = bool(_ANTIGRAVITY_RE.search(text))
    if has_codex and has_ag:
        return "both"
    if has_codex:
        return "codex"
    if has_ag:
        return "antigravity"
    if default_product and default_product != "unknown":
        return default_product
    return "unknown"


@dataclass(slots=True)
class MatchOutcome:
    matched: bool
    product: Product
    confidence: Confidence = "low"
    reasons: list[str] = field(default_factory=list)


def match_reset_announcement(
    *,
    title: str,
    summary: str = "",
    tier: Tier = "community",
    default_product: Product | None = None,
) -> MatchOutcome:
    """Evaluate whether a title+summary announces a Codex / Antigravity quota reset."""
    combined = f"{title}\n{summary}".strip()
    if not combined:
        return MatchOutcome(False, "unknown")

    if tier == "community":
        # Reject third-party API relay ads, giveaways, group buys, and trading threads immediately
        if _NEGATIVE_PROMO_RE.search(combined):
            return MatchOutcome(False, "unknown", reasons=["negative_promo"])
        # Community posts must name the target product in the title (not merely in a model list in the body)
        product = detect_product(title, default_product=default_product)
    else:
        product = detect_product(combined, default_product=default_product)

    if product == "unknown":
        return MatchOutcome(False, "unknown")

    title_strong = [name for name, pat in _STRONG_RESET_PHRASES if pat.search(title)]
    strong_hits = [name for name, pat in _STRONG_RESET_PHRASES if pat.search(combined)]
    title_has_action = bool(_GENERIC_RESET_ACTION_RE.search(title))
    title_has_quota = bool(_QUOTA_CONTEXT_RE.search(title))
    has_action = bool(_GENERIC_RESET_ACTION_RE.search(combined))
    has_quota = bool(_QUOTA_CONTEXT_RE.search(combined))
    has_global = bool(_GLOBAL_SIGNAL_RE.search(combined))
    title_has_confirm = bool(_CONFIRMATION_RE.search(title))
    has_confirm = bool(_CONFIRMATION_RE.search(combined))

    if _NEGATIVE_TECH_RE.search(combined) and not strong_hits:
        return MatchOutcome(False, product, reasons=["negative_tech"])

    if tier == "community":
        # Community threads must signal a reset in the title itself (avoids casual body mentions like "昨天才重置的")
        if not title_strong and not (title_has_action and title_has_quota):
            return MatchOutcome(False, product, reasons=["no_reset_in_title"])
        # Suppress personal Q&A questions without actual confirmation
        if _QUESTION_RE.search(title) and not has_confirm:
            return MatchOutcome(False, product, reasons=["question_post"])
        # Suppress personal quota-burn rants unless the title clearly confirms a fresh reset
        if _NEGATIVE_RANT_RE.search(title) and not title_has_confirm:
            return MatchOutcome(False, product, reasons=["personal_rant"])

    reasons: list[str] = []
    if strong_hits:
        reasons.extend(strong_hits)
    elif has_action and has_quota:
        reasons.append("action_and_quota")
    else:
        return MatchOutcome(False, product)

    if has_global:
        reasons.append("global_signal")
    if has_confirm:
        reasons.append("confirmation_signal")

    # Confidence scoring
    if tier == "official":
        confidence: Confidence = "high" if (strong_hits or has_global or has_confirm) else "medium"
    else:
        if title_strong and (has_global or has_confirm):
            confidence = "high"
        elif title_strong and not _NEGATIVE_RANT_RE.search(combined):
            confidence = "medium"
        else:
            # Weak or complaint-like community mention -> low (filtered out by default min_confidence=medium)
            confidence = "low"

    return MatchOutcome(True, product, confidence=confidence, reasons=reasons)
