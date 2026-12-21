use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{opt_bool, parse_timestamp};
use crate::matcher::{clean_text, extract_tweet_id, normalize_url};
use crate::models::{Confidence, Product, ResetEvent};

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let payload: Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
    let resets = payload
        .get("resets")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let only_verified = opt_bool(source, "only_verified", false);

    let mut events = Vec::new();
    for item in resets {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let consensus = obj
            .get("judgeSummary")
            .and_then(|j| j.get("consensus"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_verified = consensus.is_empty()
            || matches!(consensus.as_str(), "unanimous" | "verified" | "manual");
        if only_verified && !is_verified {
            continue;
        }

        let item_id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("tweetId").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();
        if item_id.is_empty() {
            continue;
        }

        let models: Vec<String> = obj
            .get("models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let scope = models.join(" / ");

        let title_raw = obj
            .get("summary")
            .and_then(|s| s.get("zh-CN").or_else(|| s.get("en")))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let title = if !title_raw.trim().is_empty() {
            clean_text(title_raw, 200)
        } else if !scope.is_empty() {
            format!("Antigravity {scope} 额度重置")
        } else {
            "Antigravity 全局额度重置".to_string()
        };

        let summary_raw = obj
            .get("textI18n")
            .and_then(|s| s.get("zh-CN").or_else(|| s.get("en")))
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("quoteText").and_then(|v| v.as_str()))
            .or_else(|| obj.get("text").and_then(|v| v.as_str()))
            .unwrap_or("");
        let summary = clean_text(summary_raw, 450);

        let raw_url = obj
            .get("url")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("tweetUrl").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();
        let tweet_id = obj
            .get("tweetId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| extract_tweet_id(&[&raw_url, &summary]));

        let author = obj
            .get("authorHandle")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("authorName").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();

        let (published_at, published_is_fallback) = parse_timestamp(obj.get("timestamp"), None);
        let event_kind = obj
            .get("type")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("regular")
            .to_string();

        let mut extra = Map::new();
        if let Some(tc) = obj.get("thanksCount") {
            extra.insert("thanks_count".to_string(), tc.clone());
        }

        events.push(ResetEvent {
            fingerprint: format!("{}:{item_id}", source.name),
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product: Product::Antigravity,
            title,
            summary,
            published_at,
            url: raw_url.clone(),
            original_url: raw_url.clone(),
            canonical_url: normalize_url(&raw_url),
            tweet_id,
            author,
            event_kind,
            scope,
            confidence: if is_verified {
                Confidence::High
            } else {
                Confidence::Medium
            },
            attribution: "antigravity-resets".to_string(),
            published_is_fallback,
            match_reasons: vec!["dedicated_tracker".to_string()],
            extra,
        });
    }

    Ok((events, resets.len()))
}
