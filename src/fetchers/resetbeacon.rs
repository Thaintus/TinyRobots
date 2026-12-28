use serde_json::{Map, Value};
use url::Url;

use crate::config::SourceConfig;
use crate::fetchers::{opt_bool, parse_timestamp};
use crate::matcher::{clean_text, extract_tweet_id, normalize_url};
use crate::models::{Confidence, Product, ResetEvent};

const BASE_SITE: &str = "https://resetbeacon.com";

fn extract_x_handle(raw_url: &str) -> String {
    let Ok(u) = Url::parse(raw_url) else {
        return String::new();
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if !host.contains("x.com") && !host.contains("twitter.com") {
        return String::new();
    }
    if let Some(first) = u.path().trim_start_matches('/').split('/').next() {
        if !first.is_empty() && !matches!(first, "i" | "status" | "home" | "search") {
            return format!("@{first}");
        }
    }
    String::new()
}

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let payload: Value =
        serde_json::from_slice(raw_bytes).map_err(|e| format!("Invalid JSON: {e}"))?;
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let notify_on_status_change = opt_bool(source, "notify_on_status_change", true);
    let include_kinds: Option<Vec<String>> = source
        .options
        .get("include_event_kinds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        });

    let mut events = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let item_id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if item_id.is_empty() {
            continue;
        }

        let status = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let event_kind_raw = obj
            .get("eventKind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let phase = obj
            .get("phase")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let kind = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let event_kind = if !event_kind_raw.is_empty() {
            event_kind_raw
        } else if !kind.is_empty() {
            kind.clone()
        } else if !phase.is_empty() {
            phase.clone()
        } else {
            "announcement".to_string()
        };

        if let Some(allow) = &include_kinds {
            if !allow.iter().any(|k| k == &event_kind) {
                continue;
            }
        }
        // Avoid delayed false-alarm alerts when an older scheduled window ages out to missed/expired
        if !opt_bool(source, "include_missed", false)
            && matches!(status.as_str(), "missed" | "expired")
        {
            continue;
        }

        let fulfilled_by = obj
            .get("fulfilledBy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let superseded_by = obj
            .get("supersededBy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        // Skip retroactively fulfilled/superseded announcements so upstream history linking
        // never mutates fingerprints or re-notifies already-settled schedules.
        if !opt_bool(source, "include_fulfilled", false)
            && (!fulfilled_by.is_empty() || !superseded_by.is_empty())
        {
            continue;
        }
        let fingerprint =
            if notify_on_status_change && fulfilled_by.is_empty() && superseded_by.is_empty() {
                format!("{}:{item_id}:{event_kind}:{status}", source.name)
            } else {
                format!("{}:{item_id}", source.name)
            };

        let raw_scope = obj
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let mut scope_parts: Vec<&str> = Vec::new();
        match raw_scope.as_str() {
            "all" => scope_parts.push("全量额度"),
            "model" => scope_parts.push("指定模型"),
            "plan" => scope_parts.push("指定套餐"),
            "partial" => scope_parts.push("部分用户"),
            _ => {}
        }
        if kind == "banked" {
            scope_parts.push("可留存重置卡");
        }
        let scope = scope_parts.join(" · ");

        let title = clean_text(
            obj.get("operativeSentence")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("title").and_then(|v| v.as_str()))
                .or_else(|| obj.get("summary").and_then(|v| v.as_str()))
                .unwrap_or("Codex 额度重置动态"),
            200,
        );
        let mut summary = clean_text(
            obj.get("summaryFull")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("summary").and_then(|v| v.as_str()))
                .unwrap_or(""),
            420,
        );
        if let Some(note) = obj
            .get("publicNote")
            .and_then(|v| v.as_str())
            .map(|s| clean_text(s, 180))
            .filter(|s| !s.is_empty() && !summary.contains(s.as_str()))
        {
            if !summary.is_empty() {
                summary.push_str(&format!("（备注：{note}）"));
            } else {
                summary = note;
            }
        }

        let original_url = obj
            .get("sources")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|s| s.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        let evidence_rel = obj
            .get("evidenceUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let url = if !evidence_rel.is_empty() {
            Url::parse(BASE_SITE)
                .ok()
                .and_then(|b| b.join(evidence_rel).ok())
                .map(String::from)
                .unwrap_or_else(|| evidence_rel.to_string())
        } else {
            original_url.clone()
        };

        let primary_for_tweet = if !original_url.is_empty() {
            original_url.as_str()
        } else {
            url.as_str()
        };
        let mut tweet_id = extract_tweet_id(&[primary_for_tweet, &summary]);
        if tweet_id.is_none() && item_id.len() >= 15 && item_id.chars().all(|c| c.is_ascii_digit())
        {
            tweet_id = Some(item_id.clone());
        }
        let author = extract_x_handle(primary_for_tweet);

        let (published_at, published_is_fallback) =
            parse_timestamp(obj.get("announcedAt").or_else(|| obj.get("date")), None);

        let ev_class = obj
            .get("evidenceClass")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let confidence = if matches!(ev_class.as_str(), "named_public_source" | "official" | "") {
            Confidence::High
        } else {
            Confidence::Medium
        };

        let mut extra = Map::new();
        extra.insert("phase".to_string(), Value::String(phase));
        extra.insert("status".to_string(), Value::String(status));
        extra.insert("kind".to_string(), Value::String(kind));
        if let Some(t) = obj.get("targetAt").and_then(|v| v.as_str()) {
            extra.insert("target_at".to_string(), Value::String(t.to_string()));
        }
        if let Some(r) = obj.get("resolvedAt").and_then(|v| v.as_str()) {
            extra.insert("resolved_at".to_string(), Value::String(r.to_string()));
        }

        events.push(ResetEvent {
            fingerprint,
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product: Product::Codex,
            title,
            summary,
            published_at,
            url: url.clone(),
            original_url: original_url.clone(),
            canonical_url: normalize_url(if !original_url.is_empty() {
                &original_url
            } else {
                &url
            }),
            tweet_id,
            author,
            event_kind,
            scope,
            confidence,
            attribution: "Reset Beacon".to_string(),
            published_is_fallback,
            match_reasons: vec!["dedicated_tracker".to_string()],
            extra,
        });
    }

    Ok((events, items.len()))
}
