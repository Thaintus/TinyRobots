use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{opt_str, parse_timestamp};
use crate::matcher::{clean_text, extract_tweet_id, match_reset_announcement, normalize_url};
use crate::models::{Product, ResetEvent};

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let payload: Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
    let items = payload
        .as_array()
        .ok_or_else(|| "V2EX response is not a JSON list".to_string())?;
    let default_prod = opt_str(source, "default_product").map(Product::from_str_lossy);

    let mut events = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title = clean_text(obj.get("title").and_then(|v| v.as_str()).unwrap_or(""), 200);
        let content = clean_text(
            obj.get("content").and_then(|v| v.as_str()).unwrap_or(""),
            450,
        );
        let outcome = match_reset_announcement(&title, &content, source.tier, default_prod);
        if !outcome.matched {
            continue;
        }

        let topic_id = obj
            .get("id")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_string))
            })
            .unwrap_or_default();
        if topic_id.is_empty() {
            continue;
        }

        let url = obj
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("https://www.v2ex.com/t/{topic_id}"));
        let author = obj
            .get("member")
            .and_then(|m| m.get("username"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let node_title = obj
            .get("node")
            .and_then(|n| n.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let source_label = if !node_title.is_empty() {
            format!("{} ({node_title})", source.label)
        } else {
            source.label.clone()
        };

        let (published_at, published_is_fallback) = parse_timestamp(obj.get("created"), None);
        let tweet_id = extract_tweet_id(&[&url, &content]);

        events.push(ResetEvent {
            fingerprint: format!("{}:{topic_id}", source.name),
            source_name: source.name.clone(),
            source_label,
            tier: source.tier,
            product: outcome.product,
            title,
            summary: content,
            published_at,
            url: url.clone(),
            original_url: url.clone(),
            canonical_url: normalize_url(&url),
            tweet_id,
            author,
            event_kind: "announcement".to_string(),
            scope: String::new(),
            confidence: outcome.confidence,
            attribution: String::new(),
            published_is_fallback,
            match_reasons: outcome.reasons,
            extra: Map::new(),
        });
    }

    Ok((events, items.len()))
}
