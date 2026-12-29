use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tracing::info;

use crate::config::SourceConfig;
use crate::formatter::{
    clean_event_body_text, event_original_post_url, format_local_time_tz,
    format_reset_time_display_tz, resolve_event_reset_time,
};
use crate::media::is_disallowed_ip_host;
use crate::models::{
    event_kind_label, is_sensitive_header_name, mask_api_key, PushTarget, TargetType, Tier,
    WeatherSubscription,
};
use crate::reminders::{format_repeat_label, parse_reminder_spec};
use crate::store::weather::WeatherSubPatch;
use crate::store::{CustomSourceInput, StoreError};
use crate::weather::{
    format_weather_push, normalize_notify_time, normalize_paused_until, normalize_weather_mode,
    normalize_weather_weekdays, weather_weekdays_label,
};
use crate::web::{ApiError, ApiResult, WebState};

#[derive(Debug, Deserialize)]
pub struct SourceToggleRequest {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct SourceOrderRequest {
    #[serde(default)]
    pub order: Vec<String>,
}

fn order_configured_sources<'a>(
    sources: &'a [(SourceConfig, bool)],
    saved_order: &[String],
) -> (Vec<&'a (SourceConfig, bool)>, bool) {
    if saved_order.is_empty() {
        return (sources.iter().collect(), false);
    }
    let by_name: HashMap<&str, &'a (SourceConfig, bool)> =
        sources.iter().map(|s| (s.0.name.as_str(), s)).collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(sources.len());
    let mut ordered: Vec<&'a (SourceConfig, bool)> = Vec::with_capacity(sources.len());

    for raw in saved_order {
        let name = raw.trim();
        if let Some(&src) = by_name.get(name) {
            if seen.insert(src.0.name.as_str()) {
                ordered.push(src);
            }
        }
    }
    for src in sources {
        if seen.insert(src.0.name.as_str()) {
            ordered.push(src);
        }
    }

    let is_custom = ordered
        .iter()
        .map(|s| s.0.name.as_str())
        .ne(sources.iter().map(|s| s.0.name.as_str()));
    (ordered, is_custom)
}

#[derive(Debug, Deserialize)]
pub struct CustomSourceWriteRequest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_rss_type")]
    pub source_type: String,
    #[serde(default = "default_comm_tier")]
    pub tier: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    #[serde(default)]
    pub options: Option<Map<String, Value>>,
}

fn mask_source_options(opts: &Map<String, Value>) -> Map<String, Value> {
    let mut out = opts.clone();
    if let Some(Value::Object(hdrs)) = out.get_mut("headers") {
        for (k, v) in hdrs.iter_mut() {
            if is_sensitive_header_name(k) {
                if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                    *v = Value::String(mask_api_key(s));
                }
            }
        }
    }
    out
}

fn default_rss_type() -> String {
    "rss".to_string()
}
fn default_comm_tier() -> String {
    "community".to_string()
}
fn default_interval() -> u64 {
    180
}

#[derive(Debug, Deserialize)]
pub struct ReminderCreateRequest {
    pub session_key: String,
    pub spec: String,
}

#[derive(Debug, Deserialize)]
pub struct ReminderListQuery {
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub include_done: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct TestPushRequest {
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WeatherSubWriteRequest {
    pub session_key: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub notify_time: Option<String>,
    #[serde(default)]
    pub weekdays: Option<String>,
    #[serde(default)]
    pub paused_until: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub location_query: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WeatherSubDeleteQuery {
    pub session_key: String,
}

#[derive(Debug, Deserialize)]
pub struct WeatherSubTestRequest {
    pub session_key: String,
    #[serde(default = "default_true")]
    pub send: bool,
}

fn default_true() -> bool {
    true
}

fn weather_sub_to_json(w: &WeatherSubscription, label: &str, today_str: &str) -> Value {
    let mut v = serde_json::to_value(w).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("label".to_string(), Value::String(label.to_string()));
        obj.insert(
            "weekdays_label".to_string(),
            Value::String(weather_weekdays_label(&w.weekdays)),
        );
        let paused_active = !w.paused_until.is_empty() && w.paused_until.as_str() >= today_str;
        obj.insert("paused_active".to_string(), Value::Bool(paused_active));
    }
    v
}

pub async fn monitor_overview(State(state): State<WebState>) -> ApiResult<Json<Value>> {
    let svc = state.service.clone();
    let tz_cached = state.tz;
    let payload = tokio::task::spawn_blocking(move || {
        let tz = &svc.config.app.timezone;
        let states = svc.store.list_source_states().unwrap_or_default();
        let targets = svc.get_push_targets();
        let active_provider = svc.store.get_active_provider().ok().flatten();
        let chat_settings = svc.store.get_chat_settings_arc().unwrap_or_default();
        let overrides = svc.store.get_source_overrides().unwrap_or_default();
        let saved_order = svc.store.get_source_order().unwrap_or_default();
        let all_sources = svc.all_sources();
        let (ordered_sources, source_order_custom) =
            order_configured_sources(&all_sources, &saved_order);

        let sources_out: Vec<Value> = ordered_sources
            .into_iter()
            .map(|(src, is_custom)| {
                let st = states.get(&src.name);
                let eff_enabled = overrides.get(&src.name).copied().unwrap_or(src.enabled);
                let overridden = overrides
                    .get(&src.name)
                    .map(|&v| v != src.enabled)
                    .unwrap_or(false);
                json!({
                    "name": src.name,
                    "label": src.label,
                    "type": src.source_type,
                    "tier": src.tier.as_str(),
                    "url": src.url,
                    "enabled": eff_enabled,
                    "default_enabled": src.enabled,
                    "overridden": overridden,
                    "is_custom": is_custom,
                    "interval_seconds": src.interval_seconds,
                    "options": mask_source_options(&src.options),
                    "last_checked_at": st.and_then(|s| s.last_checked_at).map(|dt| format_local_time_tz(dt, tz_cached, tz)),
                    "last_error": st.and_then(|s| s.last_error.clone()),
                    "consecutive_errors": st.map(|s| s.consecutive_errors).unwrap_or(0),
                    "total_seen": st.map(|s| s.total_seen).unwrap_or(0),
                    "last_raw_count": st.map(|s| s.last_raw_count).unwrap_or(0),
                    "last_duration_ms": st.map(|s| s.last_duration_ms).unwrap_or(0),
                })
            })
            .collect();

        let latest_events: Vec<Value> = svc
            .store
            .get_latest_events(None, 12, false)
            .unwrap_or_default()
            .into_iter()
            .map(|ev| {
                let kind_lbl = if ev.event_kind.is_empty() {
                    "动态"
                } else {
                    event_kind_label(&ev.event_kind)
                };
                let clean_extra = |key: &str| {
                    ev.extra
                        .get(key)
                        .and_then(|v| v.as_str())
                        .map(|s| clean_event_body_text(s, "raw"))
                        .unwrap_or_default()
                };
                json!({
                    "fingerprint": ev.fingerprint,
                    "product": ev.product.as_str(),
                    "product_label": ev.product.label(),
                    "tier": ev.tier.as_str(),
                    "event_kind": ev.event_kind,
                    "kind_label": kind_lbl,
                    "scope": ev.scope,
                    "title": clean_event_body_text(&ev.title, "raw"),
                    "title_zh": clean_extra("title_zh"),
                    "title_en": clean_extra("title_en"),
                    "summary": clean_event_body_text(&ev.summary, "raw"),
                    "summary_zh": clean_extra("summary_zh"),
                    "summary_en": clean_extra("summary_en"),
                    "source_label": ev.source_label,
                    "author": ev.author,
                    "published_at": format_local_time_tz(ev.published_at, tz_cached, tz),
                    "published_is_fallback": ev.published_is_fallback,
                    "reset_at": resolve_event_reset_time(&ev)
                        .map(|r| format_reset_time_display_tz(r, tz_cached, tz))
                        .unwrap_or_default(),
                    "url": event_original_post_url(&ev).unwrap_or_default(),
                    "tweet_id": ev.tweet_id,
                })
            })
            .collect();

        let session_labels = svc.store.get_session_labels().unwrap_or_default();
        let targets_out: Vec<Value> = targets
            .iter()
            .map(|t| {
                let skey = t.session_key();
                let lbl = session_labels
                    .get(&skey)
                    .cloned()
                    .unwrap_or_else(|| t.label.clone());
                json!({
                    "target_type": t.target_type.as_str(),
                    "target_id": t.target_id,
                    "origin": t.origin,
                    "label": lbl,
                })
            })
            .collect();

        let today_str = Utc::now()
            .with_timezone(&tz_cached)
            .format("%Y-%m-%d")
            .to_string();
        let weather_subs: Vec<Value> = svc
            .store
            .list_weather_subscriptions(false)
            .unwrap_or_default()
            .iter()
            .map(|w| {
                let lbl = session_labels
                    .get(&w.session_key)
                    .map(String::as_str)
                    .unwrap_or("");
                weather_sub_to_json(w, lbl, &today_str)
            })
            .collect();

        let reminders: Vec<Value> = svc
            .store
            .list_reminders(None, true, 50)
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                let fire_local = crate::models::parse_iso_utc(Some(&r.fire_at))
                    .map(|dt| format_local_time_tz(dt, tz_cached, tz))
                    .unwrap_or_else(|| r.fire_at.clone());
                let lbl = session_labels
                    .get(&r.session_key)
                    .cloned()
                    .unwrap_or_default();
                let repeat_label = format_repeat_label(&r.repeat_rule, &r.notify_time);
                json!({
                    "id": r.id,
                    "session_key": r.session_key,
                    "label": lbl,
                    "content": r.content,
                    "fire_at": r.fire_at,
                    "fire_local": fire_local,
                    "repeat_rule": r.repeat_rule,
                    "repeat_label": repeat_label,
                    "notify_time": r.notify_time,
                    "has_passive_reply": !r.reply_msg_id.is_empty(),
                    "status": r.status,
                })
            })
            .collect();

        let backups = svc.store.list_hot_backups().unwrap_or_default();
        let last_failover: Option<Value> = svc
            .store
            .get_meta("last_llm_failover")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok());

        json!({
            "qq_mode": svc.config.qq.mode,
            "qq_dry_run": svc.config.qq.effective_dry_run(),
            "qq_has_credentials": svc.config.qq.has_credentials(),
            "targets": targets_out,
            "pending_pushes": svc.store.count_pending_pushes().unwrap_or(0),
            "event_counts": svc.store.count_events_by_status().unwrap_or_default(),
            "chat_enabled": chat_settings.enabled,
            "active_provider": active_provider.map(|p| p.to_public_value()),
            "sources": sources_out,
            "source_order_custom": source_order_custom,
            "latest_events": latest_events,
            "weather_subscriptions": weather_subs,
            "reminders": reminders,
            "backups": backups,
            "last_failover": last_failover,
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(payload))
}

pub async fn toggle_monitor_source(
    State(state): State<WebState>,
    Path(source_name): Path<String>,
    Json(body): Json<SourceToggleRequest>,
) -> ApiResult<Json<Value>> {
    let (src, _is_custom) = state
        .service
        .find_source(&source_name)
        .ok_or_else(|| ApiError::not_found(format!("数据源不存在: {source_name}")))?;
    state
        .service
        .store
        .set_source_override(&src.name, body.enabled)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    info!(
        "Toggled source [{}] enabled={} via web console",
        src.name, body.enabled
    );
    Ok(Json(json!({
        "ok": true,
        "name": src.name,
        "label": src.label,
        "enabled": body.enabled,
        "default_enabled": src.enabled,
        "overridden": body.enabled != src.enabled,
    })))
}

async fn validate_custom_source_url(raw_url: &str, skip_ssrf: bool) -> ApiResult<String> {
    let trimmed = raw_url.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| ApiError::bad_request("数据源 URL 格式无效"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request("数据源 URL 仅支持 http/https"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ApiError::bad_request("数据源 URL 缺少域名"))?;
    if !skip_ssrf && is_disallowed_ip_host(host).await {
        return Err(ApiError::bad_request("数据源 URL 指向受限/内网地址，已拒绝"));
    }
    Ok(trimmed.to_string())
}

pub async fn create_monitor_source(
    State(state): State<WebState>,
    Json(body): Json<CustomSourceWriteRequest>,
) -> ApiResult<Json<Value>> {
    let name = body.name.trim();
    if name.eq_ignore_ascii_case("order") {
        return Err(ApiError::bad_request(
            "数据源标识 'order' 为系统保留路径，请换一个标识",
        ));
    }
    if state
        .service
        .config
        .sources
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(name))
    {
        return Err(ApiError::conflict(format!(
            "数据源标识 '{name}' 与内置配置重名，请换一个标识"
        )));
    }
    if state
        .service
        .store
        .list_custom_sources()
        .unwrap_or_default()
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(name))
    {
        return Err(ApiError::conflict(format!(
            "自定义数据源 '{name}' 已存在，请使用编辑功能或更换标识"
        )));
    }
    let clean_url =
        validate_custom_source_url(&body.url, state.service.skip_ssrf_for_test).await?;
    let input = CustomSourceInput {
        name: name.to_string(),
        label: body.label,
        source_type: body.source_type,
        tier: Tier::from_str_lossy(&body.tier),
        url: clean_url,
        enabled: body.enabled,
        interval_seconds: body.interval_seconds,
        options: body.options.unwrap_or_default(),
    };
    let saved = state
        .service
        .store
        .upsert_custom_source(&input)
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
    let _ = state.service.store.clear_source_override(&saved.name);
    info!("Created custom source [{}] ({})", saved.name, saved.source_type);
    Ok(Json(json!({
        "ok": true,
        "source": {
            "name": saved.name,
            "label": saved.label,
            "type": saved.source_type,
            "tier": saved.tier.as_str(),
            "url": saved.url,
            "enabled": saved.enabled,
            "interval_seconds": saved.interval_seconds,
            "is_custom": true,
        }
    })))
}

pub async fn update_monitor_source(
    State(state): State<WebState>,
    Path(source_name): Path<String>,
    Json(body): Json<CustomSourceWriteRequest>,
) -> ApiResult<Json<Value>> {
    if state
        .service
        .config
        .sources
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(&source_name))
    {
        return Err(ApiError::bad_request(
            "内置 config.yaml 数据源仅支持开关与排序，不可在此修改定义",
        ));
    }
    let existing = state
        .service
        .store
        .list_custom_sources()
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.name == source_name)
        .ok_or_else(|| ApiError::not_found("自定义数据源不存在"))?;
    let clean_url =
        validate_custom_source_url(&body.url, state.service.skip_ssrf_for_test).await?;
    let merged_options = match body.options {
        Some(mut incoming) => {
            // Preserve existing secret headers when client round-trips masked header values
            if let (Some(Value::Object(inc_h)), Some(Value::Object(old_h))) = (
                incoming.get_mut("headers"),
                existing.options.get("headers"),
            ) {
                for (k, v) in inc_h.iter_mut() {
                    if is_sensitive_header_name(k) {
                        if let (Some(inc_s), Some(old_s)) =
                            (v.as_str(), old_h.get(k).and_then(|ov| ov.as_str()))
                        {
                            if inc_s == mask_api_key(old_s) {
                                *v = Value::String(old_s.to_string());
                            }
                        }
                    }
                }
            }
            incoming
        }
        None => existing.options,
    };
    let input = CustomSourceInput {
        name: existing.name,
        label: body.label,
        source_type: body.source_type,
        tier: Tier::from_str_lossy(&body.tier),
        url: clean_url,
        enabled: body.enabled,
        interval_seconds: body.interval_seconds,
        // Preserve existing options when UI omits `options` on edit
        options: merged_options,
    };
    let saved = state
        .service
        .store
        .upsert_custom_source(&input)
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
    let _ = state.service.store.clear_source_override(&saved.name);
    Ok(Json(json!({ "ok": true, "name": saved.name })))
}

pub async fn delete_monitor_source(
    State(state): State<WebState>,
    Path(source_name): Path<String>,
) -> ApiResult<Json<Value>> {
    if state
        .service
        .config
        .sources
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(&source_name))
    {
        return Err(ApiError::bad_request(
            "内置 config.yaml 数据源不可删除，可直接关闭开关",
        ));
    }
    let ok = state
        .service
        .store
        .delete_custom_source(&source_name)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("自定义数据源不存在"));
    }
    info!("Deleted custom monitor source [{source_name}]");
    Ok(Json(json!({ "ok": true })))
}

pub async fn save_monitor_sources_order(
    State(state): State<WebState>,
    Json(body): Json<SourceOrderRequest>,
) -> ApiResult<Json<Value>> {
    if body.order.len() > 256 {
        return Err(ApiError::bad_request("数据源排序列表过长"));
    }
    let svc = state.service.clone();
    let req_order = body.order;
    let (canonical, is_custom) = tokio::task::spawn_blocking(move || {
        let all_sources = svc.all_sources();
        let (ordered, is_custom) = order_configured_sources(&all_sources, &req_order);
        let canonical: Vec<String> = ordered.into_iter().map(|(s, _)| s.name.clone()).collect();
        if is_custom {
            svc.store.set_source_order(&canonical)?;
        } else {
            svc.store.set_source_order(&[])?;
        }
        Ok::<_, crate::store::StoreError>((canonical, is_custom))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    info!(
        "Updated monitor source display order via web console (custom={}, count={})",
        is_custom,
        canonical.len()
    );
    Ok(Json(json!({
        "ok": true,
        "order": canonical,
        "source_order_custom": is_custom,
    })))
}

pub async fn test_monitor_source(
    State(state): State<WebState>,
    Path(source_name): Path<String>,
) -> ApiResult<Json<Value>> {
    let (src, mut res) = state
        .service
        .test_single_source(&source_name)
        .await
        .ok_or_else(|| ApiError::not_found(format!("数据源不存在: {source_name}")))?;
    let tz = &state.service.config.app.timezone;
    res.events
        .sort_by_key(|e| std::cmp::Reverse(e.published_at));
    let samples: Vec<Value> = res
        .events
        .iter()
        .take(3)
        .map(|ev| {
            let kind_lbl = if ev.event_kind.is_empty() {
                "动态"
            } else {
                event_kind_label(&ev.event_kind)
            };
            json!({
                "product": ev.product.as_str(),
                "product_label": ev.product.label(),
                "confidence": ev.confidence.as_str(),
                "kind_label": kind_lbl,
                "published_at": format_local_time_tz(ev.published_at, state.tz, tz),
                "title": ev.title,
            })
        })
        .collect();
    Ok(Json(json!({
        "ok": res.error.is_none(),
        "name": src.name,
        "label": src.label,
        "url": src.url,
        "enabled": state.service.is_source_enabled(&src),
        "duration_ms": res.duration_ms,
        "raw_count": res.raw_count,
        "matched_count": res.events.len(),
        "error": res.error,
        "samples": samples,
    })))
}

pub async fn monitor_check(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let summary = state.service.poll_once(true, false, false, None).await;
    Ok(Json(json!({
        "sources_checked": summary.sources_checked,
        "sources_not_modified": summary.sources_not_modified,
        "sources_failed": summary.sources_failed,
        "seeded": summary.seeded,
        "new_events": summary.new_events,
        "suppressed": summary.suppressed,
        "sent": summary.sent,
        "failed_pushes": summary.failed_pushes,
    })))
}

pub async fn monitor_test_push(
    State(state): State<WebState>,
    body_bytes: Bytes,
) -> ApiResult<Json<Value>> {
    let req: TestPushRequest = if body_bytes.is_empty() {
        TestPushRequest::default()
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|_| ApiError::bad_request("无效的 JSON 请求体"))?
    };
    let targets = state.service.get_push_targets();
    if targets.is_empty() {
        return Err(ApiError::bad_request(
            "当前没有已订阅的 QQ 推送目标，请先在 QQ 给机器人发送 /subscribe",
        ));
    }
    let now_str = format_local_time_tz(Utc::now(), state.tz, &state.service.config.app.timezone);
    let text = req
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("【测试通知】来自 Web 控制台的连接测试。\n时间：{now_str}"));

    let mut results = Vec::with_capacity(targets.len());
    for t in targets {
        match state
            .service
            .qq_client
            .send_text(&t, &text, None, None, None)
            .await
        {
            Ok(_) => results.push(json!({ "target": t.session_key(), "ok": true })),
            Err(exc) => results
                .push(json!({ "target": t.session_key(), "ok": false, "error": exc.to_string() })),
        }
    }
    Ok(Json(json!({ "results": results })))
}

// -------------------- Weather Reminder Subscriptions --------------------

pub async fn list_weather_subs(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let labels = state.service.store.get_session_labels().unwrap_or_default();
    let today_str = Utc::now()
        .with_timezone(&state.tz)
        .format("%Y-%m-%d")
        .to_string();
    let subs: Vec<Value> = state
        .service
        .store
        .list_weather_subscriptions(false)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .iter()
        .map(|w| {
            let lbl = labels.get(&w.session_key).map(String::as_str).unwrap_or("");
            weather_sub_to_json(w, lbl, &today_str)
        })
        .collect();
    Ok(Json(json!({ "subscriptions": subs })))
}

pub async fn put_weather_sub(
    State(state): State<WebState>,
    Json(body): Json<WeatherSubWriteRequest>,
) -> ApiResult<Json<Value>> {
    let skey = body.session_key.trim();

    let clean_mode = if let Some(ref m) = body.mode {
        let norm = normalize_weather_mode(m).ok_or_else(|| {
            ApiError::bad_request("提醒模式仅支持 daily（每天）或 rain_snow（仅雨雪）")
        })?;
        Some(norm)
    } else {
        None
    };

    let clean_time = if let Some(ref t) = body.notify_time {
        let norm = normalize_notify_time(t)
            .ok_or_else(|| ApiError::bad_request("推送时间格式应为 HH:MM（如 07:30）"))?;
        Some(norm)
    } else {
        None
    };

    let clean_weekdays = if let Some(ref w) = body.weekdays {
        let norm = normalize_weather_weekdays(w)
            .ok_or_else(|| ApiError::bad_request("推送星期格式无效，至少需选择 1 天（1-7）"))?;
        Some(norm)
    } else {
        None
    };

    let clean_paused = if let Some(ref p) = body.paused_until {
        let norm = normalize_paused_until(p)
            .ok_or_else(|| ApiError::bad_request("暂停日期格式应为 YYYY-MM-DD 或留空"))?;
        Some(norm)
    } else {
        None
    };

    let updated = if let Some(q) = body
        .location_query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // Guard before external geocoding call so unknown sessions fail fast without network I/O
        if state
            .service
            .store
            .get_weather_subscription(skey)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .is_none()
        {
            return Err(ApiError::not_found("未找到该会话的天气订阅"));
        }
        let geo = state
            .service
            .weather
            .geocode_location(q)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        state
            .service
            .store
            .patch_weather_subscription(
                skey,
                &WeatherSubPatch {
                    mode: clean_mode,
                    notify_time: clean_time.as_deref(),
                    weekdays: clean_weekdays.as_deref(),
                    paused_until: clean_paused.as_deref(),
                    enabled: body.enabled,
                    location_query: Some(q),
                    location_name: Some(&geo.display_name),
                    latitude: Some(geo.latitude),
                    longitude: Some(geo.longitude),
                },
            )
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("未找到该会话的天气订阅"))?
    } else {
        state
            .service
            .store
            .patch_weather_subscription(
                skey,
                &WeatherSubPatch {
                    mode: clean_mode,
                    notify_time: clean_time.as_deref(),
                    weekdays: clean_weekdays.as_deref(),
                    paused_until: clean_paused.as_deref(),
                    enabled: body.enabled,
                    ..Default::default()
                },
            )
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("未找到该会话的天气订阅"))?
    };

    // Prevent unintended immediate push if today's notify_time has already passed
    let local_now = Utc::now().with_timezone(&state.tz);
    let today_str = local_now.format("%Y-%m-%d").to_string();
    if updated.enabled && local_now.format("%H:%M").to_string() >= updated.notify_time {
        let _ =
            state
                .service
                .store
                .mark_weather_checked(skey, &today_str, None, &updated.last_summary);
    }
    let label = state
        .service
        .store
        .get_session_label(skey)
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "subscription": weather_sub_to_json(&updated, &label, &today_str),
    })))
}

pub async fn delete_weather_sub(
    State(state): State<WebState>,
    Query(q): Query<WeatherSubDeleteQuery>,
) -> ApiResult<Json<Value>> {
    let ok = state
        .service
        .store
        .delete_weather_subscription(q.session_key.trim())
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("天气订阅不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}

pub async fn test_weather_sub(
    State(state): State<WebState>,
    Json(body): Json<WeatherSubTestRequest>,
) -> ApiResult<Json<Value>> {
    let sub = state
        .service
        .store
        .get_weather_subscription(body.session_key.trim())
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("未找到该会话的天气订阅"))?;

    let tz = &state.service.config.app.timezone;
    let report = state
        .service
        .weather
        .fetch_weather(sub.latitude, sub.longitude, &sub.location_name, tz)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    let fallback_msg = format_weather_push(&report, &sub.mode);
    let msg = state
        .service
        .chat_service
        .compose_weather_message(
            &sub.session_key,
            &report,
            "push",
            &sub.mode,
            &sub.notify_time,
            sub.enabled,
            &fallback_msg,
        )
        .await;

    if body.send {
        let ttype = TargetType::from_str_strict(&sub.target_type)
            .ok_or_else(|| ApiError::bad_request("天气订阅目标类型无效"))?;
        let target = PushTarget::new(ttype, sub.target_id.clone(), "subscriber");
        state
            .service
            .qq_client
            .send_text(&target, &msg, None, None, None)
            .await
            .map_err(|e| ApiError::bad_gateway(format!("QQ 推送失败：{e}")))?;
        let _ = state.service.store.append_chat_message(
            &sub.session_key,
            "assistant",
            &msg,
            "天气提醒",
            "weather",
            2000,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "sent": body.send,
        "is_rain_or_snow": report.today.is_rain_or_snow(),
        "message": msg,
    })))
}

// -------------------- SQLite Online Hot Backups (Item 7b) --------------------

pub async fn list_backups(State(state): State<WebState>) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let backups = tokio::task::spawn_blocking(move || store.list_hot_backups())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "backups": backups })))
}

pub async fn create_backup(State(state): State<WebState>) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let tz = state.service.config.app.timezone.clone();
    let (created, backups) = tokio::task::spawn_blocking(move || {
        let info = store.create_hot_backup(&tz, 7)?;
        let list = store.list_hot_backups()?;
        Ok::<_, StoreError>((info, list))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    info!(
        "Created manual SQLite hot backup {} ({} bytes)",
        created.filename, created.size_bytes
    );
    Ok(Json(json!({ "ok": true, "backup": created, "backups": backups })))
}

pub async fn download_backup(
    State(state): State<WebState>,
    Path(filename): Path<String>,
) -> ApiResult<Response> {
    let path = state
        .service
        .store
        .resolve_backup_path(&filename)
        .map_err(|e| ApiError::not_found(e.to_string()))?;
    // Defense-in-depth async canonical containment check inside backups_dir()
    let dir_canon = tokio::fs::canonicalize(state.service.store.backups_dir())
        .await
        .map_err(|_| ApiError::not_found("备份目录不存在"))?;
    let path_canon = tokio::fs::canonicalize(&path)
        .await
        .map_err(|_| ApiError::not_found("备份文件不存在"))?;
    if !path_canon.starts_with(&dir_canon) {
        return Err(ApiError::not_found("备份文件不存在"));
    }
    let file = tokio::fs::File::open(&path_canon)
        .await
        .map_err(|e| ApiError::internal(format!("打开备份文件失败：{e}")))?;
    let len = file.metadata().await.map(|m| m.len()).ok();
    let clean_name = path_canon
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tinyrobots.db");
    let disp = format!("attachment; filename=\"{clean_name}\"");
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_DISPOSITION, disp)
        .header(CACHE_CONTROL, "private, no-store");
    if let Some(n) = len {
        builder = builder.header(CONTENT_LENGTH, n);
    }
    builder
        .body(crate::web::stream_file_body(file))
        .map_err(|e| ApiError::internal(e.to_string()))
}

// -------------------- Scheduled Reminders (Item 1) --------------------

pub async fn list_reminders(
    State(state): State<WebState>,
    Query(q): Query<ReminderListQuery>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let tz_name = state.service.config.app.timezone.clone();
    let tz = state.tz;
    let items = tokio::task::spawn_blocking(move || {
        let skey = q
            .session_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let rows = store
            .list_reminders(skey, !q.include_done, 100)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let single_label = skey.and_then(|sk| store.get_session_label(sk).ok().flatten());
        let all_labels = if skey.is_none() {
            store.get_session_labels().unwrap_or_default()
        } else {
            HashMap::new()
        };
        let out: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                let fire_local = crate::models::parse_iso_utc(Some(&r.fire_at))
                    .map(|dt| format_local_time_tz(dt, tz, &tz_name))
                    .unwrap_or_else(|| r.fire_at.clone());
                let lbl = if skey.is_some() {
                    single_label.clone().unwrap_or_default()
                } else {
                    all_labels.get(&r.session_key).cloned().unwrap_or_default()
                };
                json!({
                    "id": r.id,
                    "session_key": r.session_key,
                    "label": lbl,
                    "content": r.content,
                    "fire_at": r.fire_at,
                    "fire_local": fire_local,
                    "repeat_rule": r.repeat_rule,
                    "repeat_label": format_repeat_label(&r.repeat_rule, &r.notify_time),
                    "notify_time": r.notify_time,
                    "has_passive_reply": !r.reply_msg_id.is_empty(),
                    "status": r.status,
                })
            })
            .collect();
        Ok::<_, ApiError>(out)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(json!({ "reminders": items })))
}

pub async fn create_reminder(
    State(state): State<WebState>,
    Json(body): Json<ReminderCreateRequest>,
) -> ApiResult<Json<Value>> {
    let skey = body.session_key.trim();
    if skey.is_empty() || skey.len() > 200 || skey.chars().any(|c| c.is_control()) {
        return Err(ApiError::bad_request("无效的会话标识"));
    }
    if body.spec.chars().count() > 500 {
        return Err(ApiError::bad_request("提醒描述过长（最多 500 字符）"));
    }
    let Some((tt, tid)) = skey.split_once(':') else {
        return Err(ApiError::bad_request("无效的会话标识（格式如 c2c:xxx）"));
    };
    if !matches!(tt, "c2c" | "group" | "channel" | "web") || tid.trim().is_empty() {
        return Err(ApiError::bad_request("无效的会话目标类型"));
    }
    let tz = &state.service.config.app.timezone;
    let parsed = parse_reminder_spec(&body.spec, tz, Utc::now()).map_err(ApiError::bad_request)?;
    let rem = state
        .service
        .store
        .create_reminder(
            skey,
            tt,
            tid.trim(),
            &parsed.content,
            parsed.fire_at,
            &parsed.repeat_rule,
            &parsed.notify_time,
            None,
        )
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
    let fire_local = format_local_time_tz(parsed.fire_at, state.tz, tz);
    let label = state
        .service
        .store
        .get_session_label(&rem.session_key)
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "reminder": {
            "id": rem.id,
            "session_key": rem.session_key,
            "label": label,
            "content": rem.content,
            "fire_at": rem.fire_at,
            "fire_local": fire_local,
            "repeat_rule": rem.repeat_rule,
            "repeat_label": format_repeat_label(&rem.repeat_rule, &rem.notify_time),
            "notify_time": rem.notify_time,
            "has_passive_reply": !rem.reply_msg_id.is_empty(),
            "status": rem.status,
        }
    })))
}

pub async fn delete_reminder(
    State(state): State<WebState>,
    Path(reminder_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let ok = state
        .service
        .store
        .delete_reminder(reminder_id)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("提醒不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}
