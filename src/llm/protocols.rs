use std::collections::HashMap;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};
use url::Url;

use crate::llm::quirks::OpenAiQuirks;
use crate::llm::{validate_base_url, ChatTurnMessage, LLMError};
use crate::media::ImageInput;
use crate::models::truncate_chars;

pub const ANTHROPIC_IMAGE_MIMES: &[&str] = &["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Merge consecutive same-role turns (e.g. proactive weather/check-in pushes followed by normal
/// assistant replies) and ensure conversation history does not start with an orphan `assistant`
/// turn, preventing HTTP 400 from strict APIs (Anthropic, Gemini, DeepSeek-Reasoner).
pub fn normalize_turn_messages(messages: &[ChatTurnMessage]) -> Vec<ChatTurnMessage> {
    let mut merged: Vec<ChatTurnMessage> = Vec::with_capacity(messages.len() + 1);
    for m in messages {
        let role = match m.role.as_str() {
            "user" | "assistant" | "system" | "developer" => m.role.as_str(),
            _ => "user",
        };
        if let Some(last) = merged.last_mut() {
            if last.role == role {
                if !m.content.is_empty() {
                    if !last.content.is_empty() {
                        last.content.push_str("\n\n");
                    }
                    last.content.push_str(&m.content);
                }
                continue;
            }
        }
        merged.push(ChatTurnMessage::new(role, m.content.clone()));
    }
    if merged
        .first()
        .map(|m| m.role == "assistant")
        .unwrap_or(false)
    {
        merged.insert(0, ChatTurnMessage::new("user", "（此前主动消息）"));
    }
    merged
}

pub fn openai_endpoint(base_url: &str, suffix: &str) -> Result<String, LLMError> {
    let root = validate_base_url(base_url)?;
    if root.ends_with(suffix) {
        return Ok(root);
    }
    for tail in ["/chat/completions", "/responses"] {
        if let Some(stripped) = root.strip_suffix(tail) {
            return Ok(format!("{stripped}{suffix}"));
        }
    }
    let parsed = Url::parse(&root).map_err(|_| LLMError::new("Base URL 格式无效"))?;
    if parsed.path().is_empty() || parsed.path() == "/" {
        Ok(format!("{root}/v1{suffix}"))
    } else {
        Ok(format!("{root}{suffix}"))
    }
}

pub fn anthropic_endpoint(base_url: &str, suffix: &str) -> Result<String, LLMError> {
    let root = validate_base_url(base_url)?;
    if root.ends_with(suffix) {
        return Ok(root);
    }
    if suffix == "/models" {
        if let Some(stripped) = root.strip_suffix("/messages") {
            return Ok(format!("{stripped}/models"));
        }
    }
    if root.ends_with("/v1") {
        return Ok(format!("{root}{suffix}"));
    }
    let parsed = Url::parse(&root).map_err(|_| LLMError::new("Base URL 格式无效"))?;
    if parsed.path().is_empty() || parsed.path() == "/" {
        Ok(format!("{root}/v1{suffix}"))
    } else {
        Ok(format!("{root}{suffix}"))
    }
}

pub fn gemini_root(base_url: &str) -> Result<String, LLMError> {
    let root = validate_base_url(base_url)?;
    for tail in ["/v1beta/models", "/v1/models", "/v1beta", "/v1"] {
        if let Some(stripped) = root.strip_suffix(tail) {
            return Ok(stripped.to_string());
        }
    }
    Ok(root)
}

pub fn merge_extra_headers(
    headers: &mut HeaderMap,
    extra: &HashMap<String, String>,
    skip_content_type: bool,
) {
    for (k, v) in extra {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        if skip_content_type && key.eq_ignore_ascii_case("content-type") {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(hn, hv);
        }
    }
}

pub fn extract_error_message(status_code: u16, body_text: &str) -> String {
    if let Ok(Value::Object(data)) = serde_json::from_str::<Value>(body_text) {
        if let Some(err) = data.get("error") {
            if let Some(obj) = err.as_object() {
                let msg = obj
                    .get("message")
                    .and_then(value_to_str_lossy)
                    .or_else(|| obj.get("status").and_then(value_to_str_lossy))
                    .unwrap_or_else(|| err.to_string());
                return format!("HTTP {status_code}: {}", truncate_chars(&msg, 260));
            }
            if let Some(s) = err.as_str().filter(|s| !s.is_empty()) {
                return format!("HTTP {status_code}: {}", truncate_chars(s, 260));
            }
        }
        for key in ["message", "detail", "msg"] {
            if let Some(msg) = data.get(key).and_then(value_to_str_lossy) {
                if !msg.is_empty() {
                    return format!("HTTP {status_code}: {}", truncate_chars(&msg, 260));
                }
            }
        }
    }
    let snippet = body_text.trim().replace('\n', " ");
    let clipped = truncate_chars(&snippet, 220);
    if clipped.is_empty() {
        format!("HTTP {status_code}")
    } else {
        format!("HTTP {status_code}: {clipped}")
    }
}

fn value_to_str_lossy(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

fn attach_openai_images(content: &str, images: &[ImageInput]) -> Value {
    if images.is_empty() {
        return Value::String(content.to_string());
    }
    let mut parts: Vec<Value> = Vec::with_capacity(images.len() + 1);
    if !content.is_empty() {
        parts.push(json!({ "type": "text", "text": content }));
    }
    for img in images {
        parts.push(json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{}", img.mime_type, img.data_b64)
            }
        }));
    }
    Value::Array(parts)
}

#[allow(clippy::too_many_arguments)]
pub fn build_openai_body(
    model: &str,
    messages: &[ChatTurnMessage],
    system_prompt: &str,
    temperature: f64,
    max_tokens: i64,
    quirks: &OpenAiQuirks,
    images: &[ImageInput],
    reasoning_effort: Option<&str>,
) -> Value {
    let sys_text = system_prompt.trim();
    let mut copied: Vec<Map<String, Value>> = normalize_turn_messages(messages)
        .into_iter()
        .map(|m| {
            let mut obj = Map::new();
            obj.insert("role".to_string(), Value::String(m.role));
            obj.insert("content".to_string(), Value::String(m.content));
            obj
        })
        .collect();

    let mut api_msgs: Vec<Map<String, Value>> = Vec::with_capacity(copied.len() + 1);
    if !sys_text.is_empty() {
        if quirks.system_role == "system" || quirks.system_role == "developer" {
            let mut sys_obj = Map::new();
            sys_obj.insert(
                "role".to_string(),
                Value::String(quirks.system_role.clone()),
            );
            sys_obj.insert("content".to_string(), Value::String(sys_text.to_string()));
            api_msgs.push(sys_obj);
            api_msgs.extend(copied);
        } else {
            if let Some(first) = copied.first_mut() {
                if first.get("role").and_then(|v| v.as_str()) == Some("user") {
                    let prev = first
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    first.insert(
                        "content".to_string(),
                        Value::String(format!("[系统设定]\n{sys_text}\n\n[用户消息]\n{prev}")),
                    );
                } else {
                    let mut sys_u = Map::new();
                    sys_u.insert("role".to_string(), Value::String("user".to_string()));
                    sys_u.insert("content".to_string(), Value::String(sys_text.to_string()));
                    copied.insert(0, sys_u);
                }
            } else {
                let mut sys_u = Map::new();
                sys_u.insert("role".to_string(), Value::String("user".to_string()));
                sys_u.insert("content".to_string(), Value::String(sys_text.to_string()));
                copied.push(sys_u);
            }
            api_msgs.extend(copied);
        }
    } else {
        api_msgs.extend(copied);
    }

    if !images.is_empty() {
        for msg in api_msgs.iter_mut().rev() {
            if msg.get("role").and_then(|v| v.as_str()) == Some("user") {
                let txt = msg
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                msg.insert("content".to_string(), attach_openai_images(&txt, images));
                break;
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert(
        "messages".to_string(),
        Value::Array(api_msgs.into_iter().map(Value::Object).collect()),
    );
    if !quirks.omit_temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    match quirks.token_param.as_deref() {
        Some("max_tokens") => {
            body.insert("max_tokens".to_string(), json!(max_tokens));
        }
        Some("max_completion_tokens") => {
            body.insert("max_completion_tokens".to_string(), json!(max_tokens));
        }
        _ => {}
    }
    if let Some(eff) = reasoning_effort.filter(|s| !s.is_empty()) {
        body.insert(
            "reasoning_effort".to_string(),
            Value::String(eff.to_string()),
        );
    }
    Value::Object(body)
}

pub fn extract_openai_text(data: &Value) -> Result<String, LLMError> {
    if let Some(choices) = data.get("choices").and_then(|v| v.as_array()) {
        if let Some(first) = choices.first().and_then(|v| v.as_object()) {
            let msg = first.get("message").and_then(|v| v.as_object());
            if let Some(content) = msg.and_then(|m| m.get("content")) {
                if let Some(s) = content.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return Ok(trimmed.to_string());
                    }
                }
                if let Some(arr) = content.as_array() {
                    let mut parts = Vec::new();
                    for block in arr {
                        if let Some(b_obj) = block.as_object() {
                            let btype = b_obj.get("type").and_then(|v| v.as_str());
                            if matches!(btype, None | Some("text") | Some("output_text")) {
                                if let Some(txt) = b_obj.get("text").and_then(|v| v.as_str()) {
                                    if !txt.is_empty() {
                                        parts.push(txt.to_string());
                                    }
                                }
                            }
                        } else if let Some(s) = block.as_str() {
                            parts.push(s.to_string());
                        }
                    }
                    let joined = parts.concat();
                    let trimmed = joined.trim();
                    if !trimmed.is_empty() {
                        return Ok(trimmed.to_string());
                    }
                }
            }
            if let Some(t_alt) = first.get("text").and_then(|v| v.as_str()) {
                let trimmed = t_alt.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
            if let Some(refusal) = msg.and_then(|m| m.get("refusal")).and_then(|v| v.as_str()) {
                let trimmed = refusal.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
            let finish = first
                .get("finish_reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if finish == "length" {
                return Err(LLMError::new(
                    "模型未输出可见文本（finish_reason=length，推理思考可能耗尽了 token，请调大“单次最大输出 Token”）",
                ));
            }
            if !finish.is_empty() {
                return Err(LLMError::new(format!(
                    "模型未返回文本内容（finish_reason={finish}）"
                )));
            }
        }
    }
    Err(LLMError::new("上游返回中未找到有效文本内容"))
}

#[allow(clippy::too_many_arguments)]
pub fn build_openai_responses_body(
    model: &str,
    messages: &[ChatTurnMessage],
    system_prompt: &str,
    temperature: f64,
    max_tokens: i64,
    quirks: &OpenAiQuirks,
    images: &[ImageInput],
    reasoning_effort: Option<&str>,
) -> Value {
    let mut copied: Vec<(String, String)> = normalize_turn_messages(messages)
        .into_iter()
        .map(|m| {
            let role = if matches!(
                m.role.as_str(),
                "user" | "assistant" | "developer" | "system"
            ) {
                m.role
            } else {
                "user".to_string()
            };
            (role, m.content)
        })
        .collect();

    let sys_text = system_prompt.trim();
    let use_instructions = !quirks.omit_instructions;
    if !sys_text.is_empty() && !use_instructions {
        if let Some(first) = copied.first_mut() {
            if first.0 == "user" {
                first.1 = format!("[系统设定]\n{sys_text}\n\n[用户消息]\n{}", first.1);
            } else {
                copied.insert(0, ("user".to_string(), sys_text.to_string()));
            }
        } else {
            copied.push(("user".to_string(), sys_text.to_string()));
        }
    }

    let mut input_items: Vec<Map<String, Value>> = copied
        .into_iter()
        .map(|(role, content)| {
            let mut obj = Map::new();
            obj.insert("role".to_string(), Value::String(role));
            obj.insert("content".to_string(), Value::String(content));
            obj
        })
        .collect();

    if !images.is_empty() {
        for item in input_items.iter_mut().rev() {
            if item.get("role").and_then(|v| v.as_str()) == Some("user") {
                let txt = item
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut parts: Vec<Value> = Vec::with_capacity(images.len() + 1);
                if !txt.is_empty() {
                    parts.push(json!({ "type": "input_text", "text": txt }));
                }
                for img in images {
                    parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", img.mime_type, img.data_b64)
                    }));
                }
                item.insert("content".to_string(), Value::Array(parts));
                break;
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(model.to_string()));
    body.insert(
        "input".to_string(),
        Value::Array(input_items.into_iter().map(Value::Object).collect()),
    );
    if !sys_text.is_empty() && use_instructions {
        body.insert(
            "instructions".to_string(),
            Value::String(sys_text.to_string()),
        );
    }
    if !quirks.omit_temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    if !quirks.omit_max_output_tokens {
        body.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    if let Some(eff) = reasoning_effort.filter(|s| !s.is_empty()) {
        body.insert("reasoning".to_string(), json!({ "effort": eff }));
    }
    Value::Object(body)
}

pub fn extract_openai_responses_text(data: &Value) -> Result<String, LLMError> {
    if let Some(top) = data.get("output_text").and_then(|v| v.as_str()) {
        let trimmed = top.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(output) = data.get("output").and_then(|v| v.as_array()) {
        for item in output {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if let Some(content) = obj.get("content").and_then(|v| v.as_array()) {
                for block in content {
                    if let Some(b_obj) = block.as_object() {
                        let btype = b_obj.get("type").and_then(|v| v.as_str());
                        if matches!(btype, Some("output_text") | Some("text")) {
                            if let Some(t) = b_obj.get("text").and_then(value_to_str_lossy) {
                                if !t.is_empty() {
                                    parts.push(t);
                                }
                            }
                        }
                    }
                }
            } else if matches!(
                obj.get("type").and_then(|v| v.as_str()),
                Some("output_text") | Some("text")
            ) {
                if let Some(t) = obj.get("text").and_then(value_to_str_lossy) {
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
        }
    }
    if !parts.is_empty() {
        let joined = parts.join("\n").trim().to_string();
        if !joined.is_empty() {
            return Ok(joined);
        }
    }
    if data
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("incomplete"))
        .unwrap_or(false)
    {
        let reason = data
            .get("incomplete_details")
            .and_then(|v| v.get("reason"))
            .and_then(value_to_str_lossy)
            .filter(|s| !s.is_empty())
            .map(|r| format!("（reason={r}）"))
            .unwrap_or_default();
        return Err(LLMError::new(format!(
            "Responses 返回未包含有效文本内容{reason}，可尝试调大最大输出 Token 或降低思考强度"
        )));
    }
    Err(LLMError::new("Responses 返回中未找到有效文本内容"))
}

pub fn extract_anthropic_text(data: &Value) -> Result<String, LLMError> {
    if let Some(blocks) = data.get("content").and_then(|v| v.as_array()) {
        let parts: Vec<String> = blocks
            .iter()
            .filter_map(|b| {
                let obj = b.as_object()?;
                if obj.get("type").and_then(|v| v.as_str()) == Some("text") {
                    let t = obj.get("text").and_then(value_to_str_lossy)?;
                    if !t.is_empty() {
                        return Some(t);
                    }
                }
                None
            })
            .collect();
        if !parts.is_empty() {
            let joined = parts.join("\n").trim().to_string();
            if !joined.is_empty() {
                return Ok(joined);
            }
        }
    }
    Err(LLMError::new("Anthropic 返回中未找到有效文本内容"))
}

pub fn extract_gemini_text(data: &Value) -> Result<String, LLMError> {
    if let Some(cands) = data.get("candidates").and_then(|v| v.as_array()) {
        if let Some(cand) = cands.first().and_then(|v| v.as_object()) {
            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                let texts: Vec<String> = parts
                    .iter()
                    .filter_map(|p| {
                        let obj = p.as_object()?;
                        if obj
                            .get("thought")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            return None;
                        }
                        let t = obj.get("text").and_then(value_to_str_lossy)?;
                        if !t.is_empty() {
                            Some(t)
                        } else {
                            None
                        }
                    })
                    .collect();
                if !texts.is_empty() {
                    let joined = texts.concat().trim().to_string();
                    if !joined.is_empty() {
                        return Ok(joined);
                    }
                }
            }
            if let Some(finish) = cand
                .get("finishReason")
                .and_then(value_to_str_lossy)
                .filter(|s| !s.is_empty())
            {
                return Err(LLMError::new(format!(
                    "Gemini 未返回文本（finishReason={finish}）"
                )));
            }
        }
    }
    Err(LLMError::new("Gemini 返回中未找到有效文本内容"))
}

pub fn opt_i64(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}
