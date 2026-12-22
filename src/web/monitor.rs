use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::info;

use crate::config::SourceConfig;
use crate::formatter::{format_local_time, get_zone};
use crate::models::{event_kind_label, PushTarget, TargetType, WeatherSubscription};
use crate::store::weather::WeatherSubPatch;
use crate::weather::{
    format_weather_push, normalize_notify_time, normalize_paused_until, normalize_weather_mode,
    normalize_weather_weekdays, weather_weekdays_label,
};
use crate::web::{require_auth, ApiError, ApiResult, WebState};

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
    sources: &'a [SourceConfig],
    saved_order: &[String],
) -> (Vec<&'a SourceConfig>, bool) {
    if saved_order.is_empty() {
        return (sources.iter().collect(), false);
    }
    let by_name: HashMap<&str, &'a SourceConfig> =
        sources.iter().map(|s| (s.name.as_str(), s)).collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(sources.len());
    let mut ordered: Vec<&'a SourceConfig> = Vec::with_capacity(sources.len());

    for raw in saved_order {
        let name = raw.trim();
        if let Some(&src) = by_name.get(name) {
            if seen.insert(src.name.as_str()) {
                ordered.push(src);
            }
        }
    }
    for src in sources {
        if seen.insert(src.name.as_str()) {
            ordered.push(src);
        }
    }

    let is_custom = ordered
        .iter()
        .map(|s| s.name.as_str())
        .ne(sources.iter().map(|s| s.name.as_str()));
    (ordered, is_custom)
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

fn weather_sub_with_label(
    w: &WeatherSubscription,
    labels: &HashMap<String, String>,
    today_str: &str,
) -> Value {
    let mut v = serde_json::to_value(w).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert(
            "label".to_string(),
            Value::String(labels.get(&w.session_key).cloned().unwrap_or_default()),
        );
        obj.insert(
            "weekdays_label".to_string(),
            Value::String(weather_weekdays_label(&w.weekdays)),
        );
        let paused_active = !w.paused_until.is_empty() && w.paused_until.as_str() >= today_str;
        obj.insert("paused_active".to_string(), Value::Bool(paused_active));
    }
    v
}

pub async fn monitor_overview(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let svc = state.service.clone();
    let payload = tokio::task::spawn_blocking(move || {
        let tz = &svc.config.app.timezone;
        let states = svc.store.list_source_states().unwrap_or_default();
        let targets = svc.get_push_targets();
        let active_provider = svc.store.get_active_provider().ok().flatten();
        let chat_settings = svc.store.get_chat_settings().unwrap_or_default();
        let overrides = svc.store.get_source_overrides().unwrap_or_default();
        let saved_order = svc.store.get_source_order().unwrap_or_default();
        let (ordered_sources, source_order_custom) =
            order_configured_sources(&svc.config.sources, &saved_order);

        let sources_out: Vec<Value> = ordered_sources
            .into_iter()
            .map(|src| {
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
                    "interval_seconds": src.interval_seconds,
                    "last_checked_at": st.and_then(|s| s.last_checked_at).map(|dt| format_local_time(dt, tz)),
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
                json!({
                    "fingerprint": ev.fingerprint,
                    "product": ev.product.as_str(),
                    "product_label": ev.product.label(),
                    "tier": ev.tier.as_str(),
                    "event_kind": ev.event_kind,
                    "kind_label": kind_lbl,
                    "scope": ev.scope,
                    "title": ev.title,
                    "summary": ev.summary,
                    "source_label": ev.source_label,
                    "author": ev.author,
                    "published_at": format_local_time(ev.published_at, tz),
                    "url": if !ev.url.is_empty() { ev.url } else { ev.original_url },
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
            .with_timezone(&get_zone(tz))
            .format("%Y-%m-%d")
            .to_string();
        let weather_subs: Vec<Value> = svc
            .store
            .list_weather_subscriptions(false)
            .unwrap_or_default()
            .iter()
            .map(|w| weather_sub_with_label(w, &session_labels, &today_str))
            .collect();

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
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(payload))
}

pub async fn toggle_monitor_source(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(source_name): Path<String>,
    Json(body): Json<SourceToggleRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let src = state
        .service
        .config
        .sources
        .iter()
        .find(|s| s.name == source_name)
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

pub async fn save_monitor_sources_order(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<SourceOrderRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    if body.order.len() > 256 {
        return Err(ApiError::bad_request("数据源排序列表过长"));
    }
    let svc = state.service.clone();
    let req_order = body.order;
    let (canonical, is_custom) = tokio::task::spawn_blocking(move || {
        let (ordered, is_custom) = order_configured_sources(&svc.config.sources, &req_order);
        let canonical: Vec<String> = ordered.into_iter().map(|s| s.name.clone()).collect();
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
    headers: HeaderMap,
    Path(source_name): Path<String>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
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
                "published_at": format_local_time(ev.published_at, tz),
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
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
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
    headers: HeaderMap,
    body_bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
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
    let now_str = format_local_time(Utc::now(), &state.service.config.app.timezone);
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
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let labels = state.service.store.get_session_labels().unwrap_or_default();
    let today_str = Utc::now()
        .with_timezone(&get_zone(&state.service.config.app.timezone))
        .format("%Y-%m-%d")
        .to_string();
    let subs: Vec<Value> = state
        .service
        .store
        .list_weather_subscriptions(false)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .iter()
        .map(|w| weather_sub_with_label(w, &labels, &today_str))
        .collect();
    Ok(Json(json!({ "subscriptions": subs })))
}

pub async fn put_weather_sub(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<WeatherSubWriteRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let skey = body.session_key.trim();
    let existing = state
        .service
        .store
        .get_weather_subscription(skey)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("未找到该会话的天气订阅"))?;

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
    let local_now = Utc::now().with_timezone(&get_zone(&state.service.config.app.timezone));
    let today_str = local_now.format("%Y-%m-%d").to_string();
    if updated.enabled && local_now.format("%H:%M").to_string() >= updated.notify_time {
        let _ =
            state
                .service
                .store
                .mark_weather_checked(skey, &today_str, None, &updated.last_summary);
    }
    let _ = existing;

    let labels = state.service.store.get_session_labels().unwrap_or_default();
    Ok(Json(json!({
        "ok": true,
        "subscription": weather_sub_with_label(&updated, &labels, &today_str),
    })))
}

pub async fn delete_weather_sub(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<WeatherSubDeleteQuery>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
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
    headers: HeaderMap,
    Json(body): Json<WeatherSubTestRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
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
