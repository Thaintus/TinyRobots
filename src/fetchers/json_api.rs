use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{compact_fingerprint, opt_bool, opt_str, parse_timestamp};
use crate::matcher::{
    clean_text, extract_tweet_id, infer_event_kind, match_reset_announcement, normalize_url,
};
use crate::models::{Confidence, Product, ResetEvent};

fn dig<'a>(obj: &'a Value, dotted_path: &str) -> Option<&'a Value> {
    if dotted_path.trim().is_empty() {
        return Some(obj);
    }
    let mut cur = obj;
    for part in dotted_path.split('.') {
        if let Some(map) = cur.as_object() {
            cur = map.get(part)?;
        } else {
            let arr = cur.as_array()?;
            let idx: usize = part.parse().ok()?;
            cur = arr.get(idx)?;
        }
    }
    Some(cur)
}

fn value_as_text(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(map)) => map
            .get("zh-CN")
            .or_else(|| map.get("en"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let payload: Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
    let items_path = opt_str(source, "items_path").unwrap_or("");
    let items = dig(&payload, items_path)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let id_field = opt_str(source, "id_field").unwrap_or("id");
    let title_field = opt_str(source, "title_field").unwrap_or("title");
    let summary_field = opt_str(source, "summary_field").unwrap_or("summary");
    let url_field = opt_str(source, "url_field").unwrap_or("url");
    let time_field = opt_str(source, "time_field").unwrap_or("timestamp");
    let author_field = opt_str(source, "author_field").unwrap_or("author");
    let kind_field = opt_str(source, "kind_field").unwrap_or("type");
    let skip_filter = opt_bool(source, "skip_keyword_filter", false);
    let default_prod = opt_str(source, "default_product").map(Product::from_str_lossy);

    let mut events = Vec::new();
    for item in items {
        if !item.is_object() {
            continue;
        }
        let title = clean_text(&value_as_text(dig(item, title_field)), 200);
        let summary = clean_text(&value_as_text(dig(item, summary_field)), 450);
        if title.is_empty() && summary.is_empty() {
            continue;
        }

        let (product, confidence, reasons) = if skip_filter {
            (
                default_prod.unwrap_or(Product::Unknown),
                Confidence::High,
                vec!["skip_keyword_filter".to_string()],
            )
        } else {
            let outcome = match_reset_announcement(&title, &summary, source.tier, default_prod);
            if !outcome.matched {
                continue;
            }
            (outcome.product, outcome.confidence, outcome.reasons)
        };

        let url = value_as_text(dig(item, url_field)).trim().to_string();
        let raw_id = {
            let s = value_as_text(dig(item, id_field)).trim().to_string();
            if !s.is_empty() {
                s
            } else if !url.is_empty() {
                url.clone()
            } else {
                title.clone()
            }
        };
        let mut author = clean_text(&value_as_text(dig(item, author_field)), 80);
        let url_low = url.to_ascii_lowercase();
        if !author.is_empty()
            && !author.starts_with('@')
            && !author.contains(char::is_whitespace)
            && (url_low.contains("x.com/") || url_low.contains("twitter.com/"))
        {
            author = format!("@{author}");
        }
        let event_kind = {
            let k = value_as_text(dig(item, kind_field)).trim().to_string();
            if k.is_empty() {
                infer_event_kind(&format!("{title}\n{summary}")).to_string()
            } else {
                k
            }
        };
        let (published_at, published_is_fallback) = parse_timestamp(dig(item, time_field), None);
        let mut tweet_id = extract_tweet_id(&[&url, &summary]);
        if tweet_id.is_none()
            && (url_low.contains("x.com/") || url_low.contains("twitter.com/"))
            && raw_id.len() >= 15
            && raw_id.chars().all(|c| c.is_ascii_digit())
        {
            tweet_id = Some(raw_id.clone());
        }
        let attribution = opt_str(source, "attribution").unwrap_or("").to_string();

        events.push(ResetEvent {
            fingerprint: compact_fingerprint(&source.name, &raw_id),
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product,
            title,
            summary,
            published_at,
            url: url.clone(),
            original_url: url.clone(),
            canonical_url: normalize_url(&url),
            tweet_id,
            author,
            event_kind,
            scope: String::new(),
            confidence,
            attribution,
            published_is_fallback,
            match_reasons: reasons,
            extra: Map::new(),
        });
    }

    Ok((events, items.len()))
}
