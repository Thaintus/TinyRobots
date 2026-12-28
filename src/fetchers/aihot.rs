use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{compact_fingerprint, opt_bool, opt_str, parse_timestamp};
use crate::matcher::{clean_text, extract_tweet_id, match_reset_announcement, normalize_url};
use crate::models::{parse_iso_utc, Confidence, Product, ResetEvent};

pub const AIHOT_USER_AGENT: &str = "aihot-api/2.0.0 (TinyRobots/0.2)";

/// Transparently migrate the retired `aihot.virxact.com` host to `aihot.news` so existing
/// user configs or custom SQLite sources keep working without manual intervention.
pub fn normalize_source_url(raw: &str) -> Cow<'_, str> {
    if let Ok(mut parsed) = url::Url::parse(raw.trim()) {
        if parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("aihot.virxact.com"))
            && parsed.set_host(Some("aihot.news")).is_ok()
        {
            return Cow::Owned(parsed.into());
        }
    }
    Cow::Borrowed(raw)
}

/// Detect AIHOT 2.0 dedicated reset tracker endpoints (`/api/v1/{product}-resets[/recent]`).
pub fn is_resets_endpoint(raw_url: &str) -> bool {
    let path = url::Url::parse(raw_url.trim())
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|_| raw_url.to_ascii_lowercase());
    path.contains("-resets")
}

pub fn build_query_params(source: &SourceConfig) -> Vec<(String, String)> {
    // Dedicated `/api/v1/*-resets[/recent]` endpoints take no query parameters.
    if is_resets_endpoint(&source.url) {
        return Vec::new();
    }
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
    if payload.get("items").and_then(Value::as_array).is_none()
        && payload.get("events").and_then(Value::as_array).is_some()
    {
        return parse_resets_payload(source, &payload);
    }
    parse_items_payload(source, &payload)
}

fn infer_product_from_url(raw_url: &str) -> Option<Product> {
    let low = raw_url.to_ascii_lowercase();
    if low.contains("codex-resets") {
        Some(Product::Codex)
    } else if low.contains("antigravity-resets") {
        Some(Product::Antigravity)
    } else {
        None
    }
}

fn parse_resets_payload(
    source: &SourceConfig,
    payload: &Value,
) -> Result<(Vec<ResetEvent>, usize), String> {
    let raw_events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let default_prod = opt_str(source, "default_product")
        .map(Product::from_str_lossy)
        .or_else(|| infer_product_from_url(&source.url));

    let mut events = Vec::new();
    for item in raw_events {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let ev_id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        if ev_id.is_empty() {
            continue;
        }

        // Select the newest post by publishedAt so array ordering changes never regress selection.
        let latest_post = obj
            .get("posts")
            .and_then(Value::as_array)
            .and_then(|posts| {
                let mut best = None;
                for p in posts {
                    let Some(po) = p.as_object() else { continue };
                    let pdt = po
                        .get("publishedAt")
                        .and_then(Value::as_str)
                        .and_then(|s| parse_iso_utc(Some(s)));
                    match best {
                        None => best = Some((po, pdt)),
                        Some((_, best_dt)) => {
                            if let (Some(cur), Some(prev)) = (pdt, best_dt) {
                                if cur > prev {
                                    best = Some((po, pdt));
                                }
                            } else if pdt.is_some() && best_dt.is_none() {
                                best = Some((po, pdt));
                            }
                        }
                    }
                }
                best.map(|(po, _)| po)
            });

        let post_id = latest_post
            .and_then(|p| p.get("id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Prefer real post publishedAt over AIHOT's internal `updatedAt` so schema backfills
        // never make months-old events look freshly published.
        let (published_at, published_is_fallback) = if let Some(v) = latest_post
            .and_then(|p| p.get("publishedAt"))
            .filter(|v| !v.is_null() && !v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            parse_timestamp(Some(v), None)
        } else if let Some(v) = obj
            .get("confirmedAt")
            .filter(|v| !v.is_null() && !v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            parse_timestamp(Some(v), None)
        } else if let Some(v) = obj
            .get("createdAt")
            .filter(|v| !v.is_null() && !v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            parse_timestamp(Some(v), None)
        } else {
            let (dt, _) = parse_timestamp(obj.get("updatedAt"), None);
            (dt, true)
        };

        let ev_title = clean_text(obj.get("title").and_then(Value::as_str).unwrap_or(""), 200);
        let p_text = latest_post
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 200))
            .unwrap_or_default();
        let p_orig = latest_post
            .and_then(|p| p.get("originalText"))
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 200))
            .unwrap_or_default();
        let p_full = latest_post
            .and_then(|p| p.get("fullText"))
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 450))
            .unwrap_or_default();
        let p_full_orig = latest_post
            .and_then(|p| p.get("fullOriginalText"))
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 450))
            .unwrap_or_default();

        let title_from_zh_post = !p_text.is_empty();
        let title = if title_from_zh_post {
            p_text.clone()
        } else if !p_orig.is_empty() {
            p_orig.clone()
        } else {
            ev_title.clone()
        };
        let mut summary_from_zh_full = false;
        let summary = if !p_full.is_empty() && p_full != title {
            summary_from_zh_full = true;
            p_full.clone()
        } else if !p_full_orig.is_empty() && p_full_orig != title && p_full_orig != p_orig {
            p_full_orig.clone()
        } else if !ev_title.is_empty() && ev_title != title {
            ev_title.clone()
        } else {
            String::new()
        };

        let product = default_prod.unwrap_or_else(|| {
            let outcome = match_reset_announcement(
                &format!("{title} {p_orig}"),
                &format!("{summary} {p_full_orig}"),
                source.tier,
                None,
            );
            outcome.product
        });

        let aihot_url = obj
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let original_url = latest_post
            .and_then(|p| p.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let primary_url = if !aihot_url.is_empty() {
            aihot_url.clone()
        } else {
            original_url.clone()
        };
        // Only use the specific original post URL for canonical dedup; never use the shared
        // tracker landing page (`https://aihot.news/codex-reset`) which is identical across events.
        let canonical = if !original_url.is_empty() {
            normalize_url(&original_url)
        } else {
            String::new()
        };

        let author = latest_post
            .and_then(|p| p.get("author"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|a| {
                if a.starts_with('@') {
                    a.to_string()
                } else {
                    format!("@{a}")
                }
            })
            .unwrap_or_default();

        let tweet_id = extract_tweet_id(&[&original_url, &aihot_url, &summary]).or_else(|| {
            post_id.as_deref().and_then(|id| {
                if (15..=22).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()) {
                    Some(id.to_string())
                } else {
                    None
                }
            })
        });

        let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("").trim();
        let ev_status = obj.get("status").and_then(Value::as_str).unwrap_or("").trim();
        let pres = obj.get("presentation");
        let phase = pres
            .and_then(|p| p.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let confirmed_dt = obj
            .get("confirmedAt")
            .and_then(Value::as_str)
            .and_then(|s| parse_iso_utc(Some(s)));
        let is_confirmed = ev_status.eq_ignore_ascii_case("confirmed")
            || phase.eq_ignore_ascii_case("received")
            || confirmed_dt.is_some();

        let schedule = obj.get("schedule").and_then(Value::as_object);
        let event_kind = if ev_type == "reset_credit" {
            "credit_granted"
        } else if is_confirmed {
            "completed"
        } else if phase.eq_ignore_ascii_case("in_progress") {
            "in_progress"
        } else if schedule.is_some() {
            "scheduled"
        } else if ev_status.eq_ignore_ascii_case("announced") {
            "announced"
        } else {
            "regular"
        }
        .to_string();

        let mut scope_parts: Vec<&str> = Vec::new();
        if let Some(s) = obj
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            scope_parts.push(s);
        } else if let Some(p) = pres {
            if let Some(a) = p
                .get("audienceZh")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 16)
            {
                scope_parts.push(a);
            }
            if let Some(pr) = p
                .get("productsZh")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !scope_parts.contains(s))
            {
                scope_parts.push(pr);
            }
        }
        let scope = scope_parts.join(" · ");

        let mut extra = Map::new();
        if title_from_zh_post
            && !p_orig.is_empty()
            && p_orig != title
            && !crate::formatter::needs_zh_translation(&title)
            && crate::formatter::needs_zh_translation(&p_orig)
        {
            extra.insert("title_en".to_string(), Value::String(p_orig.clone()));
        }
        if summary_from_zh_full
            && !p_full_orig.is_empty()
            && p_full_orig != summary
            && p_full_orig != p_orig
            && !crate::formatter::needs_zh_translation(&summary)
            && crate::formatter::needs_zh_translation(&p_full_orig)
        {
            extra.insert("summary_en".to_string(), Value::String(p_full_orig));
        }
        if is_confirmed {
            extra.insert("status".to_string(), Value::String("completed".to_string()));
            if let Some(cdt) = confirmed_dt {
                extra.insert("resolved_at".to_string(), Value::String(cdt.to_rfc3339()));
            }
        } else if let Some(sch) = schedule {
            let precision = sch
                .get("precision")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            // Only extract clock-precise schedules ("deadline"/"exact"); skip coarse "date" windows
            // so we don't fabricate bogus HH:MM times or short-circuit text/LLM extraction.
            let qual_opt = match precision.as_str() {
                "deadline" => Some("before"),
                "exact" => Some("at"),
                _ => None,
            };
            if let Some(qual) = qual_opt {
                let target_str = sch
                    .get("through")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        sch.get("from")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                if let Some(tdt) = parse_iso_utc(target_str) {
                    extra.insert("target_at".to_string(), Value::String(tdt.to_rfc3339()));
                    extra.insert("reset_qualifier".to_string(), Value::String(qual.to_string()));
                }
            }
        }

        let fp_key = match post_id.as_deref() {
            Some(pid) => format!("{ev_id}:{pid}"),
            None => ev_id.to_string(),
        };

        events.push(ResetEvent {
            fingerprint: compact_fingerprint(&source.name, &fp_key),
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product,
            title,
            summary,
            published_at,
            url: primary_url,
            original_url,
            canonical_url: canonical,
            tweet_id,
            author,
            event_kind,
            scope,
            confidence: Confidence::High,
            attribution: "AIHOT".to_string(),
            published_is_fallback,
            match_reasons: vec!["aihot_resets_tracker".to_string()],
            extra,
        });
    }

    Ok((events, raw_events.len()))
}

fn parse_items_payload(
    source: &SourceConfig,
    payload: &Value,
) -> Result<(Vec<ResetEvent>, usize), String> {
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
