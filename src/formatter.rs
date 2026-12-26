use std::str::FromStr;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use regex::{Captures, Regex};

use crate::models::{
    collapse_whitespace, event_kind_label, parse_iso_utc, truncate_chars, ResetEvent,
};

const MAX_QQ_TEXT_LEN: usize = 1200;

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:pic\.twitter\.com|t\.co|x\.com|twitter\.com|fxtwitter\.com|vxtwitter\.com|github\.com|youtu\.be|bit\.ly)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+)",
        )
        .expect("valid url regex")
    })
}

fn short_media_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://(?:t\.co|pic\.twitter\.com)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:t\.co|pic\.twitter\.com)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+)",
        )
        .expect("valid short media url regex")
    })
}

fn qq_defang_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://([a-z0-9.-]+)|(?-u:\b)((?:[a-z0-9-]+\.)+(?:com|org|net|io|ai|co|dev|app|gg|me|cn|uk|de|jp|tv|in|news|do|ly|be|xyz|cc|sh|to|info|site|tech|page))(?-u:\b))",
        )
        .expect("valid defang domain regex")
    })
}

fn qq_strip_domain_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:[a-z0-9-]+\.)+(?:com|org|net|io|ai|co|dev|app|gg|me|cn|uk|de|jp|tv|in|news|do|ly|be|xyz|cc|sh|to|info|site|tech|page)(?-u:\b)(?::\d+)?(?:/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]*)?)",
        )
        .expect("valid strip domain regex")
    })
}

/// Defang URLs/domains for QQ (`https://x.com/a/b` -> `x[.]com/a/b`) while preserving version
/// numbers (`GPT-6.3`), code identifiers (`Cargo.toml`, `s.to_string()`), CJK prose, and nested URLs.
pub fn defang_urls_for_qq(text: &str) -> String {
    qq_defang_regex()
        .replace_all(text, |caps: &Captures<'_>| {
            let host = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str())
                .unwrap_or("");
            host.replace('.', "[.]")
        })
        .into_owned()
}

/// Aggressive fallback scrubber used only when QQ rejects a message for containing URL/domain text.
pub fn strip_all_domains_for_qq(text: &str) -> String {
    qq_strip_domain_regex()
        .replace_all(text, "[链接已省略]")
        .into_owned()
}

/// Count CJK Unified Ideographs in `text`.
pub fn cjk_char_count(text: &str) -> usize {
    text.chars()
        .filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c) || ('\u{3400}'..='\u{4DBF}').contains(c))
        .count()
}

/// Returns true if `text` contains at least one CJK Unified Ideograph.
pub fn contains_cjk(text: &str) -> bool {
    cjk_char_count(text) > 0
}

fn is_english_prose_word(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "a" | "an"
            | "the"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "will"
            | "would"
            | "can"
            | "could"
            | "should"
            | "may"
            | "might"
            | "we"
            | "you"
            | "i"
            | "it"
            | "they"
            | "them"
            | "our"
            | "your"
            | "my"
            | "their"
            | "this"
            | "that"
            | "these"
            | "those"
            | "and"
            | "or"
            | "but"
            | "not"
            | "if"
            | "when"
            | "how"
            | "what"
            | "why"
            | "for"
            | "with"
            | "from"
            | "into"
            | "about"
            | "all"
            | "every"
            | "just"
            | "now"
            | "also"
            | "here"
            | "there"
            | "back"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "up"
            | "out"
            | "some"
            | "any"
            | "more"
            | "few"
            | "single"
    )
}

/// Heuristic check for whether a reset title/summary needs Simplified Chinese translation.
/// Avoids wasting LLM calls on Chinese text that merely embeds multiple product/model names
/// (e.g. `"Antigravity Claude Opus 4.5 / Gemini 3 Pro 额度重置"`).
pub fn needs_zh_translation(text: &str) -> bool {
    let cleaned = strip_urls(text);
    let mut cjk = 0usize;
    let mut latin = 0usize;
    let mut latin_words = 0usize;
    let mut lower_words = 0usize;
    let mut prose_words = 0usize;
    let mut word_buf = [0u8; 24];
    let mut cur_word_len = 0usize;
    let mut cur_all_lower = true;

    let flush_word = |len: &mut usize,
                      all_lower: &mut bool,
                      buf: &[u8; 24],
                      lw: &mut usize,
                      low_w: &mut usize,
                      pw: &mut usize| {
        if *len == 0 {
            return;
        }
        if *len >= 2 {
            *lw += 1;
            if *all_lower {
                *low_w += 1;
            }
        }
        if *len <= buf.len() {
            if let Ok(w) = std::str::from_utf8(&buf[..*len]) {
                if is_english_prose_word(w) {
                    *pw += 1;
                }
            }
        }
        *len = 0;
        *all_lower = true;
    };

    for c in cleaned.chars() {
        if ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c) {
            cjk += 1;
            flush_word(
                &mut cur_word_len,
                &mut cur_all_lower,
                &word_buf,
                &mut latin_words,
                &mut lower_words,
                &mut prose_words,
            );
        } else if c.is_ascii_alphabetic() {
            latin += 1;
            if !c.is_ascii_lowercase() {
                cur_all_lower = false;
            }
            if cur_word_len < word_buf.len() {
                word_buf[cur_word_len] = (c as u8).to_ascii_lowercase();
            }
            cur_word_len += 1;
        } else {
            flush_word(
                &mut cur_word_len,
                &mut cur_all_lower,
                &word_buf,
                &mut latin_words,
                &mut lower_words,
                &mut prose_words,
            );
        }
    }
    flush_word(
        &mut cur_word_len,
        &mut cur_all_lower,
        &word_buf,
        &mut latin_words,
        &mut lower_words,
        &mut prose_words,
    );

    if latin < 6 {
        return false;
    }
    if cjk == 0 {
        return latin_words >= 2;
    }
    // Mixed CJK + Latin: require English sentence prose (lowercase English words or prose function
    // words), so Chinese titles embedding capitalized model/product names stay untouched.
    latin_words >= 4 && latin >= cjk.saturating_mul(2) && (lower_words >= 3 || prose_words >= 2)
}

/// Best direct link to the original post (e.g. X tweet / V2EX topic / original article),
/// preferring `original_url`, then reconstructing the X status link from `tweet_id`, then `url`.
pub fn event_original_post_url(event: &ResetEvent) -> Option<String> {
    let orig = event.original_url.trim();
    if !orig.is_empty() {
        return Some(orig.to_string());
    }
    if let Some(tid) = event
        .tweet_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let handle = event.author.trim().trim_start_matches('@');
        if !handle.is_empty() && handle.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(format!("https://x.com/{handle}/status/{tid}"));
        }
        return Some(format!("https://x.com/i/status/{tid}"));
    }
    let fallback = event.url.trim();
    if !fallback.is_empty() {
        return Some(fallback.to_string());
    }
    None
}

pub fn get_zone(tz_name: &str) -> Tz {
    let name = tz_name.trim();
    if let Ok(tz) = Tz::from_str(name) {
        return tz;
    }
    match name {
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Hong_Kong" | "Asia/Taipei" | "PRC" => {
            Tz::Asia__Shanghai
        }
        _ => Tz::UTC,
    }
}

pub fn format_local_time_tz(dt: DateTime<Utc>, tz: Tz, tz_name: &str) -> String {
    let local = dt.with_timezone(&tz);
    let label = if tz_name == "Asia/Shanghai" {
        "北京时间"
    } else {
        tz_name
    };
    format!("{} ({label})", local.format("%Y-%m-%d %H:%M"))
}

pub fn format_local_time(dt: DateTime<Utc>, tz_name: &str) -> String {
    format_local_time_tz(dt, get_zone(tz_name), tz_name)
}

pub fn strip_urls(text: &str) -> String {
    let cleaned = url_regex().replace_all(text, "");
    collapse_whitespace(&cleaned)
}

pub fn clean_event_body_text(text: &str, url_mode: &str) -> String {
    if url_mode == "omit" {
        strip_urls(text)
    } else {
        let cleaned = short_media_url_regex().replace_all(text, "");
        collapse_whitespace(&cleaned)
    }
}

fn truncate_qq(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    let head = truncate_chars(text, max_len.saturating_sub(1));
    format!("{}…", head.trim_end())
}

fn extra_str<'a>(event: &'a ResetEvent, key: &str) -> Option<&'a str> {
    event
        .extra
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn push_bilingual_field(
    lines: &mut Vec<String>,
    label: &str,
    raw: &str,
    zh_opt: Option<&str>,
    en_opt: Option<&str>,
    max_primary: usize,
    max_orig: usize,
) {
    if raw.is_empty() {
        return;
    }
    if let Some(zh) = zh_opt.filter(|s| !s.is_empty() && *s != raw) {
        lines.push(format!("{label}：{}", truncate_chars(zh, max_primary)));
        lines.push(format!("（原文：{}）", truncate_chars(raw, max_orig)));
    } else if let Some(en) = en_opt.filter(|s| !s.is_empty() && *s != raw) {
        lines.push(format!("{label}：{}", truncate_chars(raw, max_primary)));
        lines.push(format!("（原文：{}）", truncate_chars(en, max_orig)));
    } else {
        lines.push(format!("{label}：{}", truncate_chars(raw, max_primary)));
    }
}

pub fn format_event_message(event: &ResetEvent, tz_name: &str, url_mode: &str) -> String {
    let prod_label = event.product.label();
    let tier_label = event.tier.label_zh();
    let kind_label = event_kind_label(&event.event_kind);

    let mut head: Vec<String> = Vec::with_capacity(4);
    head.push(format!("【{prod_label} 额度重置 · {tier_label}】"));

    let mut status_line = format!("状态：{kind_label}");
    if !event.scope.is_empty() {
        status_line.push_str(&format!(" | 范围：{}", event.scope));
    }
    head.push(status_line);

    let time_prefix = if event.published_is_fallback {
        "收录时间"
    } else {
        "时间"
    };
    head.push(format!(
        "{time_prefix}：{}",
        format_local_time(event.published_at, tz_name)
    ));

    if let Some(target_at) = event.extra.get("target_at").and_then(|v| v.as_str()) {
        if let Some(tdt) = parse_iso_utc(Some(target_at)) {
            head.push(format!("预计：{}", format_local_time(tdt, tz_name)));
        }
    }

    let title = clean_event_body_text(&event.title, url_mode);
    let summary = clean_event_body_text(&event.summary, url_mode);
    let title_zh = extra_str(event, "title_zh").map(|s| clean_event_body_text(s, url_mode));
    let title_en = extra_str(event, "title_en").map(|s| clean_event_body_text(s, url_mode));
    let summary_zh = extra_str(event, "summary_zh").map(|s| clean_event_body_text(s, url_mode));
    let summary_en = extra_str(event, "summary_en").map(|s| clean_event_body_text(s, url_mode));

    let mut tail: Vec<String> = Vec::with_capacity(2);
    let mut source_text = event.source_label.clone();
    if !event.author.is_empty() && !source_text.contains(&event.author) {
        source_text.push_str(&format!(" ({})", event.author));
    }
    if !event.attribution.is_empty()
        && !source_text
            .to_lowercase()
            .contains(&event.attribution.to_lowercase())
    {
        source_text.push_str(&format!(" · via {}", event.attribution));
    }
    tail.push(format!("来源：{source_text}"));

    if url_mode == "raw" {
        if let Some(post_url) = event_original_post_url(event) {
            tail.push(format!("参考：{post_url}"));
        }
    } else {
        let mut refs: Vec<String> = Vec::new();
        if let Some(tid) = event.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            refs.push(format!("X 推文 ID {tid}"));
        }
        if event.attribution == "AIHOT" {
            refs.push("可在 AIHOT 站内检索标题查看原文".to_string());
        }
        if !refs.is_empty() {
            tail.push(format!("参考：{}", refs.join("；")));
        }
    }

    let build_with_summary_cap = |sum_primary_cap: usize, sum_orig_cap: usize| -> String {
        let mut lines: Vec<String> = Vec::with_capacity(head.len() + 4 + tail.len());
        lines.extend(head.iter().cloned());
        push_bilingual_field(
            &mut lines,
            "标题",
            &title,
            title_zh.as_deref(),
            title_en.as_deref(),
            180,
            180,
        );
        if !summary.is_empty() && summary != title && sum_primary_cap > 0 {
            push_bilingual_field(
                &mut lines,
                "摘要",
                &summary,
                summary_zh.as_deref(),
                summary_en.as_deref(),
                sum_primary_cap,
                sum_orig_cap,
            );
        }
        lines.extend(tail.iter().cloned());
        lines.join("\n")
    };

    // Preserve 来源 & 参考 tail intact by trimming summary caps before resorting to hard truncation.
    let mut last = build_with_summary_cap(360, 360);
    if last.chars().count() <= MAX_QQ_TEXT_LEN {
        return last;
    }
    for (p_cap, o_cap) in [(220, 220), (140, 140), (80, 80), (0, 0)] {
        let candidate = build_with_summary_cap(p_cap, o_cap);
        if candidate.chars().count() <= MAX_QQ_TEXT_LEN {
            return candidate;
        }
        last = candidate;
    }
    truncate_qq(&last, MAX_QQ_TEXT_LEN)
}

pub fn format_latest_digest(events: &[ResetEvent], tz_name: &str, url_mode: &str) -> String {
    if events.is_empty() {
        return "暂无已记录的 Codex / Antigravity 重置消息。".to_string();
    }
    let mut lines: Vec<String> = Vec::with_capacity(events.len() + 1);
    lines.push(format!("最近 {} 条重置记录：", events.len()));
    for (idx, ev) in events.iter().enumerate() {
        let prod = ev.product.label();
        let tier = ev.tier.label_zh();
        let kind = event_kind_label(&ev.event_kind);
        let t_str = format_local_time(ev.published_at, tz_name);
        let title_raw = clean_event_body_text(&ev.title, url_mode);
        let title_zh = extra_str(ev, "title_zh").map(|s| clean_event_body_text(s, url_mode));
        let title_display = match title_zh {
            Some(ref zh) if !zh.is_empty() && zh != &title_raw => {
                format!(
                    "{} ({})",
                    truncate_chars(zh, 60),
                    truncate_chars(&title_raw, 60)
                )
            }
            _ => truncate_chars(&title_raw, 90),
        };
        let mut item = format!(
            "{}. [{prod}·{tier}·{kind}] {title_display}\n   {t_str} · {}",
            idx + 1,
            ev.source_label
        );
        if url_mode == "raw" {
            if let Some(link) = event_original_post_url(ev) {
                item.push_str(&format!("\n   {link}"));
            }
        } else if let Some(tid) = ev.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            item.push_str(&format!(" (推文 {tid})"));
        }
        lines.push(item);
    }
    truncate_qq(&lines.join("\n"), MAX_QQ_TEXT_LEN)
}

/// Convert Markdown-flavored LLM output into clean, phone-readable plain text for QQ `msg_type=0`.
/// Preserves technical commands/code clearly without raw `###`, `**`, `` ` ``, or triple-backtick fences.
pub fn render_qq_plain_text(text: &str) -> String {
    static HEADING_RE: OnceLock<Regex> = OnceLock::new();
    static BOLD_STAR_RE: OnceLock<Regex> = OnceLock::new();
    static BOLD_UNDER_RE: OnceLock<Regex> = OnceLock::new();
    static INLINE_CODE_RE: OnceLock<Regex> = OnceLock::new();
    static MD_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static LIST_RE: OnceLock<Regex> = OnceLock::new();
    static HR_RE: OnceLock<Regex> = OnceLock::new();
    static MULTI_NL_RE: OnceLock<Regex> = OnceLock::new();

    let heading_re =
        HEADING_RE.get_or_init(|| Regex::new(r"^\s*#{1,6}\s+(.+?)\s*#*$").expect("regex"));
    let bold_star_re =
        BOLD_STAR_RE.get_or_init(|| Regex::new(r"\*\*([^*\n]+?)\*\*").expect("regex"));
    let bold_under_re = BOLD_UNDER_RE.get_or_init(|| {
        Regex::new(r"(^|[\s，。！？；：(\[（【])__((?:[^_\n]|_[^_\n])+?)__").expect("regex")
    });
    let inline_code_re = INLINE_CODE_RE.get_or_init(|| Regex::new(r"`([^`\n]+?)`").expect("regex"));
    let md_link_re = MD_LINK_RE
        .get_or_init(|| Regex::new(r"\[([^\]\n]+?)\]\((https?://[^)\s]+)\)").expect("regex"));
    let list_re = LIST_RE.get_or_init(|| Regex::new(r"^(\s*)[-*]\s+").expect("regex"));
    let hr_re = HR_RE.get_or_init(|| Regex::new(r"^\s*[-*_]{3,}\s*$").expect("regex"));
    let multi_nl_re = MULTI_NL_RE.get_or_init(|| Regex::new(r"\n{3,}").expect("regex"));

    let normalized: std::borrow::Cow<'_, str> = if text.contains("\r\n") {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                let lang = rest.trim();
                if !lang.is_empty() && lang.len() <= 20 {
                    out_lines.push(format!("〔{lang}〕"));
                }
            } else {
                in_fence = false;
            }
            continue;
        }
        if in_fence {
            if raw_line.trim().is_empty() {
                out_lines.push(String::new());
            } else {
                out_lines.push(format!("  {raw_line}"));
            }
            continue;
        }

        if (trimmed.len() >= 3
            && (trimmed.starts_with('-') || trimmed.starts_with('*') || trimmed.starts_with('_')))
            && hr_re.is_match(raw_line)
        {
            out_lines.push("────────".to_string());
            continue;
        }

        let mut line: std::borrow::Cow<'_, str> = if trimmed.starts_with('#') {
            if let Some(caps) = heading_re.captures(raw_line) {
                std::borrow::Cow::Owned(format!("【{}】", caps[1].trim()))
            } else {
                std::borrow::Cow::Borrowed(raw_line)
            }
        } else if trimmed.starts_with('-') || trimmed.starts_with('*') {
            list_re.replace(raw_line, "$1• ")
        } else {
            std::borrow::Cow::Borrowed(raw_line)
        };

        // Guard each regex with a cheap byte check so plain lines allocate zero times
        if line.contains("](") {
            if let std::borrow::Cow::Owned(next) = md_link_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains("**") {
            if let std::borrow::Cow::Owned(next) = bold_star_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains("__") {
            if let std::borrow::Cow::Owned(next) = bold_under_re.replace_all(&line, "$1$2") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains('`') {
            if let std::borrow::Cow::Owned(next) = inline_code_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        out_lines.push(line.trim_end().to_string());
    }

    multi_nl_re
        .replace_all(&out_lines.join("\n"), "\n\n")
        .trim()
        .to_string()
}
