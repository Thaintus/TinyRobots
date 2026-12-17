use std::str::FromStr;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use regex::Regex;

use crate::models::{event_kind_label, parse_iso_utc, truncate_chars, ResetEvent};

const MAX_QQ_TEXT_LEN: usize = 1200;

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)https?://\S+").expect("valid url regex"))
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
