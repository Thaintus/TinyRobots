pub mod auth;
pub mod chat;
pub mod memes;
pub mod monitor;
pub mod providers;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    REFERRER_POLICY, SET_COOKIE,
};
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Semaphore};
use tower_http::compression::CompressionLayer;
use tracing::{error, info, warn};

use crate::assets::get_asset;
use crate::formatter::get_zone;
use crate::models::parse_iso_utc;
use crate::qq::webhook_bot::webhook_router;
use crate::service::MonitorService;
use crate::web::auth::{
    check_password, create_session_token, extract_cookie, verify_session_token, LoginRateLimiter,
    SESSION_COOKIE_NAME,
};

pub const PLAYGROUND_SESSION_KEY: &str = "web:playground";

#[derive(Clone)]
pub struct WebState {
    pub service: Arc<MonitorService>,
    pub install_secret: String,
    pub limiter: Arc<StdMutex<LoginRateLimiter>>,
    pub preview_sem: Arc<Semaphore>,
    pub index_etag: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: String,
}

impl ApiError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, detail)
    }

    pub fn bad_gateway(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, detail)
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, detail)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "detail": self.detail }))).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

pub fn is_authenticated(state: &WebState, headers: &HeaderMap) -> bool {
    let expected = state.service.config.web.admin_password.as_str();
    if expected.is_empty() {
        return false;
    }
    if let Some(auth_val) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if auth_val.len() >= 7 && auth_val[..7].eq_ignore_ascii_case("bearer ") {
            let bearer = auth_val[7..].trim();
            if verify_session_token(Some(bearer), expected, &state.install_secret, None) {
                return true;
            }
            let ip = extract_client_ip(headers, None);
            let blocked = {
                let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
                lim.retry_after_seconds(&ip) > 0
            };
            if blocked {
                return false;
            }
            if check_password(expected, bearer) {
                let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
                lim.reset(&ip);
                return true;
            }
            {
                let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
                lim.record_failure(&ip);
            }
            warn!("Failed web Bearer auth attempt from {ip}");
            return false;
        }
    }
    let cookie_val = extract_cookie(headers, SESSION_COOKIE_NAME);
    verify_session_token(cookie_val.as_deref(), expected, &state.install_secret, None)
}

pub fn require_auth(state: &WebState, headers: &HeaderMap) -> ApiResult<()> {
    if !state.service.config.web.has_password() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "管理控制台未设置 ADMIN_PASSWORD，已在服务端安全锁定。请在 .env 配置 ADMIN_PASSWORD 后重启。",
        ));
    }
    if let Some(auth_val) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if auth_val.len() >= 7 && auth_val[..7].eq_ignore_ascii_case("bearer ") {
            let bearer = auth_val[7..].trim();
            let expected = state.service.config.web.admin_password.as_str();
            if !verify_session_token(Some(bearer), expected, &state.install_secret, None) {
                let ip = extract_client_ip(headers, None);
                let wait = {
                    let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
                    lim.retry_after_seconds(&ip)
                };
                if wait > 0 {
                    return Err(ApiError::new(
                        StatusCode::TOO_MANY_REQUESTS,
                        format!("认证失败次数过多，请 {wait} 秒后再试"),
                    ));
                }
            }
        }
    }
    if !is_authenticated(state, headers) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "请先登录管理控制台",
        ));
    }
    Ok(())
}

pub fn is_https(state: &WebState, headers: &HeaderMap) -> bool {
    if state.service.config.web.has_tls() {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

pub fn extract_client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if let Some(addr) = peer {
        return addr.ip().to_string();
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return first.to_string();
        }
    }
    "unknown".to_string()
}

pub fn split_session_key(session_key: &str) -> (&'static str, String) {
    let raw = session_key.trim();
    if let Some((prefix, rest)) = raw.split_once(':') {
        match prefix.to_ascii_lowercase().as_str() {
            "c2c" => return ("c2c", rest.to_string()),
            "group" => return ("group", rest.to_string()),
            "channel" => return ("channel", rest.to_string()),
            "web" => return ("web", rest.to_string()),
            _ => {}
        }
    }
    ("other", raw.to_string())
}

pub fn format_iso_local_parts(iso_raw: &str, tz_name: &str) -> (String, String, String) {
    let text = iso_raw.trim();
    if text.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    if let Some(dt) = parse_iso_utc(Some(text)) {
        let local = dt.with_timezone(&get_zone(tz_name));
        return (
            local.format("%Y-%m-%d %H:%M:%S").to_string(),
            local.format("%Y-%m-%d").to_string(),
            local.format("%H:%M:%S").to_string(),
        );
    }
    let cleaned: String = text.chars().take(19).collect::<String>().replace('T', " ");
    let date_part: String = cleaned.chars().take(10).collect();
    let time_part: String = cleaned.chars().skip(11).take(8).collect();
    (cleaned, date_part, time_part)
}

async fn security_headers_middleware(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(HeaderName::from_static("x-content-type-options"))
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(HeaderName::from_static("x-frame-options"))
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    headers.entry(CONTENT_SECURITY_POLICY).or_insert_with(|| {
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'",
        )
    });
    resp
}

// -------------------- Health, Static Assets & Auth --------------------

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn serve_index(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some((bytes, _mime)) = get_asset("index.html") else {
        return (StatusCode::NOT_FOUND, "Frontend assets not found").into_response();
    };
    let etag = &state.index_etag;
    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        let inm_trim = inm.trim();
        let matched = inm_trim == "*" || inm_trim.split(',').any(|t| t.trim() == etag.as_str());
        if matched {
            return Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(ETAG, etag.as_str())
                .header(CACHE_CONTROL, "no-cache")
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(CACHE_CONTROL, "no-cache")
        .header(ETAG, etag.as_str())
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_static_asset(Path(path): Path<String>) -> Response {
    let key = format!("assets/{}", path.trim_start_matches('/'));
    let Some((bytes, mime)) = get_asset(&key) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ct = if mime.starts_with("text/") || mime.contains("javascript") {
        format!("{mime}; charset=utf-8")
    } else {
        mime
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ct)
        .header(CACHE_CONTROL, "public, max-age=31536000, immutable")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Debug, Deserialize)]
struct LoginRequest {
    password: String,
}

async fn auth_me(State(state): State<WebState>, headers: HeaderMap) -> Json<Value> {
    Json(json!({
        "configured": state.service.config.web.has_password(),
        "authenticated": is_authenticated(&state, &headers),
        "tls": is_https(&state, &headers),
    }))
}

async fn auth_login(
    State(state): State<WebState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(body): Json<LoginRequest>,
) -> ApiResult<Response> {
    if !state.service.config.web.has_password() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "未配置 ADMIN_PASSWORD，无法登录。请在服务器 .env 中设置 ADMIN_PASSWORD 后重启。",
        ));
    }
    if body.password.is_empty() || body.password.len() > 256 {
        return Err(ApiError::bad_request("密码长度无效"));
    }
    let peer = extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = extract_client_ip(&headers, peer);
    {
        let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
        let wait = lim.retry_after_seconds(&ip);
        if wait > 0 {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                format!("登录失败次数过多，请 {wait} 秒后再试"),
            ));
        }
    }

    if !check_password(&state.service.config.web.admin_password, &body.password) {
        {
            let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
            lim.record_failure(&ip);
        }
        warn!("Failed web admin login attempt from {ip}");
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "密码错误"));
    }

    {
        let mut lim = state.limiter.lock().unwrap_or_else(|e| e.into_inner());
        lim.reset(&ip);
    }
    let ttl_seconds = state.service.config.web.session_ttl_hours * 3600;
    let token = create_session_token(
        &state.service.config.web.admin_password,
        &state.install_secret,
        ttl_seconds,
        None,
    );
    let secure_flag = if is_https(&state, &headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={token}; Max-Age={ttl_seconds}; Path=/; HttpOnly; SameSite=Lax{secure_flag}"
    );
    info!("Web admin login succeeded from {ip}");
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(SET_COOKIE, hv);
    }
    Ok(resp)
}

async fn auth_logout() -> Response {
    let cookie = format!("{SESSION_COOKIE_NAME}=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax");
    let mut resp = Json(json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(SET_COOKIE, hv);
    }
    resp
}

// -------------------- Router Builder & Server --------------------

pub fn create_web_app(service: Arc<MonitorService>, include_webhook: bool) -> Router {
    let install_secret = if !service.config.web.session_secret.trim().is_empty() {
        service.config.web.session_secret.trim().to_string()
    } else {
        service
            .store
            .get_or_create_meta("web_session_secret", None)
            .unwrap_or_else(|_| "tinyrobots-fallback-secret".to_string())
    };
    let index_etag = match get_asset("index.html") {
        Some((bytes, _)) => {
            let h = hex::encode(Sha256::digest(&bytes));
            format!("W/\"{:x}-{}\"", bytes.len(), &h[..12])
        }
        None => "W/\"0\"".to_string(),
    };

    let state = WebState {
        service: Arc::clone(&service),
        install_secret,
        limiter: Arc::new(StdMutex::new(LoginRateLimiter::new(8, 300, 2048))),
        preview_sem: Arc::new(Semaphore::new(3)),
        index_etag,
    };

    let mut router = Router::new()
        .route("/health", get(health))
        .route("/", get(serve_index))
        .route("/assets/{*path}", get(serve_static_asset))
        // Auth
        .route("/api/auth/me", get(auth_me))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        // Presets & Providers
        .route("/api/presets", get(providers::get_presets))
        .route(
            "/api/providers",
            get(providers::list_providers).post(providers::create_provider),
        )
        .route(
            "/api/providers/models",
            post(providers::fetch_provider_models),
        )
        .route("/api/providers/test", post(providers::test_provider))
        .route(
            "/api/providers/{provider_id}",
            put(providers::update_provider).delete(providers::delete_provider),
        )
        .route(
            "/api/providers/{provider_id}/thinking",
            patch(providers::patch_provider_thinking),
        )
        .route(
            "/api/providers/{provider_id}/quota",
            post(providers::fetch_provider_quota),
        )
        .route(
            "/api/providers/{provider_id}/usage",
            delete(providers::clear_provider_usage),
        )
        .route(
            "/api/providers/{provider_id}/activate",
            post(providers::activate_provider),
        )
        // Chat Settings, Sessions, Memories & Playground
        .route(
            "/api/chat/settings",
            get(chat::get_chat_settings).put(chat::put_chat_settings),
        )
        .route("/api/chat/daily-state", post(chat::update_chat_daily_state))
        .route(
            "/api/chat/sessions",
            get(chat::list_chat_sessions).delete(chat::clear_chat_sessions),
        )
        .route(
            "/api/chat/sessions/label",
            patch(chat::update_session_label),
        )
        .route("/api/chat/messages", get(chat::list_chat_messages))
        .route(
            "/api/chat/memories",
            get(chat::get_chat_memories)
                .post(chat::create_chat_memory)
                .delete(chat::clear_chat_memories),
        )
        .route("/api/chat/memories/export", get(chat::export_chat_memories))
        .route(
            "/api/chat/memories/curate",
            post(chat::curate_chat_memories),
        )
        .route(
            "/api/chat/memories/compact",
            post(chat::compact_chat_memories),
        )
        .route("/api/chat/memories/notes", put(chat::put_chat_memory_notes))
        .route(
            "/api/chat/memories/{memory_id}",
            patch(chat::patch_chat_memory).delete(chat::remove_chat_memory),
        )
        .route(
            "/api/chat/playground",
            get(chat::get_playground_history)
                .post(chat::send_playground_message)
                .delete(chat::clear_playground_history),
        )
        // Meme Library & Remote Sources
        .route(
            "/api/memes",
            get(memes::list_memes).post(memes::upload_memes),
        )
        .route(
            "/api/memes/remote/config",
            put(memes::put_meme_remote_config),
        )
        .route(
            "/api/memes/remote/memecub/search",
            get(memes::search_remote_memecub),
        )
        .route(
            "/api/memes/remote/bqb/categories",
            get(memes::list_remote_bqb_categories),
        )
        .route(
            "/api/memes/remote/bqb/items",
            get(memes::list_remote_bqb_items),
        )
        .route("/api/memes/remote/preview", get(memes::preview_remote_meme))
        .route("/api/memes/remote/import", post(memes::import_remote_memes))
        .route("/api/memes/{meme_id}/file", get(memes::get_meme_file))
        .route("/api/memes/{meme_id}/auto-tag", post(memes::auto_tag_meme))
        .route(
            "/api/memes/{meme_id}",
            patch(memes::patch_meme).delete(memes::remove_meme),
        )
        // Monitor Overview & Weather Subscriptions
        .route("/api/monitor/overview", get(monitor::monitor_overview))
        .route(
            "/api/monitor/sources/{source_name}",
            patch(monitor::toggle_monitor_source),
        )
        .route(
            "/api/monitor/sources/{source_name}/test",
            post(monitor::test_monitor_source),
        )
        .route("/api/monitor/check", post(monitor::monitor_check))
        .route("/api/monitor/test-push", post(monitor::monitor_test_push))
        .route(
            "/api/weather/subscriptions",
            get(monitor::list_weather_subs)
                .put(monitor::put_weather_sub)
                .delete(monitor::delete_weather_sub),
        )
        .route(
            "/api/weather/subscriptions/test",
            post(monitor::test_weather_sub),
        )
        .with_state(state);

    if include_webhook {
        router = router.merge(webhook_router(service));
    }

    router
        .layer(middleware::from_fn(csrf_origin_middleware))
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(28 * 1024 * 1024))
}

async fn csrf_origin_middleware(req: Request<Body>, next: Next) -> Response {
    let method = req.method().clone();
    let is_mutating = matches!(
        method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    );
    if is_mutating && req.uri().path().starts_with("/api/") {
        let headers = req.headers();
        if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if sfs.trim().eq_ignore_ascii_case("cross-site") {
                return ApiError::new(StatusCode::FORBIDDEN, "禁止跨站请求（CSRF 校验未通过）")
                    .into_response();
            }
        }
        if let Some(origin_raw) = headers.get("origin").and_then(|v| v.to_str().ok()) {
            let origin = origin_raw.trim();
            if !origin.is_empty() && origin != "null" {
                if let Some(host_raw) = headers.get("host").and_then(|v| v.to_str().ok()) {
                    let host_expected = host_raw.trim().to_ascii_lowercase();
                    let origin_host = url::Url::parse(origin)
                        .ok()
                        .and_then(|u| {
                            let h = u.host_str()?.to_ascii_lowercase();
                            Some(match u.port() {
                                Some(p) => format!("{h}:{p}"),
                                None => h,
                            })
                        })
                        .unwrap_or_default();
                    if !origin_host.is_empty() && origin_host != host_expected {
                        return ApiError::new(
                            StatusCode::FORBIDDEN,
                            "请求来源与当前站点不匹配（CSRF 校验未通过）",
                        )
                        .into_response();
                    }
                }
            }
        }
    }
    next.run(req).await
}

pub async fn serve_web(
    service: Arc<MonitorService>,
    include_webhook: bool,
    mut stop_rx: watch::Receiver<bool>,
) {
    let addr_str = format!("{}:{}", service.config.web.host, service.config.web.port);
    let addr: SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(e) => {
            error!("Invalid web bind address '{addr_str}': {e}");
            return;
        }
    };
    let app = create_web_app(Arc::clone(&service), include_webhook);

    if service.config.web.has_tls() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = service.config.web.ssl_certfile.trim().to_string();
        let key = service.config.web.ssl_keyfile.trim().to_string();
        let tls_cfg = match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key).await
        {
            Ok(c) => c,
            Err(e) => {
                error!("Failed to load TLS cert/key ({cert} / {key}): {e}");
                return;
            }
        };
        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();
        tokio::spawn(async move {
            let _ = stop_rx.changed().await;
            shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
        });
        info!("Web Admin Console listening on https://{addr} (webhook={include_webhook})");
        if let Err(e) = axum_server::bind_rustls(addr, tls_cfg)
            .handle(handle)
            .serve(app.into_make_service_with_connect_info::<SocketAddr>())
            .await
        {
            error!("HTTPS Web server error: {e}");
        }
    } else {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => {
                info!("Web Admin Console listening on http://{addr} (webhook={include_webhook})");
                let _ = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.changed().await;
                })
                .await;
            }
            Err(e) => error!("Web bind failed ({addr}): {e}"),
        }
    }
}
