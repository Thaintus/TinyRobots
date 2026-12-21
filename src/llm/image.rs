use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use lru::LruCache;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION};
use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde_json::{json, Value};

use crate::llm::protocols::{extract_error_message, merge_extra_headers, openai_endpoint};
use crate::llm::{validate_protocol, LLMError};
use crate::media::{
    detect_image_mime, download_image_as_input, ImageInput, MAX_IMAGES_PER_MESSAGE, MAX_IMAGE_BYTES,
};
use crate::models::{collapse_whitespace, truncate_chars, LLMProvider, DEFAULT_IMAGE_MODEL};

pub const RECENT_IMAGE_TTL: Duration = Duration::from_secs(180);
pub const RECENT_IMAGE_MAX_SESSIONS: usize = 4;
pub const RECENT_IMAGE_MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub latency_ms: i64,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

pub struct RecentImageCache {
    entries: LruCache<String, (Instant, Vec<ImageInput>)>,
}

impl Default for RecentImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RecentImageCache {
    pub fn new() -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(RECENT_IMAGE_MAX_SESSIONS).expect("non-zero")),
        }
    }

    pub fn clear(&mut self, session_key: Option<&str>) {
        if let Some(sk) = session_key {
            self.entries.pop(sk);
        } else {
            self.entries.clear();
        }
    }

    pub fn get(&mut self, session_key: &str) -> Vec<ImageInput> {
        let now = Instant::now();
        if let Some((saved_at, _)) = self.entries.peek(session_key) {
            if now.duration_since(*saved_at) > RECENT_IMAGE_TTL {
                self.entries.pop(session_key);
                return Vec::new();
            }
        }
        self.entries
            .get(session_key)
            .map(|(_, imgs)| imgs.clone())
            .unwrap_or_default()
    }

    pub fn purge_expired(&mut self) {
        let now = Instant::now();
        let stale: Vec<String> = self
            .entries
            .iter()
            .filter_map(|(k, (ts, _))| {
                if now.duration_since(*ts) > RECENT_IMAGE_TTL {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        for k in stale {
            self.entries.pop(&k);
        }
    }

    pub fn remember(&mut self, session_key: &str, images: Vec<ImageInput>) {
        if images.is_empty() {
            return;
        }
        self.purge_expired();
        let item_mem: usize = images
            .iter()
            .map(|img| img.size_bytes.max(img.data_b64.len()))
            .sum();
        if item_mem > RECENT_IMAGE_MAX_TOTAL_BYTES {
            // Drop stale previous image for this session so follow-ups don't recall the wrong image
            self.entries.pop(session_key);
            return;
        }
        self.entries
            .put(session_key.to_string(), (Instant::now(), images));
        while self.entries.len() > 1 {
            let total_mem: usize = self
                .entries
                .iter()
                .flat_map(|(_, (_, imgs))| imgs.iter())
                .map(|img| img.size_bytes.max(img.data_b64.len()))
                .sum();
            if total_mem <= RECENT_IMAGE_MAX_TOTAL_BYTES {
                break;
            }
            self.entries.pop_lru();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_generate_image(
    client: &Client,
    no_redir_client: &Client,
    skip_ssrf_for_test: bool,
    provider: &LLMProvider,
    prompt: &str,
    model: &str,
    source_images: &[ImageInput],
    size: &str,
    timeout_seconds: f64,
) -> Result<GeneratedImage, LLMError> {
    let protocol = validate_protocol(&provider.protocol)?;
    if protocol != "openai" && protocol != "openai_responses" {
        return Err(LLMError::new(
            "当前供应商不是 OpenAI 兼容协议，暂不支持生图",
        ));
    }
    let clean_prompt = truncate_chars(&collapse_whitespace(prompt), 1000);
    if clean_prompt.is_empty() {
        return Err(LLMError::new("画面描述不能为空"));
    }
    let clean_model = if model.trim().is_empty() {
        DEFAULT_IMAGE_MODEL.to_string()
    } else {
        model.trim().to_string()
    };

    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if !provider.api_key.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", provider.api_key)) {
            headers.insert(AUTHORIZATION, hv);
        }
    }
    merge_extra_headers(&mut headers, &provider.extra_headers, true);

    let timeout = Duration::from_secs_f64(timeout_seconds.max(5.0));
    let srcs: Vec<&ImageInput> = source_images.iter().take(MAX_IMAGES_PER_MESSAGE).collect();
    let t0 = Instant::now();

    let (status, resp_text) = if !srcs.is_empty() {
        let url = openai_endpoint(&provider.base_url, "/images/edits")?;
        let mut decoded_srcs: Vec<(String, Vec<u8>, String)> = Vec::with_capacity(srcs.len());
        for (idx, img) in srcs.iter().enumerate() {
            let ext = match img.mime_type.as_str() {
                "image/png" => ".png",
                "image/jpeg" => ".jpg",
                "image/webp" => ".webp",
                "image/gif" => ".gif",
                _ => ".png",
            };
            let mut fname = if img.filename.trim().is_empty() {
                format!("input_{idx}{ext}")
            } else {
                img.filename.trim().to_string()
            };
            if !fname.contains('.') {
                fname.push_str(ext);
            }
            let raw = img
                .decode_bytes()
                .map_err(|e| LLMError::new(format!("待编辑图片解码失败：{e}")))?;
            let mime = if img.mime_type.is_empty() {
                "image/png".to_string()
            } else {
                img.mime_type.clone()
            };
            decoded_srcs.push((fname, raw, mime));
        }

        let mut include_output_format = true;
        let mut field_name = "image[]";
        let mut last_status = 500u16;
        let mut last_text = String::new();
        for _ in 0..3 {
            let mut form = Form::new()
                .text("model", clean_model.clone())
                .text("prompt", clean_prompt.clone())
                .text("size", size.to_string());
            if include_output_format {
                form = form.text("output_format", "jpeg");
            }
            for (fname, raw, mime) in &decoded_srcs {
                let part = Part::bytes(raw.clone())
                    .file_name(fname.clone())
                    .mime_str(mime)
                    .unwrap_or_else(|_| Part::bytes(raw.clone()).file_name(fname.clone()));
                form = form.part(field_name.to_string(), part);
            }
            let resp = client
                .post(&url)
                .headers(headers.clone())
                .multipart(form)
                .timeout(timeout)
                .send()
                .await
                .map_err(map_image_reqwest_err)?;
            last_status = resp.status().as_u16();
            last_text = crate::net::text_capped(resp, crate::net::IMAGE_CAP)
                .await
                .map_err(map_image_reqwest_err)?;
            if last_status != 400 {
                break;
            }
            let err_low = last_text.to_lowercase();
            if include_output_format && err_low.contains("output_format") {
                include_output_format = false;
                continue;
            }
            if field_name == "image[]"
                && decoded_srcs.len() == 1
                && (err_low.contains("image[]") || err_low.contains("unknown parameter"))
            {
                field_name = "image";
                continue;
            }
            break;
        }
        (last_status, last_text)
    } else {
        let url = openai_endpoint(&provider.base_url, "/images/generations")?;
        let mut payload = json!({
            "model": clean_model,
            "prompt": clean_prompt,
            "size": size,
            "output_format": "jpeg",
        });
        let resp = client
            .post(&url)
            .headers(headers.clone())
            .json(&payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(map_image_reqwest_err)?;
        let mut st = resp.status().as_u16();
        let mut txt = crate::net::text_capped(resp, crate::net::IMAGE_CAP)
            .await
            .map_err(map_image_reqwest_err)?;
        if st == 400 && txt.to_lowercase().contains("output_format") {
            if let Some(obj) = payload.as_object_mut() {
                obj.remove("output_format");
            }
            let resp2 = client
                .post(&url)
                .headers(headers)
                .json(&payload)
                .timeout(timeout)
                .send()
                .await
                .map_err(map_image_reqwest_err)?;
            st = resp2.status().as_u16();
            txt = crate::net::text_capped(resp2, crate::net::IMAGE_CAP)
                .await
                .map_err(map_image_reqwest_err)?;
        }
        (st, txt)
    };

    let latency_ms = t0.elapsed().as_millis() as i64;
    if status >= 400 {
        return Err(LLMError::new(extract_error_message(status, &resp_text)));
    }
    let body: Value = serde_json::from_str(&resp_text)
        .map_err(|_| LLMError::new("生图接口返回了非 JSON 内容"))?;
    // Release up-to-40 MiB raw HTTP text before decoding the image payload
    drop(resp_text);
    let usage = body.get("usage").and_then(|v| v.as_object());
    let num_i64 = |k: &str| -> Option<i64> {
        usage
            .and_then(|u| u.get(k))
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
    };
    let p_tok = num_i64("input_tokens").or_else(|| num_i64("prompt_tokens"));
    let c_tok = num_i64("output_tokens").or_else(|| num_i64("completion_tokens"));
    let t_tok = num_i64("total_tokens");

    let first = body
        .get("data")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_object())
        .ok_or_else(|| LLMError::new("生图接口未返回图片数据"))?;

    let (raw_bytes, mime) = if let Some(b64_val) = first
        .get("b64_json")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let decoded = BASE64
            .decode(b64_val.as_bytes())
            .map_err(|_| LLMError::new("生图结果 base64 解码失败"))?;
        drop(body);
        if decoded.is_empty() {
            return Err(LLMError::new("生图结果为空"));
        }
        if decoded.len() > MAX_IMAGE_BYTES {
            return Err(LLMError::new("生成图片体积超过 8MB 上限"));
        }
        let m = detect_image_mime(&decoded, "", "").unwrap_or("image/jpeg");
        (decoded, m.to_string())
    } else if let Some(url_val) = first
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        drop(body);
        let img_in = download_image_as_input(
            no_redir_client,
            &url_val,
            "",
            "",
            MAX_IMAGE_BYTES,
            20.0,
            true,
            skip_ssrf_for_test,
        )
        .await
        .map_err(|e| LLMError::new(e.to_string()))?;
        let raw = img_in
            .decode_bytes()
            .map_err(|e| LLMError::new(e.to_string()))?;
        let m = if img_in.mime_type.is_empty() {
            "image/jpeg".to_string()
        } else {
            img_in.mime_type
        };
        (raw, m)
    } else {
        return Err(LLMError::new("生图接口未返回有效的图片内容或链接"));
    };

    Ok(GeneratedImage {
        bytes: raw_bytes,
        mime_type: mime,
        latency_ms,
        prompt_tokens: p_tok,
        completion_tokens: c_tok,
        total_tokens: t_tok,
    })
}

fn map_image_reqwest_err(e: reqwest::Error) -> LLMError {
    if e.is_timeout() {
        LLMError::new("生图超时了，可以精简描述稍后再试")
    } else {
        LLMError::new(format!("生图网络请求失败：{e}"))
    }
}
