use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{compact_fingerprint, opt_bool, opt_str, parse_timestamp};
use crate::matcher::{clean_text, extract_tweet_id, match_reset_announcement, normalize_url};
use crate::models::{Confidence, Product, ResetEvent};

pub fn build_query_params(source: &SourceConfig) -> Vec<(String, String)> {
    let mut params = vec![
        (
            "mode".to_string(),
            opt_str(source, "mode").unwrap_or("all").to_string(),
        ),
        (
            "window".to_string(),
            opt_str(source, "window").unwrap_or("24h").to_string(),
        ),
        (
            "by".to_string(),
            opt_str(source, "by").unwrap_or("timeline").to_string(),
        ),
        (
            "limit".to_string(),
            source
                .options
                .get("limit")
                .and_then(|v| v.as_i64())
                .unwrap_or(20)
                .clamp(1, 100)
                .to_string(),
        ),
    ];
    if let Some(q) = opt_str(source, "query") {
        params.push(("q".to_string(), q.to_string()));
    }
    if let Some(cat) = opt_str(source, "category") {
        params.push(("category".to_string(), cat.to_string()));
    }
    params
}

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let payload: Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let default_prod = opt_str(source, "default_product").map(Product::from_str_lossy);
    let skip_filter = opt_bool(source, "skip_keyword_filter", false);

    let mut events = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title = clean_text(obj.get("title").and_then(|v| v.as_str()).unwrap_or(""), 200);
        let orig_title = clean_text(
            obj.get("originalTitle")
                .and_then(|v| v.as_str())
                .unwrap_or(""),
            200,
        );
        let summary = clean_text(
            obj.get("summary").and_then(|v| v.as_str()).unwrap_or(""),
            450,
        );
        let match_title = if !orig_title.is_empty() && orig_title != title {
            format!("{title} {orig_title}")
        } else {
            title.clone()
        };

        let (product, confidence, reasons) = if skip_filter {
            (
                default_prod.unwrap_or(Product::Unknown),
                Confidence::Medium,
                vec!["skip_keyword_filter".to_string()],
            )
        } else {
            let outcome =
                match_reset_announcement(&match_title, &summary, source.tier, default_prod);
            if !outcome.matched {
                continue;
            }
            (outcome.product, outcome.confidence, outcome.reasons)
        };

        let links = obj.get("links");
        let aihot_url = links
            .and_then(|l| l.get("aihot"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let original_url = links
            .and_then(|l| l.get("original"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let primary_url = if !aihot_url.is_empty() {
            aihot_url.clone()
        } else {
            original_url.clone()
        };
        let canonical = normalize_url(if !original_url.is_empty() {
            &original_url
        } else {
            &aihot_url
        });

        let item_id = obj
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if !canonical.is_empty() {
                    canonical.clone()
                } else {
                    title.clone()
                }
            });

        let (published_at, published_is_fallback) = match obj.get("publishedAt") {
            Some(v)
                if !v.is_null() && !v.as_str().map(|s| s.trim().is_empty()).unwrap_or(false) =>
            {
                parse_timestamp(Some(v), None)
            }
            _ => {
                let (dt, _) = parse_timestamp(obj.get("discoveredAt"), None);
                (dt, true)
            }
        };

        let src_sub = obj
            .get("source")
            .and_then(|s| s.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let source_label = if !src_sub.is_empty() {
            format!("{} · {src_sub}", source.label)
        } else {
            source.label.clone()
        };

        let tweet_id = extract_tweet_id(&[&original_url, &aihot_url, &summary]);
        let mut extra = Map::new();
        for key in ["score", "selected", "category"] {
            if let Some(v) = obj.get(key) {
                extra.insert(key.to_string(), v.clone());
            }
        }
        if !orig_title.is_empty()
            && orig_title != title
            && !crate::formatter::needs_zh_translation(&title)
            && crate::formatter::needs_zh_translation(&orig_title)
        {
            extra.insert("title_en".to_string(), Value::String(orig_title));
        }

        events.push(ResetEvent {
            fingerprint: compact_fingerprint(&source.name, &item_id),
            source_name: source.name.clone(),
            source_label,
            tier: source.tier,
            product,
            title,
            summary,
            published_at,
            url: primary_url,
            original_url,
            canonical_url: canonical,
            tweet_id,
            author: String::new(),
            event_kind: "announcement".to_string(),
            scope: String::new(),
            confidence,
            attribution: "AIHOT".to_string(),
            published_is_fallback,
            match_reasons: reasons,
            extra,
        });
    }

    Ok((events, items.len()))
}
