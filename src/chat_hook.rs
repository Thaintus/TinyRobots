use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::media::ImageInput;
use crate::models::{ChatMessage, UserMemory};
use crate::weather::WeatherReport;

#[derive(Debug, Clone, Default)]
pub struct ResetEventTranslation {
    pub title_zh: Option<String>,
    pub summary_zh: Option<String>,
    pub reset_at_utc: Option<String>,
    pub reset_qualifier: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatReplyData {
    pub text: String,
    pub bubbles: Vec<String>,
    pub provider_name: String,
    pub model: String,
    pub meme_id: Option<i64>,
    pub meme_bytes: Option<Vec<u8>>,
    pub meme_mime: String,
    pub meme_sha256: String,
    pub meme_tags: String,
}

#[derive(Debug, Clone)]
pub struct ChatBackendError {
    pub code: String,
}

impl ChatBackendError {
    pub fn new(code: impl Into<String>) -> Self {
        Self { code: code.into() }
    }
}

impl std::fmt::Display for ChatBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code)
    }
}

impl std::error::Error for ChatBackendError {}

/// Clean abstraction between Phase 3 (QQ/Weather/MonitorService) and Phase 4 (Full AI ChatService).
#[async_trait]
pub trait ChatBackend: Send + Sync {
    async fn reply(
        &self,
        session_key: &str,
        user_text: &str,
        images: Vec<ImageInput>,
    ) -> Result<ChatReplyData, ChatBackendError>;

    async fn draw_image(
        &self,
        session_key: &str,
        prompt: &str,
        source_images: Vec<ImageInput>,
    ) -> Result<ChatReplyData, ChatBackendError>;

    async fn tag_meme_image(&self, image: &ImageInput) -> Result<String, ChatBackendError>;

    #[allow(clippy::too_many_arguments)]
    async fn compose_weather_message(
        &self,
        session_key: &str,
        report: &WeatherReport,
        scene: &str,
        mode: &str,
        notify_time: &str,
        enabled: bool,
        fallback: &str,
    ) -> String;

    async fn compose_proactive_checkin(
        &self,
        _session_key: &str,
        _episode: &UserMemory,
    ) -> Option<String> {
        None
    }

    async fn translate_reset_event(
        &self,
        _title: Option<&str>,
        _summary: Option<&str>,
        _published_at: Option<DateTime<Utc>>,
    ) -> Option<ResetEventTranslation> {
        None
    }

    fn get_recent_images(&self, session_key: &str) -> Vec<ImageInput>;
    fn clear_recent_images(&self, session_key: Option<&str>);
    fn purge_expired_images(&self);
    fn schedule_idle_curation(&self) -> usize;
    fn schedule_session_curation(&self, session_key: &str, messages_override: Vec<ChatMessage>);
}

/// Phase 3 default backend before Phase 4's full LLM engine is wired in.
#[derive(Debug, Default)]
pub struct NoopChatBackend;

#[async_trait]
impl ChatBackend for NoopChatBackend {
    async fn reply(
        &self,
        _session_key: &str,
        _user_text: &str,
        _images: Vec<ImageInput>,
    ) -> Result<ChatReplyData, ChatBackendError> {
        Err(ChatBackendError::new("NO_PROVIDER"))
    }

    async fn draw_image(
        &self,
        _session_key: &str,
        _prompt: &str,
        _source_images: Vec<ImageInput>,
    ) -> Result<ChatReplyData, ChatBackendError> {
        Err(ChatBackendError::new("NO_IMAGE_PROVIDER"))
    }

    async fn tag_meme_image(&self, _image: &ImageInput) -> Result<String, ChatBackendError> {
        Err(ChatBackendError::new("NO_PROVIDER"))
    }

    async fn compose_weather_message(
        &self,
        _session_key: &str,
        _report: &WeatherReport,
        _scene: &str,
        _mode: &str,
        _notify_time: &str,
        _enabled: bool,
        fallback: &str,
    ) -> String {
        fallback.to_string()
    }

    fn get_recent_images(&self, _session_key: &str) -> Vec<ImageInput> {
        Vec::new()
    }

    fn clear_recent_images(&self, _session_key: Option<&str>) {}

    fn purge_expired_images(&self) {}

    fn schedule_idle_curation(&self) -> usize {
        0
    }

    fn schedule_session_curation(&self, _session_key: &str, _messages_override: Vec<ChatMessage>) {}
}
