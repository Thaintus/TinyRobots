use std::sync::OnceLock;

use regex::{Regex, RegexSet};
use url::Url;

use crate::models::{Confidence, Product, Tier};

const TRACKING_QUERY_PREFIXES: &[&str] = &["utm_", "fbclid", "gclid", "ref", "s", "t", "si"];

const STRONG_PHRASE_NAMES: &[&str] = &[
    "en_reset_everyone",
    "en_quota_reset",
    "en_banked_reset",
    "en_reset_again",
    "en_reset_landing",
    "en_we_reset",
    "zh_global_reset",
    "zh_quota_reset",
    "zh_reset_quota",
    "zh_reset_card",
    "zh_reset_done",
];

const OFFICIAL_STRONG_NAMES: &[&str] = &["en_official_back_100", "en_official_reset_live"];

struct MatcherRegexes {
    tag: Regex,
    tweet_id: Regex,
    codex: Regex,
    antigravity: Regex,
    strong_phrases: RegexSet,
    official_strong_phrases: RegexSet,
    generic_action: Regex,
    quota_context: Regex,
    global_signal: Regex,
    negative_tech: Regex,
    negative_promo: Regex,
    negative_rant: Regex,
    question: Regex,
    confirmation: Regex,
}

fn rx() -> &'static MatcherRegexes {
    static RX: OnceLock<MatcherRegexes> = OnceLock::new();
    RX.get_or_init(|| {
        let clause = r"[^，。！？；,.\n]";
        let strong_patterns = [
            r"(?i)\breset(?:ting|s)?\b[^.!?\n]{0,45}\b(?:everyone|all\s+users|all\s+paid|global(?:ly)?|weekly\s+limit|usage\s+limit|rate\s+limit|quota|credit|gemini\s+quota|codex)\b".to_string(),
            r"(?i)\b(?:quota|usage\s+limit(?:s)?|rate\s+limit(?:s)?|weekly\s+limit(?:s)?|cap(?:s)?)\b[^.!?\n]{0,30}\b(?:has\s+been\s+|is\s+|was\s+|were\s+|will\s+be\s+)?(?:reset(?:ting)?|refreshed|cleared|wiped|restored|lifted)\b".to_string(),
            r"(?i)\b(?:banked\s+(?:quota\s+)?reset(?:s)?|reset\s+credit(?:s)?|bonus\s+(?:quota|credit(?:s)?)|extra\s+reset)\b".to_string(),
            r"(?i)\b(?:reset(?:ting)?\s+again|reset\s+is\s+(?:done|complete|live|rolling\s+out))\b".to_string(),
            r"(?i)\breset\s+land(?:s|ed|ing)\b".to_string(),
            r"(?i)\bwe\s+reset(?:\s+again)?\b".to_string(),
            format!(r"(?i)(?:全员|全体|所有人|所有用户|全部用户|全局|统一|官方){clause}{{0,16}}(?:重置|回满|清零|刷新|补偿){clause}{{0,10}}(?:额度|配额|限额|用量|次数|gemini|codex)?"),
            format!(r"(?i)(?:额度|配额|限额|用量|周额度|周限|gemini\s*额度|codex\s*额度){clause}{{0,8}}(?:已|已经|即将|将|再次|又|突然|提前|全面|全额|立即|好像)?(?:重置|回满|清零|恢复|刷新|双倍|翻倍)"),
            format!(r"(?i)(?:重置|清零|回满|刷新|补偿){clause}{{0,10}}(?:gemini\s*|codex\s*)?(?:额度|配额|限额|用量|周额度|周限|重置卡)"),
            r"(?:额度重置卡|重置卡|重置额度)".to_string(),
            format!(r"(?i)(?:codex|antigravity|反重力){clause}{{0,10}}(?:又|已经|刚|刚刚|突然|提前|全面|全员|再次)重置(?:了|啦|！|!)?"),
        ];
        let strong_phrases = RegexSet::new(&strong_patterns).unwrap();
        let official_strong_phrases = RegexSet::new([
            r"(?i)\bback\s+to\s+100%",
            r"(?i)\breset\s+(?:is\s+)?(?:live|done|complete|out)\b",
        ])
        .unwrap();

        MatcherRegexes {
            tag: Regex::new(r"<[^>]+>").unwrap(),
            tweet_id: Regex::new(
                r"(?i)(?:https?://)?(?:www\.|mobile\.)?(?:x\.com|twitter\.com|fxtwitter\.com|vxtwitter\.com|nitter\.[^/]+)/[^/\s]+/status/(\d+)",
            )
            .unwrap(),
            codex: Regex::new(r"(?i)(?:\bcodex\b|gpt-[\d.]+-codex|@thsottiaux\b|thsottiaux)")
                .unwrap(),
            antigravity: Regex::new(
                r"(?i)(?:\bantigravity\b|google\s+antigravity|反重力|@_mohansolo\b|_mohansolo)",
            )
            .unwrap(),
            strong_phrases,
            official_strong_phrases,
            generic_action: Regex::new(
                r"(?i)(?:\breset(?:ting|s)?\b|\brefresh(?:ed|ing)?\b|\brefill(?:ed|ing)?\b|重置|清零|回满|补偿|翻倍|双倍)",
            )
            .unwrap(),
            quota_context: Regex::new(
                r"(?i)(?:\bquota(?:s)?\b|\brate[- ]?limit(?:s)?\b|\busage\s+limit(?:s)?\b|\bweekly\s+limit(?:s)?\b|\blimit(?:s)?\b|\bcredit(?:s)?\b|\bcap(?:s)?\b|额度|配额|限额|用量|周额度|周限|次数|积分)",
            )
            .unwrap(),
            global_signal: Regex::new(
                r"(?i)(?:\beveryone\b|\ball\s+users\b|\ball\s+paid\b|\bglobal(?:ly)?\b|\bofficial(?:ly)?\b|\bannounced?\b|\brolling\s+out\b|\bplus\b|\bpro\b|\bultra\b|\bteam\b|\benterprise\b|全员|全体|所有人|所有用户|全部用户|全局|统一|官方|宣布|公告|全额|立即|提前|已到账|已生效|实测|大家|全站)",
            )
            .unwrap(),
            negative_tech: Regex::new(
                r"(?i)(?:\bgit\s+reset\b|\bhard\s+reset\b|\bsoft\s+reset\b|\bfactory\s+reset\b|\bpassword\s+reset\b|\breset\s+(?:your\s+)?password\b|\bcss\s+reset\b|\breset\s+branch\b|\breset\s+config\b|\breset\s+settings?\b|\breset\s+session\b|\breset\s+state\b|\breset\s+button\b|\breset\s+cache\b|重置密码|重置配置|重置设置|重置系统|重置环境|重置网络|重置缓存|重置会话|重置\s*api\s*key|恢复出厂)",
            )
            .unwrap(),
            negative_promo: Regex::new(
                r"(?i)(?:中转站|自建站|公益站|api\s*站|我是.{0,12}站长|1\s*[:：]\s*1\s*充|按量计费|首次?充值|先测再充|先白嫖|注册送|注册赠送|邀请码|优惠码|兑换码|拼车|合租|发卡|代充|出号|收号|卖号|出闲置|抽奖|联系客服|核对即到|加.{0,6}(?:qq|微信|tg|电报)\s*群|\baff\b|[¥￥]\s*\d+|\d+\s*刀\s*(?:额度|余额)|分组齐全|模型广场|多路上游|单线路|满血渠道|本周福利)",
            )
            .unwrap(),
            negative_rant: Regex::new(
                r"(?i)(?:不对劲|用完了|用光了|耗尽|掉得(?:太|好)快|扣得(?:太|好)快|缩水|降智|被限额|只剩\s*\d+%|就剩\s*\d+%|还剩\s*\d+%)",
            )
            .unwrap(),
            question: Regex::new(
                r"(?i)(?:什么时候重置|几点重置|多久重置|怎么重置|如何重置|为啥没重置|为什么没重置|求问.*重置|请问.*重置|\bwhen\s+does\s+(?:my|the)\b.{0,50}\breset\b|\bhow\s+(?:do\s+i|to|often\s+does)\b.{0,50}\breset\b|\bwhy\s+didn'?t\s+my\b.{0,50}\breset\b)",
            )
            .unwrap(),
            confirmation: Regex::new(
                r"(?i)(?:宣布|公告|已重置|已经重置|刚重置|刚刚重置|突然重置|又重置|再次重置|重置(?:gemini|codex|额度|配额|限额|周限|周额度|\s){0,10}(?:了|啦)|回满了|已回满|发重置卡|领重置卡|已到账|已生效|is\s+done|has\s+been\s+reset|resetting\s+.{0,20}\bfor\s+everyone\b|reset\s+complete|we\s+have\s+reset)",
            )
            .unwrap(),
        }
    })
}

/// Single-pass control-char stripping, whitespace collapsing, and optional character capping.
pub fn clean_text(raw: &str, max_len: usize) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let cap_hint = if max_len > 0 {
        raw.len().min(max_len.saturating_mul(4))
    } else {
        raw.len()
    };
    let mut out = String::with_capacity(cap_hint);
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    for ch in raw.chars() {
        let code = ch as u32;
        if (code <= 0x08)
            || code == 0x0b
            || code == 0x0c
            || (0x0e..=0x1f).contains(&code)
            || code == 0x7f
        {
            continue;
        }
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if max_len > 0 && count >= max_len {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if max_len > 0 && count >= max_len {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }

    if truncated && max_len > 0 {
        // Keep exact `max_len - 1` chars + ellipsis semantics matching previous `clean_text`
        let keep = max_len.saturating_sub(1);
        let cut = out
            .char_indices()
            .nth(keep)
            .map(|(i, _)| i)
            .unwrap_or(out.len());
        let trimmed_len = out[..cut].trim_end().len();
        out.truncate(trimmed_len);
        out.push('…');
    }
    out
}

pub fn strip_html_capped(raw: &str, max_len: usize) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let decoded = html_escape::decode_html_entities(raw);
    let stripped = rx().tag.replace_all(&decoded, " ");
    clean_text(&stripped, max_len)
}

pub fn strip_html(raw: &str) -> String {
    strip_html_capped(raw, 0)
}

pub fn extract_tweet_id(texts: &[&str]) -> Option<String> {
    for raw in texts {
        if raw.is_empty() {
            continue;
        }
        if let Some(caps) = rx().tweet_id.captures(raw) {
            if let Some(m) = caps.get(1) {
                return Some(m.as_str().to_string());
            }
        }
    }
    None
}

pub fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let Some(host_raw) = parsed.host_str() else {
        return trimmed.to_string();
    };
    let mut host = host_raw.to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix("www.") {
        host = stripped.to_string();
    }
    if matches!(
        host.as_str(),
        "twitter.com" | "mobile.twitter.com" | "mobile.x.com" | "fxtwitter.com" | "vxtwitter.com"
    ) {
        host = "x.com".to_string();
    }
    let _ = parsed.set_host(Some(&host));

    let path = {
        let p = parsed.path().trim_end_matches('/');
        if p.is_empty() {
            "/".to_string()
        } else {
            p.to_string()
        }
    };
    parsed.set_path(&path);
    parsed.set_fragment(None);

    let mut pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, v)| {
            if v.is_empty() {
                return false;
            }
            let kl = k.to_ascii_lowercase();
            !TRACKING_QUERY_PREFIXES
                .iter()
                .any(|p| kl == *p || kl.starts_with(p))
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();
    if pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
        parsed.set_query(Some(&ser.finish()));
    }

    parsed.into()
}

pub fn detect_product(text: &str, default_product: Option<Product>) -> Product {
    let r = rx();
    let has_codex = r.codex.is_match(text);
    let has_ag = r.antigravity.is_match(text);
    if has_codex && has_ag {
        return Product::Both;
    }
    if has_codex {
        return Product::Codex;
    }
    if has_ag {
        return Product::Antigravity;
    }
    match default_product {
        Some(p) if p != Product::Unknown => p,
        _ => Product::Unknown,
    }
}

#[derive(Debug, Clone)]
pub struct MatchOutcome {
    pub matched: bool,
    pub product: Product,
    pub confidence: Confidence,
    pub reasons: Vec<String>,
}

impl MatchOutcome {
    fn rejected(product: Product, reason: Option<&str>) -> Self {
        Self {
            matched: false,
            product,
            confidence: Confidence::Low,
            reasons: reason.map(|r| vec![r.to_string()]).unwrap_or_default(),
        }
    }
}

pub fn match_reset_announcement(
    title: &str,
    summary: &str,
    tier: Tier,
    default_product: Option<Product>,
) -> MatchOutcome {
    let combined = format!("{title}\n{summary}").trim().to_string();
    if combined.is_empty() {
        return MatchOutcome::rejected(Product::Unknown, None);
    }
    let r = rx();

    let product = if tier == Tier::Community {
        if r.negative_promo.is_match(&combined) {
            return MatchOutcome::rejected(Product::Unknown, Some("negative_promo"));
        }
        detect_product(title, default_product)
    } else {
        detect_product(&combined, default_product)
    };
    if product == Product::Unknown {
        return MatchOutcome::rejected(Product::Unknown, None);
    }

    let neg_tech = r.negative_tech.is_match(&combined);
    let mut title_has_strong = false;

    if tier == Tier::Community {
        if neg_tech && !r.strong_phrases.is_match(&combined) {
            return MatchOutcome::rejected(product, Some("negative_tech"));
        }
        title_has_strong = r.strong_phrases.is_match(title);
        if !title_has_strong
            && !(r.generic_action.is_match(title) && r.quota_context.is_match(title))
        {
            return MatchOutcome::rejected(product, Some("no_reset_in_title"));
        }
        if r.question.is_match(title) && !r.confirmation.is_match(&combined) {
            return MatchOutcome::rejected(product, Some("question_post"));
        }
        if r.negative_rant.is_match(title) && !r.confirmation.is_match(title) {
            return MatchOutcome::rejected(product, Some("personal_rant"));
        }
    }

    let mut strong_hits: Vec<&'static str> = r
        .strong_phrases
        .matches(&combined)
        .into_iter()
        .map(|idx| STRONG_PHRASE_NAMES[idx])
        .collect();
    if tier == Tier::Official {
        for idx in r.official_strong_phrases.matches(&combined) {
            strong_hits.push(OFFICIAL_STRONG_NAMES[idx]);
        }
        if neg_tech && strong_hits.is_empty() {
            return MatchOutcome::rejected(product, Some("negative_tech"));
        }
    }

    let mut reasons: Vec<String> = Vec::new();
    if !strong_hits.is_empty() {
        reasons.extend(strong_hits.iter().map(|s| (*s).to_string()));
    } else if r.generic_action.is_match(&combined) && r.quota_context.is_match(&combined) {
        reasons.push("action_and_quota".to_string());
    } else {
        return MatchOutcome::rejected(product, None);
    }

    let has_global = r.global_signal.is_match(&combined);
    let has_confirm = r.confirmation.is_match(&combined);
    if has_global {
        reasons.push("global_signal".to_string());
    }
    if has_confirm {
        reasons.push("confirmation_signal".to_string());
    }

    let confidence = if tier == Tier::Official {
        if !strong_hits.is_empty() || has_global || has_confirm {
            Confidence::High
        } else {
            Confidence::Medium
        }
    } else if title_has_strong && (has_global || has_confirm) {
        Confidence::High
    } else if title_has_strong && !r.negative_rant.is_match(&combined) {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    MatchOutcome {
        matched: true,
        product,
        confidence,
        reasons,
    }
}

/// Infer a more specific `event_kind` from raw announcement text when an upstream feed
/// does not provide a structured kind field (e.g. raw X tweet evidence or RSS items).
pub fn infer_event_kind(text: &str) -> &'static str {
    static COMPLETED_RE: OnceLock<Regex> = OnceLock::new();
    static ROLLING_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEDULED_RE: OnceLock<Regex> = OnceLock::new();

    let comp = COMPLETED_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\bback\s+to\s+100%|\breset\s+landed\b|\breset\s+is\s+(?:done|complete|live)\b|\breset\s+complete\b|\bhas\s+been\s+reset\b|\bwe\s+have\s+reset\b|已重置|已经重置|刚重置|已回满|回满了|已到账|已生效)",
        )
        .expect("regex")
    });
    if comp.is_match(text) {
        return "completed";
    }
    let roll = ROLLING_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\brolling\s+out\b|\bresetting\b|正在重置|推送中|逐步生效)")
            .expect("regex")
    });
    if roll.is_match(text) {
        return "rolling_out";
    }
    let sched = SCHEDULED_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\breset\s+land(?:s|ing)\b|\btomorrow\b|\bwill\s+(?:be\s+)?reset\b|\bupcoming\b|即将重置|计划重置|将于|明天.*重置)",
        )
        .expect("regex")
    });
    if sched.is_match(text) {
        return "scheduled";
    }
    "announcement"
}
