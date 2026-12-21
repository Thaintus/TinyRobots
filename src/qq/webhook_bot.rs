use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use ed25519_dalek::{SigningKey, VerifyingKey};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

use crate::qq::commands::CommandHandler;
use crate::qq::crypto::{
    derive_signing_key, sign_webhook_validation_with_key, verify_webhook_signature_with_key,
};
use crate::service::MonitorService;

const WEBHOOK_MAX_CONCURRENT_TASKS: usize = 32;
const WEBHOOK_MAX_TIMESTAMP_SKEW_SECS: i64 = 300;
const WEBHOOK_MAX_BODY_BYTES: usize = 512 * 1024;
const WEBHOOK_VALIDATION_MAX_BODY_BYTES: usize = 2048;

#[derive(Clone)]
pub struct WebhookState {
    pub service: Arc<MonitorService>,
    pub commands: Arc<CommandHandler>,
    pub dispatch_sem: Arc<Semaphore>,
    pub keys: Option<(SigningKey, VerifyingKey)>,
}

async fn webhook_handler(
    State(state): State<WebhookState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let Some((ref signing_key, ref verifying_key)) = state.keys else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "QQ client_secret 未配置"})),
        )
            .into_response();
    };

    let sig_hdr = headers
        .get("X-Signature-Ed25519")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ts_hdr = headers
        .get("X-Signature-Timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let has_sig_headers = !sig_hdr.is_empty() || !ts_hdr.is_empty();

    // Verify timestamp & Ed25519 signature BEFORE JSON DOM parsing whenever signature headers exist;
    // unsigned requests are strictly bounded to 2 KiB and only permitted for QQ `op=13` validation.
    if has_sig_headers {
        let ts_valid = ts_hdr
            .trim()
            .parse::<i64>()
            .ok()
            .map(|ts| (Utc::now().timestamp() - ts).abs() <= WEBHOOK_MAX_TIMESTAMP_SKEW_SECS)
            .unwrap_or(false);
        if !ts_valid
            || !verify_webhook_signature_with_key(verifying_key, sig_hdr, ts_hdr, &raw_body)
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Invalid Ed25519 signature or stale timestamp"})),
            )
                .into_response();
        }
    } else if raw_body.len() > WEBHOOK_VALIDATION_MAX_BODY_BYTES {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid Ed25519 signature or stale timestamp"})),
        )
            .into_response();
    }

    let Ok(body_str) = std::str::from_utf8(&raw_body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid UTF-8"})),
        )
            .into_response();
    };
    let Ok(payload) = serde_json::from_str::<Value>(body_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid JSON"})),
        )
            .into_response();
    };
    if !payload.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "JSON body must be an object"})),
        )
            .into_response();
    }

    let op = payload.get("op").and_then(|v| v.as_i64()).unwrap_or(-1);
    if op == 13 {
        let d = payload.get("d");
        let plain_token = d
            .and_then(|v| v.get("plain_token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let event_ts = d
            .and_then(|v| v.get("event_ts"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if plain_token.is_empty() || event_ts.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "Missing plain_token or event_ts"})),
            )
                .into_response();
        }
        let sig = sign_webhook_validation_with_key(signing_key, event_ts, plain_token);
        return Json(json!({
            "plain_token": plain_token,
            "signature": sig,
        }))
        .into_response();
    }

    if !has_sig_headers {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid Ed25519 signature or stale timestamp"})),
        )
            .into_response();
    }

    if op == 0 {
        let cmds = state.commands.clone();
        let sem = state.dispatch_sem.clone();
        if let Ok(permit) = sem.try_acquire_owned() {
            tokio::spawn(async move {
                let _permit = permit;
                cmds.handle_dispatch(payload).await;
            });
        }
    }

    Json(json!({"op": 12, "d": 0})).into_response()
}

pub fn webhook_router(service: Arc<MonitorService>) -> Router {
    let path = service.config.qq.webhook.path.clone();
    let commands = Arc::new(CommandHandler::new(service.clone(), true, true));
    let keys = derive_signing_key(service.config.qq.client_secret.trim())
        .ok()
        .map(|sk| {
            let vk = sk.verifying_key();
            (sk, vk)
        });
    let state = WebhookState {
        service,
        commands,
        dispatch_sem: Arc::new(Semaphore::new(WEBHOOK_MAX_CONCURRENT_TASKS)),
        keys,
    };
    Router::new()
        .route(&path, post(webhook_handler))
        .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY_BYTES))
        .with_state(state)
}

pub fn create_standalone_webhook_app(service: Arc<MonitorService>) -> Router {
    let svc_health = service.clone();
    let health = get(move || {
        let svc = svc_health.clone();
        async move {
            let enabled_sources = svc.get_enabled_sources().len();
            let targets = svc.get_push_targets().len();
            let pending = svc.store.count_pending_pushes().unwrap_or(0);
            Json(json!({
                "status": "ok",
                "dry_run": svc.config.qq.effective_dry_run(),
                "enabled_sources": enabled_sources,
                "targets": targets,
                "pending_pushes": pending,
            }))
        }
    });
    Router::new()
        .route("/health", health)
        .merge(webhook_router(service))
}
