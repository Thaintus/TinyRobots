use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::media::{parse_data_url_bytes, ImageInput};
use crate::models::{
    truncate_chars, MemeItem, MemeStats, MEME_MAX_COUNT, MEME_MAX_FILE_BYTES, MEME_MAX_TOTAL_BYTES,
};
use crate::store::StoreError;
use crate::web::{format_iso_local_tz, require_auth, ApiError, ApiResult, WebState};

#[derive(Debug, Deserialize)]
pub struct MemeRemoteConfigWriteRequest {
    #[serde(default)]
    pub meme_online_search: Option<bool>,
    #[serde(default)]
    pub meme_auto_save_online: Option<bool>,
    #[serde(default)]
    pub memecub_api_key: Option<String>,
    #[serde(default)]
    pub clear_memecub_api_key: bool,
}

#[derive(Debug, Deserialize)]
pub struct MemeCubSearchQuery {
    pub q: String,
    #[serde(default = "default_mc_limit")]
    pub limit: usize,
    #[serde(default)]
    pub kind: String,
}

fn default_mc_limit() -> usize {
    18
}

#[derive(Debug, Deserialize)]
pub struct BqbCategoriesQuery {
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Deserialize)]
pub struct BqbItemsQuery {
    pub category: String,
    #[serde(default)]
    pub q: String,
    #[serde(default = "default_bqb_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub refresh: bool,
}

fn default_bqb_limit() -> usize {
    24
}

#[derive(Debug, Deserialize)]
pub struct RemotePreviewQuery {
    pub url: String,
}

#[derive(Debug, Deserialize)]
pub struct RemoteMemeImportItem {
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default = "default_import_src")]
    pub source: String,
}

fn default_import_src() -> String {
    "memecub".to_string()
}

#[derive(Debug, Deserialize)]
pub struct RemoteMemeImportRequest {
    pub items: Vec<RemoteMemeImportItem>,
}

#[derive(Debug, Deserialize)]
pub struct MemeUploadItem {
    pub data_url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default)]
    pub auto_tag: bool,
}

#[derive(Debug, Deserialize)]
pub struct MemeUploadRequest {
    pub items: Vec<MemeUploadItem>,
}

#[derive(Debug, Deserialize)]
pub struct MemePatchRequest {
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

fn meme_source_label(source_session: &str, labels: &HashMap<String, String>) -> String {
    let s = source_session.trim();
    if s.is_empty() {
        return String::new();
    }
    match s {
        "web:admin" => "网页".to_string(),
        "remote:memecub" => "MemeCub".to_string(),
        "remote:chinesebqb" => "ChineseBQB".to_string(),
        other => labels.get(other).cloned().unwrap_or_default(),
    }
}

fn meme_to_json(
    item: &MemeItem,
    tz: chrono_tz::Tz,
    labels: Option<&HashMap<String, String>>,
    created: Option<bool>,
) -> Value {
    let mut d = item.to_public_value();
    let created_local = format_iso_local_tz(&item.created_at, tz);
    if let Some(obj) = d.as_object_mut() {
        obj.insert("created_local".to_string(), Value::String(created_local));
        if let Some(lbls) = labels {
            obj.insert(
                "source_label".to_string(),
                Value::String(meme_source_label(&item.source_session, lbls)),
            );
        }
        if let Some(c) = created {
            obj.insert("created".to_string(), Value::Bool(c));
        }
    }
    d
}

pub async fn list_memes(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let store = state.service.store.clone();
    let tz = state.tz;
    let (items, stats) = tokio::task::spawn_blocking(move || {
        let labels = store.get_session_labels().unwrap_or_default();
        let memes = store.list_memes(false, MEME_MAX_COUNT)?;
        let items: Vec<Value> = memes
            .iter()
            .map(|m| meme_to_json(m, tz, Some(&labels), None))
            .collect();
        // When the full library fit in `memes`, compute stats in-memory and skip a 2nd table scan
        let stats = if memes.len() < MEME_MAX_COUNT {
            let enabled = memes.iter().filter(|m| m.enabled).count() as i64;
            let total_bytes: i64 = memes.iter().map(|m| m.size_bytes).sum();
            MemeStats {
                total_count: memes.len() as i64,
                enabled_count: enabled,
                total_bytes,
                max_count: MEME_MAX_COUNT,
                max_bytes: MEME_MAX_TOTAL_BYTES,
            }
        } else {
            store.get_meme_stats()?
        };
        Ok::<_, StoreError>((items, stats))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "memes": items, "stats": stats })))
}

pub async fn put_meme_remote_config(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<MemeRemoteConfigWriteRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let saved = state
        .service
        .store
        .update_meme_remote_config(
            body.meme_online_search,
            body.meme_auto_save_online,
            body.memecub_api_key.as_deref(),
            body.clear_memecub_api_key,
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let cooldown = state
        .service
        .remote_memes
        .get_memecub_cooldown_seconds(&saved.memecub_api_key);
    Ok(Json(json!({
        "ok": true,
        "settings": saved.to_public_value(),
        "cooldown_seconds": cooldown,
    })))
}

pub async fn search_remote_memecub(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<MemeCubSearchQuery>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    if q.q.trim().is_empty() {
        return Err(ApiError::bad_request("搜索关键词不能为空"));
    }
    let cfg_s = state.service.store.get_chat_settings().unwrap_or_default();
    let items = state
        .service
        .remote_memes
        .search_memecub(
            &q.q,
            &cfg_s.memecub_api_key,
            q.limit.clamp(1, 36),
            0,
            &q.kind,
            12.0,
        )
        .await
        .map_err(|e| {
            // Never forward upstream 401 as console 401 (which would forcibly log out the admin!)
            let st = match e.status_code {
                401 | 403 => StatusCode::BAD_GATEWAY,
                code => StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
            };
            ApiError::new(st, e.to_string())
        })?;
    let total = items.len();
    let public_items: Vec<Value> = items.iter().map(|it| it.to_public_value()).collect();
    let cooldown = state
        .service
        .remote_memes
        .get_memecub_cooldown_seconds(&cfg_s.memecub_api_key);
    Ok(Json(json!({
        "items": public_items,
        "total": total,
        "has_api_key": !cfg_s.memecub_api_key.is_empty(),
        "cooldown_seconds": cooldown,
    })))
}

pub async fn list_remote_bqb_categories(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<BqbCategoriesQuery>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let cats = state
        .service
        .remote_memes
        .list_bqb_categories(q.refresh)
        .await
        .map_err(|e| {
            // Never forward upstream 401 as console 401 (which would forcibly log out the admin!)
            let st = match e.status_code {
                401 | 403 => StatusCode::BAD_GATEWAY,
                code => StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
            };
            ApiError::new(st, e.to_string())
        })?;
    let count = cats.len();
    Ok(Json(json!({ "categories": cats, "count": count })))
}

pub async fn list_remote_bqb_items(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<BqbItemsQuery>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    if q.category.trim().is_empty() {
        return Err(ApiError::bad_request("分类名不能为空"));
    }
    let limit = q.limit.clamp(1, 48);
    let offset = q.offset.min(5000);
    let (items, total) = state
        .service
        .remote_memes
        .list_bqb_items(&q.category, &q.q, limit, offset, q.shuffle, q.refresh)
        .await
        .map_err(|e| {
            // Never forward upstream 401 as console 401 (which would forcibly log out the admin!)
            let st = match e.status_code {
                401 | 403 => StatusCode::BAD_GATEWAY,
                code => StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
            };
            ApiError::new(st, e.to_string())
        })?;
    let public_items: Vec<Value> = items.iter().map(|it| it.to_public_value()).collect();
    Ok(Json(json!({
        "category": q.category,
        "items": public_items,
        "total": total,
        "offset": offset,
        "limit": limit,
    })))
}

pub async fn preview_remote_meme(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<RemotePreviewQuery>,
) -> ApiResult<Response> {
    require_auth(&state, &headers)?;
    if q.url.trim().len() < 12 {
        return Err(ApiError::bad_request("图片链接无效"));
    }
    let (raw, mime, _) = {
        let _permit = state
            .preview_sem
            .acquire()
            .await
            .map_err(|_| ApiError::internal("预览并发队列不可用"))?;
        state
            .service
            .remote_memes
            .download_remote_image(&q.url, "", MEME_MAX_FILE_BYTES, 12.0)
            .await
            .map_err(|e| {
                let st = StatusCode::from_u16(e.status_code).unwrap_or(StatusCode::BAD_GATEWAY);
                ApiError::new(st, e.to_string())
            })?
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, mime)
        .header(CACHE_CONTROL, "private, max-age=3600")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(raw))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub async fn import_remote_memes(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<RemoteMemeImportRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    if body.items.is_empty() {
        return Err(ApiError::bad_request("请至少选择一张表情包"));
    }
    let tz = state.tz;
    // Empty labels map suffices: remote imports only ever use `remote:chinesebqb` / `remote:memecub`
    let empty_labels = Arc::new(HashMap::new());
    // Semaphore(2) + immediate write caps peak RAM at ~8MB instead of 20*4MB
    let sem = Arc::new(Semaphore::new(2));

    let mut futs = Vec::new();
    for entry in body.items.into_iter().take(20) {
        let sem_c = Arc::clone(&sem);
        let svc = Arc::clone(&state.service);
        let lbls = Arc::clone(&empty_labels);
        futs.push(async move {
            let _permit = sem_c.acquire_owned().await;
            let dl = svc
                .remote_memes
                .download_remote_image(&entry.url, &entry.filename, MEME_MAX_FILE_BYTES, 15.0)
                .await;
            let (raw_bytes, mime, fname) = match dl {
                Ok(v) => v,
                Err(exc) => {
                    let lbl = if entry.filename.is_empty() {
                        "图片"
                    } else {
                        &entry.filename
                    };
                    return (None, false, format!("{lbl}: {exc}"));
                }
            };
            let src_session = if entry.source.trim().eq_ignore_ascii_case("chinesebqb") {
                "remote:chinesebqb"
            } else {
                "remote:memecub"
            };
            let store_bg = svc.store.clone();
            let tags_bg = entry.tags;
            let fname_err = fname.clone();
            match tokio::task::spawn_blocking(move || {
                store_bg.add_meme(&raw_bytes, &mime, &fname, &tags_bg, true, src_session)
            })
            .await
            {
                Ok(Ok((item, created))) => (
                    Some(meme_to_json(&item, tz, Some(&lbls), Some(created))),
                    created,
                    String::new(),
                ),
                Ok(Err(exc)) => (None, false, format!("{fname_err}: {exc}")),
                Err(exc) => (None, false, format!("{fname_err}: {exc}")),
            }
        });
    }

    let results = futures_util::future::join_all(futs).await;
    let mut imported = Vec::new();
    let mut failed = Vec::new();
    let mut created_count = 0usize;
    let mut duplicate_count = 0usize;
    for (row_opt, created, err) in results {
        match row_opt {
            Some(row) => {
                if created {
                    created_count += 1;
                } else {
                    duplicate_count += 1;
                }
                imported.push(row);
            }
            None => failed.push(err),
        }
    }
    let stats = state
        .service
        .store
        .get_meme_stats()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "imported": imported,
        "created_count": created_count,
        "duplicate_count": duplicate_count,
        "failed": failed,
        "stats": stats,
    })))
}

pub async fn upload_memes(
    State(state): State<WebState>,
    headers: HeaderMap,
    Json(body): Json<MemeUploadRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    if body.items.is_empty() {
        return Err(ApiError::bad_request("请至少上传一张表情包"));
    }
    let tz = state.tz;
    let mut results = Vec::new();
    let mut warnings = Vec::new();

    for entry in body.items.into_iter().take(10) {
        let filename_owned = entry.filename;
        let auto_tag = entry.auto_tag;
        let mut tags = entry.tags.trim().to_string();
        // Single-pass base64 decode & immediate drop of multi-MB `data_url`
        let (raw_bytes, mime) = parse_data_url_bytes(&entry.data_url, MEME_MAX_FILE_BYTES)
            .map_err(|e| {
                let lbl = if filename_owned.is_empty() {
                    "图片"
                } else {
                    filename_owned.as_str()
                };
                ApiError::bad_request(format!("{lbl}: {e}"))
            })?;
        drop(entry.data_url);

        if auto_tag && tags.is_empty() {
            let img_for_tag = ImageInput::from_bytes(&raw_bytes, mime, &filename_owned);
            match state
                .service
                .chat_service
                .tag_meme_image(&img_for_tag, None)
                .await
            {
                Ok(t) => tags = t,
                Err(exc) => {
                    let lbl = if filename_owned.is_empty() {
                        "图片"
                    } else {
                        filename_owned.as_str()
                    };
                    warnings.push(format!(
                        "{lbl} 自动打标跳过：{}",
                        truncate_chars(&exc.to_string(), 80)
                    ));
                }
            }
        }
        let fname = if filename_owned.trim().is_empty() {
            "meme".to_string()
        } else {
            filename_owned.trim().to_string()
        };
        let store_bg = state.service.store.clone();
        let (item, created) = tokio::task::spawn_blocking(move || {
            store_bg.add_meme(&raw_bytes, mime, &fname, &tags, true, "web:admin")
        })
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(|e| match e {
            StoreError::Validation(msg) => ApiError::bad_request(msg),
            other => ApiError::internal(other.to_string()),
        })?;
        results.push(meme_to_json(&item, tz, None, Some(created)));
    }

    let stats = state
        .service
        .store
        .get_meme_stats()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "memes": results,
        "warnings": warnings,
        "stats": stats,
    })))
}

pub async fn get_meme_file(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(meme_id): Path<i64>,
) -> ApiResult<Response> {
    require_auth(&state, &headers)?;
    let item = state
        .service
        .store
        .get_meme(meme_id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("表情包不存在"))?;
    let etag = if item.sha256.len() >= 16 {
        format!("\"{}\"", &item.sha256[..16])
    } else {
        format!("\"m-{}\"", item.id)
    };
    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        if crate::web::if_none_match_matches(inm, etag.as_str()) {
            return Ok(Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(ETAG, etag.as_str())
                .header(CACHE_CONTROL, "private, max-age=31536000, immutable")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response()));
        }
    }
    let path = state
        .service
        .store
        .get_meme_path(&item)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let raw = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("表情包文件已丢失"))?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, item.mime_type)
        .header(ETAG, etag.as_str())
        .header(CACHE_CONTROL, "private, max-age=31536000, immutable")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(raw))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

pub async fn patch_meme(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(meme_id): Path<i64>,
    Json(body): Json<MemePatchRequest>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let updated = state
        .service
        .store
        .update_meme(meme_id, body.tags.as_deref(), body.enabled)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("表情包不存在"))?;
    let stats = state
        .service
        .store
        .get_meme_stats()
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({
        "meme": meme_to_json(&updated, state.tz, None, None),
        "stats": stats,
    })))
}

pub async fn auto_tag_meme(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(meme_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let item = state
        .service
        .store
        .get_meme(meme_id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("表情包不存在"))?;
    let path = state
        .service
        .store
        .get_meme_path(&item)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let raw = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("表情包文件已丢失"))?;
    let img = ImageInput::from_bytes(&raw, item.mime_type.clone(), item.filename.clone());
    drop(raw);
    let tags = state
        .service
        .chat_service
        .tag_meme_image(&img, None)
        .await
        .map_err(|e| ApiError::bad_gateway(e.to_string()))?;
    let updated = state
        .service
        .store
        .update_meme(meme_id, Some(&tags), None)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("表情包不存在"))?;
    Ok(Json(json!({
        "meme": meme_to_json(&updated, state.tz, None, None)
    })))
}

pub async fn remove_meme(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(meme_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    require_auth(&state, &headers)?;
    let store_bg = state.service.store.clone();
    let (ok, stats_opt) = tokio::task::spawn_blocking(move || {
        let deleted = store_bg.delete_meme(meme_id)?;
        let stats = if deleted {
            Some(store_bg.get_meme_stats()?)
        } else {
            None
        };
        Ok::<_, StoreError>((deleted, stats))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    if !ok {
        return Err(ApiError::not_found("表情包不存在"));
    }
    Ok(Json(json!({ "ok": true, "stats": stats_opt })))
}
