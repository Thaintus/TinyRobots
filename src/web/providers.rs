use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::info;

use crate::llm::{provider_presets, validate_base_url, validate_protocol, ChatTurnMessage};
use crate::models::{
    is_sensitive_header_name, mask_api_key, truncate_chars, LLMProvider, ProviderUsageSummary,
    DEFAULT_THINKING_EFFORTS, MODEL_THINKING_EFFORTS,
};
use crate::store::{ProviderInput, StoreError, UsageRecord};
use crate::web::{format_iso_local_tz, ApiError, ApiResult, WebState};

#[derive(Debug, Deserialize)]
pub struct ProviderWriteRequest {
    pub name: String,
    #[serde(default = "default_openai_proto")]
    pub protocol: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    pub model: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default)]
    pub use_proxy: bool,
    #[serde(default)]
    pub set_active: Option<bool>,
    #[serde(default)]
    pub thinking_enabled: Option<bool>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub model_thinking: Option<HashMap<String, String>>,
    #[serde(default)]
    pub fallback_enabled: Option<bool>,
    #[serde(default)]
    pub priority: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ProviderFailoverWriteRequest {
    #[serde(default)]
    pub fallback_enabled: Option<bool>,
    #[serde(default)]
    pub priority: Option<i64>,
}

fn default_openai_proto() -> String {
    "openai".to_string()
}

#[derive(Debug, Deserialize)]
pub struct ProviderThinkingWriteRequest {
    #[serde(default)]
    pub thinking_enabled: Option<bool>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub model_thinking: Option<HashMap<String, String>>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ProviderActivateRequest {
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ProviderProbeRequest {
    #[serde(default)]
    pub provider_id: Option<i64>,
    #[serde(default = "default_probe_name")]
    pub name: String,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub extra_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub use_proxy: Option<bool>,
    #[serde(default)]
    pub thinking_enabled: Option<bool>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    #[serde(default)]
    pub model_thinking: Option<HashMap<String, String>>,
    #[serde(default = "default_probe_prompt")]
    pub prompt: String,
}

fn default_probe_name() -> String {
    "测试供应商".to_string()
}

fn default_probe_prompt() -> String {
    "你好，请用一句话简短回复“连接测试成功”。".to_string()
}

fn clean_headers(raw: &HashMap<String, String>) -> ApiResult<HashMap<String, String>> {
    let mut cleaned = HashMap::new();
    for (k, v) in raw {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        if key.chars().count() > 100 || v.chars().count() > 1000 {
            return Err(ApiError::bad_request(format!(
                "自定义 Header 过长: {}",
                truncate_chars(key, 40)
            )));
        }
        cleaned.insert(key.to_string(), v.clone());
    }
    Ok(cleaned)
}

fn validate_default_effort(raw: Option<&str>, fallback: &str) -> ApiResult<String> {
    let Some(r) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(fallback.to_string());
    };
    let val = r.to_ascii_lowercase();
    if !DEFAULT_THINKING_EFFORTS.contains(&val.as_str()) {
        return Err(ApiError::bad_request(format!(
            "无效的默认思考强度: '{r}'（支持: {}）",
            DEFAULT_THINKING_EFFORTS.join(", ")
        )));
    }
    Ok(val)
}

fn validate_model_thinking_map(
    raw: Option<&HashMap<String, String>>,
) -> ApiResult<HashMap<String, String>> {
    let Some(map) = raw else {
        return Ok(HashMap::new());
    };
    let mut cleaned = HashMap::new();
    for (k, v) in map {
        let mk = k.trim();
        if mk.is_empty() {
            continue;
        }
        if mk.chars().count() > 180 {
            return Err(ApiError::bad_request(format!(
                "模型名称过长: {}",
                truncate_chars(mk, 40)
            )));
        }
        let mv = v.trim().to_ascii_lowercase();
        if matches!(mv.as_str(), "" | "inherit" | "default") {
            continue;
        }
        if mv != "off" && !DEFAULT_THINKING_EFFORTS.contains(&mv.as_str()) {
            return Err(ApiError::bad_request(format!(
                "模型 {mk} 的思考强度无效: '{v}'（支持: {}）",
                MODEL_THINKING_EFFORTS.join(", ")
            )));
        }
        cleaned.insert(mk.to_string(), mv);
    }
    Ok(cleaned)
}

fn empty_usage_value() -> Value {
    let zero = json!({
        "calls": 0,
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "reasoning_tokens": 0,
        "total_tokens": 0
    });
    json!({
        "total": zero.clone(),
        "today": zero.clone(),
        "month": zero,
        "by_model": [],
        "last_used_at": "",
        "last_used_local": "",
    })
}

fn provider_with_usage(
    prov: &LLMProvider,
    usage_map: &HashMap<i64, ProviderUsageSummary>,
    tz: chrono_tz::Tz,
) -> Value {
    let mut out = prov.to_public_value();
    let usage_val = if let Some(u) = usage_map.get(&prov.id) {
        let last_local = format_iso_local_tz(&u.last_used_at, tz);
        let mut uv = serde_json::to_value(u).unwrap_or_else(|_| empty_usage_value());
        if let Some(obj) = uv.as_object_mut() {
            obj.insert("last_used_local".to_string(), Value::String(last_local));
        }
        uv
    } else {
        empty_usage_value()
    };
    if let Some(obj) = out.as_object_mut() {
        obj.insert("usage".to_string(), usage_val);
    }
    out
}

fn unmask_sensitive_headers(
    extra_headers: &mut HashMap<String, String>,
    existing_headers: &HashMap<String, String>,
) {
    for (k, v) in extra_headers.iter_mut() {
        if is_sensitive_header_name(k) {
            let old_opt = existing_headers.get(k).or_else(|| {
                existing_headers
                    .iter()
                    .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
                    .map(|(_, ev)| ev)
            });
            if let Some(old_v) = old_opt {
                if !old_v.is_empty() && *v == mask_api_key(old_v) {
                    *v = old_v.clone();
                }
            }
        }
    }
}

fn resolve_probe_provider(
    state: &WebState,
    body: &ProviderProbeRequest,
    require_model: bool,
) -> ApiResult<LLMProvider> {
    let stored = if let Some(pid) = body.provider_id {
        match state.service.store.get_provider(pid) {
            Ok(Some(p)) => Some(p),
            Ok(None) => return Err(ApiError::not_found("指定的供应商不存在")),
            Err(e) => return Err(ApiError::internal(e.to_string())),
        }
    } else {
        None
    };

    let proto_raw = body
        .protocol
        .as_deref()
        .or_else(|| stored.as_ref().map(|p| p.protocol.as_str()))
        .unwrap_or("openai");
    let base_raw = body
        .base_url
        .as_deref()
        .or_else(|| stored.as_ref().map(|p| p.base_url.as_str()))
        .unwrap_or("");
    let model_raw = body
        .model
        .as_deref()
        .or_else(|| stored.as_ref().map(|p| p.model.as_str()))
        .unwrap_or("");
    let api_key = match body.api_key.as_deref().map(str::trim) {
        Some(k) if !k.is_empty() => k.to_string(),
        _ => stored
            .as_ref()
            .map(|p| p.api_key.clone())
            .unwrap_or_default(),
    };
    let mut extra_headers = clean_headers(
        body.extra_headers
            .as_ref()
            .or_else(|| stored.as_ref().map(|p| &p.extra_headers))
            .unwrap_or(&HashMap::new()),
    )?;
    if body.extra_headers.is_some() {
        if let Some(ref existing) = stored {
            unmask_sensitive_headers(&mut extra_headers, &existing.extra_headers);
        }
    }
    let use_proxy = body
        .use_proxy
        .or_else(|| stored.as_ref().map(|p| p.use_proxy))
        .unwrap_or(false);
    let name = if !body.name.trim().is_empty() {
        body.name.trim().to_string()
    } else if let Some(p) = &stored {
        p.name.clone()
    } else {
        "测试供应商".to_string()
    };

    let protocol =
        validate_protocol(proto_raw).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let base_url = validate_base_url(base_raw).map_err(|e| ApiError::bad_request(e.to_string()))?;

    if require_model && model_raw.trim().is_empty() {
        return Err(ApiError::bad_request("请先填写或选择一个模型名称"));
    }

    let thinking_enabled = body
        .thinking_enabled
        .or_else(|| stored.as_ref().map(|p| p.thinking_enabled))
        .unwrap_or(false);
    let thinking_effort = if body.thinking_effort.is_some() {
        validate_default_effort(body.thinking_effort.as_deref(), "medium")?
    } else {
        stored
            .as_ref()
            .map(|p| p.thinking_effort.clone())
            .unwrap_or_else(|| "medium".to_string())
    };
    let model_thinking = if body.model_thinking.is_some() {
        validate_model_thinking_map(body.model_thinking.as_ref())?
    } else {
        stored
            .as_ref()
            .map(|p| p.model_thinking.clone())
            .unwrap_or_default()
    };

    Ok(LLMProvider {
        id: stored.as_ref().map(|p| p.id).unwrap_or(0),
        name,
        protocol,
        base_url,
        api_key,
        model: model_raw.trim().to_string(),
        models: stored
            .as_ref()
            .map(|p| p.models.clone())
            .unwrap_or_default(),
        extra_headers,
        use_proxy,
        is_active: stored.as_ref().map(|p| p.is_active).unwrap_or(false),
        created_at: String::new(),
        updated_at: String::new(),
        thinking_enabled,
        thinking_effort,
        model_thinking,
        last_quota: None,
        fallback_enabled: false,
        priority: 100,
    })
}

pub async fn get_presets() -> ApiResult<axum::response::Response> {
    static CACHED_JSON: std::sync::OnceLock<axum::body::Bytes> = std::sync::OnceLock::new();
    let bytes = CACHED_JSON.get_or_init(|| {
        axum::body::Bytes::from(
            serde_json::to_vec(&json!({ "presets": provider_presets() }))
                .unwrap_or_else(|_| b"{\"presets\":[]}".to_vec()),
        )
    });
    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CACHE_CONTROL, "private, max-age=86400")
        .body(axum::body::Body::from(bytes.clone()))
        .unwrap_or_else(|_| {
            axum::response::IntoResponse::into_response(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            )
        }))
}

pub async fn list_providers(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let tz_str = state.service.config.app.timezone.clone();
    let (usage_map, list) = tokio::task::spawn_blocking(move || {
        let usage = store
            .get_provider_usage_summary(&tz_str, None, None)
            .unwrap_or_default();
        let providers = store.list_providers()?;
        Ok::<_, crate::store::StoreError>((usage, providers))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let tz = state.tz;
    let items: Vec<Value> = list
        .iter()
        .map(|p| provider_with_usage(p, &usage_map, tz))
        .collect();
    Ok(Json(json!({
        "providers": items,
        "proxy_configured": !state.service.config.app.proxy.trim().is_empty(),
    })))
}

pub async fn create_provider(
    State(state): State<WebState>,
    Json(body): Json<ProviderWriteRequest>,
) -> ApiResult<Json<Value>> {
    if body.name.trim().is_empty() || body.name.chars().count() > 80 {
        return Err(ApiError::bad_request("供应商名称不能为空且不超过 80 字"));
    }
    if body.model.trim().is_empty() || body.model.chars().count() > 180 {
        return Err(ApiError::bad_request("模型名称不能为空且不超过 180 字"));
    }
    let protocol =
        validate_protocol(&body.protocol).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let base_url =
        validate_base_url(&body.base_url).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let extra_headers = clean_headers(&body.extra_headers)?;
    let t_effort = validate_default_effort(body.thinking_effort.as_deref(), "medium")?;
    let m_thinking = validate_model_thinking_map(body.model_thinking.as_ref())?;

    let input = ProviderInput {
        name: body.name.trim().to_string(),
        protocol,
        base_url,
        api_key: body.api_key,
        clear_api_key: false,
        model: body.model.trim().to_string(),
        models: body.models,
        extra_headers,
        use_proxy: body.use_proxy,
        set_active: body.set_active,
        thinking_enabled: Some(body.thinking_enabled.unwrap_or(false)),
        thinking_effort: Some(t_effort),
        model_thinking: Some(m_thinking),
    };
    let mut created = state
        .service
        .store
        .create_provider(&input)
        .map_err(|e| match e {
            StoreError::Conflict(msg) => ApiError::conflict(msg),
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
    if body.fallback_enabled.is_some() || body.priority.is_some() {
        if let Some(upd) = state
            .service
            .store
            .update_provider_failover(created.id, body.fallback_enabled, body.priority)
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            created = upd;
        }
    }
    info!(
        "Created LLM provider id={} name={} protocol={} model={}",
        created.id, created.name, created.protocol, created.model
    );
    Ok(Json(json!({
        "provider": provider_with_usage(&created, &HashMap::new(), state.tz)
    })))
}

pub async fn update_provider(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
    Json(body): Json<ProviderWriteRequest>,
) -> ApiResult<Json<Value>> {
    let name = body.name.trim().to_string();
    let model = body.model.trim().to_string();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(ApiError::bad_request("供应商名称不能为空且长度不超过 80"));
    }
    if model.is_empty() || model.chars().count() > 180 {
        return Err(ApiError::bad_request(
            "默认模型 ID 不能为空且长度不超过 180",
        ));
    }
    let protocol =
        validate_protocol(&body.protocol).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let base_url =
        validate_base_url(&body.base_url).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mut extra_headers = clean_headers(&body.extra_headers)?;
    // Preserve stored sensitive header values when UI submits back masked placeholders
    if let Ok(Some(existing)) = state.service.store.get_provider(provider_id) {
        unmask_sensitive_headers(&mut extra_headers, &existing.extra_headers);
    }
    let t_effort = if body.thinking_effort.is_some() {
        Some(validate_default_effort(
            body.thinking_effort.as_deref(),
            "medium",
        )?)
    } else {
        None
    };
    let m_thinking = if body.model_thinking.is_some() {
        Some(validate_model_thinking_map(body.model_thinking.as_ref())?)
    } else {
        None
    };

    let input = ProviderInput {
        name,
        protocol,
        base_url,
        api_key: body.api_key,
        clear_api_key: body.clear_api_key,
        model,
        models: body.models,
        extra_headers,
        use_proxy: body.use_proxy,
        set_active: body.set_active,
        thinking_enabled: body.thinking_enabled,
        thinking_effort: t_effort,
        model_thinking: m_thinking,
    };
    let store = state.service.store.clone();
    let tz_name = state.service.config.app.timezone.clone();
    let tz = state.tz;
    let fb_enabled = body.fallback_enabled;
    let prio = body.priority;
    let (updated, usage_map) = tokio::task::spawn_blocking(move || {
        let mut updated = store
            .update_provider(provider_id, &input)
            .map_err(|e| match e {
                StoreError::Conflict(msg) => ApiError::conflict(msg),
                StoreError::Validation(msg) => ApiError::bad_request(msg),
                other => ApiError::internal(other.to_string()),
            })?
            .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
        if fb_enabled.is_some() || prio.is_some() {
            if let Some(upd) = store
                .update_provider_failover(updated.id, fb_enabled, prio)
                .map_err(|e| ApiError::internal(e.to_string()))?
            {
                updated = upd;
            }
        }
        let usage_map = store
            .get_provider_usage_summary(&tz_name, Some(updated.id), None)
            .unwrap_or_default();
        Ok::<_, ApiError>((updated, usage_map))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    info!(
        "Updated LLM provider id={} name={} model={} active={}",
        updated.id, updated.name, updated.model, updated.is_active
    );
    Ok(Json(json!({
        "provider": provider_with_usage(&updated, &usage_map, tz)
    })))
}

pub async fn patch_provider_thinking(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
    Json(body): Json<ProviderThinkingWriteRequest>,
) -> ApiResult<Json<Value>> {
    let t_effort = if body.thinking_effort.is_some() {
        Some(validate_default_effort(
            body.thinking_effort.as_deref(),
            "medium",
        )?)
    } else {
        None
    };
    let m_thinking = if body.model_thinking.is_some() {
        Some(validate_model_thinking_map(body.model_thinking.as_ref())?)
    } else {
        None
    };
    let single_pair = if let Some(ref m_raw) = body.model {
        let mk = m_raw.trim().to_string();
        if mk.is_empty() {
            return Err(ApiError::bad_request("模型名称不能为空"));
        }
        let mv = body
            .effort
            .as_deref()
            .unwrap_or("inherit")
            .trim()
            .to_ascii_lowercase();
        if !matches!(mv.as_str(), "" | "default") && !MODEL_THINKING_EFFORTS.contains(&mv.as_str())
        {
            return Err(ApiError::bad_request(format!(
                "无效的模型思考强度: '{mv}'（支持: {}）",
                MODEL_THINKING_EFFORTS.join(", ")
            )));
        }
        Some((mk, mv))
    } else {
        None
    };

    let store = state.service.store.clone();
    let tz_name = state.service.config.app.timezone.clone();
    let tz = state.tz;
    let t_en = body.thinking_enabled;
    let (updated, usage_map) = tokio::task::spawn_blocking(move || {
        let updated = store
            .update_provider_thinking(
                provider_id,
                t_en,
                t_effort.as_deref(),
                m_thinking.as_ref(),
                single_pair.as_ref().map(|(k, v)| (k.as_str(), v.as_str())),
            )
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
        let usage_map = store
            .get_provider_usage_summary(&tz_name, Some(updated.id), None)
            .unwrap_or_default();
        Ok::<_, ApiError>((updated, usage_map))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;

    Ok(Json(json!({
        "provider": provider_with_usage(&updated, &usage_map, tz)
    })))
}

pub async fn patch_provider_failover(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
    Json(body): Json<ProviderFailoverWriteRequest>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let tz_name = state.service.config.app.timezone.clone();
    let tz = state.tz;
    let (updated, usage_map) = tokio::task::spawn_blocking(move || {
        let updated = store
            .update_provider_failover(provider_id, body.fallback_enabled, body.priority)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
        let usage_map = store
            .get_provider_usage_summary(&tz_name, Some(updated.id), None)
            .unwrap_or_default();
        Ok::<_, ApiError>((updated, usage_map))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(json!({
        "provider": provider_with_usage(&updated, &usage_map, tz)
    })))
}

pub async fn fetch_provider_quota(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let provider = state
        .service
        .store
        .get_provider(provider_id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
    let tz = &state.service.config.app.timezone;
    let quota = state.service.llm.fetch_quota(&provider, tz, 12.0).await;
    let _ = state
        .service
        .store
        .update_provider_quota(provider.id, &quota);
    Ok(Json(json!({
        "ok": true,
        "provider_id": provider.id,
        "quota": quota,
    })))
}

pub async fn clear_provider_usage(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let deleted = tokio::task::spawn_blocking(move || {
        let _ = store
            .get_provider(provider_id)
            .map_err(|e| ApiError::internal(e.to_string()))?
            .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
        store
            .clear_provider_usage(Some(provider_id))
            .map_err(|e| ApiError::internal(e.to_string()))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(json!({
        "ok": true,
        "provider_id": provider_id,
        "deleted": deleted,
    })))
}

pub async fn activate_provider(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
    body_bytes: Bytes,
) -> ApiResult<Json<Value>> {
    let req: ProviderActivateRequest = if body_bytes.is_empty() {
        ProviderActivateRequest::default()
    } else {
        serde_json::from_slice(&body_bytes)
            .map_err(|_| ApiError::bad_request("无效的 JSON 请求体"))?
    };
    let updated = state
        .service
        .store
        .set_active_provider(provider_id, req.model.as_deref())
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("供应商不存在"))?;
    info!(
        "Activated LLM provider id={} name={} model={}",
        updated.id, updated.name, updated.model
    );
    Ok(Json(json!({ "provider": updated.to_public_value() })))
}

pub async fn delete_provider(
    State(state): State<WebState>,
    Path(provider_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let ok = tokio::task::spawn_blocking(move || {
        store
            .delete_provider(provider_id)
            .map_err(|e| ApiError::internal(e.to_string()))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    if !ok {
        return Err(ApiError::not_found("供应商不存在"));
    }
    info!("Deleted LLM provider id={provider_id}");
    Ok(Json(json!({ "ok": true })))
}

pub async fn fetch_provider_models(
    State(state): State<WebState>,
    Json(body): Json<ProviderProbeRequest>,
) -> ApiResult<Json<Value>> {
    let provider = resolve_probe_provider(&state, &body, false)?;
    let models = state
        .service
        .llm
        .list_models(&provider, 18.0)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    let count = models.len();
    Ok(Json(json!({ "models": models, "count": count })))
}

pub async fn test_provider(
    State(state): State<WebState>,
    Json(body): Json<ProviderProbeRequest>,
) -> ApiResult<Json<Value>> {
    let provider = resolve_probe_provider(&state, &body, true)?;
    let has_thinking = provider.effective_thinking(None) != "off";
    let reply = state
        .service
        .llm
        .chat(
            &provider,
            &[ChatTurnMessage::new(
                "user",
                truncate_chars(&body.prompt, 400),
            )],
            &[],
            "你正在进行连通性测试，请简短回复。",
            0.2,
            if has_thinking { 2048 } else { 1024 },
            if has_thinking { 60.0 } else { 45.0 },
        )
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;

    if provider.id > 0 {
        let used_model = if reply.model.is_empty() {
            provider.model.clone()
        } else {
            reply.model.clone()
        };
        let _ = state.service.store.record_llm_usage(&UsageRecord {
            provider_id: Some(provider.id),
            provider_name: provider.name.clone(),
            model: used_model,
            source: "test".to_string(),
            thinking_effort: reply.thinking_effort.clone(),
            prompt_tokens: reply.prompt_tokens.unwrap_or(0),
            completion_tokens: reply.completion_tokens.unwrap_or(0),
            reasoning_tokens: reply.reasoning_tokens.unwrap_or(0),
            total_tokens: reply.total_tokens.unwrap_or(0),
            latency_ms: reply.latency_ms,
        });
    }

    Ok(Json(json!({
        "ok": true,
        "reply": reply.text,
        "model": reply.model,
        "latency_ms": reply.latency_ms,
        "prompt_tokens": reply.prompt_tokens,
        "completion_tokens": reply.completion_tokens,
        "reasoning_tokens": reply.reasoning_tokens,
        "total_tokens": reply.total_tokens,
        "thinking_effort": reply.thinking_effort,
    })))
}
