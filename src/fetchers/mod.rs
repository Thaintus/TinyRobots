pub mod aihot;
pub mod antigravity_resets;
pub mod json_api;
pub mod resetbeacon;
pub mod rss;
pub mod v2ex;

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_ENCODING, IF_MODIFIED_SINCE, IF_NONE_MATCH,
    USER_AGENT,
};
use reqwest::Client;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::SourceConfig;
use crate::models::{parse_iso_utc, truncate_chars, FetchResult, ResetEvent, SourceState};

pub const DEFAULT_USER_AGENT: &str = "TinyRobots/0.2 (+https://github.com/Thaintus/TinyRobots)";
pub const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024; // 5 MiB

pub fn parse_timestamp(
    value: Option<&Value>,
    fallback: Option<DateTime<Utc>>,
) -> (DateTime<Utc>, bool) {
    let fb = fallback.unwrap_or_else(Utc::now);
    let Some(v) = value else {
        return (fb, true);
    };
    if v.is_null() {
        return (fb, true);
    }
    if let Some(n) = v.as_i64() {
        let secs = if n.abs() > 1_000_000_000_000 {
            n / 1000
        } else {
            n
        };
        if let Some(dt) = DateTime::from_timestamp(secs, 0) {
            return (dt, false);
        }
    }
    if let Some(f) = v.as_f64() {
        let secs = if f.abs() > 1e12 { f / 1000.0 } else { f };
        if let Some(dt) = DateTime::from_timestamp(secs as i64, 0) {
            return (dt, false);
        }
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return (fb, true);
        }
        if trimmed.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = trimmed.parse::<i64>() {
                let secs = if n > 1_000_000_000_000 { n / 1000 } else { n };
                if let Some(dt) = DateTime::from_timestamp(secs, 0) {
                    return (dt, false);
                }
            }
        }
        if let Some(dt) = parse_iso_utc(Some(trimmed)) {
            return (dt, false);
        }
        if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
            return (dt.with_timezone(&Utc), false);
        }
    }
    (fb, true)
}

pub fn compact_fingerprint(source_name: &str, raw_key: &str) -> String {
    if raw_key.chars().count() > 120 {
        let digest = hex::encode(Sha256::digest(raw_key.as_bytes()));
        format!("{source_name}:{}", &digest[..24])
    } else {
        format!("{source_name}:{raw_key}")
    }
}

pub fn opt_str<'a>(source: &'a SourceConfig, key: &str) -> Option<&'a str> {
    source
        .options
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn opt_bool(source: &SourceConfig, key: &str, default: bool) -> bool {
    match source.options.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(default),
        _ => default,
    }
}

pub struct RawFetched {
    pub bytes: Vec<u8>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

pub fn summarize_http_error_body(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Extract concise human-readable reason from RFC 9457 / JSON API error payloads
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            let pick = |k: &str| {
                obj.get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let title = pick("title");
            let detail = pick("detail")
                .or_else(|| pick("message"))
                .or_else(|| pick("msg"));
            let nested_err = obj
                .get("error")
                .and_then(|v| {
                    v.as_str()
                        .or_else(|| v.get("message").and_then(Value::as_str))
                        .or_else(|| v.get("title").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let combined = match (title, detail) {
                (Some(t), Some(d)) if !d.eq_ignore_ascii_case(t) => format!("{t} — {d}"),
                (Some(t), _) => t.to_string(),
                (None, Some(d)) => d.to_string(),
                (None, None) => nested_err.or_else(|| pick("reason")).unwrap_or("").to_string(),
            };
            if !combined.is_empty() {
                return truncate_chars(&crate::models::collapse_whitespace(&combined), 180);
            }
        }
    }
    // Extract <title> from HTML gateway/CDN error pages instead of dumping raw markup
    if trimmed.starts_with('<') {
        let low = trimmed.to_ascii_lowercase();
        if let Some(s) = low.find("<title") {
            if let Some(gt) = trimmed[s..].find('>') {
                let start = s + gt + 1;
                if let Some(end_rel) = low[start..].find("</title>") {
                    let decoded = html_escape::decode_html_entities(&trimmed[start..start + end_rel]);
                    let title = crate::models::collapse_whitespace(&decoded);
                    if !title.is_empty() {
                        return truncate_chars(&title, 180);
                    }
                }
            }
        }
    }
    truncate_chars(&crate::models::collapse_whitespace(trimmed), 180)
}

#[allow(clippy::too_many_arguments)]
async fn http_get_capped(
    client: &Client,
    source: &SourceConfig,
    state: Option<&SourceState>,
    use_cache: bool,
    timeout_secs: f64,
    extra_headers: &[(&str, &str)],
    query_params: &[(String, String)],
    enforce_ssrf: bool,
) -> Result<Option<RawFetched>, String> {
    let mut base_headers = HeaderMap::new();
    let ua = opt_str(source, "user_agent").unwrap_or(DEFAULT_USER_AGENT);
    if let Ok(v) = HeaderValue::from_str(ua) {
        base_headers.insert(USER_AGENT, v);
    }
    base_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));

    for (k, v) in extra_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            base_headers.insert(hn, hv);
        }
    }
    if use_cache {
        if let Some(st) = state {
            if let Some(etag) = st.etag.as_deref().filter(|s| !s.is_empty()) {
                if let Ok(v) = HeaderValue::from_str(etag) {
                    base_headers.insert(IF_NONE_MATCH, v);
                }
            }
            if let Some(lm) = st.last_modified.as_deref().filter(|s| !s.is_empty()) {
                if let Ok(v) = HeaderValue::from_str(lm) {
                    base_headers.insert(IF_MODIFIED_SINCE, v);
                }
            }
        }
    }

    let mut headers = base_headers.clone();
    if let Some(Value::Object(opt_hdrs)) = source.options.get("headers") {
        for (k, v) in opt_hdrs {
            if let Some(vs) = v.as_str() {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(vs),
                ) {
                    headers.insert(hn, hv);
                }
            }
        }
    }

    let mut last_err = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        let raw_url = if source.source_type == "aihot" {
            aihot::normalize_source_url(&source.url)
        } else {
            std::borrow::Cow::Borrowed(source.url.as_str())
        };
        let mut cur_url = url::Url::parse(raw_url.as_ref()).map_err(|_| "无效的数据源 URL".to_string())?;
        if !query_params.is_empty() {
            let mut pairs = cur_url.query_pairs_mut();
            for (k, v) in query_params {
                pairs.append_pair(k, v);
            }
        }
        let initial_origin = (
            cur_url.scheme().to_string(),
            cur_url.host_str().unwrap_or("").to_ascii_lowercase(),
            cur_url.port_or_known_default(),
        );
        let mut cur_headers = headers.clone();
        let mut final_resp = None;
        let mut retry_attempt = false;

        for hop in 0..6 {
            if enforce_ssrf {
                if !matches!(cur_url.scheme(), "http" | "https") {
                    return Err("自定义数据源仅支持 http/https 协议".to_string());
                }
                let host = cur_url.host_str().unwrap_or("");
                if crate::media::is_disallowed_ip_host(host).await {
                    return Err("自定义数据源目标地址受限（禁止访问内网/本机）".to_string());
                }
            }
            let resp = match client
                .get(cur_url.clone())
                .headers(cur_headers.clone())
                .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let msg = if e.is_timeout() {
                        "ReadTimeout".to_string()
                    } else {
                        e.to_string()
                    };
                    if attempt == 0 && (e.is_timeout() || e.is_connect() || e.is_request()) {
                        last_err = msg;
                        retry_attempt = true;
                        break;
                    }
                    return Err(msg);
                }
            };
            if enforce_ssrf && matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop >= 5 {
                    return Err("自定义数据源重定向次数过多".to_string());
                }
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .unwrap_or("");
                if loc.is_empty() {
                    return Err("自定义数据源重定向缺少 Location".to_string());
                }
                let next_url = cur_url
                    .join(loc)
                    .map_err(|_| "自定义数据源重定向地址无效".to_string())?;
                let next_origin = (
                    next_url.scheme().to_string(),
                    next_url.host_str().unwrap_or("").to_ascii_lowercase(),
                    next_url.port_or_known_default(),
                );
                if next_origin != initial_origin {
                    cur_headers = base_headers.clone();
                }
                cur_url = next_url;
                continue;
            }
            final_resp = Some(resp);
            break;
        }
        if retry_attempt {
            continue;
        }
        let Some(resp) = final_resp else {
            return Err("请求未获得有效响应".to_string());
        };

        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let status = resp.status().as_u16();
        if status == 304 {
            return Ok(None);
        }
        if status >= 400 {
            let mut snippet_bytes = Vec::new();
            let mut st = resp.bytes_stream();
            while let Some(Ok(chunk)) = st.next().await {
                let take = 2048usize.saturating_sub(snippet_bytes.len());
                snippet_bytes.extend_from_slice(&chunk[..take.min(chunk.len())]);
                if snippet_bytes.len() >= 2048 {
                    break;
                }
            }
            let snippet = summarize_http_error_body(&snippet_bytes);
            let msg = if snippet.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {snippet}")
            };
            if attempt == 0
                && matches!(status, 429 | 500 | 502 | 503 | 504 | 520..=524 | 530)
            {
                last_err = msg;
                continue;
            }
            return Err(msg);
        }

        if let Some(cl) = resp.content_length() {
            if cl as usize > MAX_RESPONSE_BYTES {
                return Err(format!(
                    "Response too large ({cl} bytes > {MAX_RESPONSE_BYTES} bytes)"
                ));
            }
        }

        let (buf, truncated) = match crate::net::bytes_capped(resp, MAX_RESPONSE_BYTES).await {
            Ok(pair) => pair,
            Err(e) => {
                let se = e.to_string();
                if attempt == 0 {
                    last_err = se;
                    continue;
                }
                return Err(se);
            }
        };
        if truncated {
            return Err(format!(
                "Response exceeded limit (> {MAX_RESPONSE_BYTES} bytes)"
            ));
        }

        return Ok(Some(RawFetched {
            bytes: buf,
            etag,
            last_modified,
        }));
    }
    Err(last_err)
}

pub async fn fetch_source(
    client: &Client,
    source: &SourceConfig,
    state: Option<&SourceState>,
    use_cache: bool,
    timeout_secs: f64,
) -> FetchResult {
    fetch_source_guarded(client, source, state, use_cache, timeout_secs, false).await
}

pub async fn fetch_source_guarded(
    client: &Client,
    source: &SourceConfig,
    state: Option<&SourceState>,
    use_cache: bool,
    timeout_secs: f64,
    enforce_ssrf: bool,
) -> FetchResult {
    let started = Instant::now();
    let (extra_headers, query_params) =
        match source.source_type.as_str() {
            "aihot" => {
                let mut hdrs = vec![(ACCEPT.as_str(), "application/json")];
                if opt_str(source, "user_agent").is_none() {
                    hdrs.push((USER_AGENT.as_str(), aihot::AIHOT_USER_AGENT));
                }
                (hdrs, aihot::build_query_params(source))
            }
            "rss" | "atom" => (
                vec![(
                    ACCEPT.as_str(),
                    "application/rss+xml, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.8",
                )],
                Vec::new(),
            ),
            "antigravity_resets" | "resetbeacon" | "v2ex" | "json_api" => {
                (vec![(ACCEPT.as_str(), "application/json")], Vec::new())
            }
            other => {
                return FetchResult {
                    source_name: source.name.clone(),
                    error: Some(format!("Unknown fetcher type: {other}")),
                    duration_ms: started.elapsed().as_millis() as i64,
                    ..Default::default()
                };
            }
        };

    let fetched = match http_get_capped(
        client,
        source,
        state,
        use_cache,
        timeout_secs,
        &extra_headers,
        &query_params,
        enforce_ssrf,
    )
    .await
    {
        Ok(Some(f)) => f,
        Ok(None) => {
            return FetchResult {
                source_name: source.name.clone(),
                not_modified: true,
                etag: state.and_then(|s| s.etag.clone()),
                last_modified: state.and_then(|s| s.last_modified.clone()),
                duration_ms: started.elapsed().as_millis() as i64,
                ..Default::default()
            };
        }
        Err(err) => {
            return FetchResult {
                source_name: source.name.clone(),
                error: Some(err),
                duration_ms: started.elapsed().as_millis() as i64,
                ..Default::default()
            };
        }
    };

    let parsed: Result<(Vec<ResetEvent>, usize), String> = match source.source_type.as_str() {
        "antigravity_resets" => antigravity_resets::parse(source, &fetched.bytes),
        "resetbeacon" => resetbeacon::parse(source, &fetched.bytes),
        "aihot" => aihot::parse(source, &fetched.bytes),
        "v2ex" => v2ex::parse(source, &fetched.bytes),
        "rss" | "atom" => rss::parse(source, &fetched.bytes),
        "json_api" => json_api::parse(source, &fetched.bytes),
        other => Err(format!("Unknown fetcher type: {other}")),
    };

    let duration_ms = started.elapsed().as_millis() as i64;
    match parsed {
        Ok((events, raw_count)) => {
            // Guard against silent schema drift in dedicated trackers (e.g. raw=146, matched=0)
            let is_dedicated = matches!(
                source.source_type.as_str(),
                "antigravity_resets" | "resetbeacon"
            ) || (source.source_type == "aihot" && aihot::is_resets_endpoint(&source.url));
            if is_dedicated && raw_count >= 10 && events.is_empty() {
                return FetchResult {
                    source_name: source.name.clone(),
                    error: Some(format!(
                        "Schema anomaly: upstream returned {raw_count} items but 0 matched events"
                    )),
                    raw_count,
                    duration_ms,
                    ..Default::default()
                };
            }
            FetchResult {
                source_name: source.name.clone(),
                events,
                not_modified: false,
                etag: fetched.etag,
                last_modified: fetched.last_modified,
                error: None,
                raw_count,
                duration_ms,
            }
        }
        Err(err) => FetchResult {
            source_name: source.name.clone(),
            error: Some(err),
            etag: fetched.etag,
            last_modified: fetched.last_modified,
            duration_ms,
            ..Default::default()
        },
    }
}
