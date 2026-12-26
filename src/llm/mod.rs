pub mod chat;
pub mod image;
pub mod memory;
pub mod protocols;
pub mod quirks;
pub mod quota;
pub mod tools;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use thiserror::Error;
use tracing::info;
use url::Url;

use crate::llm::image::{run_generate_image, GeneratedImage};
use crate::llm::protocols::{
    anthropic_endpoint, build_openai_body, build_openai_responses_body, extract_anthropic_text,
    extract_error_message, extract_gemini_text, extract_openai_responses_text, extract_openai_text,
    gemini_root, merge_extra_headers, normalize_turn_messages, openai_endpoint, opt_i64,
    ANTHROPIC_IMAGE_MIMES,
};
use crate::llm::quirks::{
    adapt_openai_quirks, adapt_responses_quirks, anthropic_thinking_budget, default_openai_quirks,
    gemini_thinking_config, looks_like_vision_unsupported, pick_openai_reasoning_effort,
    OpenAiQuirks,
};
use crate::llm::quota::fetch_provider_quota;
use crate::media::{ImageInput, MAX_IMAGES_PER_MESSAGE};
use crate::models::LLMProvider;

pub const SUPPORTED_PROTOCOLS: &[&str] = &["openai", "openai_responses", "anthropic", "gemini"];

/// Percent-encoding set matching Python `urllib.parse.quote(model, safe='.-_:@')`.
pub(crate) const GEMINI_MODEL_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b':')
    .remove(b'@');

#[derive(Debug, Error)]
#[error("{message}")]
pub struct LLMError {
    pub message: String,
}

impl LLMError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// True for transient transport, rate-limit, server, or quota exhaustion errors where
    /// automatically failing over to a backup provider can recover the turn.
    pub fn is_failover_eligible(&self) -> bool {
        let low = self.message.to_ascii_lowercase();
        if low.contains("不支持图片识别") || low.contains("base url") || low.contains("未指定模型") {
            return false;
        }
        for code in [
            "http 429", "http 500", "http 502", "http 503", "http 504", "http 408", "http 402",
            "http 520", "http 522", "http 524", "http 529",
        ] {
            if low.contains(code) {
                return true;
            }
        }
        if low.contains("http 403")
            && (low.contains("quota")
                || low.contains("exhausted")
                || low.contains("balance")
                || low.contains("credit")
                || low.contains("limit")
                || self.message.contains("额度")
                || self.message.contains("余额")
                || self.message.contains("已用尽"))
        {
            return true;
        }
        [
            "请求超时",
            "网络请求失败",
            "timeout",
            "rate limit",
            "too many requests",
            "insufficient_quota",
            "quota exceeded",
            "overloaded",
            "service unavailable",
            "bad gateway",
            "gateway timeout",
            "connection reset",
            "connection refused",
        ]
        .iter()
        .any(|pat| low.contains(pat))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurnMessage {
    pub role: String,
    pub content: String,
}

impl ChatTurnMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatReply {
    pub text: String,
    pub provider_name: String,
    pub model: String,
    pub latency_ms: i64,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub thinking_effort: String,
    pub meme_id: Option<i64>,
    pub meme_bytes: Option<Vec<u8>>,
    pub meme_mime: String,
    pub meme_sha256: String,
    pub meme_tags: String,
    pub bubbles: Vec<String>,
}

pub fn validate_base_url(base_url: &str) -> Result<String, LLMError> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return Err(LLMError::new("Base URL 不能为空"));
    }
    let parsed = Url::parse(raw)
        .map_err(|_| LLMError::new("Base URL 必须以 http:// 或 https:// 开头并包含有效域名/IP"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(LLMError::new(
            "Base URL 必须以 http:// 或 https:// 开头并包含有效域名/IP",
        ));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

pub fn validate_protocol(protocol: &str) -> Result<String, LLMError> {
    let mut p = protocol.trim().to_ascii_lowercase();
    if p == "responses" || p == "openai-responses" {
        p = "openai_responses".to_string();
    }
    if !SUPPORTED_PROTOCOLS.contains(&p.as_str()) {
        return Err(LLMError::new(format!(
            "不支持的协议类型: '{protocol}'（支持: {}）",
            SUPPORTED_PROTOCOLS.join(", ")
        )));
    }
    Ok(p)
}

pub fn provider_presets() -> Vec<Value> {
    vec![
        json!({
            "id": "openai",
            "name": "OpenAI",
            "protocol": "openai",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-4.1-mini",
            "models": ["gpt-4.1-mini", "gpt-4.1", "gpt-4o-mini", "o4-mini"],
            "hint": "官方 API 或任意兼容 OpenAI Chat Completions 格式的中转站"
        }),
        json!({
            "id": "openai_responses",
            "name": "OpenAI (Responses)",
            "protocol": "openai_responses",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-5.4",
            "models": ["gpt-5.4", "chat-latest", "gpt-4.1", "o4-mini"],
            "hint": "OpenAI 新一代 Responses 协议（/v1/responses），原生支持多模态与推理强度"
        }),
        json!({
            "id": "deepseek",
            "name": "DeepSeek",
            "protocol": "openai",
            "base_url": "https://api.deepseek.com/v1",
            "model": "deepseek-chat",
            "models": ["deepseek-chat", "deepseek-reasoner"],
            "hint": "性价比高，中文对话流畅"
        }),
        json!({
            "id": "gemini",
            "name": "Google Gemini",
            "protocol": "gemini",
            "base_url": "https://generativelanguage.googleapis.com",
            "model": "gemini-2.5-flash",
            "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-3-flash-preview"],
            "hint": "原生 Gemini REST 协议（使用 x-goog-api-key 请求头）"
        }),
        json!({
            "id": "anthropic",
            "name": "Anthropic Claude",
            "protocol": "anthropic",
            "base_url": "https://api.anthropic.com",
            "model": "claude-sonnet-4-5",
            "models": ["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"],
            "hint": "原生 Claude Messages API（支持兼容中转站）"
        }),
        json!({
            "id": "openrouter",
            "name": "OpenRouter",
            "protocol": "openai",
            "base_url": "https://openrouter.ai/api/v1",
            "model": "google/gemini-2.5-flash",
            "models": ["google/gemini-2.5-flash", "openai/gpt-4.1-mini", "anthropic/claude-sonnet-4.5"],
            "hint": "聚合多厂商模型，支持一键拉取全部模型"
        }),
        json!({
            "id": "siliconflow",
            "name": "硅基流动 SiliconFlow",
            "protocol": "openai",
            "base_url": "https://api.siliconflow.cn/v1",
            "model": "deepseek-ai/DeepSeek-V3",
            "models": ["deepseek-ai/DeepSeek-V3", "Qwen/Qwen2.5-72B-Instruct"],
            "hint": "国内直连速度快，托管 DeepSeek / Qwen 等开源模型"
        }),
        json!({
            "id": "zhipu",
            "name": "智谱 GLM",
            "protocol": "openai",
            "base_url": "https://open.bigmodel.cn/api/paas/v4",
            "model": "glm-4-flash",
            "models": ["glm-4-flash", "glm-4-plus", "glm-4.5"],
            "hint": "智谱开放平台 OpenAI 兼容接口"
        }),
        json!({
            "id": "moonshot",
            "name": "Moonshot Kimi",
            "protocol": "openai",
            "base_url": "https://api.moonshot.cn/v1",
            "model": "moonshot-v1-8k",
            "models": ["moonshot-v1-8k", "moonshot-v1-32k", "kimi-k2-0711-preview"],
            "hint": "月之暗面 Kimi API"
        }),
        json!({
            "id": "dashscope",
            "name": "通义千问 Qwen",
            "protocol": "openai",
            "base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "model": "qwen-plus",
            "models": ["qwen-plus", "qwen-turbo", "qwen-max"],
            "hint": "阿里云百炼 OpenAI 兼容模式"
        }),
        json!({
            "id": "custom_openai",
            "name": "自定义中转 (OneAPI / NewAPI)",
            "protocol": "openai",
            "base_url": "https://your-relay.example.com/v1",
            "model": "gpt-4.1-mini",
            "models": [],
            "hint": "填入你的中转站 Base URL 和 Key，点击“拉取模型”自动获取"
        }),
        json!({
            "id": "ollama",
            "name": "Ollama 本地模型",
            "protocol": "openai",
            "base_url": "http://127.0.0.1:11434/v1",
            "model": "qwen2.5:7b",
            "models": ["qwen2.5:7b", "llama3.1:8b"],
            "hint": "本地部署无需 API Key"
        }),
    ]
}

type QuirkKey = (String, String, String);
type NoThinkKey = (String, String, String, String);
type NoToolsKey = (String, String, String);

pub struct LLMClient {
    proxy: String,
    direct: Client,
    proxied: StdMutex<Option<Client>>,
    no_redir: StdMutex<Option<Client>>,
    proxied_no_redir: StdMutex<Option<Client>>,
    skip_ssrf_for_test: bool,
    openai_quirks: StdMutex<HashMap<QuirkKey, OpenAiQuirks>>,
    no_thinking_models: StdMutex<HashSet<NoThinkKey>>,
    no_tools_models: StdMutex<HashSet<NoToolsKey>>,
}

impl LLMClient {
    pub fn new(proxy: &str) -> Self {
        let direct = Self::build_client(None, true);
        Self {
            proxy: proxy.trim().to_string(),
            direct,
            proxied: StdMutex::new(None),
            no_redir: StdMutex::new(None),
            proxied_no_redir: StdMutex::new(None),
            skip_ssrf_for_test: false,
            openai_quirks: StdMutex::new(HashMap::new()),
            no_thinking_models: StdMutex::new(HashSet::new()),
            no_tools_models: StdMutex::new(HashSet::new()),
        }
    }

    pub fn with_clients(
        proxy: &str,
        direct: Client,
        no_redir: Client,
        proxied: Option<Client>,
        proxied_no_redir: Option<Client>,
    ) -> Self {
        Self {
            proxy: proxy.trim().to_string(),
            direct,
            proxied: StdMutex::new(proxied),
            no_redir: StdMutex::new(Some(no_redir)),
            proxied_no_redir: StdMutex::new(proxied_no_redir),
            skip_ssrf_for_test: false,
            openai_quirks: StdMutex::new(HashMap::new()),
            no_thinking_models: StdMutex::new(HashSet::new()),
            no_tools_models: StdMutex::new(HashSet::new()),
        }
    }

    pub fn for_tests(direct: Client, no_redir: Client) -> Self {
        Self {
            proxy: String::new(),
            direct,
            proxied: StdMutex::new(None),
            no_redir: StdMutex::new(Some(no_redir)),
            proxied_no_redir: StdMutex::new(None),
            skip_ssrf_for_test: true,
            openai_quirks: StdMutex::new(HashMap::new()),
            no_thinking_models: StdMutex::new(HashSet::new()),
            no_tools_models: StdMutex::new(HashSet::new()),
        }
    }

    pub(crate) fn client_for(&self, use_proxy: bool) -> Client {
        self.get_client(use_proxy)
    }

    pub(crate) fn get_openai_quirks(&self, key: &QuirkKey, model: &str) -> OpenAiQuirks {
        self.openai_quirks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or_else(|| default_openai_quirks(model))
    }

    pub(crate) fn save_openai_quirks(&self, key: QuirkKey, quirks: OpenAiQuirks) {
        let mut map = self
            .openai_quirks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() > 256 {
            map.clear();
        }
        map.insert(key, quirks);
    }

    pub(crate) fn is_tools_unsupported(&self, key: &NoToolsKey) -> bool {
        self.no_tools_models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    pub(crate) fn mark_tools_unsupported(&self, key: NoToolsKey) {
        let mut set = self
            .no_tools_models
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() > 256 {
            set.clear();
        }
        set.insert(key);
    }

    fn build_client(proxy: Option<&str>, follow_redirects: bool) -> Client {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(3)
            .pool_idle_timeout(Duration::from_secs(15));
        if !follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        if let Some(p_url) = proxy.filter(|s| !s.is_empty()) {
            if let Ok(p) = reqwest::Proxy::all(p_url) {
                builder = builder.proxy(p);
            }
        } else {
            builder = builder.no_proxy();
        }
        builder.build().expect("build LLM reqwest client")
    }

    fn get_client(&self, use_proxy: bool) -> Client {
        if use_proxy && !self.proxy.is_empty() {
            let mut guard = self.proxied.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(Self::build_client(Some(&self.proxy), true));
            }
            if let Some(c) = guard.as_ref() {
                return c.clone();
            }
        }
        self.direct.clone()
    }

    fn get_no_redir_client(&self, use_proxy: bool) -> Client {
        if use_proxy && !self.proxy.is_empty() {
            let mut guard = self
                .proxied_no_redir
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(Self::build_client(Some(&self.proxy), false));
            }
            if let Some(c) = guard.as_ref() {
                return c.clone();
            }
        }
        let mut guard = self.no_redir.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(Self::build_client(None, false));
        }
        guard.as_ref().expect("direct no_redir client").clone()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn chat(
        &self,
        provider: &LLMProvider,
        messages: &[ChatTurnMessage],
        images: &[ImageInput],
        system_prompt: &str,
        temperature: f64,
        max_tokens: i64,
        timeout_seconds: f64,
    ) -> Result<ChatReply, LLMError> {
        let protocol = validate_protocol(&provider.protocol)?;
        let model = provider.model.trim();
        if model.is_empty() {
            return Err(LLMError::new("未指定模型名称"));
        }

        let img_slice = &images[..images.len().min(MAX_IMAGES_PER_MESSAGE)];
        let desired_effort = provider.effective_thinking(Some(model));
        let mut applied_effort = desired_effort.clone();
        let client = self.get_client(provider.use_proxy);
        let timeout = Duration::from_secs_f64(timeout_seconds.max(3.0));
        let started = Instant::now();

        let (text, p_tok, c_tok, r_tok, t_tok, actual_model) = match protocol.as_str() {
            "openai" => {
                let url = openai_endpoint(&provider.base_url, "/chat/completions")?;
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);

                let eff_bucket = if desired_effort == "off" { "off" } else { "on" }.to_string();
                let cache_key: QuirkKey = (url.clone(), model.to_ascii_lowercase(), eff_bucket);
                let mut quirks = {
                    let map = self.openai_quirks.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&cache_key)
                        .cloned()
                        .unwrap_or_else(|| default_openai_quirks(model))
                };
                let mut tried_token_params: HashSet<Option<String>> = HashSet::new();
                let mut resp_ok_body: Option<String> = None;

                for _ in 0..6 {
                    tried_token_params.insert(quirks.token_param.clone());
                    let sent_effort = pick_openai_reasoning_effort(&desired_effort, model, &quirks);
                    let payload = {
                        let body = build_openai_body(
                            model,
                            messages,
                            system_prompt,
                            temperature,
                            max_tokens,
                            &quirks,
                            img_slice,
                            sent_effort.as_deref(),
                        );
                        serde_json::to_vec(&body)
                            .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?
                    };
                    let resp = client
                        .post(&url)
                        .headers(headers.clone())
                        .body(payload)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                    let status = resp.status().as_u16();
                    let resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                        .await
                        .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                    if status < 400 {
                        {
                            let mut map =
                                self.openai_quirks.lock().unwrap_or_else(|e| e.into_inner());
                            if map.len() > 500 {
                                map.clear();
                            }
                            map.insert(cache_key.clone(), quirks.clone());
                        }
                        applied_effort = match sent_effort.as_deref() {
                            None | Some("none") => "off".to_string(),
                            Some(e) => e.to_string(),
                        };
                        resp_ok_body = Some(resp_text);
                        break;
                    }
                    let err_msg = extract_error_message(status, &resp_text);
                    if !img_slice.is_empty()
                        && matches!(status, 400 | 422)
                        && looks_like_vision_unsupported(&err_msg)
                    {
                        return Err(LLMError::new(format!(
                            "当前模型（{model}）不支持图片识别，请在 Web 控制台或用 /model 切换到支持视觉的模型（如 gpt-4.1-mini / gpt-5 / gemini-2.5-flash / claude-sonnet-4-5）。原始报错：{err_msg}"
                        )));
                    }
                    if matches!(status, 400 | 422) {
                        let prev_tp = quirks.token_param.clone();
                        if adapt_openai_quirks(&err_msg, &mut quirks, sent_effort.as_deref()) {
                            if quirks.token_param != prev_tp
                                && tried_token_params.contains(&quirks.token_param)
                            {
                                quirks.token_param = None;
                            }
                            info!(
                                "Retrying OpenAI-compatible request for {model} with adapted quirks"
                            );
                            continue;
                        }
                    }
                    return Err(LLMError::new(err_msg));
                }

                let ok_text = resp_ok_body.ok_or_else(|| LLMError::new("重试次数耗尽"))?;
                let data: Value = serde_json::from_str(&ok_text)
                    .map_err(|e| LLMError::new(format!("响应 JSON 解析失败：{e}")))?;
                let text = extract_openai_text(&data)?;
                let usage = data.get("usage").and_then(|v| v.as_object());
                let p_tok = usage.and_then(|u| opt_i64(u.get("prompt_tokens")));
                let c_tok = usage.and_then(|u| opt_i64(u.get("completion_tokens")));
                let c_details = usage
                    .and_then(|u| {
                        u.get("completion_tokens_details")
                            .or_else(|| u.get("output_tokens_details"))
                    })
                    .and_then(|v| v.as_object());
                let r_tok = c_details.and_then(|d| opt_i64(d.get("reasoning_tokens")));
                let t_tok = usage.and_then(|u| opt_i64(u.get("total_tokens")));
                let actual_model = data
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model)
                    .to_string();
                (text, p_tok, c_tok, r_tok, t_tok, actual_model)
            }
            "openai_responses" => {
                let url = openai_endpoint(&provider.base_url, "/responses")?;
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);

                let eff_bucket = if desired_effort == "off" { "off" } else { "on" }.to_string();
                let cache_key: QuirkKey = (url.clone(), model.to_ascii_lowercase(), eff_bucket);
                let mut quirks = {
                    let map = self.openai_quirks.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&cache_key)
                        .cloned()
                        .unwrap_or_else(|| default_openai_quirks(model))
                };
                let mut resp_ok_body: Option<String> = None;

                for _ in 0..6 {
                    let sent_effort = pick_openai_reasoning_effort(&desired_effort, model, &quirks);
                    let payload = {
                        let body = build_openai_responses_body(
                            model,
                            messages,
                            system_prompt,
                            temperature,
                            max_tokens,
                            &quirks,
                            img_slice,
                            sent_effort.as_deref(),
                        );
                        serde_json::to_vec(&body)
                            .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?
                    };
                    let resp = client
                        .post(&url)
                        .headers(headers.clone())
                        .body(payload)
                        .timeout(timeout)
                        .send()
                        .await
                        .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                    let status = resp.status().as_u16();
                    let resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                        .await
                        .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                    if status < 400 {
                        {
                            let mut map =
                                self.openai_quirks.lock().unwrap_or_else(|e| e.into_inner());
                            if map.len() > 500 {
                                map.clear();
                            }
                            map.insert(cache_key.clone(), quirks.clone());
                        }
                        applied_effort = match sent_effort.as_deref() {
                            None | Some("none") => "off".to_string(),
                            Some(e) => e.to_string(),
                        };
                        resp_ok_body = Some(resp_text);
                        break;
                    }
                    let err_msg = extract_error_message(status, &resp_text);
                    if !img_slice.is_empty()
                        && matches!(status, 400 | 422)
                        && looks_like_vision_unsupported(&err_msg)
                    {
                        return Err(LLMError::new(format!(
                            "当前模型（{model}）不支持图片识别，请在 Web 控制台或用 /model 切换到支持视觉的模型（如 gpt-5.4 / gpt-4.1-mini / gemini-2.5-flash / claude-sonnet-4-5）。原始报错：{err_msg}"
                        )));
                    }
                    if matches!(status, 400 | 422)
                        && adapt_responses_quirks(&err_msg, &mut quirks, sent_effort.as_deref())
                    {
                        info!("Retrying OpenAI Responses request for {model} with adapted quirks");
                        continue;
                    }
                    return Err(LLMError::new(err_msg));
                }

                let ok_text = resp_ok_body.ok_or_else(|| LLMError::new("重试次数耗尽"))?;
                let data: Value = serde_json::from_str(&ok_text)
                    .map_err(|e| LLMError::new(format!("响应 JSON 解析失败：{e}")))?;
                let text = extract_openai_responses_text(&data)?;
                let usage = data.get("usage").and_then(|v| v.as_object());
                let p_tok = usage.and_then(|u| {
                    opt_i64(u.get("input_tokens")).or_else(|| opt_i64(u.get("prompt_tokens")))
                });
                let c_tok = usage.and_then(|u| {
                    opt_i64(u.get("output_tokens")).or_else(|| opt_i64(u.get("completion_tokens")))
                });
                let c_details = usage
                    .and_then(|u| {
                        u.get("output_tokens_details")
                            .or_else(|| u.get("completion_tokens_details"))
                    })
                    .and_then(|v| v.as_object());
                let r_tok = c_details.and_then(|d| opt_i64(d.get("reasoning_tokens")));
                let t_tok = usage.and_then(|u| opt_i64(u.get("total_tokens")));
                let actual_model = data
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model)
                    .to_string();
                (text, p_tok, c_tok, r_tok, t_tok, actual_model)
            }
            "anthropic" => {
                let url = anthropic_endpoint(&provider.base_url, "/messages")?;
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&provider.api_key) {
                        headers.insert("x-api-key", hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);

                let mut ant_msgs: Vec<Map<String, Value>> = normalize_turn_messages(messages)
                    .into_iter()
                    .map(|m| {
                        let mut obj = Map::new();
                        let role = if m.role == "assistant" {
                            "assistant"
                        } else {
                            "user"
                        };
                        obj.insert("role".to_string(), Value::String(role.to_string()));
                        obj.insert("content".to_string(), Value::String(m.content));
                        obj
                    })
                    .collect();

                if !img_slice.is_empty() {
                    for img in img_slice {
                        if !ANTHROPIC_IMAGE_MIMES.contains(&img.mime_type.as_str()) {
                            return Err(LLMError::new(format!(
                                "Anthropic 暂不支持 {} 格式图片（支持 JPEG / PNG / GIF / WEBP）",
                                img.mime_type
                            )));
                        }
                    }
                    for msg in ant_msgs.iter_mut().rev() {
                        if msg.get("role").and_then(|v| v.as_str()) == Some("user") {
                            let mut blocks: Vec<Value> = img_slice
                                .iter()
                                .map(|img| {
                                    json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": img.mime_type,
                                            "data": img.data_b64,
                                        }
                                    })
                                })
                                .collect();
                            let txt_val = msg
                                .get("content")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !txt_val.is_empty() {
                                blocks.push(json!({ "type": "text", "text": txt_val }));
                            }
                            msg.insert("content".to_string(), Value::Array(blocks));
                            break;
                        }
                    }
                }

                let mut body = Map::new();
                body.insert("model".to_string(), Value::String(model.to_string()));
                body.insert("max_tokens".to_string(), json!(max_tokens));
                body.insert(
                    "messages".to_string(),
                    Value::Array(ant_msgs.into_iter().map(Value::Object).collect()),
                );

                let ant_tkey: NoThinkKey = (
                    "anthropic".to_string(),
                    url.clone(),
                    model.to_ascii_lowercase(),
                    desired_effort.clone(),
                );
                let skip_thinking = {
                    let set = self
                        .no_thinking_models
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    set.contains(&ant_tkey)
                };
                if let Some(budget) =
                    anthropic_thinking_budget(&desired_effort).filter(|_| !skip_thinking)
                {
                    body.insert(
                        "thinking".to_string(),
                        json!({ "type": "enabled", "budget_tokens": budget }),
                    );
                    body.insert(
                        "max_tokens".to_string(),
                        json!(16384_i64.min(max_tokens.max(budget + 512))),
                    );
                } else {
                    body.insert("temperature".to_string(), json!(temperature));
                    applied_effort = "off".to_string();
                }
                if !system_prompt.trim().is_empty() {
                    body.insert(
                        "system".to_string(),
                        Value::String(system_prompt.trim().to_string()),
                    );
                }

                let has_thinking = body.contains_key("thinking");
                let payload = serde_json::to_vec(&body)
                    .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?;
                let mut body_for_retry = if has_thinking { Some(body) } else { None };
                let mut resp = client
                    .post(&url)
                    .headers(headers.clone())
                    .body(payload)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                let mut status = resp.status().as_u16();
                let mut resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;

                if matches!(status, 400 | 422) {
                    if let Some(mut body) = body_for_retry.take() {
                        let err_low = extract_error_message(status, &resp_text).to_lowercase();
                        if err_low.contains("thinking")
                            && [
                                "unsupported",
                                "not support",
                                "does not support",
                                "invalid",
                                "unknown",
                                "unrecognized",
                            ]
                            .iter()
                            .any(|k| err_low.contains(k))
                        {
                            info!(
                                "Retrying Anthropic request for {model} without thinking parameter"
                            );
                            body.remove("thinking");
                            body.insert("max_tokens".to_string(), json!(max_tokens));
                            body.insert("temperature".to_string(), json!(temperature));
                            applied_effort = "off".to_string();
                            let retry_payload = serde_json::to_vec(&body)
                                .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?;
                            drop(body);
                            resp = client
                                .post(&url)
                                .headers(headers)
                                .body(retry_payload)
                                .timeout(timeout)
                                .send()
                                .await
                                .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                            status = resp.status().as_u16();
                            resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                                .await
                                .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                            if status < 400 {
                                let mut set = self
                                    .no_thinking_models
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if set.len() > 256 {
                                    set.clear();
                                }
                                set.insert(ant_tkey);
                            }
                        }
                    }
                }

                if status >= 400 {
                    let err_msg = extract_error_message(status, &resp_text);
                    if !img_slice.is_empty()
                        && matches!(status, 400 | 422)
                        && looks_like_vision_unsupported(&err_msg)
                    {
                        return Err(LLMError::new(format!(
                            "当前模型（{model}）不支持图片识别。原始报错：{err_msg}"
                        )));
                    }
                    return Err(LLMError::new(err_msg));
                }
                let data: Value = serde_json::from_str(&resp_text)
                    .map_err(|e| LLMError::new(format!("响应 JSON 解析失败：{e}")))?;
                let text = extract_anthropic_text(&data)?;
                let usage = data.get("usage").and_then(|v| v.as_object());
                let p_tok = usage.and_then(|u| opt_i64(u.get("input_tokens")));
                let c_tok = usage.and_then(|u| opt_i64(u.get("output_tokens")));
                let actual_model = data
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model)
                    .to_string();
                (text, p_tok, c_tok, None, None, actual_model)
            }
            _ => {
                // gemini
                let root = gemini_root(&provider.base_url)?;
                let model_clean = model.strip_prefix("models/").unwrap_or(model);
                let encoded_model = utf8_percent_encode(model_clean, GEMINI_MODEL_SAFE).to_string();
                let url = format!("{root}/v1beta/models/{encoded_model}:generateContent");
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&provider.api_key) {
                        headers.insert("x-goog-api-key", hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);

                let mut contents: Vec<Map<String, Value>> = normalize_turn_messages(messages)
                    .into_iter()
                    .map(|m| {
                        let mut obj = Map::new();
                        let role = if m.role == "assistant" {
                            "model"
                        } else {
                            "user"
                        };
                        obj.insert("role".to_string(), Value::String(role.to_string()));
                        obj.insert("parts".to_string(), json!([{ "text": m.content }]));
                        obj
                    })
                    .collect();

                if !img_slice.is_empty() {
                    for msg in contents.iter_mut().rev() {
                        if msg.get("role").and_then(|v| v.as_str()) == Some("user") {
                            let mut parts: Vec<Value> = img_slice
                                .iter()
                                .map(|img| {
                                    json!({
                                        "inlineData": {
                                            "mimeType": img.mime_type,
                                            "data": img.data_b64,
                                        }
                                    })
                                })
                                .collect();
                            if let Some(existing) = msg.get("parts").and_then(|v| v.as_array()) {
                                parts.extend(existing.iter().cloned());
                            }
                            msg.insert("parts".to_string(), Value::Array(parts));
                            break;
                        }
                    }
                }

                let mut gen_cfg = Map::new();
                gen_cfg.insert("temperature".to_string(), json!(temperature));
                gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tokens));

                let gem_tkey: NoThinkKey = (
                    "gemini".to_string(),
                    url.clone(),
                    model_clean.to_ascii_lowercase(),
                    desired_effort.clone(),
                );
                let skip_thinking = {
                    let set = self
                        .no_thinking_models
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    set.contains(&gem_tkey)
                };
                if let Some(t_cfg) =
                    gemini_thinking_config(model_clean, &desired_effort).filter(|_| !skip_thinking)
                {
                    if let Some(budget) = t_cfg.get("thinkingBudget").and_then(|v| v.as_i64()) {
                        if budget > 0 {
                            gen_cfg.insert(
                                "maxOutputTokens".to_string(),
                                json!(16384_i64.min(max_tokens.max(budget + 512))),
                            );
                        }
                    } else if let Some(lvl) = t_cfg.get("thinkingLevel").and_then(|v| v.as_str()) {
                        if lvl != "minimal" {
                            gen_cfg.insert(
                                "maxOutputTokens".to_string(),
                                json!(16384_i64.min(max_tokens.max(2048))),
                            );
                        }
                    }
                    gen_cfg.insert("thinkingConfig".to_string(), t_cfg);
                } else {
                    applied_effort = "off".to_string();
                }

                let mut body = Map::new();
                body.insert(
                    "contents".to_string(),
                    Value::Array(contents.into_iter().map(Value::Object).collect()),
                );
                body.insert(
                    "generationConfig".to_string(),
                    Value::Object(gen_cfg.clone()),
                );
                if !system_prompt.trim().is_empty() {
                    body.insert(
                        "systemInstruction".to_string(),
                        json!({ "parts": [{ "text": system_prompt.trim() }] }),
                    );
                }

                let has_thinking = gen_cfg.contains_key("thinkingConfig");
                let payload = serde_json::to_vec(&body)
                    .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?;
                let mut body_for_retry = if has_thinking { Some(body) } else { None };
                let mut resp = client
                    .post(&url)
                    .headers(headers.clone())
                    .body(payload)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                let mut status = resp.status().as_u16();
                let mut resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;

                if matches!(status, 400 | 422) {
                    if let Some(mut body) = body_for_retry.take() {
                        let err_low = extract_error_message(status, &resp_text).to_lowercase();
                        if err_low.contains("thinking") {
                            info!(
                                "Retrying Gemini request for {model_clean} without thinkingConfig"
                            );
                            gen_cfg.remove("thinkingConfig");
                            gen_cfg.insert(
                                "maxOutputTokens".to_string(),
                                json!(16384_i64.min(max_tokens.max(1024))),
                            );
                            body.insert("generationConfig".to_string(), Value::Object(gen_cfg));
                            applied_effort = "off".to_string();
                            let retry_payload = serde_json::to_vec(&body)
                                .map_err(|e| LLMError::new(format!("请求序列化失败：{e}")))?;
                            drop(body);
                            resp = client
                                .post(&url)
                                .headers(headers)
                                .body(retry_payload)
                                .timeout(timeout)
                                .send()
                                .await
                                .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                            status = resp.status().as_u16();
                            resp_text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                                .await
                                .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                            if status < 400 {
                                let mut set = self
                                    .no_thinking_models
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if set.len() > 256 {
                                    set.clear();
                                }
                                set.insert(gem_tkey);
                            }
                        }
                    }
                }

                if status >= 400 {
                    let err_msg = extract_error_message(status, &resp_text);
                    if !img_slice.is_empty()
                        && matches!(status, 400 | 422)
                        && looks_like_vision_unsupported(&err_msg)
                    {
                        return Err(LLMError::new(format!(
                            "当前模型（{model}）不支持图片识别。原始报错：{err_msg}"
                        )));
                    }
                    return Err(LLMError::new(err_msg));
                }
                let data: Value = serde_json::from_str(&resp_text)
                    .map_err(|e| LLMError::new(format!("响应 JSON 解析失败：{e}")))?;
                let text = extract_gemini_text(&data)?;
                let usage = data.get("usageMetadata").and_then(|v| v.as_object());
                let p_tok = usage.and_then(|u| opt_i64(u.get("promptTokenCount")));
                let c_tok = usage.and_then(|u| opt_i64(u.get("candidatesTokenCount")));
                let r_tok = usage.and_then(|u| opt_i64(u.get("thoughtsTokenCount")));
                let t_tok = usage.and_then(|u| opt_i64(u.get("totalTokenCount")));
                let actual_model = data
                    .get("modelVersion")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(model_clean)
                    .to_string();
                (text, p_tok, c_tok, r_tok, t_tok, actual_model)
            }
        };

        let elapsed_ms = started.elapsed().as_millis() as i64;
        let final_total = t_tok.or_else(|| {
            if p_tok.is_some() || c_tok.is_some() {
                Some(p_tok.unwrap_or(0) + c_tok.unwrap_or(0))
            } else {
                None
            }
        });

        Ok(ChatReply {
            text,
            provider_name: provider.name.clone(),
            model: actual_model,
            latency_ms: elapsed_ms,
            prompt_tokens: p_tok,
            completion_tokens: c_tok,
            reasoning_tokens: r_tok,
            total_tokens: final_total,
            thinking_effort: applied_effort,
            ..Default::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn generate_image(
        &self,
        provider: &LLMProvider,
        prompt: &str,
        model: &str,
        source_images: &[ImageInput],
        size: &str,
        timeout_seconds: f64,
    ) -> Result<GeneratedImage, LLMError> {
        let client = self.get_client(provider.use_proxy);
        let no_redir = self.get_no_redir_client(provider.use_proxy);
        run_generate_image(
            &client,
            &no_redir,
            self.skip_ssrf_for_test,
            provider,
            prompt,
            model,
            source_images,
            size,
            timeout_seconds,
        )
        .await
    }

    pub async fn list_models(
        &self,
        provider: &LLMProvider,
        timeout_seconds: f64,
    ) -> Result<Vec<String>, LLMError> {
        let protocol = validate_protocol(&provider.protocol)?;
        let client = self.get_client(provider.use_proxy);
        let timeout = Duration::from_secs_f64(timeout_seconds.max(3.0));

        let map_err = |e: reqwest::Error| -> LLMError {
            if e.is_timeout() {
                LLMError::new(format!("拉取模型列表超时（>{timeout_seconds:.0}s）"))
            } else {
                LLMError::new(format!("拉取模型列表失败：{e}"))
            }
        };

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        match protocol.as_str() {
            "openai" | "openai_responses" => {
                let url = openai_endpoint(&provider.base_url, "/models")?;
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                        headers.insert(AUTHORIZATION, hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);
                let resp = client
                    .get(&url)
                    .headers(headers)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(map_err)?;
                let status = resp.status().as_u16();
                let text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(map_err)?;
                if status >= 400 {
                    return Err(LLMError::new(extract_error_message(status, &text)));
                }
                let data: Value = serde_json::from_str(&text)
                    .map_err(|e| LLMError::new(format!("模型列表响应解析失败：{e}")))?;
                let raw_items = data
                    .get("data")
                    .and_then(|v| v.as_array())
                    .or_else(|| data.as_array());
                let mut ids = BTreeSet::new();
                if let Some(arr) = raw_items {
                    for item in arr {
                        if let Some(id) = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            ids.insert(id.to_string());
                        }
                    }
                }
                Ok(ids.into_iter().collect())
            }
            "anthropic" => {
                let url = anthropic_endpoint(&provider.base_url, "/models")?;
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&provider.api_key) {
                        headers.insert("x-api-key", hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);
                let resp = client
                    .get(&url)
                    .headers(headers)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(map_err)?;
                let status = resp.status().as_u16();
                let text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(map_err)?;
                if status >= 400 {
                    return Err(LLMError::new(extract_error_message(status, &text)));
                }
                let data: Value = serde_json::from_str(&text)
                    .map_err(|e| LLMError::new(format!("模型列表响应解析失败：{e}")))?;
                let mut ids = BTreeSet::new();
                if let Some(arr) = data.get("data").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(id) = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            ids.insert(id.to_string());
                        }
                    }
                }
                Ok(ids.into_iter().collect())
            }
            _ => {
                let root = gemini_root(&provider.base_url)?;
                let url = format!("{root}/v1beta/models");
                if !provider.api_key.is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&provider.api_key) {
                        headers.insert("x-goog-api-key", hv);
                    }
                }
                merge_extra_headers(&mut headers, &provider.extra_headers, false);
                let resp = client
                    .get(&url)
                    .query(&[("pageSize", "100")])
                    .headers(headers)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(map_err)?;
                let status = resp.status().as_u16();
                let text = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(map_err)?;
                if status >= 400 {
                    return Err(LLMError::new(extract_error_message(status, &text)));
                }
                let data: Value = serde_json::from_str(&text)
                    .map_err(|e| LLMError::new(format!("模型列表响应解析失败：{e}")))?;
                let mut ids = BTreeSet::new();
                if let Some(arr) = data.get("models").and_then(|v| v.as_array()) {
                    for item in arr {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        if let Some(methods) = obj
                            .get("supportedGenerationMethods")
                            .and_then(|v| v.as_array())
                        {
                            let ok = methods
                                .iter()
                                .any(|m| m.as_str() == Some("generateContent"));
                            if !ok {
                                continue;
                            }
                        }
                        if let Some(raw_name) = obj.get("name").and_then(|v| v.as_str()) {
                            let clean = raw_name.trim();
                            let clean = clean.strip_prefix("models/").unwrap_or(clean);
                            if !clean.is_empty() {
                                ids.insert(clean.to_string());
                            }
                        }
                    }
                }
                Ok(ids.into_iter().collect())
            }
        }
    }

    pub async fn fetch_quota(
        &self,
        provider: &LLMProvider,
        tz_name: &str,
        timeout_seconds: f64,
    ) -> Value {
        let client = self.get_client(provider.use_proxy);
        fetch_provider_quota(&client, provider, tz_name, timeout_seconds).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn chat_with_tools<F, Fut>(
        &self,
        provider: &LLMProvider,
        messages: &[ChatTurnMessage],
        images: &[ImageInput],
        system_prompt: &str,
        temperature: f64,
        max_tokens: i64,
        timeout_seconds: f64,
        tools: &[tools::ToolDef],
        executor: F,
    ) -> Result<(ChatReply, Vec<String>), LLMError>
    where
        F: FnMut(tools::ToolCall) -> Fut,
        Fut: std::future::Future<Output = String>,
    {
        tools::run_chat_with_tools(
            self,
            provider,
            messages,
            images,
            system_prompt,
            temperature,
            max_tokens,
            timeout_seconds,
            tools,
            executor,
        )
        .await
    }

    /// Generate lightweight text embeddings via OpenAI-compatible `/embeddings` or Gemini `:embedContent`.
    pub async fn embed_texts(
        &self,
        provider: &LLMProvider,
        model: &str,
        texts: &[String],
        timeout_seconds: f64,
    ) -> Result<Vec<Vec<f32>>, LLMError> {
        let m = model.trim();
        if m.is_empty() || texts.is_empty() {
            return Ok(Vec::new());
        }
        let protocol = validate_protocol(&provider.protocol)?;
        let client = self.get_client(provider.use_proxy);
        let timeout = Duration::from_secs_f64(timeout_seconds.clamp(3.0, 30.0));

        if protocol == "gemini" {
            let root = gemini_root(&provider.base_url)?;
            let m_clean = m.strip_prefix("models/").unwrap_or(m);
            let encoded = utf8_percent_encode(m_clean, GEMINI_MODEL_SAFE).to_string();
            let url = format!("{root}/v1beta/models/{encoded}:embedContent");
            let mut headers = HeaderMap::new();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            if !provider.api_key.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&provider.api_key) {
                    headers.insert("x-goog-api-key", hv);
                }
            }
            merge_extra_headers(&mut headers, &provider.extra_headers, false);
            let mut out = Vec::with_capacity(texts.len());
            for t in texts {
                let body = json!({
                    "content": { "parts": [{ "text": t }] }
                });
                let resp = client
                    .post(&url)
                    .headers(headers.clone())
                    .json(&body)
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                let status = resp.status().as_u16();
                let txt = crate::net::text_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
                if status >= 400 {
                    return Err(LLMError::new(extract_error_message(status, &txt)));
                }
                let val: Value = serde_json::from_str(&txt)
                    .map_err(|e| LLMError::new(format!("Embedding 响应解析失败：{e}")))?;
                let vec: Vec<f32> = val
                    .get("embedding")
                    .and_then(|e| e.get("values"))
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_f64().map(|f| f as f32))
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(vec);
            }
            return Ok(out);
        }

        // OpenAI-compatible `/embeddings`
        let url = openai_endpoint(&provider.base_url, "/embeddings")?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !provider.api_key.is_empty() {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                headers.insert(AUTHORIZATION, hv);
            }
        }
        merge_extra_headers(&mut headers, &provider.extra_headers, false);
        let body = json!({
            "model": m,
            "input": texts,
        });
        let resp = client
            .post(&url)
            .headers(headers)
            .json(&body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        let status = resp.status().as_u16();
        let txt = crate::net::text_capped(resp, crate::net::TEXT_CAP)
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        if status >= 400 {
            return Err(LLMError::new(extract_error_message(status, &txt)));
        }
        let val: Value = serde_json::from_str(&txt)
            .map_err(|e| LLMError::new(format!("Embedding 响应解析失败：{e}")))?;
        let data = val
            .get("data")
            .and_then(|v| v.as_array())
            .ok_or_else(|| LLMError::new("Embedding 响应缺少 data 数组"))?;
        let mut indexed: Vec<(usize, Vec<f32>)> = data
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let idx = item
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(i);
                let vec: Vec<f32> = item
                    .get("embedding")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_f64().map(|f| f as f32))
                            .collect()
                    })
                    .unwrap_or_default();
                (idx, vec)
            })
            .collect();
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, v)| v).collect())
    }

    /// Transcribe audio via OpenAI-compatible `/audio/transcriptions` (Whisper / gpt-4o-mini-transcribe).
    pub async fn transcribe_audio(
        &self,
        provider: &LLMProvider,
        model: &str,
        audio_bytes: Vec<u8>,
        filename: &str,
        mime_type: &str,
        timeout_seconds: f64,
    ) -> Result<String, LLMError> {
        let url = openai_endpoint(&provider.base_url, "/audio/transcriptions")?;
        let client = self.get_client(provider.use_proxy);
        let timeout = Duration::from_secs_f64(timeout_seconds.clamp(5.0, 60.0));

        let mut headers = HeaderMap::new();
        if !provider.api_key.is_empty() {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                headers.insert(AUTHORIZATION, hv);
            }
        }
        merge_extra_headers(&mut headers, &provider.extra_headers, true);

        let clean_name = if filename.trim().is_empty() {
            "voice.mp3".to_string()
        } else {
            filename.trim().to_string()
        };
        let mut file_part = reqwest::multipart::Part::bytes(audio_bytes).file_name(clean_name);
        let clean_mime = mime_type.trim();
        if !clean_mime.is_empty()
            && clean_mime.contains('/')
            && clean_mime.bytes().all(|b| b > 32 && b < 127)
        {
            if let Ok(p) = file_part.mime_str(clean_mime) {
                file_part = p;
            } else {
                return Err(LLMError::new("无效的语音 MIME 类型"));
            }
        }
        let form = reqwest::multipart::Form::new()
            .text("model", model.trim().to_string())
            .part("file", file_part);

        let resp = client
            .post(&url)
            .headers(headers)
            .multipart(form)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        let status = resp.status().as_u16();
        let txt = crate::net::text_capped(resp, crate::net::TEXT_CAP)
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        if status >= 400 {
            return Err(LLMError::new(extract_error_message(status, &txt)));
        }
        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
            if let Some(t) = val.get("text").and_then(|v| v.as_str()) {
                let clean = t.trim();
                if clean.is_empty() {
                    return Err(LLMError::new("语音识别结果为空"));
                }
                return Ok(clean.to_string());
            }
        }
        let plain = txt.trim();
        if plain.is_empty() {
            Err(LLMError::new("语音识别结果为空"))
        } else {
            Ok(plain.to_string())
        }
    }

    /// Synthesize speech via OpenAI-compatible `/audio/speech`, returning raw audio bytes & MIME.
    pub async fn synthesize_speech(
        &self,
        provider: &LLMProvider,
        model: &str,
        voice: &str,
        text: &str,
        response_format: &str,
        timeout_seconds: f64,
    ) -> Result<(Vec<u8>, String), LLMError> {
        let url = openai_endpoint(&provider.base_url, "/audio/speech")?;
        let client = self.get_client(provider.use_proxy);
        let timeout = Duration::from_secs_f64(timeout_seconds.clamp(5.0, 60.0));

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !provider.api_key.is_empty() {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
                headers.insert(AUTHORIZATION, hv);
            }
        }
        merge_extra_headers(&mut headers, &provider.extra_headers, false);

        let fmt = if response_format.trim().is_empty() {
            "mp3"
        } else {
            response_format.trim()
        };
        let body = json!({
            "model": model.trim(),
            "voice": voice.trim(),
            "input": crate::models::truncate_chars(text.trim(), 500),
            "response_format": fmt,
        });
        let resp = client
            .post(&url)
            .headers(headers)
            .json(&body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        let status = resp.status().as_u16();
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("audio/mpeg")
            .to_string();
        let (bytes, truncated) = crate::net::bytes_capped(resp, 10 * 1024 * 1024)
            .await
            .map_err(|e| map_chat_reqwest_err(e, timeout_seconds))?;
        if status >= 400 {
            let err_s = String::from_utf8_lossy(&bytes);
            return Err(LLMError::new(extract_error_message(status, &err_s)));
        }
        if bytes.is_empty() || truncated {
            return Err(LLMError::new("TTS 音频响应为空或超出大小限制"));
        }
        Ok((bytes, ct))
    }
}

pub(crate) fn map_chat_reqwest_err(e: reqwest::Error, timeout_seconds: f64) -> LLMError {
    if e.is_timeout() {
        LLMError::new(format!("请求超时（>{timeout_seconds:.0}s）"))
    } else {
        LLMError::new(format!("网络请求失败：{e}"))
    }
}
