use std::collections::VecDeque;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use lru::LruCache;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method};
use serde_json::{json, Map, Value};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use crate::config::QQSettings;
use crate::formatter::{defang_urls_for_qq, format_event_message, strip_all_domains_for_qq};
use crate::models::{truncate_chars, PushTarget, ResetEvent, TargetType};
use crate::qq::auth::TokenManager;

#[derive(Debug, Error)]
#[error("{message}")]
pub struct QQApiError {
    pub message: String,
    pub status_code: u16,
    pub code: Option<i64>,
}

impl QQApiError {
    pub fn new(message: impl Into<String>, status_code: u16, code: Option<i64>) -> Self {
        Self {
            message: message.into(),
            status_code,
            code,
        }
    }

    pub fn looks_like_url_rejection(&self) -> bool {
        if self.code == Some(40054005) {
            return true;
        }
        let lower = self.message.to_lowercase();
        (lower.contains("url")
            || lower.contains("domain")
            || lower.contains("链接")
            || lower.contains("外链")
            || lower.contains("网址"))
            && (lower.contains("not allow")
                || lower.contains("prohibit")
                || lower.contains("不允许")
                || lower.contains("禁止")
                || lower.contains("拦截"))
    }
}

struct PerTargetRateLimiter {
    max_per_minute: usize,
    hits: AsyncMutex<LruCache<(TargetType, String), VecDeque<Instant>>>,
}

impl PerTargetRateLimiter {
    fn new(max_per_minute: usize) -> Self {
        Self {
            max_per_minute: max_per_minute.max(1),
            hits: AsyncMutex::new(LruCache::new(NonZeroUsize::new(2048).unwrap())),
        }
    }

    async fn acquire(&self, key: (TargetType, String)) {
        loop {
            let wait_dur = {
                let mut map = self.hits.lock().await;
                let now = Instant::now();
                let bucket = map.get_or_insert_mut(key.clone(), VecDeque::new);
                while let Some(&front) = bucket.front() {
                    if now.duration_since(front) >= Duration::from_secs(60) {
                        bucket.pop_front();
                    } else {
                        break;
                    }
                }
                if bucket.len() < self.max_per_minute {
                    bucket.push_back(now);
                    return;
                }
                let oldest = bucket[0];
                let elapsed = now.duration_since(oldest);
                Duration::from_secs(60)
                    .saturating_sub(elapsed)
                    .max(Duration::from_millis(100))
            };
            tokio::time::sleep(wait_dur).await;
        }
    }
}

type MediaCacheKey = (TargetType, String, String);
type MediaCacheVal = (Instant, String);

pub struct QQBotClient {
    pub settings: QQSettings,
    pub tz_name: String,
    api_base_url: String,
    client: Client,
    tokens: TokenManager,
    limiter: PerTargetRateLimiter,
    msg_seq: StdMutex<LruCache<String, u32>>,
    media_cache: StdMutex<LruCache<MediaCacheKey, MediaCacheVal>>,
}

impl QQBotClient {
    pub fn new(settings: QQSettings, tz_name: String) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(15))
            .build()
            .expect("build QQ reqwest client");
        Self::with_client(settings, tz_name, client, None)
    }

    pub fn with_client(
        settings: QQSettings,
        tz_name: String,
        client: Client,
        api_base_override: Option<String>,
    ) -> Self {
        let api_base_url = api_base_override
            .unwrap_or_else(|| settings.api_base_url().to_string())
            .trim_end_matches('/')
            .to_string();
        let tokens = TokenManager::new(
            settings.app_id.clone(),
            settings.client_secret.clone(),
            settings.token_url.clone(),
            client.clone(),
        );
        let max_rpm = settings.max_messages_per_minute;
        Self {
            settings,
            tz_name,
            api_base_url,
            client,
            tokens,
            limiter: PerTargetRateLimiter::new(max_rpm),
            msg_seq: StdMutex::new(LruCache::new(NonZeroUsize::new(2000).unwrap())),
            media_cache: StdMutex::new(LruCache::new(NonZeroUsize::new(256).unwrap())),
        }
    }

    pub async fn get_token(&self, force_refresh: bool) -> Result<String, QQApiError> {
        self.tokens
            .get_token(force_refresh)
            .await
            .map_err(|e| QQApiError::new(e.to_string(), 401, None))
    }

    pub async fn invalidate_token(&self) {
        self.tokens.invalidate().await;
    }

    fn next_msg_seq(&self, msg_id: &str) -> u32 {
        let mut cache = self.msg_seq.lock().unwrap_or_else(|e| e.into_inner());
        let next = cache.get(msg_id).copied().unwrap_or(0).saturating_add(1);
        cache.put(msg_id.to_string(), next);
        next
    }

    /// Ensure subsequent passive replies for `msg_id` start above `min_seq` (prevents restart `msg_seq=1` collisions).
    pub fn ensure_min_msg_seq(&self, msg_id: &str, min_seq: u32) {
        if msg_id.is_empty() || min_seq == 0 {
            return;
        }
        let mut cache = self.msg_seq.lock().unwrap_or_else(|e| e.into_inner());
        let cur = cache.get(msg_id).copied().unwrap_or(0);
        if cur < min_seq {
            cache.put(msg_id.to_string(), min_seq);
        }
    }

    fn get_cached_media(&self, target: &PushTarget, cache_key: &str) -> Option<String> {
        if cache_key.is_empty() {
            return None;
        }
        let key = (
            target.target_type,
            target.target_id.clone(),
            cache_key.to_string(),
        );
        let mut cache = self.media_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((exp, file_info)) = cache.get(&key) {
            if *exp > Instant::now() {
                return Some(file_info.clone());
            }
            cache.pop(&key);
        }
        None
    }

    fn put_cached_media(
        &self,
        target: &PushTarget,
        cache_key: &str,
        file_info: &str,
        ttl_secs: u64,
    ) {
        if cache_key.is_empty() || file_info.is_empty() {
            return;
        }
        let usable = ttl_secs.saturating_sub(300).clamp(60, 82_800);
        let key = (
            target.target_type,
            target.target_id.clone(),
            cache_key.to_string(),
        );
        let mut cache = self.media_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.put(
            key,
            (
                Instant::now() + Duration::from_secs(usable),
                file_info.to_string(),
            ),
        );
    }

    fn pop_cached_media(&self, target: &PushTarget, cache_key: &str) {
        if cache_key.is_empty() {
            return;
        }
        let key = (
            target.target_type,
            target.target_id.clone(),
            cache_key.to_string(),
        );
        let mut cache = self.media_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.pop(&key);
    }

    pub fn is_dry_run(&self, dry_run_override: Option<bool>) -> bool {
        dry_run_override.unwrap_or_else(|| self.settings.effective_dry_run())
    }

    async fn request_raw_json(
        &self,
        method: Method,
        path: &str,
        raw_body: Option<axum::body::Bytes>,
        timeout_secs: f64,
    ) -> Result<Value, QQApiError> {
        let url = format!("{}{}", self.api_base_url, path);
        for attempt in 0..2 {
            let token = self.get_token(attempt > 0).await?;
            let mut req = self
                .client
                .request(method.clone(), &url)
                .header(AUTHORIZATION, format!("QQBot {token}"))
                .header(CONTENT_TYPE, "application/json")
                .timeout(Duration::from_secs_f64(timeout_secs.max(5.0)));
            if let Some(ref b) = raw_body {
                req = req.body(b.clone());
            }
            let resp = req
                .send()
                .await
                .map_err(|e| QQApiError::new(format!("QQ 请求失败：{e}"), 0, None))?;
            let status = resp.status().as_u16();
            let raw = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                .await
                .map_err(|e| QQApiError::new(format!("读取 QQ 响应失败：{e}"), status, None))?;

            if status == 401 && attempt == 0 {
                self.tokens.invalidate().await;
                continue;
            }
            let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            if status >= 400 {
                let code = parsed.get("code").and_then(|v| v.as_i64());
                let raw_preview = truncate_chars(raw.trim(), 200);
                let msg = parsed
                    .get("message")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&raw_preview);
                return Err(QQApiError::new(
                    format!("QQ HTTP {status} (code={code:?}): {msg}"),
                    status,
                    code,
                ));
            }
            if let Some(code) = parsed.get("code").and_then(|v| v.as_i64()) {
                if code != 0 {
                    let msg = parsed.get("message").and_then(|v| v.as_str()).unwrap_or("");
                    return Err(QQApiError::new(
                        format!("QQ 业务错误 code={code}: {msg}"),
                        status,
                        Some(code),
                    ));
                }
            }
            return Ok(parsed);
        }
        Err(QQApiError::new("QQ API 认证重试失败", 401, None))
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout_secs: f64,
    ) -> Result<Value, QQApiError> {
        let raw_body = body
            .map(|b| {
                serde_json::to_vec(b)
                    .map(axum::body::Bytes::from)
                    .map_err(|e| QQApiError::new(format!("QQ 请求序列化失败：{e}"), 0, None))
            })
            .transpose()?;
        self.request_raw_json(method, path, raw_body, timeout_secs)
            .await
    }

    pub async fn get_gateway_url(&self) -> Result<String, QQApiError> {
        let data = self.request(Method::GET, "/gateway", None, 15.0).await?;
        data.get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| QQApiError::new("QQ /gateway 未返回 url", 502, None))
    }

    pub async fn send_text(
        &self,
        target: &PushTarget,
        content: &str,
        msg_id: Option<&str>,
        event_id: Option<&str>,
        dry_run_override: Option<bool>,
    ) -> Result<Value, QQApiError> {
        if self.is_dry_run(dry_run_override) {
            info!(
                "[DRY-RUN] QQ send_text -> {}:{} | {}",
                target.target_type, target.target_id, content
            );
            return Ok(json!({"dry_run": true, "target": target.session_key()}));
        }

        self.limiter.acquire(target.key()).await;

        let mut payload = Map::new();
        payload.insert("content".to_string(), Value::String(content.to_string()));
        let path = match target.target_type {
            TargetType::C2c => {
                payload.insert("msg_type".to_string(), json!(0));
                if let Some(mid) = msg_id.filter(|s| !s.is_empty()) {
                    payload.insert("msg_id".to_string(), json!(mid));
                    payload.insert("msg_seq".to_string(), json!(self.next_msg_seq(mid)));
                } else if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
                    payload.insert("event_id".to_string(), json!(eid));
                } else if self.settings.use_wakeup_on_active_c2c {
                    payload.insert("is_wakeup".to_string(), json!(true));
                }
                format!("/v2/users/{}/messages", target.target_id)
            }
            TargetType::Group => {
                payload.insert("msg_type".to_string(), json!(0));
                if let Some(mid) = msg_id.filter(|s| !s.is_empty()) {
                    payload.insert("msg_id".to_string(), json!(mid));
                    payload.insert("msg_seq".to_string(), json!(self.next_msg_seq(mid)));
                } else if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
                    payload.insert("event_id".to_string(), json!(eid));
                }
                format!("/v2/groups/{}/messages", target.target_id)
            }
            TargetType::Channel => {
                if let Some(mid) = msg_id.filter(|s| !s.is_empty()) {
                    payload.insert("msg_id".to_string(), json!(mid));
                } else if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
                    payload.insert("event_id".to_string(), json!(eid));
                }
                format!("/channels/{}/messages", target.target_id)
            }
        };

        self.request(Method::POST, &path, Some(&Value::Object(payload)), 15.0)
            .await
    }

    pub async fn upload_image(
        &self,
        target: &PushTarget,
        image_bytes: &[u8],
        cache_key: &str,
        force_refresh: bool,
    ) -> Result<String, QQApiError> {
        if !force_refresh {
            if let Some(cached) = self.get_cached_media(target, cache_key) {
                return Ok(cached);
            }
        }
        let path = match target.target_type {
            TargetType::C2c => format!("/v2/users/{}/files", target.target_id),
            TargetType::Group => format!("/v2/groups/{}/files", target.target_id),
            TargetType::Channel => {
                return Err(QQApiError::new(
                    "QQ 频道暂不支持富媒体图片接口上传",
                    400,
                    None,
                ));
            }
        };
        // Build JSON directly without an intermediate `serde_json::Value` DOM copy of the base64 payload
        let b64_len = image_bytes.len().div_ceil(3) * 4;
        let mut json_buf = String::with_capacity(64 + b64_len);
        json_buf.push_str("{\"file_type\":1,\"file_data\":\"");
        BASE64.encode_string(image_bytes, &mut json_buf);
        json_buf.push_str("\",\"srv_send_msg\":false}");
        let raw_json = axum::body::Bytes::from(json_buf.into_bytes());
        let data = self
            .request_raw_json(Method::POST, &path, Some(raw_json), 30.0)
            .await?;
        let file_info = data
            .get("file_info")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| QQApiError::new("QQ 上传图片未返回 file_info", 502, None))?
            .to_string();
        let ttl_s = data.get("ttl").and_then(|v| v.as_u64()).unwrap_or(3600);
        self.put_cached_media(target, cache_key, &file_info, ttl_s);
        Ok(file_info)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_image_with_loader<F, Fut>(
        &self,
        target: &PushTarget,
        initial_bytes: Option<Vec<u8>>,
        loader: Option<F>,
        cache_key: &str,
        content: &str,
        msg_id: Option<&str>,
        event_id: Option<&str>,
        dry_run_override: Option<bool>,
    ) -> Result<Value, QQApiError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, String>>,
    {
        if self.is_dry_run(dry_run_override) {
            info!(
                "[DRY-RUN] QQ send_image -> {}:{} (cache_key={})",
                target.target_type, target.target_id, cache_key
            );
            return Ok(json!({"dry_run": true, "target": target.session_key()}));
        }

        let path = match target.target_type {
            TargetType::C2c => format!("/v2/users/{}/messages", target.target_id),
            TargetType::Group => format!("/v2/groups/{}/messages", target.target_id),
            TargetType::Channel => {
                return Err(QQApiError::new(
                    "QQ 频道暂不支持富媒体表情包发送",
                    400,
                    None,
                ));
            }
        };

        self.limiter.acquire(target.key()).await;

        let mut loaded_bytes = initial_bytes;
        for attempt in 0..2 {
            let (file_info, used_cache) = if attempt == 0 {
                if let Some(fi) = self.get_cached_media(target, cache_key) {
                    (fi, true)
                } else {
                    let fi = self
                        .load_and_upload_image(target, &mut loaded_bytes, &loader, cache_key)
                        .await?;
                    (fi, false)
                }
            } else {
                let fi = self
                    .load_and_upload_image(target, &mut loaded_bytes, &loader, cache_key)
                    .await?;
                (fi, false)
            };

            let mut payload = Map::new();
            payload.insert("msg_type".to_string(), json!(7));
            payload.insert("media".to_string(), json!({"file_info": file_info}));
            if !content.trim().is_empty() {
                payload.insert("content".to_string(), json!(content.trim()));
            }
            if let Some(mid) = msg_id.filter(|s| !s.is_empty()) {
                payload.insert("msg_id".to_string(), json!(mid));
                payload.insert("msg_seq".to_string(), json!(self.next_msg_seq(mid)));
            } else if let Some(eid) = event_id.filter(|s| !s.is_empty()) {
                payload.insert("event_id".to_string(), json!(eid));
            } else if target.target_type == TargetType::C2c
                && self.settings.use_wakeup_on_active_c2c
            {
                payload.insert("is_wakeup".to_string(), json!(true));
            }

            match self
                .request(Method::POST, &path, Some(&Value::Object(payload)), 15.0)
                .await
            {
                Ok(v) => return Ok(v),
                Err(_err) if attempt == 0 && used_cache => {
                    self.pop_cached_media(target, cache_key);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(QQApiError::new("图片发送失败", 500, None))
    }

    async fn load_and_upload_image<F, Fut>(
        &self,
        target: &PushTarget,
        loaded_bytes: &mut Option<Vec<u8>>,
        loader: &Option<F>,
        cache_key: &str,
    ) -> Result<String, QQApiError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, String>>,
    {
        if loaded_bytes.is_none() {
            if let Some(ref f) = loader {
                let b = f().await.map_err(|e| QQApiError::new(e, 500, None))?;
                *loaded_bytes = Some(b);
            } else {
                return Err(QQApiError::new("缺少待发送图片内容", 400, None));
            }
        }
        let raw = loaded_bytes.as_deref().unwrap_or(&[]);
        if raw.is_empty() {
            return Err(QQApiError::new("待发送图片内容为空", 400, None));
        }
        let fi = self.upload_image(target, raw, cache_key, true).await?;
        // Once uploaded, drop raw bytes before POST /messages
        *loaded_bytes = None;
        Ok(fi)
    }

    /// Unified text sender with QQ `40054005` URL-rejection fallback: raw -> defanged -> stripped.
    pub async fn send_text_with_url_fallback(
        &self,
        target: &PushTarget,
        content: &str,
        msg_id: Option<&str>,
        event_id: Option<&str>,
        dry_run_override: Option<bool>,
    ) -> Result<Value, QQApiError> {
        match self
            .send_text(target, content, msg_id, event_id, dry_run_override)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) if self.settings.fallback_without_url && err.looks_like_url_rejection() => {
                let defanged = defang_urls_for_qq(content);
                if defanged != content {
                    match self
                        .send_text(target, &defanged, msg_id, event_id, dry_run_override)
                        .await
                    {
                        Ok(v) => return Ok(v),
                        Err(err2) if err2.looks_like_url_rejection() => {}
                        Err(err2) => return Err(err2),
                    }
                }
                let safe = strip_all_domains_for_qq(content);
                if safe == content {
                    return Err(err);
                }
                self.send_text(target, &safe, msg_id, event_id, dry_run_override)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Upload voice media (`file_type: 3`, SILK format expected by live QQ API v2) and send as `msg_type: 7`.
    pub async fn send_voice(
        &self,
        target: &PushTarget,
        voice_bytes: &[u8],
        msg_id: Option<&str>,
        dry_run_override: Option<bool>,
    ) -> Result<Value, QQApiError> {
        if voice_bytes.is_empty() {
            return Err(QQApiError::new("待发送语音内容为空", 400, None));
        }
        if self.is_dry_run(dry_run_override) {
            info!(
                "[DRY-RUN] QQ send_voice -> {}:{} ({} bytes)",
                target.target_type,
                target.target_id,
                voice_bytes.len()
            );
            return Ok(json!({"dry_run": true, "target": target.session_key()}));
        }
        let (upload_path, send_path) = match target.target_type {
            TargetType::C2c => (
                format!("/v2/users/{}/files", target.target_id),
                format!("/v2/users/{}/messages", target.target_id),
            ),
            TargetType::Group => (
                format!("/v2/groups/{}/files", target.target_id),
                format!("/v2/groups/{}/messages", target.target_id),
            ),
            TargetType::Channel => {
                return Err(QQApiError::new(
                    "QQ 频道暂不支持富媒体语音接口发送",
                    400,
                    None,
                ));
            }
        };

        self.limiter.acquire(target.key()).await;

        let b64_len = voice_bytes.len().div_ceil(3) * 4;
        let mut json_buf = String::with_capacity(64 + b64_len);
        json_buf.push_str("{\"file_type\":3,\"file_data\":\"");
        BASE64.encode_string(voice_bytes, &mut json_buf);
        json_buf.push_str("\",\"srv_send_msg\":false}");
        let raw_json = axum::body::Bytes::from(json_buf.into_bytes());
        let data = self
            .request_raw_json(Method::POST, &upload_path, Some(raw_json), 30.0)
            .await?;
        let file_info = data
            .get("file_info")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| QQApiError::new("QQ 上传语音未返回 file_info", 502, None))?
            .to_string();

        let mut payload = Map::new();
        payload.insert("msg_type".to_string(), json!(7));
        payload.insert("media".to_string(), json!({ "file_info": file_info }));
        if let Some(mid) = msg_id.filter(|s| !s.is_empty()) {
            payload.insert("msg_id".to_string(), json!(mid));
            payload.insert("msg_seq".to_string(), json!(self.next_msg_seq(mid)));
        }
        self.request(Method::POST, &send_path, Some(&Value::Object(payload)), 15.0)
            .await
    }

    pub async fn send_event(
        &self,
        target: &PushTarget,
        event: &ResetEvent,
        dry_run_override: Option<bool>,
    ) -> Result<Value, QQApiError> {
        let msg = format_event_message(event, &self.tz_name, &self.settings.url_mode);
        match self
            .send_text(target, &msg, None, None, dry_run_override)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) if self.settings.fallback_without_url && err.looks_like_url_rejection() => {
                if self.settings.url_mode == "raw" {
                    let defanged = defang_urls_for_qq(&msg);
                    if defanged != msg {
                        warn!(
                            "QQ rejected raw URL in reset push ({err}); retrying with defanged link"
                        );
                        match self
                            .send_text(target, &defanged, None, None, dry_run_override)
                            .await
                        {
                            Ok(v) => return Ok(v),
                            Err(err2) if err2.looks_like_url_rejection() => {
                                warn!("QQ also rejected defanged link ({err2}); falling back to omit mode");
                            }
                            Err(err2) => return Err(err2),
                        }
                    }
                    let safe_base = format_event_message(event, &self.tz_name, "omit");
                    let ultra_safe = strip_all_domains_for_qq(&safe_base);
                    self.send_text(target, &ultra_safe, None, None, dry_run_override)
                        .await
                } else {
                    let ultra_safe = strip_all_domains_for_qq(&msg);
                    self.send_text(target, &ultra_safe, None, None, dry_run_override)
                        .await
                }
            }
            Err(err) => Err(err),
        }
    }
}
