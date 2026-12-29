use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::media::{is_disallowed_ip_host, parse_data_url_image, ImageInput, MAX_IMAGES_PER_MESSAGE};
use crate::models::{
    truncate_chars, ChatSettings, UserMemory, DEFAULT_IMAGE_MODEL, DEFAULT_STT_MODEL,
    DEFAULT_TTS_MODEL, DEFAULT_TTS_VOICE,
};
use crate::store::{CustomToolInput, StoreError};
use crate::web::{
    format_iso_local_parts_tz, format_iso_local_tz, split_session_key, ApiError, ApiResult,
    WebState, PLAYGROUND_SESSION_KEY,
};

#[derive(Debug, Deserialize)]
pub struct ChatSettingsWriteRequest {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default = "default_temp")]
    pub temperature: f64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: i64,
    #[serde(default = "default_history_turns")]
    pub history_turns: i64,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: f64,
    #[serde(default = "default_true")]
    pub inject_reset_context: bool,
    #[serde(default = "default_true")]
    pub human_mode: bool,
    #[serde(default = "default_true")]
    pub split_bubbles: bool,
    #[serde(default = "default_true")]
    pub memory_enabled: bool,
    #[serde(default = "default_true")]
    pub meme_enabled: bool,
    #[serde(default = "default_meme_cd")]
    pub meme_cooldown_turns: i64,
    #[serde(default = "default_true")]
    pub meme_online_search: bool,
    #[serde(default = "default_true")]
    pub meme_auto_save_online: bool,
    #[serde(default)]
    pub memecub_api_key: Option<String>,
    #[serde(default)]
    pub clear_memecub_api_key: bool,
    #[serde(default)]
    pub memory_provider_id: Option<i64>,
    #[serde(default)]
    pub memory_model: String,
    #[serde(default = "default_mem_batch")]
    pub memory_batch_messages: i64,
    #[serde(default = "default_mem_idle")]
    pub memory_idle_minutes: i64,
    #[serde(default = "default_true")]
    pub memory_recall_enabled: bool,
    #[serde(default = "default_true")]
    pub memory_familiarity_enabled: bool,
    #[serde(default = "default_debounce")]
    pub debounce_seconds: f64,
    #[serde(default = "default_true")]
    pub daily_state_enabled: bool,
    #[serde(default = "default_user_limit")]
    pub daily_user_limit: i64,
    #[serde(default)]
    pub daily_token_limit: i64,
    #[serde(default = "default_true")]
    pub image_gen_enabled: bool,
    #[serde(default = "default_img_model")]
    pub image_model: String,
    #[serde(default = "default_img_limit")]
    pub daily_image_limit: i64,
    #[serde(default)]
    pub failover_enabled: Option<bool>,
    #[serde(default)]
    pub tool_calling_enabled: Option<bool>,
    #[serde(default)]
    pub typing_delay_enabled: Option<bool>,
    #[serde(default)]
    pub proactive_daily_limit: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_opt_nullable_i64")]
    pub embedding_provider_id: Option<Option<i64>>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default)]
    pub night_reflection_enabled: Option<bool>,
    #[serde(default)]
    pub voice_stt_enabled: Option<bool>,
    #[serde(default)]
    pub stt_model: Option<String>,
    #[serde(default)]
    pub voice_tts_enabled: Option<bool>,
    #[serde(default)]
    pub tts_model: Option<String>,
    #[serde(default)]
    pub tts_voice: Option<String>,
}

fn default_true() -> bool {
    true
}
fn deserialize_opt_nullable_i64<'de, D>(de: D) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<i64>::deserialize(de)?))
}
fn default_temp() -> f64 {
    0.9
}
fn default_max_tokens() -> i64 {
    1024
}
fn default_history_turns() -> i64 {
    10
}
fn default_timeout() -> f64 {
    45.0
}
fn default_meme_cd() -> i64 {
    2
}
fn default_mem_batch() -> i64 {
    10
}
fn default_mem_idle() -> i64 {
    10
}
fn default_debounce() -> f64 {
    2.0
}
fn default_user_limit() -> i64 {
    80
}
fn default_img_model() -> String {
    DEFAULT_IMAGE_MODEL.to_string()
}
fn default_img_limit() -> i64 {
    10
}

#[derive(Debug, Deserialize)]
pub struct DailyStateWriteRequest {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub reroll: bool,
}

#[derive(Debug, Deserialize)]
pub struct SessionLabelWriteRequest {
    pub session_key: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Deserialize)]
pub struct SessionOptionalQuery {
    #[serde(default)]
    pub session_key: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionRequiredQuery {
    pub session_key: String,
}

#[derive(Debug, Deserialize)]
pub struct MemoriesListQuery {
    pub session_key: String,
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize)]
pub struct MessagesListQuery {
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub before_id: Option<i64>,
    #[serde(default = "default_msg_limit")]
    pub limit: usize,
}

fn default_msg_limit() -> usize {
    100
}

#[derive(Debug, Deserialize)]
pub struct UserMemoryWriteRequest {
    pub session_key: String,
    pub fact: String,
    #[serde(default = "default_fact_kind")]
    pub kind: String,
    #[serde(default)]
    pub event_date: String,
    #[serde(default)]
    pub follow_up: bool,
}

fn default_fact_kind() -> String {
    "fact".to_string()
}

#[derive(Debug, Deserialize)]
pub struct UserMemoryPatchRequest {
    #[serde(default)]
    pub fact: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub event_date: Option<String>,
    #[serde(default)]
    pub follow_up: Option<bool>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct UserMemoryCurateRequest {
    pub session_key: String,
}

#[derive(Debug, Deserialize)]
pub struct SessionNotesWriteRequest {
    pub session_key: String,
    #[serde(default)]
    pub persona_note: Option<String>,
    #[serde(default)]
    pub rolling_summary: Option<String>,
    #[serde(default)]
    pub reset_summary_cursor: bool,
    #[serde(default)]
    pub affinity: Option<i32>,
    #[serde(default)]
    pub checkin_enabled: Option<bool>,
    #[serde(default)]
    pub mood: Option<String>,
    #[serde(default)]
    pub slang: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct BookmarksListQuery {
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CustomToolWriteRequest {
    pub name: String,
    pub description: String,
    #[serde(default = "default_get_method")]
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Option<std::collections::HashMap<String, String>>,
    #[serde(default)]
    pub params_schema: Option<Value>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_get_method() -> String {
    "GET".to_string()
}

fn sanitize_event_date_input(raw: &str) -> Result<String, ApiError> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(String::new());
    }
    let b = s.as_bytes();
    let valid = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !valid {
        return Err(ApiError::bad_request(
            "事件日期格式应为 YYYY-MM-DD（例如 2026-12-21）",
        ));
    }
    Ok(s.to_string())
}

#[derive(Debug, Deserialize)]
pub struct PlaygroundImageItem {
    pub data_url: String,
    #[serde(default)]
    pub filename: String,
}

#[derive(Debug, Deserialize)]
pub struct PlaygroundMessageRequest {
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub images: Vec<PlaygroundImageItem>,
}

fn validate_session_key(raw: &str) -> ApiResult<String> {
    let skey = raw.trim();
    if skey.is_empty() || skey.chars().count() > 200 || skey.chars().any(|c| (c as u32) < 32) {
        return Err(ApiError::bad_request("无效的会话标识"));
    }
    Ok(skey.to_string())
}

fn memory_to_json(m: &UserMemory, tz: chrono_tz::Tz) -> Value {
    let upd_local = format_iso_local_tz(&m.updated_at, tz);
    let mut v = serde_json::to_value(m).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("updated_local".to_string(), Value::String(upd_local));
    }
    v
}

// -------------------- Settings & Daily State --------------------

pub async fn get_chat_settings(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let tz = &state.service.config.app.timezone;
    let settings = state
        .service
        .store
        .get_chat_settings_arc()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let ds = state
        .service
        .store
        .get_or_create_daily_state(tz, None, false)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let usage = state
        .service
        .store
        .get_today_usage_stats(tz, None)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "settings": settings.to_public_value(),
        "daily_state": ds,
        "today_usage": usage,
    })))
}

pub async fn put_chat_settings(
    State(state): State<WebState>,
    Json(body): Json<ChatSettingsWriteRequest>,
) -> ApiResult<Json<Value>> {
    let tz = &state.service.config.app.timezone;
    let existing = state.service.store.get_chat_settings_arc().unwrap_or_default();
    let final_memecub_key = if body.clear_memecub_api_key {
        String::new()
    } else if let Some(k) = body.memecub_api_key.as_deref().map(str::trim) {
        if !k.is_empty() {
            truncate_chars(k, 256)
        } else {
            existing.memecub_api_key.clone()
        }
    } else {
        existing.memecub_api_key.clone()
    };

    let next = ChatSettings {
        enabled: body.enabled,
        system_prompt: body.system_prompt,
        temperature: body.temperature,
        max_tokens: body.max_tokens,
        history_turns: body.history_turns,
        timeout_seconds: body.timeout_seconds,
        inject_reset_context: body.inject_reset_context,
        human_mode: body.human_mode,
        split_bubbles: body.split_bubbles,
        memory_enabled: body.memory_enabled,
        meme_enabled: body.meme_enabled,
        meme_cooldown_turns: body.meme_cooldown_turns,
        meme_online_search: body.meme_online_search,
        meme_auto_save_online: body.meme_auto_save_online,
        memecub_api_key: final_memecub_key,
        memory_provider_id: body.memory_provider_id,
        memory_model: body.memory_model,
        memory_batch_messages: body.memory_batch_messages,
        memory_idle_minutes: body.memory_idle_minutes,
        memory_recall_enabled: body.memory_recall_enabled,
        memory_familiarity_enabled: body.memory_familiarity_enabled,
        debounce_seconds: body.debounce_seconds,
        daily_state_enabled: body.daily_state_enabled,
        daily_user_limit: body.daily_user_limit,
        daily_token_limit: body.daily_token_limit,
        image_gen_enabled: body.image_gen_enabled,
        image_model: body.image_model,
        daily_image_limit: body.daily_image_limit,
        failover_enabled: body.failover_enabled.unwrap_or(existing.failover_enabled),
        tool_calling_enabled: body
            .tool_calling_enabled
            .unwrap_or(existing.tool_calling_enabled),
        typing_delay_enabled: body
            .typing_delay_enabled
            .unwrap_or(existing.typing_delay_enabled),
        proactive_daily_limit: body
            .proactive_daily_limit
            .unwrap_or(existing.proactive_daily_limit),
        embedding_provider_id: match body.embedding_provider_id {
            Some(opt_id) => opt_id.filter(|&id| id > 0),
            None => existing.embedding_provider_id.filter(|&id| id > 0),
        },
        embedding_model: body
            .embedding_model
            .unwrap_or_else(|| existing.embedding_model.clone()),
        night_reflection_enabled: body
            .night_reflection_enabled
            .unwrap_or(existing.night_reflection_enabled),
        voice_stt_enabled: body.voice_stt_enabled.unwrap_or(existing.voice_stt_enabled),
        stt_model: match body.stt_model {
            Some(s) if s.trim().is_empty() => DEFAULT_STT_MODEL.to_string(),
            Some(s) => s.trim().to_string(),
            None => {
                if existing.stt_model.is_empty() {
                    DEFAULT_STT_MODEL.to_string()
                } else {
                    existing.stt_model.clone()
                }
            }
        },
        voice_tts_enabled: body.voice_tts_enabled.unwrap_or(existing.voice_tts_enabled),
        tts_model: match body.tts_model {
            Some(s) if s.trim().is_empty() => DEFAULT_TTS_MODEL.to_string(),
            Some(s) => s.trim().to_string(),
            None => {
                if existing.tts_model.is_empty() {
                    DEFAULT_TTS_MODEL.to_string()
                } else {
                    existing.tts_model.clone()
                }
            }
        },
        tts_voice: match body.tts_voice {
            Some(s) if s.trim().is_empty() => DEFAULT_TTS_VOICE.to_string(),
            Some(s) => s.trim().to_string(),
            None => {
                if existing.tts_voice.is_empty() {
                    DEFAULT_TTS_VOICE.to_string()
                } else {
                    existing.tts_voice.clone()
                }
            }
        },
        updated_at: String::new(),
    };
    let saved = state
        .service
        .store
        .save_chat_settings(&next)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let ds = state
        .service
        .store
        .get_or_create_daily_state(tz, None, false)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let usage = state
        .service
        .store
        .get_today_usage_stats(tz, None)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "settings": saved.to_public_value(),
        "daily_state": ds,
        "today_usage": usage,
    })))
}

pub async fn update_chat_daily_state(
    State(state): State<WebState>,
    Json(body): Json<DailyStateWriteRequest>,
) -> ApiResult<Json<Value>> {
    let tz = &state.service.config.app.timezone;
    let ds = if body.reroll || body.text.is_none() {
        state
            .service
            .store
            .get_or_create_daily_state(tz, None, true)
    } else {
        state
            .service
            .store
            .set_daily_state(body.text.as_deref().unwrap_or(""), tz, None)
    }
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true, "daily_state": ds })))
}

// -------------------- Sessions & Messages --------------------

pub async fn list_chat_sessions(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let store = state.service.store.clone();
    let tz = state.tz;
    let tz_name = state.service.config.app.timezone.clone();
    let (sessions_out, total_messages) = tokio::task::spawn_blocking(move || {
        let raw_sessions = store.list_chat_sessions()?;
        let mem_counts = store.count_user_memories_by_session().unwrap_or_default();
        let mut sessions_out = Vec::with_capacity(raw_sessions.len());
        let mut total_messages: i64 = 0;
        for row in raw_sessions {
            let (stype, target_id) = split_session_key(&row.session_key);
            let first_local = format_iso_local_tz(&row.first_message_at, tz);
            let last_local = format_iso_local_tz(&row.last_message_at, tz);
            total_messages += row.message_count;
            let mem_cnt = mem_counts.get(&row.session_key).copied().unwrap_or(0);
            let mut obj = serde_json::to_value(&row).unwrap_or_else(|_| json!({}));
            if let Some(map) = obj.as_object_mut() {
                map.insert("session_type".to_string(), Value::String(stype.to_string()));
                map.insert("target_id".to_string(), Value::String(target_id));
                map.insert("memory_count".to_string(), json!(mem_cnt));
                map.insert(
                    "first_message_local".to_string(),
                    Value::String(first_local),
                );
                map.insert("last_message_local".to_string(), Value::String(last_local));
            }
            sessions_out.push(obj);
        }
        Ok::<_, StoreError>((sessions_out, total_messages))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "sessions": sessions_out,
        "total_messages": total_messages,
        "timezone": tz_name,
    })))
}

pub async fn update_session_label(
    State(state): State<WebState>,
    Json(body): Json<SessionLabelWriteRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    let saved = state
        .service
        .store
        .set_session_label(&skey, &body.label)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "session_key": skey,
        "label": saved,
    })))
}

pub async fn list_chat_messages(
    State(state): State<WebState>,
    Query(q): Query<MessagesListQuery>,
) -> ApiResult<Json<Value>> {
    let clean_role = q
        .role
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref r) = clean_role {
        if r != "user" && r != "assistant" {
            return Err(ApiError::bad_request("role 仅支持 user 或 assistant"));
        }
    }
    let clean_session = q
        .session_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let q_text = q.q.clone();
    let before_id = q.before_id;
    let limit = q.limit.clamp(1, 500);
    let store = state.service.store.clone();
    let tz = state.tz;

    let (items, total, has_more, next_before_id) = tokio::task::spawn_blocking(move || {
        let (msgs, has_more, total) = store.query_chat_messages(
            clean_session.as_deref(),
            q_text.as_deref(),
            clean_role.as_deref(),
            before_id,
            limit,
        )?;
        let single_label = if let Some(ref sk) = clean_session {
            if msgs.is_empty() {
                None
            } else {
                Some(
                    store
                        .get_session_label(sk)
                        .ok()
                        .flatten()
                        .unwrap_or_default(),
                )
            }
        } else {
            None
        };
        let all_labels = if clean_session.is_none() && !msgs.is_empty() {
            Some(store.get_session_labels().unwrap_or_default())
        } else {
            None
        };
        let next_before_id = if has_more {
            msgs.first().map(|m| m.id)
        } else {
            None
        };
        let items: Vec<Value> = msgs
            .iter()
            .map(|m| {
                let (stype, target_id) = split_session_key(&m.session_key);
                let (full_local, date_local, time_local) =
                    format_iso_local_parts_tz(&m.created_at, tz);
                let lbl = if let Some(ref sl) = single_label {
                    sl.clone()
                } else if let Some(ref map) = all_labels {
                    map.get(&m.session_key).cloned().unwrap_or_default()
                } else {
                    String::new()
                };
                json!({
                    "id": m.id,
                    "session_key": m.session_key,
                    "session_type": stype,
                    "target_id": target_id,
                    "label": lbl,
                    "role": m.role,
                    "content": m.content,
                    "provider_name": m.provider_name,
                    "model": m.model,
                    "created_at": m.created_at,
                    "created_local": full_local,
                    "date_local": date_local,
                    "time_local": time_local,
                })
            })
            .collect();
        Ok::<_, StoreError>((items, total, has_more, next_before_id))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "messages": items,
        "total": total,
        "has_more": has_more,
        "next_before_id": next_before_id,
        "timezone": state.service.config.app.timezone,
    })))
}

pub async fn clear_chat_sessions(
    State(state): State<WebState>,
    Query(q): Query<SessionOptionalQuery>,
) -> ApiResult<Json<Value>> {
    let skey = q
        .session_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let deleted = state
        .service
        .store
        .clear_chat_history(skey)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state.service.chat.clear_recent_images(skey);
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

// -------------------- Long-Term Memories --------------------

pub async fn get_chat_memories(
    State(state): State<WebState>,
    Query(q): Query<MemoriesListQuery>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&q.session_key)?;
    let store = state.service.store.clone();
    let tz_name = state.service.config.app.timezone.clone();
    let tz = state.tz;
    let include_archived = q.include_archived;
    let payload = tokio::task::spawn_blocking(move || {
        let rows = store
            .list_user_memories(&skey, None, include_archived, 100)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let mems_json: Vec<Value> = rows.iter().map(|m| memory_to_json(m, tz)).collect();

        let win_msgs = (store
            .get_chat_settings_arc()
            .map(|s| s.history_turns.max(0) as usize)
            .unwrap_or(10))
            * 2;
        let fam = store
            .get_session_familiarity(&skey, &tz_name, Some(win_msgs))
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let last_cur_local = format_iso_local_tz(&fam.last_curated_at, tz);
        let (checkin_enabled, last_checkin_at) = store
            .get_checkin_flags(&skey)
            .unwrap_or((false, String::new()));
        let last_checkin_local = format_iso_local_tz(&last_checkin_at, tz);
        let mut fam_val = serde_json::to_value(&fam).unwrap_or_else(|_| json!({}));
        if let Some(obj) = fam_val.as_object_mut() {
            obj.insert(
                "last_curated_local".to_string(),
                Value::String(last_cur_local),
            );
            obj.insert("checkin_enabled".to_string(), Value::Bool(checkin_enabled));
            obj.insert(
                "last_checkin_at".to_string(),
                Value::String(last_checkin_at),
            );
            obj.insert(
                "last_checkin_local".to_string(),
                Value::String(last_checkin_local),
            );
        }
        Ok::<_, ApiError>(json!({
            "session_key": skey,
            "memories": mems_json,
            "familiarity": fam_val,
        }))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(payload))
}

pub async fn export_chat_memories(
    State(state): State<WebState>,
    Query(q): Query<SessionRequiredQuery>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&q.session_key)?;
    let lbl = state
        .service
        .store
        .get_session_label(&skey)
        .ok()
        .flatten()
        .unwrap_or_default();
    let md = state
        .service
        .store
        .export_user_memories_markdown(&skey, &lbl, &state.service.config.app.timezone)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "session_key": skey, "markdown": md })))
}

pub async fn curate_chat_memories(
    State(state): State<WebState>,
    Json(body): Json<UserMemoryCurateRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    let res = state
        .service
        .chat_service
        .curate_session_memories(&skey, None, true, 1, true, true)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    Ok(Json(res))
}

pub async fn compact_chat_memories(
    State(state): State<WebState>,
    Json(body): Json<UserMemoryCurateRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    let res = state
        .service
        .chat_service
        .compact_session_summary(&skey, 1, true)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    Ok(Json(res))
}

pub async fn reflect_chat_memories(
    State(state): State<WebState>,
    Json(body): Json<UserMemoryCurateRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    let res = state
        .service
        .chat_service
        .run_night_reflection(&skey, true)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    Ok(Json(res))
}

pub async fn put_chat_memory_notes(
    State(state): State<WebState>,
    Json(body): Json<SessionNotesWriteRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    if let Some(a) = body.affinity {
        if !(-50..=100).contains(&a) {
            return Err(ApiError::bad_request("好感度范围应为 -50 ~ 100"));
        }
    }
    let store = state.service.store.clone();
    let payload = tokio::task::spawn_blocking(move || {
        let touch_core_notes = body.rolling_summary.is_some()
            || body.persona_note.is_some()
            || body.reset_summary_cursor
            || body.affinity.is_some();
        let mut notes_opt = if touch_core_notes {
            Some(
                store
                    .update_session_notes(
                        &skey,
                        body.rolling_summary.as_deref(),
                        body.persona_note.as_deref(),
                        None,
                        body.reset_summary_cursor,
                        body.affinity,
                    )
                    .map_err(|e| ApiError::internal(e.to_string()))?,
            )
        } else {
            None
        };
        if let Some(en) = body.checkin_enabled {
            store
                .set_checkin_enabled(&skey, en)
                .map_err(|e| ApiError::internal(e.to_string()))?;
        }
        if let Some(ref m) = body.mood {
            store
                .update_session_mood(&skey, m, None)
                .map_err(|e| ApiError::internal(e.to_string()))?;
            notes_opt = None;
        }
        if let Some(ref sl) = body.slang {
            store
                .set_session_slang(&skey, sl)
                .map_err(|e| ApiError::internal(e.to_string()))?;
            notes_opt = None;
        }
        let refreshed_notes = match notes_opt {
            Some(n) => n,
            None => store
                .get_session_notes(&skey)
                .map_err(|e| ApiError::internal(e.to_string()))?,
        };
        let (checkin_enabled, last_checkin_at) = store
            .get_checkin_flags(&skey)
            .unwrap_or((false, String::new()));
        Ok::<_, ApiError>(json!({
            "ok": true,
            "notes": refreshed_notes,
            "checkin_enabled": checkin_enabled,
            "last_checkin_at": last_checkin_at,
        }))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(payload))
}

pub async fn create_chat_memory(
    State(state): State<WebState>,
    Json(body): Json<UserMemoryWriteRequest>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&body.session_key)?;
    let kind = if body.kind.trim().eq_ignore_ascii_case("episode") {
        "episode"
    } else {
        "fact"
    };
    let ev_date = if kind == "episode" && body.event_date.trim().is_empty() {
        Utc::now()
            .with_timezone(&state.tz)
            .format("%Y-%m-%d")
            .to_string()
    } else {
        sanitize_event_date_input(&body.event_date)?
    };
    let saved = state
        .service
        .store
        .add_user_memory(&skey, &body.fact, kind, &ev_date, body.follow_up, 20)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::bad_request("记忆内容过短（至少 2 个字）"))?;
    Ok(Json(json!({
        "ok": true,
        "memory": memory_to_json(&saved, state.tz),
    })))
}

pub async fn patch_chat_memory(
    State(state): State<WebState>,
    Path(memory_id): Path<i64>,
    Json(body): Json<UserMemoryPatchRequest>,
) -> ApiResult<Json<Value>> {
    let clean_ev_date = match body.event_date.as_deref() {
        Some(raw) => Some(sanitize_event_date_input(raw)?),
        None => None,
    };
    let updated = state
        .service
        .store
        .update_user_memory(
            memory_id,
            None,
            body.fact.as_deref(),
            body.kind.as_deref(),
            clean_ev_date.as_deref(),
            body.follow_up,
            body.archived,
        )
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            StoreError::Conflict(msg) => ApiError::conflict(msg),
            other => ApiError::internal(other.to_string()),
        })?
        .ok_or_else(|| ApiError::not_found("记忆条目不存在或内容过短"))?;
    Ok(Json(json!({
        "ok": true,
        "memory": memory_to_json(&updated, state.tz),
    })))
}

pub async fn remove_chat_memory(
    State(state): State<WebState>,
    Path(memory_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let ok = state
        .service
        .store
        .delete_user_memory(memory_id, None)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("记忆条目不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}

pub async fn clear_chat_memories(
    State(state): State<WebState>,
    Query(q): Query<SessionRequiredQuery>,
) -> ApiResult<Json<Value>> {
    let skey = validate_session_key(&q.session_key)?;
    let deleted = state
        .service
        .store
        .clear_user_memories(&skey)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

// -------------------- Playground --------------------

pub async fn get_playground_history(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let msgs = state
        .service
        .store
        .get_chat_history(PLAYGROUND_SESSION_KEY, 40)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let out: Vec<Value> = msgs
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "role": m.role,
                "content": m.content,
                "provider_name": m.provider_name,
                "model": m.model,
                "created_at": m.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "messages": out })))
}

pub async fn send_playground_message(
    State(state): State<WebState>,
    Json(body): Json<PlaygroundMessageRequest>,
) -> ApiResult<Json<Value>> {
    let message = truncate_chars(&body.message, 2000);
    let raw_images = body.images;
    // Consume & drop multi-MB base64 data URLs off Tokio worker threads before awaiting the LLM
    let parsed_images: Vec<ImageInput> = if raw_images.is_empty() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(raw_images.len().min(MAX_IMAGES_PER_MESSAGE));
            for item in raw_images.into_iter().take(MAX_IMAGES_PER_MESSAGE) {
                let img = parse_data_url_image(&item.data_url, &item.filename, 6 * 1024 * 1024)
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                drop(item.data_url);
                out.push(img);
            }
            Ok::<_, ApiError>(out)
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??
    };
    if message.trim().is_empty() && parsed_images.is_empty() {
        return Err(ApiError::bad_request("请输入消息或选择至少一张图片"));
    }

    let mut reply = state
        .service
        .chat_service
        .reply(PLAYGROUND_SESSION_KEY, &message, parsed_images)
        .await
        .map_err(|e| {
            let code = e.to_string();
            if code == "CHAT_DISABLED" {
                ApiError::bad_request("聊天总开关已关闭，请先在“聊天设置”中开启。")
            } else if code == "NO_PROVIDER" {
                ApiError::bad_request("尚未启用任何模型供应商，请先添加并启用。")
            } else if code == "DAILY_USER_LIMIT" {
                ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "当前会话今日对话次数已达上限，可在“聊天设置”调高或明日再试。",
                )
            } else if code == "DAILY_TOKEN_LIMIT" {
                ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "全站今日 Token 预算已达上限，可在“聊天设置”调整配额。",
                )
            } else {
                ApiError::bad_gateway(code)
            }
        })?;

    let bubbles = if reply.bubbles.is_empty() {
        vec![reply.text.clone()]
    } else {
        reply.bubbles
    };
    let image_data_url: Option<String> = if let Some(bytes) = reply.meme_bytes.take() {
        let mime = if reply.meme_mime.trim().is_empty() {
            "image/png".to_string()
        } else {
            std::mem::take(&mut reply.meme_mime)
        };
        let encoded = tokio::task::spawn_blocking(move || {
            use base64::Engine;
            let b64_len = bytes.len().div_ceil(3) * 4;
            let mut out = String::with_capacity(13 + mime.len() + b64_len);
            out.push_str("data:");
            out.push_str(&mime);
            out.push_str(";base64,");
            base64::engine::general_purpose::STANDARD.encode_string(&bytes, &mut out);
            drop(bytes);
            out
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        Some(encoded)
    } else {
        None
    };
    Ok(Json(json!({
        "reply": reply.text,
        "bubbles": bubbles,
        "provider_name": reply.provider_name,
        "model": reply.model,
        "latency_ms": reply.latency_ms,
        "prompt_tokens": reply.prompt_tokens,
        "completion_tokens": reply.completion_tokens,
        "meme_id": reply.meme_id,
        "image_data_url": image_data_url,
    })))
}

pub async fn clear_playground_history(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let deleted = state
        .service
        .store
        .clear_chat_history(Some(PLAYGROUND_SESSION_KEY))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state
        .service
        .chat
        .clear_recent_images(Some(PLAYGROUND_SESSION_KEY));
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

// -------------------- Read-Later Bookmarks (Item 6) --------------------

pub async fn list_bookmarks(
    State(state): State<WebState>,
    Query(q): Query<BookmarksListQuery>,
) -> ApiResult<Json<Value>> {
    let tz = state.tz;
    let store = state.service.store.clone();
    let skey_owned = q
        .session_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let query_txt = q.q.as_deref().map(str::trim).unwrap_or("").to_string();
    let items = tokio::task::spawn_blocking(move || {
        let skey = skey_owned.as_deref();
        let rows = if !query_txt.is_empty() {
            store
                .search_bookmarks(skey, &query_txt, None, 50)
                .map_err(|e| ApiError::internal(e.to_string()))?
        } else {
            store
                .list_bookmarks(skey, 100)
                .map_err(|e| ApiError::internal(e.to_string()))?
        };
        let single_label = skey.and_then(|sk| store.get_session_label(sk).ok().flatten());
        let all_labels = if skey.is_none() {
            store.get_session_labels().unwrap_or_default()
        } else {
            HashMap::new()
        };
        let out: Vec<Value> = rows
            .into_iter()
            .map(|b| {
                let updated_local = format_iso_local_tz(&b.updated_at, tz);
                let lbl = if skey.is_some() {
                    single_label.clone().unwrap_or_default()
                } else {
                    all_labels.get(&b.session_key).cloned().unwrap_or_default()
                };
                json!({
                    "id": b.id,
                    "session_key": b.session_key,
                    "label": lbl,
                    "url": b.url,
                    "title": b.title,
                    "summary": b.summary,
                    "tags": b.tags,
                    "created_at": b.created_at,
                    "updated_at": b.updated_at,
                    "updated_local": updated_local,
                })
            })
            .collect();
        Ok::<_, ApiError>(out)
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(json!({ "bookmarks": items })))
}

pub async fn delete_bookmark(
    State(state): State<WebState>,
    Path(bookmark_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let ok = state
        .service
        .store
        .delete_bookmark(bookmark_id, None)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("收藏条目不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}

// -------------------- Custom Webhook Tools (Item 2) --------------------

pub async fn list_custom_tools(
    State(state): State<WebState>,
) -> ApiResult<Json<Value>> {
    let tools: Vec<Value> = state
        .service
        .store
        .list_custom_tools(false)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .into_iter()
        .map(|t| t.to_public_value())
        .collect();
    Ok(Json(json!({ "tools": tools })))
}

pub async fn upsert_custom_tool(
    State(state): State<WebState>,
    Json(body): Json<CustomToolWriteRequest>,
) -> ApiResult<Json<Value>> {
    let url_trimmed = body.url.trim();
    if url_trimmed.len() > 2048 {
        return Err(ApiError::bad_request("工具 URL 长度不能超过 2048 字符"));
    }
    let parsed =
        url::Url::parse(url_trimmed).map_err(|_| ApiError::bad_request("工具 URL 格式无效"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request("工具 URL 仅支持 http/https"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ApiError::bad_request("工具 URL 缺少主机名"))?;
    if !state.service.skip_ssrf_for_test && is_disallowed_ip_host(host).await {
        return Err(ApiError::bad_request("工具 URL 指向受限/内网地址，已拒绝"));
    }
    let existing_tool = state
        .service
        .store
        .list_custom_tools(false)
        .unwrap_or_default()
        .into_iter()
        .find(|t| t.name == body.name.trim());
    let clean_hdrs = match body.headers {
        Some(hdrs) => {
            if hdrs.len() > 16 {
                return Err(ApiError::bad_request("自定义请求头最多 16 个"));
            }
            const FORBIDDEN_HDRS: &[&str] = &[
                "host",
                "content-length",
                "transfer-encoding",
                "connection",
                "keep-alive",
                "proxy-authorization",
                "te",
                "trailer",
                "upgrade",
            ];
            let mut out = std::collections::HashMap::with_capacity(hdrs.len());
            for (k, v) in hdrs {
                let kt = k.trim();
                let vt = v.trim();
                if kt.is_empty() {
                    continue;
                }
                if kt.len() > 100
                    || vt.len() > 1000
                    || kt.contains('\r')
                    || kt.contains('\n')
                    || vt.contains('\r')
                    || vt.contains('\n')
                {
                    return Err(ApiError::bad_request("自定义请求头键名或值格式无效或超长"));
                }
                if FORBIDDEN_HDRS.iter().any(|f| kt.eq_ignore_ascii_case(f)) {
                    return Err(ApiError::bad_request(format!("不允许覆盖受限请求头：{kt}")));
                }
                // Preserve real stored secret if caller round-tripped the masked value from GET /api/chat/tools
                let final_v = if crate::models::is_sensitive_header_name(kt) {
                    if let Some(old_v) = existing_tool.as_ref().and_then(|t| t.headers.get(kt)) {
                        if vt == crate::models::mask_api_key(old_v) {
                            old_v.clone()
                        } else {
                            vt.to_string()
                        }
                    } else {
                        vt.to_string()
                    }
                } else {
                    vt.to_string()
                };
                out.insert(kt.to_string(), final_v);
            }
            out
        }
        None => existing_tool
            .as_ref()
            .map(|t| t.headers.clone())
            .unwrap_or_default(),
    };
    let schema = match body.params_schema {
        Some(ps) if ps.is_object() => {
            let raw_len = serde_json::to_string(&ps).map(|s| s.len()).unwrap_or(0);
            if raw_len > 16 * 1024 {
                return Err(ApiError::bad_request("参数 Schema 大小不能超过 16 KiB"));
            }
            ps
        }
        Some(_) => json!({ "type": "object", "properties": {} }),
        None => existing_tool
            .as_ref()
            .map(|t| t.params_schema.clone())
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
    };
    let input = CustomToolInput {
        name: body.name,
        description: body.description,
        method: body.method,
        url: url_trimmed.to_string(),
        headers: clean_hdrs,
        params_schema: schema,
        enabled: body.enabled,
    };
    let tool = state
        .service
        .store
        .upsert_custom_tool(&input)
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
    Ok(Json(json!({ "ok": true, "tool": tool.to_public_value() })))
}

pub async fn delete_custom_tool(
    State(state): State<WebState>,
    Path(tool_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    let ok = state
        .service
        .store
        .delete_custom_tool(tool_id)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("自定义工具不存在"));
    }
    Ok(Json(json!({ "ok": true })))
}
