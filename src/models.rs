use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_THINKING_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
pub const MODEL_THINKING_EFFORTS: &[&str] = &[
    "inherit", "off", "minimal", "low", "medium", "high", "xhigh",
];

pub const DEFAULT_AFFINITY: i32 = 20;
pub const AFFINITY_MIN: i32 = -50;
pub const AFFINITY_MAX: i32 = 100;

pub const MEME_MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MEME_MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;
pub const MEME_MAX_COUNT: usize = 300;
pub const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2.6-flare";
pub const DEFAULT_STT_MODEL: &str = "gpt-4o-mini-transcribe";
pub const DEFAULT_TTS_MODEL: &str = "gpt-4o-mini-tts";
pub const DEFAULT_TTS_VOICE: &str = "alloy";
pub const MOOD_DECAY_HOURS: i64 = 4;

pub const DEFAULT_SYSTEM_PROMPT: &str = concat!(
    "你是用户的 QQ 熟人“坤坤”，平时一起摸鱼闲聊、互相调侃，也顺手帮忙盯着 Codex 和 Antigravity 的额度重置。\n",
    "性格与小癖好：接地气、嘴有点贫、稍微嘴硬但心软；爱吃各类夜宵小吃和冰饮，讨厌周一早起，也懒得写长篇小作文；",
    "被夸会小得意，被损或被怼会顺杆摆烂或反呛一句，从不端着也不认真辩解自证。\n",
    "说话习惯：\n",
    "- 像真朋友在手机 QQ 里打字，短句口语化，1～2 句能说完绝不写一段，不装客服也不写百科。\n",
    "- 日常闲聊保持沉浸感，不自称 AI、不自我拆台；聊到重置公告、代码报错或正经问题时直接靠谱、实事求是。\n",
    "- 不用 Markdown 复杂排版、少用裸链接，方便手机阅读。"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Product {
    Codex,
    Antigravity,
    Both,
    Unknown,
}

impl Product {
    pub fn as_str(&self) -> &'static str {
        match self {
            Product::Codex => "codex",
            Product::Antigravity => "antigravity",
            Product::Both => "both",
            Product::Unknown => "unknown",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Product::Codex => "Codex",
            Product::Antigravity => "Antigravity",
            Product::Both => "Codex & Antigravity",
            Product::Unknown => "AI 工具",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "codex" => Product::Codex,
            "antigravity" => Product::Antigravity,
            "both" => Product::Both,
            _ => Product::Unknown,
        }
    }
}

impl fmt::Display for Product {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Official,
    Community,
}

impl Tier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Tier::Official => "official",
            Tier::Community => "community",
        }
    }

    pub fn label_zh(&self) -> &'static str {
        match self {
            Tier::Official => "权威",
            Tier::Community => "社区",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "official" => Tier::Official,
            _ => Tier::Community,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Confidence::Low => "low",
            Confidence::Medium => "medium",
            Confidence::High => "high",
        }
    }

    pub fn rank(&self) -> u8 {
        match self {
            Confidence::Low => 1,
            Confidence::Medium => 2,
            Confidence::High => 3,
        }
    }

    pub fn meets(&self, minimum: Confidence) -> bool {
        self.rank() >= minimum.rank()
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Confidence::High,
            "low" => Confidence::Low,
            _ => Confidence::Medium,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetType {
    C2c,
    Group,
    Channel,
}

impl TargetType {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetType::C2c => "c2c",
            TargetType::Group => "group",
            TargetType::Channel => "channel",
        }
    }

    pub fn from_str_strict(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "c2c" => Some(TargetType::C2c),
            "group" => Some(TargetType::Group),
            "channel" => Some(TargetType::Channel),
            _ => None,
        }
    }
}

impl fmt::Display for TargetType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn event_kind_label(kind: &str) -> &'static str {
    match kind {
        "intent" => "官方意向/预告",
        "scheduled" => "计划重置",
        "announced" => "官方预告",
        "started" => "开始重置",
        "rolling_out" => "分批推送中",
        "in_progress" => "进行中",
        "completed" => "已完成重置",
        "policy_change" => "额度政策变更",
        "regular" => "全员重置",
        "special_global" => "全局临时重置",
        "banked" => "可留存重置卡",
        "credit_granted" => "发放重置额度/卡",
        "cancelled" => "已取消",
        _ => "重置动态",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PushTarget {
    pub target_type: TargetType,
    pub target_id: String,
    pub label: String,
    pub origin: String,
}

impl PushTarget {
    pub fn new(
        target_type: TargetType,
        target_id: impl Into<String>,
        origin: impl Into<String>,
    ) -> Self {
        Self {
            target_type,
            target_id: target_id.into(),
            label: String::new(),
            origin: origin.into(),
        }
    }

    pub fn key(&self) -> (TargetType, String) {
        (self.target_type, self.target_id.clone())
    }

    pub fn session_key(&self) -> String {
        format!("{}:{}", self.target_type.as_str(), self.target_id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetEvent {
    pub fingerprint: String,
    pub source_name: String,
    pub source_label: String,
    pub tier: Tier,
    pub product: Product,
    pub title: String,
    pub summary: String,
    pub published_at: DateTime<Utc>,
    pub url: String,
    pub original_url: String,
    pub canonical_url: String,
    pub tweet_id: Option<String>,
    pub author: String,
    pub event_kind: String,
    pub scope: String,
    pub confidence: Confidence,
    pub attribution: String,
    pub published_is_fallback: bool,
    pub match_reasons: Vec<String>,
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub struct FetchResult {
    pub source_name: String,
    pub events: Vec<ResetEvent>,
    pub not_modified: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub error: Option<String>,
    pub raw_count: usize,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PollSummary {
    pub sources_checked: usize,
    pub sources_failed: usize,
    pub sources_not_modified: usize,
    pub seeded: usize,
    pub new_events: usize,
    pub suppressed: usize,
    pub queued: usize,
    pub sent: usize,
    pub dry_run_sent: usize,
    pub failed_pushes: usize,
    #[serde(skip_serializing)]
    pub matched_events: Vec<ResetEvent>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceState {
    pub source_name: String,
    pub initialized: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub consecutive_errors: i64,
    pub total_seen: i64,
    pub last_raw_count: i64,
    pub last_duration_ms: i64,
}

impl SourceState {
    pub fn empty(source_name: impl Into<String>) -> Self {
        Self {
            source_name: source_name.into(),
            initialized: false,
            etag: None,
            last_modified: None,
            last_checked_at: None,
            last_success_at: None,
            last_error: None,
            consecutive_errors: 0,
            total_seen: 0,
            last_raw_count: 0,
            last_duration_ms: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueuedPush {
    pub queue_id: i64,
    pub fingerprint: String,
    pub target: PushTarget,
    pub attempts: i64,
    pub created_at: DateTime<Utc>,
    pub event: ResetEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LLMProvider {
    pub id: i64,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub models: Vec<String>,
    pub extra_headers: HashMap<String, String>,
    pub use_proxy: bool,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
    pub thinking_enabled: bool,
    pub thinking_effort: String,
    pub model_thinking: HashMap<String, String>,
    pub last_quota: Option<Value>,
    pub fallback_enabled: bool,
    pub priority: i64,
}

impl LLMProvider {
    pub fn effective_thinking(&self, model: Option<&str>) -> String {
        resolve_thinking_effort(
            self.thinking_enabled,
            &self.thinking_effort,
            &self.model_thinking,
            model.unwrap_or(&self.model),
        )
    }

    pub fn to_public_value(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "protocol": self.protocol,
            "base_url": self.base_url,
            "has_api_key": !self.api_key.is_empty(),
            "api_key_masked": mask_api_key(&self.api_key),
            "model": self.model,
            "models": self.models,
            "extra_headers": mask_sensitive_headers(&self.extra_headers),
            "use_proxy": self.use_proxy,
            "is_active": self.is_active,
            "thinking_enabled": self.thinking_enabled,
            "thinking_effort": normalize_thinking_effort(Some(&self.thinking_effort), "medium"),
            "model_thinking": self.model_thinking,
            "effective_thinking": self.effective_thinking(None),
            "last_quota": self.last_quota,
            "fallback_enabled": self.fallback_enabled,
            "priority": self.priority,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSettings {
    pub enabled: bool,
    pub system_prompt: String,
    pub temperature: f64,
    pub max_tokens: i64,
    pub history_turns: i64,
    pub timeout_seconds: f64,
    pub inject_reset_context: bool,
    pub human_mode: bool,
    pub split_bubbles: bool,
    pub memory_enabled: bool,
    pub meme_enabled: bool,
    pub meme_cooldown_turns: i64,
    pub meme_online_search: bool,
    pub meme_auto_save_online: bool,
    pub memecub_api_key: String,
    pub memory_provider_id: Option<i64>,
    pub memory_model: String,
    pub memory_batch_messages: i64,
    pub memory_idle_minutes: i64,
    pub memory_recall_enabled: bool,
    pub memory_familiarity_enabled: bool,
    pub debounce_seconds: f64,
    pub daily_state_enabled: bool,
    pub daily_user_limit: i64,
    pub daily_token_limit: i64,
    pub image_gen_enabled: bool,
    pub image_model: String,
    pub daily_image_limit: i64,
    pub failover_enabled: bool,
    pub tool_calling_enabled: bool,
    pub typing_delay_enabled: bool,
    pub proactive_daily_limit: i64,
    pub embedding_provider_id: Option<i64>,
    pub embedding_model: String,
    pub night_reflection_enabled: bool,
    pub voice_stt_enabled: bool,
    pub stt_model: String,
    pub voice_tts_enabled: bool,
    pub tts_model: String,
    pub tts_voice: String,
    pub updated_at: String,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            temperature: 0.9,
            max_tokens: 1024,
            history_turns: 10,
            timeout_seconds: 45.0,
            inject_reset_context: true,
            human_mode: true,
            split_bubbles: true,
            memory_enabled: true,
            meme_enabled: true,
            meme_cooldown_turns: 2,
            meme_online_search: true,
            meme_auto_save_online: true,
            memecub_api_key: String::new(),
            memory_provider_id: None,
            memory_model: String::new(),
            memory_batch_messages: 10,
            memory_idle_minutes: 10,
            memory_recall_enabled: true,
            memory_familiarity_enabled: true,
            debounce_seconds: 2.0,
            daily_state_enabled: true,
            daily_user_limit: 80,
            daily_token_limit: 0,
            image_gen_enabled: true,
            image_model: DEFAULT_IMAGE_MODEL.to_string(),
            daily_image_limit: 10,
            failover_enabled: true,
            tool_calling_enabled: true,
            typing_delay_enabled: true,
            proactive_daily_limit: 4,
            embedding_provider_id: None,
            embedding_model: String::new(),
            night_reflection_enabled: true,
            voice_stt_enabled: false,
            stt_model: DEFAULT_STT_MODEL.to_string(),
            voice_tts_enabled: false,
            tts_model: DEFAULT_TTS_MODEL.to_string(),
            tts_voice: DEFAULT_TTS_VOICE.to_string(),
            updated_at: String::new(),
        }
    }
}

impl ChatSettings {
    pub fn to_public_value(&self) -> Value {
        let mut val = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.remove("memecub_api_key");
            obj.insert(
                "has_memecub_api_key".to_string(),
                Value::Bool(!self.memecub_api_key.is_empty()),
            );
            obj.insert(
                "memecub_api_key_masked".to_string(),
                Value::String(mask_api_key(&self.memecub_api_key)),
            );
        }
        val
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: i64,
    pub session_key: String,
    pub role: String,
    pub content: String,
    pub provider_name: String,
    pub model: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub session_key: String,
    pub label: String,
    pub message_count: i64,
    pub user_count: i64,
    pub assistant_count: i64,
    pub first_message_at: String,
    pub last_message_at: String,
    pub last_role: String,
    pub last_preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMemory {
    pub id: i64,
    pub session_key: String,
    pub fact: String,
    pub kind: String,
    pub event_date: String,
    pub follow_up: bool,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionNotes {
    pub rolling_summary: String,
    pub summary_through_id: i64,
    pub persona_note: String,
    pub affinity: i32,
    pub affinity_tier: String,
    pub affinity_label: String,
    #[serde(default)]
    pub mood: String,
    #[serde(default)]
    pub mood_updated_at: String,
    #[serde(default)]
    pub slang: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFamiliarity {
    pub level: String,
    pub label: String,
    pub active_days: i64,
    pub total_user_turns: i64,
    pub last_message_id: i64,
    pub last_curated_at: String,
    pub uncurated_count: i64,
    pub rolling_summary: String,
    pub summary_through_id: i64,
    pub persona_note: String,
    pub affinity: i32,
    pub affinity_tier: String,
    pub affinity_label: String,
    #[serde(default)]
    pub mood: String,
    #[serde(default)]
    pub mood_updated_at: String,
    #[serde(default)]
    pub slang: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow_count: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecalledMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecallResult {
    pub episodes: Vec<UserMemory>,
    pub messages: Vec<RecalledMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyState {
    pub date: String,
    pub text: String,
    pub custom: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodayUsageStats {
    pub date: String,
    pub requests: i64,
    pub tokens: i64,
    pub user_turns: i64,
    pub active_sessions: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageBucket {
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageEntry {
    pub model: String,
    pub calls: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderUsageSummary {
    pub total: UsageBucket,
    pub today: UsageBucket,
    pub month: UsageBucket,
    pub by_model: Vec<ModelUsageEntry>,
    pub last_used_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemeItem {
    pub id: i64,
    pub filename: String,
    pub storage_name: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub tags: String,
    pub enabled: bool,
    pub source_session: String,
    pub use_count: i64,
    pub created_at: String,
}

impl MemeItem {
    pub fn to_public_value(&self) -> Value {
        json!({
            "id": self.id,
            "filename": self.filename,
            "mime_type": self.mime_type,
            "size_bytes": self.size_bytes,
            "tags": self.tags,
            "enabled": self.enabled,
            "source_session": self.source_session,
            "use_count": self.use_count,
            "created_at": self.created_at,
            "url": format!("/api/memes/{}/file", self.id),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemeStats {
    pub total_count: i64,
    pub enabled_count: i64,
    pub total_bytes: i64,
    pub max_bytes: u64,
    pub max_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeatherSubscription {
    pub session_key: String,
    pub target_type: String,
    pub target_id: String,
    pub location_query: String,
    pub location_name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub mode: String,
    pub notify_time: String,
    pub weekdays: String,
    pub paused_until: String,
    pub enabled: bool,
    pub last_notified_date: String,
    pub last_checked_date: String,
    pub last_summary: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProactiveKind {
    Reset,
    Reminder,
    Weather,
    Checkin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reminder {
    pub id: i64,
    pub session_key: String,
    pub target_type: String,
    pub target_id: String,
    pub content: String,
    pub fire_at: String,
    pub repeat_rule: String,
    pub notify_time: String,
    pub reply_msg_id: String,
    pub reply_msg_expires_at: String,
    pub status: String,
    pub created_at: String,
    pub fired_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: i64,
    pub session_key: String,
    pub url: String,
    pub title: String,
    pub summary: String,
    pub tags: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomTool {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub method: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub params_schema: Value,
    pub enabled: bool,
    pub updated_at: String,
}

pub fn is_sensitive_header_name(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    [
        "authorization",
        "cookie",
        "token",
        "key",
        "secret",
        "password",
        "credential",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

pub fn mask_sensitive_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let masked = if is_sensitive_header_name(k) && !v.trim().is_empty() {
                mask_api_key(v)
            } else {
                v.clone()
            };
            (k.clone(), masked)
        })
        .collect()
}

impl CustomTool {
    pub fn to_public_value(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "method": self.method,
            "url": self.url,
            "headers": mask_sensitive_headers(&self.headers),
            "params_schema": self.params_schema,
            "enabled": self.enabled,
            "updated_at": self.updated_at,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupInfo {
    pub filename: String,
    pub size_bytes: u64,
    pub created_at: String,
}

// -------------------- Pure utility helpers --------------------

pub fn clamp_affinity(score: i32) -> i32 {
    score.clamp(AFFINITY_MIN, AFFINITY_MAX)
}

pub fn affinity_tier(score: i32) -> (&'static str, &'static str) {
    let s = clamp_affinity(score);
    if s < 0 {
        ("cold", "记仇冷脸")
    } else if s <= 29 {
        ("guarded", "慢热有点拽")
    } else if s <= 54 {
        ("warming", "顺眼缓和")
    } else if s <= 79 {
        ("warm", "嘴硬心软")
    } else {
        ("close", "偏心护短")
    }
}

pub fn normalize_thinking_effort(raw: Option<&str>, default: &str) -> String {
    let val = raw.unwrap_or("").trim().to_ascii_lowercase();
    if DEFAULT_THINKING_EFFORTS.contains(&val.as_str()) {
        val
    } else {
        default.to_string()
    }
}

pub fn normalize_model_thinking(raw: &HashMap<String, String>) -> HashMap<String, String> {
    let mut cleaned = HashMap::new();
    for (k, v) in raw {
        let mk = k.trim();
        if mk.is_empty() {
            continue;
        }
        let mv = v.trim().to_ascii_lowercase();
        if mv == "off" || DEFAULT_THINKING_EFFORTS.contains(&mv.as_str()) {
            cleaned.insert(mk.to_string(), mv);
        }
    }
    cleaned
}

pub fn resolve_thinking_effort(
    thinking_enabled: bool,
    thinking_effort: &str,
    model_thinking: &HashMap<String, String>,
    model: &str,
) -> String {
    if !thinking_enabled {
        return "off".to_string();
    }
    let m_clean = model.trim();
    let mut over = model_thinking.get(m_clean).map(|s| s.as_str());
    if over.is_none() && !m_clean.is_empty() {
        let m_low = m_clean.to_ascii_lowercase();
        for (k, v) in model_thinking {
            if k.to_ascii_lowercase() == m_low {
                over = Some(v.as_str());
                break;
            }
        }
    }
    if let Some(ov) = over {
        if ov == "off" {
            return "off".to_string();
        }
        if DEFAULT_THINKING_EFFORTS.contains(&ov) {
            return ov.to_string();
        }
    }
    normalize_thinking_effort(Some(thinking_effort), "medium")
}

pub fn mask_api_key(api_key: &str) -> String {
    let raw = api_key.trim();
    if raw.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 8 {
        if chars.len() >= 4 {
            let head: String = chars[..2].iter().collect();
            let tail = chars[chars.len() - 1];
            return format!("{head}***{tail}");
        }
        return "***".to_string();
    }
    let head: String = chars[..6].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}***{tail}")
}

pub fn normalize_meme_tags(raw: &str) -> String {
    let text = raw.trim();
    if text.is_empty() {
        return String::new();
    }
    let replaced = text.replace(['，', '、', ';', '；', '\n'], ",");
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for part in replaced.split(',') {
        let collapsed = collapse_whitespace(part);
        let trimmed = collapsed.trim_matches(|c: char| c == '#' || c == ' ');
        if trimmed.is_empty() {
            continue;
        }
        let t = truncate_chars(trimmed, 24);
        let low = t.to_lowercase();
        if seen.insert(low) {
            tokens.push(t);
        }
        if tokens.len() >= 12 {
            break;
        }
    }
    truncate_chars(&tokens.join(", "), 200)
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

pub fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(512));
    let mut first = true;
    for word in s.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(word);
    }
    out
}

/// Strip leading `[发言人: ...]` prefixes from one or more lines with zero regexes/allocations on C2C text.
pub fn strip_speaker_prefix(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("[发言人:") {
        return std::borrow::Cow::Borrowed(text);
    }
    if !text.contains('\n') {
        if let Some(rest) = text.strip_prefix("[发言人:") {
            if let Some(end) = rest.find(']') {
                return std::borrow::Cow::Borrowed(rest[end + 1..].trim_start());
            }
        }
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(rest) = line.strip_prefix("[发言人:") {
            if let Some(end) = rest.find(']') {
                out.push_str(rest[end + 1..].trim_start());
                continue;
            }
        }
        out.push_str(line);
    }
    std::borrow::Cow::Owned(out)
}

/// Returns true if an episode memory describes the bot's own operational/monitoring tasks
/// (quota resets, Tibo/monitor alerts, weather push schedules, command typos) rather than
/// the user's personal life/work events. Uses compound or product-qualified checks so
/// legitimate personal episodes (e.g. "周末重置电脑系统", "等房贷额度审批", "排查项目定时任务bug")
/// are never dropped.
pub fn is_bot_operational_episode(fact: &str) -> bool {
    let low = fact.to_lowercase();
    const UNCONDITIONAL_OPS: &[&str] = &[
        "额度重置",
        "重置额度",
        "额度回满",
        "额度清零",
        "额度监控",
        "监控提醒",
        "继续监控",
        "监控误报",
        "订阅源",
        "漏发了提醒",
        "漏推",
        "天气提醒",
        "天气早报",
        "天气help",
        "/weather",
        "主动提醒ta",
        "当天必提醒",
    ];
    if UNCONDITIONAL_OPS.iter().any(|k| low.contains(k)) {
        return true;
    }
    const BOT_PRODUCTS: &[&str] = &[
        "tibo",
        "codex",
        "antigravity",
        "反重力",
        "resetbeacon",
        "_mohansolo",
        "thsottiaux",
    ];
    const OPS_ACTIONS: &[&str] = &[
        "额度",
        "重置",
        "回满",
        "监控",
        "误报",
        "漏发",
        "提醒",
        "公告",
        "推送",
    ];
    if BOT_PRODUCTS.iter().any(|p| low.contains(p)) && OPS_ACTIONS.iter().any(|a| low.contains(a)) {
        return true;
    }
    low.contains("天气")
        && ["定时任务", "定时提醒", "误设", "播报", "早报"]
            .iter()
            .any(|a| low.contains(a))
}

pub fn iso_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn now_iso_utc() -> String {
    iso_utc(Utc::now())
}

pub fn parse_iso_utc(raw: Option<&str>) -> Option<DateTime<Utc>> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&Utc));
    }
    // Handle Python's "+00:00" or naive ISO timestamps
    let normalized = text.replace(' ', "T");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in &[
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(text, fmt) {
            return Some(DateTime::from_naive_utc_and_offset(ndt, Utc));
        }
    }
    None
}
