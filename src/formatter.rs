use std::str::FromStr;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use regex::Regex;

use crate::models::{event_kind_label, parse_iso_utc, truncate_chars, ResetEvent};

const MAX_QQ_TEXT_LEN: usize = 1200;

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://\S+|\b(?:pic\.twitter\.com|t\.co|x\.com|twitter\.com|fxtwitter\.com|vxtwitter\.com|github\.com|youtu\.be|bit\.ly)/\S+)",
        )
        .expect("valid url regex")
    })
}

/// Aggressive fallback scrubber used only when QQ rejects a message for containing URL/domain text.
pub fn strip_all_domains_for_qq(text: &str) -> String {
    static DOMAIN_RE: OnceLock<Regex> = OnceLock::new();
    let re = DOMAIN_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://\S+|\b(?:[a-z0-9-]+\.)+(?:com|org|net|io|ai|co|dev|app|gg|me|cn|uk|de|jp|tv|in|news|do|ly|be)(?:/\S*)?)",
        )
        .expect("valid domain regex")
    });
    re.replace_all(text, "[链接已省略]").into_owned()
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

pub fn format_local_time(dt: DateTime<Utc>, tz_name: &str) -> String {
    let tz = get_zone(tz_name);
    let local = dt.with_timezone(&tz);
    let label = if tz_name == "Asia/Shanghai" {
        "北京时间"
    } else {
        tz_name
    };
    format!("{} ({label})", local.format("%Y-%m-%d %H:%M"))
}

fn strip_urls(text: &str) -> String {
    let cleaned = url_regex().replace_all(text, "");
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_qq(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    let head = truncate_chars(text, max_len.saturating_sub(1));
    format!("{}…", head.trim_end())
}

pub fn format_event_message(event: &ResetEvent, tz_name: &str, url_mode: &str) -> String {
    let prod_label = event.product.label();
    let tier_label = event.tier.label_zh();
    let kind_label = event_kind_label(&event.event_kind);

    let mut lines: Vec<String> = Vec::with_capacity(8);
    lines.push(format!("【{prod_label} 额度重置 · {tier_label}】"));

    let mut status_line = format!("状态：{kind_label}");
    if !event.scope.is_empty() {
        status_line.push_str(&format!(" | 范围：{}", event.scope));
    }
    lines.push(status_line);

    let time_prefix = if event.published_is_fallback {
        "收录时间"
    } else {
        "时间"
    };
    lines.push(format!(
        "{time_prefix}：{}",
        format_local_time(event.published_at, tz_name)
    ));

    if let Some(target_at) = event.extra.get("target_at").and_then(|v| v.as_str()) {
        if let Some(tdt) = parse_iso_utc(Some(target_at)) {
            lines.push(format!("预计：{}", format_local_time(tdt, tz_name)));
        }
    }

    let mut title = event.title.trim().to_string();
    let mut summary = event.summary.trim().to_string();
    if url_mode == "omit" {
        title = strip_urls(&title);
        summary = strip_urls(&summary);
    }

    if !title.is_empty() {
        lines.push(format!("标题：{}", truncate_chars(&title, 180)));
    }
    if !summary.is_empty() && summary != title {
        lines.push(format!("摘要：{}", truncate_chars(&summary, 420)));
    }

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
    lines.push(format!("来源：{source_text}"));

    if url_mode == "raw" {
        let primary_url = if !event.url.is_empty() {
            event.url.as_str()
        } else {
            event.original_url.as_str()
        };
        if !primary_url.is_empty() {
            let link_label = if event.attribution == "AIHOT" {
                "AIHOT"
            } else {
                "链接"
            };
            lines.push(format!("{link_label}：{primary_url}"));
        }
        if !event.original_url.is_empty() && event.original_url != primary_url {
            lines.push(format!("原文：{}", event.original_url));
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
            lines.push(format!("参考：{}", refs.join("；")));
        }
    }

    truncate_qq(&lines.join("\n"), MAX_QQ_TEXT_LEN)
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
        let mut title = ev.title.trim().to_string();
        if url_mode == "omit" {
            title = strip_urls(&title);
        }
        let title_short = truncate_chars(&title, 90);
        let mut item = format!(
            "{}. [{prod}·{tier}·{kind}] {title_short}\n   {t_str} · {}",
            idx + 1,
            ev.source_label
        );
        if url_mode == "raw" {
            let link = if !ev.url.is_empty() {
                ev.url.as_str()
            } else {
                ev.original_url.as_str()
            };
            if !link.is_empty() {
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
