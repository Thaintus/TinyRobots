use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct OpenAiQuirks {
    pub token_param: Option<String>,
    pub omit_temperature: bool,
    pub system_role: String,
    pub omit_reasoning_effort: bool,
    pub unsupported_efforts: HashSet<String>,
    pub always_thinking: bool,
    pub omit_instructions: bool,
    pub omit_max_output_tokens: bool,
}

pub fn default_openai_quirks(model: &str) -> OpenAiQuirks {
    let tail = model.trim().to_ascii_lowercase();
    let tail = tail.rsplit('/').next().unwrap_or("");
    let is_chat_latest = tail == "chat-latest" || tail.ends_with("-chat-latest");
    let is_new_openai = tail.starts_with("gpt-5")
        || tail.starts_with("gpt-6")
        || is_chat_latest
        || tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4");
    OpenAiQuirks {
        token_param: Some(if is_new_openai {
            "max_completion_tokens".to_string()
        } else {
            "max_tokens".to_string()
        }),
        omit_temperature: is_chat_latest,
        system_role: "system".to_string(),
        omit_reasoning_effort: false,
        unsupported_efforts: HashSet::new(),
        always_thinking: false,
        omit_instructions: false,
        omit_max_output_tokens: false,
    }
}

pub fn looks_like_reasoning_openai_model(model: &str) -> bool {
    let tail = model.trim().to_ascii_lowercase();
    let tail = tail.rsplit('/').next().unwrap_or("");
    const PREFIXES: &[&str] = &[
        "gpt-5",
        "gpt-6",
        "o1",
        "o3",
        "o4",
        "deepseek-r",
        "qwq",
        "qwen3",
        "glm-4.5",
        "glm-4.6",
        "glm-4.7",
        "glm-5",
        "glm-z1",
        "gemini-2.5",
        "gemini-3",
        "gemini-4",
        "claude-3-7",
        "claude-sonnet-4",
        "claude-opus-4",
        "claude-haiku-4",
        "kimi-k2-thinking",
        "grok-3-mini",
        "grok-4",
    ];
    PREFIXES.iter().any(|p| tail.starts_with(p))
}

pub fn pick_openai_reasoning_effort(
    desired: &str,
    model: &str,
    quirks: &OpenAiQuirks,
) -> Option<String> {
    if quirks.omit_reasoning_effort {
        return None;
    }
    let tail = model.trim().to_ascii_lowercase();
    let tail = tail.rsplit('/').next().unwrap_or("");
    if desired == "off" {
        if !looks_like_reasoning_openai_model(model) {
            return None;
        }
        // Always-thinking models (e.g. o1/o3/o4, glm-5.4) reject 'none'; send 'low' instead of
        // omitting so they don't fall back to expensive server-side medium/high thinking budgets.
        if tail.starts_with("o1")
            || tail.starts_with("o3")
            || tail.starts_with("o4")
            || quirks.always_thinking
        {
            return if quirks.unsupported_efforts.contains("low") {
                None
            } else {
                Some("low".to_string())
            };
        }
        return if quirks.unsupported_efforts.contains("none") {
            None
        } else {
            Some("none".to_string())
        };
    }

    let cands: &[&str] = match desired {
        "xhigh" => &["xhigh", "high", "medium"],
        "high" => &["high", "medium"],
        "medium" => &["medium", "low"],
        "low" => &["low", "medium"],
        "minimal" => &["minimal", "low", "medium"],
        other => {
            return if quirks.unsupported_efforts.contains(other) {
                None
            } else {
                Some(other.to_string())
            };
        }
    };
    for &cand in cands {
        if !quirks.unsupported_efforts.contains(cand) {
            return Some(cand.to_string());
        }
    }
    None
}

pub fn adapt_reasoning_effort_error(
    lower: &str,
    quirks: &mut OpenAiQuirks,
    sent_effort: Option<&str>,
    allow_bare_reasoning: bool,
) -> bool {
    let Some(sent) = sent_effort else {
        return false;
    };
    if sent.is_empty() {
        return false;
    }
    let cn_thinking_cue = lower.contains("思考")
        && ["不支持", "始终", "关闭", "无效", "请使用", "仅支持"]
            .iter()
            .any(|k| lower.contains(k));
    let single_q = format!("'{sent}'");
    let double_q = format!("\"{sent}\"");
    let en_reasoning_cue = lower.contains("reasoning_effort")
        || (allow_bare_reasoning && lower.contains("reasoning"))
        || (lower.contains("reasoning")
            && (lower.contains("effort")
                || lower.contains(&single_q)
                || lower.contains(&double_q)))
        || (lower.contains(&single_q) && lower.contains("effort"))
        || (lower.contains(&double_q) && lower.contains("effort"));

    if !(en_reasoning_cue || cn_thinking_cue) {
        return false;
    }

    let param_rejected = [
        "unknown parameter",
        "unrecognized request argument",
        "extra inputs are not permitted",
        "unexpected keyword",
        "unsupported parameter",
        "is not a valid parameter",
    ]
    .iter()
    .any(|k| lower.contains(k))
        && !lower.contains("value")
        && !lower.contains("supported values");

    if param_rejected && !quirks.omit_reasoning_effort {
        quirks.omit_reasoning_effort = true;
        return true;
    }

    let val_rejected = cn_thinking_cue
        || [
            "unsupported",
            "not support",
            "does not support",
            "invalid",
            "supported values",
            "allowed",
            "must be",
            "enum",
            "unknown",
            "cannot be disabled",
        ]
        .iter()
        .any(|k| lower.contains(k));

    if val_rejected {
        let mut changed = false;
        if quirks.unsupported_efforts.insert(sent.to_string()) {
            changed = true;
        }
        if sent == "none"
            && !quirks.always_thinking
            && [
                "始终思考",
                "不支持关闭思考",
                "cannot be disabled",
                "low",
                "minimal",
            ]
            .iter()
            .any(|k| lower.contains(k))
        {
            quirks.always_thinking = true;
            changed = true;
        }
        return changed;
    }
    false
}

pub fn adapt_openai_quirks(
    err_msg: &str,
    quirks: &mut OpenAiQuirks,
    sent_effort: Option<&str>,
) -> bool {
    let lower = err_msg.to_lowercase();
    let mut changed = false;

    // 1. max_tokens <-> max_completion_tokens
    let cur_tp = quirks.token_param.as_deref().unwrap_or("");
    if lower.contains("max_completion_tokens") && lower.contains("max_tokens") {
        if lower.contains("use 'max_completion_tokens'")
            || lower.contains("use \"max_completion_tokens\"")
            || cur_tp == "max_tokens"
        {
            if cur_tp != "max_completion_tokens" {
                quirks.token_param = Some("max_completion_tokens".to_string());
                changed = true;
            }
        } else if cur_tp == "max_completion_tokens" {
            quirks.token_param = Some("max_tokens".to_string());
            changed = true;
        }
    } else if lower.contains("max_tokens")
        && [
            "unsupported",
            "not support",
            "unknown",
            "unexpected",
            "unrecognized",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        if cur_tp == "max_tokens" {
            quirks.token_param = Some("max_completion_tokens".to_string());
            changed = true;
        }
    } else if lower.contains("max_completion_tokens")
        && [
            "unsupported",
            "not support",
            "unknown",
            "unexpected",
            "unrecognized",
        ]
        .iter()
        .any(|k| lower.contains(k))
        && cur_tp == "max_completion_tokens"
    {
        quirks.token_param = Some("max_tokens".to_string());
        changed = true;
    }

    // 2. temperature unsupported / only default (1) or only with reasoning_effort='none'
    let mut temp_changed = false;
    if !quirks.omit_temperature
        && lower.contains("temperature")
        && [
            "unsupported",
            "not support",
            "does not support",
            "only the default",
            "only supported",
            "cannot be set",
            "unknown",
            "invalid",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        quirks.omit_temperature = true;
        changed = true;
        temp_changed = true;
    }

    // 3. system role unsupported -> developer -> user_prefix
    if lower.contains("role")
        && ["unsupported", "not support", "does not support", "invalid"]
            .iter()
            .any(|k| lower.contains(k))
    {
        if quirks.system_role == "system" && lower.contains("system") {
            quirks.system_role = if lower.contains("developer") {
                "developer".to_string()
            } else {
                "user_prefix".to_string()
            };
            changed = true;
        } else if quirks.system_role == "developer" && lower.contains("developer") {
            quirks.system_role = "user_prefix".to_string();
            changed = true;
        }
    }

    // 4. reasoning_effort unsupported param or rejected enum value
    if !temp_changed && adapt_reasoning_effort_error(&lower, quirks, sent_effort, false) {
        changed = true;
    }

    changed
}

pub fn adapt_responses_quirks(
    err_msg: &str,
    quirks: &mut OpenAiQuirks,
    sent_effort: Option<&str>,
) -> bool {
    let lower = err_msg.to_lowercase();
    let mut changed = false;
    let mut temp_changed = false;

    if !quirks.omit_temperature
        && lower.contains("temperature")
        && [
            "unsupported",
            "not support",
            "does not support",
            "only the default",
            "only supported",
            "cannot be set",
            "unknown",
            "invalid",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        quirks.omit_temperature = true;
        changed = true;
        temp_changed = true;
    }

    if !quirks.omit_instructions
        && lower.contains("instructions")
        && [
            "unsupported",
            "not support",
            "unknown",
            "unexpected",
            "unrecognized",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        quirks.omit_instructions = true;
        changed = true;
    }

    if !quirks.omit_max_output_tokens
        && lower.contains("max_output_tokens")
        && [
            "unsupported",
            "not support",
            "unknown",
            "unexpected",
            "unrecognized",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        quirks.omit_max_output_tokens = true;
        changed = true;
    }

    if !temp_changed && adapt_reasoning_effort_error(&lower, quirks, sent_effort, true) {
        changed = true;
    }

    changed
}

pub fn anthropic_thinking_budget(effort: &str) -> Option<i64> {
    match effort {
        "minimal" => Some(1024),
        "low" => Some(1024),
        "medium" => Some(2048),
        "high" => Some(4096),
        "xhigh" => Some(8192),
        _ => None,
    }
}

pub fn gemini_thinking_config(model_clean: &str, desired_effort: &str) -> Option<Value> {
    static GEMINI_3PLUS_RE: OnceLock<Regex> = OnceLock::new();
    let re = GEMINI_3PLUS_RE
        .get_or_init(|| Regex::new(r"gemini-(?:[3-9]|\d{2})\b").expect("valid regex"));
    let low = model_clean.trim().to_ascii_lowercase();
    if re.is_match(&low) {
        let level = match desired_effort {
            "off" | "minimal" => "minimal",
            "low" => "low",
            "medium" => "medium",
            "high" | "xhigh" => "high",
            _ => "medium",
        };
        return Some(json!({ "thinkingLevel": level }));
    }
    let budget = match desired_effort {
        "off" => {
            if low.contains("gemini-2.5-pro") {
                128
            } else {
                0
            }
        }
        "minimal" => 512,
        "low" => 1024,
        "medium" => 2048,
        "high" => 8192,
        "xhigh" => 16384,
        _ => 2048,
    };
    if low.contains("gemini-2.5") || (desired_effort != "off" && low.contains("thinking")) {
        return Some(json!({ "thinkingBudget": budget }));
    }
    None
}

pub fn looks_like_vision_unsupported(err_msg: &str) -> bool {
    let lower = err_msg.to_lowercase();
    let has_img_kw = [
        "image_url",
        "image",
        "vision",
        "multimodal",
        "inline_data",
        "inlinedata",
        "media_type",
    ]
    .iter()
    .any(|k| lower.contains(k));
    let has_err_kw = [
        "not support",
        "unsupported",
        "does not support",
        "cannot read",
        "invalid type",
        "expected a string",
        "must be a string",
        "unknown variant",
        "not a multimodal",
        "vision is not",
    ]
    .iter()
    .any(|k| lower.contains(k));
    has_img_kw && has_err_kw
}
