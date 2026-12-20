use std::time::{Duration, Instant};

use reqwest::Client;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct QQAuthError(pub String);

struct CachedToken {
    token: String,
    expires_at: Instant,
}

pub struct TokenManager {
    app_id: String,
    client_secret: String,
    token_url: String,
    refresh_margin_secs: u64,
    client: Client,
    state: Mutex<Option<CachedToken>>,
}

impl TokenManager {
    pub fn new(app_id: String, client_secret: String, token_url: String, client: Client) -> Self {
        Self {
            app_id,
            client_secret,
            token_url,
            refresh_margin_secs: 90,
            client,
            state: Mutex::new(None),
        }
    }

    pub async fn invalidate(&self) {
        let mut guard = self.state.lock().await;
        *guard = None;
    }

    pub async fn get_token(&self, force_refresh: bool) -> Result<String, QQAuthError> {
        if self.app_id.trim().is_empty() || self.client_secret.trim().is_empty() {
            return Err(QQAuthError("QQ app_id / client_secret 未配置".to_string()));
        }
        let mut guard = self.state.lock().await;
        let now = Instant::now();
        if !force_refresh {
            if let Some(cached) = guard.as_ref() {
                if now < cached.expires_at {
                    return Ok(cached.token.clone());
                }
            }
        }

        let resp = self
            .client
            .post(&self.token_url)
            .json(&json!({
                "appId": self.app_id,
                "clientSecret": self.client_secret,
            }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| QQAuthError(format!("获取 QQ Token 失败：{e}")))?;

        let status = resp.status().as_u16();
        let raw_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
            .await
            .map_err(|e| QQAuthError(format!("读取 QQ Token 响应失败：{e}")))?;
        if status >= 400 {
            return Err(QQAuthError(format!(
                "获取 QQ Token HTTP {status}: {}",
                crate::models::truncate_chars(&raw_text, 200)
            )));
        }

        let data: Value = serde_json::from_str(&raw_text)
            .map_err(|_| QQAuthError("QQ Token 响应不是合法 JSON".to_string()))?;
        if let Some(code) = data.get("code").and_then(|v| v.as_i64()) {
            if code != 0 {
                let msg = data.get("message").and_then(|v| v.as_str()).unwrap_or("");
                return Err(QQAuthError(format!("QQ Token 业务错误 code={code}: {msg}")));
            }
        }

        let token = data
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| QQAuthError("QQ Token 响应缺少 access_token".to_string()))?
            .to_string();

        let expires_in = data
            .get("expires_in")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(7200);
        let ttl = expires_in.saturating_sub(self.refresh_margin_secs).max(30);

        *guard = Some(CachedToken {
            token: token.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(token)
    }
}
