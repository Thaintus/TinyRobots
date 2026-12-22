use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD as BASE64, STANDARD_NO_PAD as BASE64_NO_PAD};
use base64::Engine;
use chrono::Utc;
use lru::LruCache;
use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::formatter::{
    format_latest_digest, format_local_time, get_zone, render_qq_plain_text,
    strip_all_domains_for_qq,
};
use crate::media::{
    download_image_as_input, looks_like_image_attachment, normalize_attachment_url,
    should_recall_recent_image, ImageInput, MAX_IMAGES_PER_MESSAGE, MAX_IMAGE_BYTES,
};
use crate::models::{truncate_chars, Product, PushTarget, TargetType};
use crate::qq::crypto::constant_time_equals;
use crate::service::MonitorService;
use crate::store::weather::WeatherSubPatch;
use crate::weather::{
    format_weather_policy_summary, format_weather_reply, normalize_notify_time,
    normalize_weather_mode, parse_weather_cmd_weekdays, summarize_day,
};

const CHUNK_MAX_LEN: usize = 950;
const MAX_REPLY_CHUNKS: usize = 3;
const DEBOUNCE_MAX_MESSAGES: usize = 6;

const SAVE_CMDS: &[&str] = &["/save", "/steal", "存图", "存表情", "偷图", "收藏表情"];
const EDIT_ONLY_CMDS: &[&str] = &["/edit", "改图", "修图"];
const DRAW_CMDS: &[&str] = &[
    "/draw", "/img", "/paint", "/画图", "画图", "生图", "/edit", "改图", "修图",
];
const WEATHER_CMDS: &[&str] = &["/weather", "/天气", "天气提醒"];
const CHECKIN_CMDS: &[&str] = &["/checkin", "/惦记", "主动关心", "惦记开关"];
const NICK_CMDS: &[&str] = &["/nick", "/昵称", "改昵称"];
const CLEAR_CMDS: &[&str] = &["/clear", "/new", "/reset", "清空对话", "新对话", "重置对话"];
const TEXT_ONLY_CMDS: &[&str] = &[
    "/help",
    "help",
    "/start",
    "帮助",
    "菜单",
    "/id",
    "id",
    "openid",
    "/subscribe",
    "/sub",
    "订阅",
    "/unsubscribe",
    "/unsub",
    "退订",
    "取消订阅",
    "/latest",
    "latest",
    "最新",
    "最近",
    "/status",
    "status",
    "状态",
    "/check",
    "check",
    "检查",
    "刷新",
    "/models",
    "模型列表",
    "/model",
    "切换模型",
    "/weather",
    "/天气",
    "天气提醒",
    "/checkin",
    "/惦记",
    "主动关心",
    "惦记开关",
    "/nick",
    "/昵称",
    "改昵称",
    "/clear",
    "/new",
    "/reset",
    "清空对话",
    "新对话",
    "重置对话",
];

pub const HELP_TEXT: &str = concat!(
    "直接发文字或图片即可正常聊天与识图！也支持以下指令：\n",
    "• /subscribe — 订阅重置推送\n",
    "• /unsubscribe — 取消订阅\n",
    "• /latest [codex|antigravity] — 查看最近重置记录\n",
    "• /status — 查看各监控源健康状态\n",
    "• /check [口令] — 立即手动拉取一次\n",
    "• /models — 查看已配置的模型供应商\n",
    "• /model [名称或模型ID] — 查看或切换当前模型\n",
    "• /save [标签] — 收藏表情包到斗图库（带图或发图后 3 分钟内发）\n",
    "• /draw <描述> — AI 画图（带图或发图后 3 分钟内发 /edit 可改图）\n",
    "• /weather <地址> [每天|仅雨雪] [工作日|仅周末] [HH:MM] — 开启/查询天气提醒（也可直接聊天口语调整）\n",
    "• /checkin [on|off|状态] — 开启/关闭基于日记的克制主动惦记\n",
    "• /nick <昵称> — 群聊中设置自己的专属称呼（群聊认人）\n",
    "• /clear — 清空当前对话记忆（开启新对话）\n",
    "• /id — 查看当前会话 OpenID\n",
    "• /help — 查看帮助"
);

#[derive(Debug, Clone)]
pub struct AttachmentInfo {
    pub url: String,
    pub content_type: String,
    pub filename: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct IncomingMessage {
    pub target: PushTarget,
    pub text: String,
    pub msg_id: String,
    pub attachments: Vec<AttachmentInfo>,
    pub message_type: i64,
    pub sender_id: String,
    pub sender_name: String,
}

#[derive(Debug, Default)]
pub struct ReplyMeta {
    pub bubbles: Vec<String>,
    pub meme_id: Option<i64>,
    pub meme_bytes: Option<Vec<u8>>,
    pub meme_cache_key: String,
    pub is_generated_image: bool,
}

struct DebounceBatch {
    target: PushTarget,
    texts: Vec<String>,
    attachments: Vec<AttachmentInfo>,
    latest_msg_id: String,
    gen: u64,
    count: usize,
    waiter: Option<JoinHandle<()>>,
}

fn mention_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<@!?\w+>\s*").unwrap())
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)https?://\S+").unwrap())
}

fn qq_face_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<faceType=\d+[^>]*>").unwrap())
}

fn qq_face_ext_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)ext="([^"]+)""#).unwrap())
}

pub fn decode_qq_faces(text: &str) -> String {
    if !text.to_ascii_lowercase().contains("<facetype=") {
        return text.to_string();
    }
    qq_face_re()
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            if let Some(ext_m) = qq_face_ext_re().captures(full) {
                let b64 = ext_m[1].trim();
                let decoded = BASE64
                    .decode(b64.as_bytes())
                    .or_else(|_| BASE64_NO_PAD.decode(b64.trim_end_matches('=').as_bytes()));
                if let Ok(raw) = decoded {
                    if let Ok(info) = serde_json::from_slice::<Value>(&raw) {
                        if let Some(lbl) = info.get("text").and_then(|v| v.as_str()) {
                            let clean = truncate_chars(lbl.trim().trim_start_matches('/'), 16);
                            if !clean.is_empty() {
                                return format!("[表情:{clean}]");
                            }
                        }
                    }
                }
            }
            "[QQ表情]".to_string()
        })
        .into_owned()
}

fn is_bare_non_slash_cmd_allowed(first_low: &str, rest_arg: &str) -> bool {
    if first_low.starts_with('/') {
        return true;
    }
    let rest = rest_arg.trim();
    match first_low {
        "help" | "帮助" | "菜单" | "id" | "openid" | "订阅" | "退订" | "取消订阅" | "status"
        | "状态" | "清空对话" | "新对话" | "重置对话" | "模型列表" => {
            rest.is_empty()
        }
        "latest" | "最新" | "最近" => {
            rest.is_empty()
                || matches!(
                    rest.to_ascii_lowercase().as_str(),
                    "codex" | "c" | "antigravity" | "ag" | "反重力"
                )
        }
        "check" | "检查" | "刷新" => {
            rest.is_empty() || (!rest.contains(char::is_whitespace) && rest.is_ascii())
        }
        "切换模型" | "天气提醒" | "主动关心" | "惦记开关" | "改昵称" => true,
        _ => false,
    }
}

pub fn is_instant_command(text: &str, has_attachments: bool) -> bool {
    let raw = text.trim();
    if raw.is_empty() && !has_attachments {
        return true;
    }
    if raw.is_empty() {
        return false;
    }
    let mut parts = raw.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();
    let has_rest = !rest.is_empty();
    if SAVE_CMDS.contains(&first.as_str()) {
        return true;
    }
    if DRAW_CMDS.contains(&first.as_str())
        && (first.starts_with('/') || has_attachments || has_rest)
    {
        return true;
    }
    if !has_attachments
        && (raw.starts_with('/')
            || (TEXT_ONLY_CMDS.contains(&first.as_str())
                && is_bare_non_slash_cmd_allowed(&first, rest))
            || first.starts_with("/weather+")
            || first.starts_with("/天气+"))
    {
        return true;
    }
    false
}

fn human_image_fail_reply(err: &str) -> &'static str {
    if err.contains("过大") {
        "你这图太大了我这边直接加载裂开了（超过 8MB），截个图或者压小点再甩过来瞅瞅"
    } else if err.contains("超时") {
        "这图转圈半天刷不出来，网抽风了吧，要不过会儿再发一次"
    } else {
        "哎这图我这边裂了打不开，方便重发一张或者截个图不"
    }
}

pub fn split_qq_chunks(text: &str, max_len: usize, max_chunks: usize) -> Vec<String> {
    let clean = text.trim();
    if clean.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= max_len {
        return vec![clean.to_string()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let total = chars.len();
    let min_cut_rel = (max_len * 45) / 100;

    while pos < total {
        let remaining = total - pos;
        if chunks.len() + 1 >= max_chunks {
            if remaining <= max_len {
                let tail: String = chars[pos..].iter().collect();
                chunks.push(tail.trim().to_string());
            } else {
                let keep = max_len.saturating_sub(18);
                let head: String = chars[pos..pos + keep].iter().collect();
                chunks.push(format!("{}…\n（回复较长，已截断）", head.trim_end()));
            }
            break;
        }
        if remaining <= max_len {
            let tail: String = chars[pos..].iter().collect();
            chunks.push(tail.trim().to_string());
            break;
        }

        let window: String = chars[pos..pos + max_len].iter().collect();
        let mut cut_chars = max_len;
        for sep in ["\n\n", "\n", "。", ". "] {
            if let Some(byte_idx) = window.rfind(sep) {
                let rel_chars = window[..byte_idx].chars().count() + sep.chars().count();
                if rel_chars >= min_cut_rel && rel_chars <= max_len {
                    cut_chars = rel_chars;
                    break;
                }
            }
        }
        let piece: String = chars[pos..pos + cut_chars].iter().collect();
        let trimmed = piece.trim().to_string();
        if !trimmed.is_empty() {
            chunks.push(trimmed);
        }
        pos += cut_chars;
        while pos < total && chars[pos].is_whitespace() {
            pos += 1;
        }
    }

    chunks
}

pub fn parse_incoming_message(payload: &Value) -> Option<IncomingMessage> {
    let ev_type = payload.get("t").and_then(|v| v.as_str()).unwrap_or("");
    let d = payload.get("d")?;

    if matches!(ev_type, "FRIEND_ADD" | "GROUP_ADD_ROBOT") {
        let oid = d
            .get("openid")
            .or_else(|| d.get("group_openid"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        info!("QQ Bot event {ev_type}: openid={oid}");
        return None;
    }

    let target = match ev_type {
        "C2C_MESSAGE_CREATE" => {
            let oid = d
                .get("author")
                .and_then(|a| a.get("user_openid").or_else(|| a.get("id")))
                .and_then(|v| v.as_str())?
                .trim();
            if oid.is_empty() {
                return None;
            }
            PushTarget::new(TargetType::C2c, oid, "subscriber")
        }
        "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
            let gid = d.get("group_openid").and_then(|v| v.as_str())?.trim();
            if gid.is_empty() {
                return None;
            }
            PushTarget::new(TargetType::Group, gid, "subscriber")
        }
        "AT_MESSAGE_CREATE" | "MESSAGE_CREATE" => {
            let cid = d.get("channel_id").and_then(|v| v.as_str())?.trim();
            if cid.is_empty() {
                return None;
            }
            PushTarget::new(TargetType::Channel, cid, "subscriber")
        }
        _ => return None,
    };

    let raw_content = d.get("content").and_then(|v| v.as_str()).unwrap_or("");
    let no_mention = mention_re().replace_all(raw_content, "");
    let decoded = decode_qq_faces(&no_mention).trim().to_string();

    let msg_id = d
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let message_type = d.get("message_type").and_then(|v| v.as_i64()).unwrap_or(0);

    let mut attachments = Vec::new();
    if let Some(arr) = d.get("attachments").and_then(|v| v.as_array()) {
        for att in arr {
            let Some(obj) = att.as_object() else {
                continue;
            };
            let raw_u = obj.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let url = normalize_attachment_url(raw_u);
            if url.is_empty() {
                continue;
            }
            attachments.push(AttachmentInfo {
                url,
                content_type: obj
                    .get("content_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                filename: obj
                    .get("filename")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                size: obj.get("size").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            });
        }
    }

    let author = d.get("author");
    let sender_id = match ev_type {
        "C2C_MESSAGE_CREATE" => author
            .and_then(|a| a.get("user_openid").or_else(|| a.get("id")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => author
            .and_then(|a| {
                a.get("member_openid")
                    .or_else(|| a.get("id"))
                    .or_else(|| a.get("user_openid"))
            })
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        _ => author
            .and_then(|a| {
                a.get("id")
                    .or_else(|| a.get("member_openid"))
                    .or_else(|| a.get("user_openid"))
            })
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
    };
    let sender_name = d
        .get("member")
        .and_then(|m| m.get("nick"))
        .or_else(|| author.and_then(|a| a.get("nick")))
        .or_else(|| author.and_then(|a| a.get("username")))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 24))
        .unwrap_or_default();

    Some(IncomingMessage {
        target,
        text: decoded,
        msg_id,
        attachments,
        message_type,
        sender_id,
        sender_name,
    })
}

pub struct CommandHandler {
    service: Arc<MonitorService>,
    bubble_delay: bool,
    debounce_enabled: bool,
    skip_ssrf_for_test: bool,
    seen_msgs: StdMutex<LruCache<String, ()>>,
    debounce_batches: AsyncMutex<HashMap<String, DebounceBatch>>,
    media_client: Client,
}

impl CommandHandler {
    pub fn new(service: Arc<MonitorService>, bubble_delay: bool, debounce_enabled: bool) -> Self {
        let media_client = service.direct_no_redir_client.clone();
        Self {
            service,
            bubble_delay,
            debounce_enabled,
            skip_ssrf_for_test: false,
            seen_msgs: StdMutex::new(LruCache::new(NonZeroUsize::new(256).unwrap())),
            debounce_batches: AsyncMutex::new(HashMap::new()),
            media_client,
        }
    }

    pub fn with_skip_ssrf_for_test(mut self, skip: bool) -> Self {
        self.skip_ssrf_for_test = skip;
        self
    }

    pub async fn close(&self) {
        let mut batches = self.debounce_batches.lock().await;
        for (_, mut b) in batches.drain() {
            if let Some(h) = b.waiter.take() {
                h.abort();
            }
        }
    }

    fn mark_msg_seen(&self, msg_id: &str) -> bool {
        if msg_id.is_empty() {
            return false;
        }
        let mut cache = self.seen_msgs.lock().unwrap_or_else(|e| e.into_inner());
        if cache.contains(msg_id) {
            return true;
        }
        cache.put(msg_id.to_string(), ());
        false
    }

    fn check_token(&self, provided: &str) -> bool {
        let expected = self.service.config.qq.subscribe_token.trim();
        if expected.is_empty() {
            return true;
        }
        constant_time_equals(expected, provided.trim())
    }

    pub async fn handle_dispatch(self: &Arc<Self>, payload: Value) {
        let Some(msg) = parse_incoming_message(&payload) else {
            return;
        };
        if self.mark_msg_seen(&msg.msg_id) {
            return;
        }

        let session_key = msg.target.session_key();
        let has_atts = !msg.attachments.is_empty();
        let debounce_sec = if self.debounce_enabled {
            self.service
                .store
                .get_chat_settings()
                .map(|s| s.debounce_seconds)
                .unwrap_or(0.0)
        } else {
            0.0
        };

        if debounce_sec <= 0.0 || is_instant_command(&msg.text, has_atts) {
            let first = msg
                .text
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !has_atts && CLEAR_CMDS.contains(&first.as_str()) {
                let mut batches = self.debounce_batches.lock().await;
                if let Some(mut old) = batches.remove(&session_key) {
                    if let Some(h) = old.waiter.take() {
                        h.abort();
                    }
                }
            }
            self.process_and_reply(
                msg.target,
                &msg.text,
                &msg.attachments,
                &msg.msg_id,
                &msg.sender_id,
                &msg.sender_name,
                false,
            )
            .await;
            return;
        }

        // Merge into per-session debounce batch
        let speaker_line = if !msg.text.trim().is_empty() {
            self.format_group_speaker_line(
                &msg.target,
                &msg.sender_id,
                &msg.sender_name,
                msg.text.trim(),
            )
        } else if !msg.attachments.is_empty()
            && matches!(
                msg.target.target_type,
                TargetType::Group | TargetType::Channel
            )
        {
            self.format_group_speaker_line(
                &msg.target,
                &msg.sender_id,
                &msg.sender_name,
                "（发了一张图片）",
            )
        } else {
            String::new()
        };
        let (should_flush_now, wait_gen) = {
            let mut batches = self.debounce_batches.lock().await;
            let batch = batches
                .entry(session_key.clone())
                .or_insert_with(|| DebounceBatch {
                    target: msg.target.clone(),
                    texts: Vec::new(),
                    attachments: Vec::new(),
                    latest_msg_id: msg.msg_id.clone(),
                    gen: 0,
                    count: 0,
                    waiter: None,
                });
            if let Some(h) = batch.waiter.take() {
                h.abort();
            }
            if !speaker_line.is_empty() {
                batch.texts.push(speaker_line);
            }
            for att in msg.attachments {
                if batch.attachments.len() < MAX_IMAGES_PER_MESSAGE * 2 {
                    batch.attachments.push(att);
                }
            }
            if !msg.msg_id.is_empty() {
                batch.latest_msg_id = msg.msg_id;
            }
            batch.count += 1;
            batch.gen += 1;
            let cur_gen = batch.gen;
            if batch.count >= DEBOUNCE_MAX_MESSAGES {
                (true, cur_gen)
            } else {
                let handler = Arc::clone(self);
                let sk = session_key.clone();
                let dur = Duration::from_secs_f64(debounce_sec);
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(dur).await;
                    handler.flush_debounce_batch(&sk, cur_gen).await;
                });
                batch.waiter = Some(handle);
                (false, cur_gen)
            }
        };

        if should_flush_now {
            self.flush_debounce_batch(&session_key, wait_gen).await;
        }
    }

    async fn flush_debounce_batch(&self, session_key: &str, expected_gen: u64) {
        let maybe_batch = {
            let mut batches = self.debounce_batches.lock().await;
            match batches.get(session_key) {
                Some(b) if b.gen == expected_gen => batches.remove(session_key),
                _ => None,
            }
        };
        let Some(batch) = maybe_batch else {
            return;
        };
        let merged_text = batch.texts.join("\n");
        let already_prefixed = matches!(
            batch.target.target_type,
            TargetType::Group | TargetType::Channel
        );
        self.process_and_reply(
            batch.target,
            &merged_text,
            &batch.attachments,
            &batch.latest_msg_id,
            "",
            "",
            already_prefixed,
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_and_reply(
        &self,
        target: PushTarget,
        text: &str,
        attachments: &[AttachmentInfo],
        msg_id: &str,
        sender_id: &str,
        sender_name: &str,
        already_prefixed: bool,
    ) {
        let mut meta = ReplyMeta::default();
        let reply = self
            .handle_command_with_sender(
                &target,
                text,
                attachments,
                sender_id,
                sender_name,
                already_prefixed,
                &mut meta,
            )
            .await;
        if reply.is_empty() && meta.meme_id.is_none() && meta.meme_bytes.is_none() {
            return;
        }
        self.send_reply_safe(&target, &reply, msg_id, meta).await;
    }

    fn member_label_key(target: &PushTarget, sender_id: &str) -> String {
        format!("member:{}:{}", target.target_id.trim(), sender_id.trim())
    }

    pub fn resolve_group_speaker_label(
        &self,
        target: &PushTarget,
        sender_id: &str,
        sender_name: &str,
    ) -> Option<String> {
        if !matches!(target.target_type, TargetType::Group | TargetType::Channel) {
            return None;
        }
        let sid = sender_id.trim();
        if !sid.is_empty() {
            let key = Self::member_label_key(target, sid);
            if let Ok(Some(nick)) = self.service.store.get_session_label(&key) {
                return Some(nick);
            }
        }
        let sname = sender_name.trim();
        if !sname.is_empty() {
            return Some(truncate_chars(sname, 20));
        }
        if !sid.is_empty() {
            let chars: Vec<char> = sid.chars().collect();
            let suffix: String = if chars.len() > 4 {
                chars[chars.len() - 4..].iter().collect()
            } else {
                sid.to_string()
            };
            return Some(format!("成员-{suffix}"));
        }
        None
    }

    fn format_group_speaker_line(
        &self,
        target: &PushTarget,
        sender_id: &str,
        sender_name: &str,
        text: &str,
    ) -> String {
        let clean = text.trim();
        if let Some(label) = self.resolve_group_speaker_label(target, sender_id, sender_name) {
            if clean.is_empty() {
                format!("[发言人: {label}]")
            } else {
                format!("[发言人: {label}] {clean}")
            }
        } else {
            clean.to_string()
        }
    }

    async fn download_image_attachments(
        &self,
        attachments: &[AttachmentInfo],
        allow_gif_first_frame: bool,
    ) -> (Vec<ImageInput>, Vec<String>, usize) {
        let img_atts: Vec<&AttachmentInfo> = attachments
            .iter()
            .filter(|a| looks_like_image_attachment(&a.content_type, &a.filename, &a.url))
            .collect();
        let extra_dropped = img_atts.len().saturating_sub(MAX_IMAGES_PER_MESSAGE);
        let mut futs = Vec::new();
        for att in img_atts.into_iter().take(MAX_IMAGES_PER_MESSAGE) {
            let client = self.media_client.clone();
            let url = att.url.clone();
            let ct = att.content_type.clone();
            let fname = att.filename.clone();
            let skip_ssrf = self.skip_ssrf_for_test;
            futs.push(async move {
                download_image_as_input(
                    &client,
                    &url,
                    &ct,
                    &fname,
                    MAX_IMAGE_BYTES,
                    20.0,
                    allow_gif_first_frame,
                    skip_ssrf,
                )
                .await
            });
        }
        let results = futures_util::future::join_all(futs).await;
        let mut images = Vec::new();
        let mut errors = Vec::new();
        for res in results {
            match res {
                Ok(img) => images.push(img),
                Err(e) => errors.push(e.to_string()),
            }
        }
        (images, errors, extra_dropped)
    }

    pub async fn handle_command(
        &self,
        target: &PushTarget,
        text: &str,
        attachments: &[AttachmentInfo],
        out_meta: &mut ReplyMeta,
    ) -> String {
        self.handle_command_with_sender(target, text, attachments, "", "", false, out_meta)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_command_with_sender(
        &self,
        target: &PushTarget,
        text: &str,
        attachments: &[AttachmentInfo],
        sender_id: &str,
        sender_name: &str,
        already_prefixed: bool,
        out_meta: &mut ReplyMeta,
    ) -> String {
        let raw = text.trim();
        let session_key = target.session_key();
        let settings = self.service.store.get_chat_settings().unwrap_or_default();

        // 0. Empty message
        if raw.is_empty() && attachments.is_empty() {
            return if settings.human_mode {
                "嗯？找我啥事呀（发 /help 可看指令）".to_string()
            } else {
                HELP_TEXT.to_string()
            };
        }

        let mut split_iter = raw.splitn(2, char::is_whitespace);
        let first_raw = split_iter.next().unwrap_or("");
        let first_low = first_raw.to_ascii_lowercase();
        let rest_arg = split_iter.next().unwrap_or("").trim();

        // 1. /save (allowed with attachments)
        if SAVE_CMDS.contains(&first_low.as_str()) {
            return self
                .handle_save_meme(&session_key, rest_arg, attachments)
                .await;
        }

        // 2. /draw & /edit (allowed with attachments)
        if DRAW_CMDS.contains(&first_low.as_str())
            && (first_low.starts_with('/') || !attachments.is_empty() || !rest_arg.is_empty())
        {
            return self
                .handle_draw_cmd(&session_key, &first_low, rest_arg, attachments, out_meta)
                .await;
        }

        // Attachment barrier: commands 3..14 only match when there are NO attachments
        if !raw.is_empty() && attachments.is_empty() {
            let allow_bare = is_bare_non_slash_cmd_allowed(&first_low, rest_arg);
            // 3. Help
            if allow_bare
                && matches!(
                    first_low.as_str(),
                    "/help" | "help" | "/start" | "帮助" | "菜单"
                )
            {
                return HELP_TEXT.to_string();
            }

            // 4. /id
            if allow_bare && matches!(first_low.as_str(), "/id" | "id" | "openid") {
                let env_key = match target.target_type {
                    TargetType::C2c => "QQ_C2C_OPENIDS",
                    TargetType::Group => "QQ_GROUP_OPENIDS",
                    TargetType::Channel => "QQ_CHANNEL_IDS",
                };
                return format!(
                    "当前会话类型：{}\nOpenID / ID：{}\n如需静态写入 .env，可填入 {env_key}。",
                    target.target_type, target.target_id
                );
            }

            // 5. /subscribe
            if allow_bare && matches!(first_low.as_str(), "/subscribe" | "/sub" | "订阅") {
                if !self.service.config.qq.allow_self_subscribe {
                    return "管理员已关闭自助订阅，请发送 /id 获取 OpenID 交由管理员配置。"
                        .to_string();
                }
                return match self.service.store.add_subscriber(
                    target.target_type,
                    &target.target_id,
                    "",
                ) {
                    Ok(true) => {
                        "订阅成功！后续检测到 Codex / Antigravity 额度重置时会第一时间通知你。"
                            .to_string()
                    }
                    Ok(false) => "你已经在订阅列表中啦，无需重复订阅。".to_string(),
                    Err(e) => format!("订阅失败：{e}"),
                };
            }

            // 6. /unsubscribe
            if allow_bare
                && matches!(
                    first_low.as_str(),
                    "/unsubscribe" | "/unsub" | "退订" | "取消订阅"
                )
            {
                return match self
                    .service
                    .store
                    .remove_subscriber(target.target_type, &target.target_id)
                {
                    Ok(true) => {
                        "已取消动态订阅。若管理员在 .env 静态配置了你的 OpenID，请一并移除。"
                            .to_string()
                    }
                    Ok(false) => {
                        "当前未在动态订阅列表中。若仍在静态配置里，请从 .env 移除对应 OpenID。"
                            .to_string()
                    }
                    Err(e) => format!("退订失败：{e}"),
                };
            }

            // 7. /latest
            if allow_bare && matches!(first_low.as_str(), "/latest" | "latest" | "最新" | "最近")
            {
                let arg_low = rest_arg
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let prod = match arg_low.as_str() {
                    "codex" | "c" => Some(Product::Codex),
                    "antigravity" | "ag" | "反重力" => Some(Product::Antigravity),
                    _ => None,
                };
                let events = self
                    .service
                    .store
                    .get_latest_events(prod, 5, false)
                    .unwrap_or_default();
                return format_latest_digest(
                    &events,
                    &self.service.config.app.timezone,
                    &self.service.config.qq.url_mode,
                );
            }

            // 8. /status
            if allow_bare && matches!(first_low.as_str(), "/status" | "status" | "状态") {
                return self.build_status_text();
            }

            // 9. /check
            if allow_bare && matches!(first_low.as_str(), "/check" | "check" | "检查" | "刷新")
            {
                let tok = rest_arg.split_whitespace().next().unwrap_or("");
                if !self.check_token(tok) {
                    return "口令不正确，无法触发手动检查。用法：/check <口令>".to_string();
                }
                let s = self.service.poll_once(true, false, false, None).await;
                return format!(
                    "手动拉取完成：检查 {} 个源（304 跳过 {}，失败 {}）；新命中 {} 条，基线收录 {} 条，去重抑制 {} 条，成功发送 {} 条。",
                    s.sources_checked,
                    s.sources_not_modified,
                    s.sources_failed,
                    s.new_events,
                    s.seeded,
                    s.suppressed,
                    s.sent + s.dry_run_sent
                );
            }

            // 10. /clear
            if allow_bare && CLEAR_CMDS.contains(&first_low.as_str()) {
                let snap = if settings.memory_enabled {
                    self.service
                        .store
                        .get_uncurated_messages(&session_key, 40)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let deleted = self
                    .service
                    .store
                    .clear_chat_history(Some(&session_key))
                    .unwrap_or(0);
                self.service.chat.clear_recent_images(Some(&session_key));
                if snap.len() >= 2 {
                    self.service
                        .chat
                        .schedule_session_curation(&session_key, snap);
                }
                return format!("已清空本会话 {deleted} 条上下文记录，开启全新对话。");
            }

            // 11. /models
            if allow_bare && matches!(first_low.as_str(), "/models" | "模型列表") {
                return self.build_models_text();
            }

            // 12. /model
            if matches!(first_low.as_str(), "/model" | "切换模型") {
                return self.handle_model_cmd(rest_arg);
            }

            // 13. /weather
            if WEATHER_CMDS.contains(&first_low.as_str())
                || first_low.starts_with("/weather+")
                || first_low.starts_with("/天气+")
            {
                let combined_arg =
                    if first_low.starts_with("/weather+") || first_low.starts_with("/天气+") {
                        let after = first_raw
                            .split_once('+')
                            .map(|(_, tail)| tail)
                            .unwrap_or("");
                        if rest_arg.is_empty() {
                            after.to_string()
                        } else {
                            format!("{after} {rest_arg}")
                        }
                    } else {
                        rest_arg.to_string()
                    };
                let reply = self
                    .handle_weather_cmd(target, &session_key, &combined_arg)
                    .await;
                let model_tag = if reply.contains("实况：") {
                    "weather"
                } else {
                    "weather_cmd"
                };
                let _ =
                    self.service
                        .store
                        .append_chat_message(&session_key, "user", raw, "", "", 2000);
                let _ = self.service.store.append_chat_message(
                    &session_key,
                    "assistant",
                    &reply,
                    "天气",
                    model_tag,
                    2000,
                );
                return reply;
            }

            // 13b. /checkin (Item 4: opt-in proactive follow-up check-in)
            if CHECKIN_CMDS.contains(&first_low.as_str()) {
                return self.handle_checkin_cmd(&session_key, rest_arg);
            }

            // 13c. /nick (Item 6: group member display nickname)
            if NICK_CMDS.contains(&first_low.as_str()) {
                return self.handle_nick_cmd(target, sender_id, sender_name, rest_arg);
            }

            // 14. Unknown slash command
            if raw.starts_with('/') {
                return "未识别的指令。发送 /help 查看可用命令，或直接发送文字/图片与我聊天。"
                    .to_string();
            }
        }

        // Natural multimodal chat (with group speaker attribution when applicable)
        let chat_input = if already_prefixed {
            raw.to_string()
        } else if !raw.is_empty() {
            self.format_group_speaker_line(target, sender_id, sender_name, raw)
        } else if !attachments.is_empty()
            && matches!(target.target_type, TargetType::Group | TargetType::Channel)
        {
            self.format_group_speaker_line(target, sender_id, sender_name, "（发了一张图片）")
        } else {
            String::new()
        };
        self.handle_natural_chat(&session_key, &chat_input, attachments, &settings, out_meta)
            .await
    }

    fn handle_checkin_cmd(&self, session_key: &str, rest_arg: &str) -> String {
        let low = rest_arg.trim().to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "on" | "开启" | "开" | "1" | "true" | "启用" | "打开"
        ) {
            return match self.service.store.set_checkin_enabled(session_key, true) {
                Ok(_) => {
                    let mem_on = self
                        .service
                        .store
                        .get_chat_settings()
                        .map(|s| s.memory_enabled)
                        .unwrap_or(true);
                    let suffix = if mem_on {
                        ""
                    } else {
                        "\n（提示：当前长期记忆开关为关闭状态，建议在控制台开启以便自动提取待跟进事项）"
                    };
                    format!(
                        "已开启【克制主动惦记】。你之后聊到需要跟进的事（面试、看病、考试等），我会在合适时间主动轻问一句（白天 10:00–21:30、静默时段不打扰、间隔至少 36 小时）。发 /checkin off 可随时关闭。{suffix}"
                    )
                }
                Err(e) => format!("开启主动惦记失败：{e}"),
            };
        }
        if matches!(
            low.as_str(),
            "off" | "关闭" | "关" | "0" | "false" | "停止" | "禁用" | "取消"
        ) {
            return match self.service.store.set_checkin_enabled(session_key, false) {
                Ok(_) => "已关闭【克制主动惦记】，之后不会再主动发惦记消息（发 /checkin on 可随时重开）。"
                    .to_string(),
                Err(e) => format!("关闭主动惦记失败：{e}"),
            };
        }

        let (enabled, last_at, pending_followups) = self
            .service
            .store
            .get_checkin_status(session_key)
            .unwrap_or((false, String::new(), 0));
        let state = if enabled { "已开启" } else { "未开启" };
        let last_part = if last_at.is_empty() {
            "暂无主动惦记记录".to_string()
        } else if let Some(dt) = crate::models::parse_iso_utc(Some(&last_at)) {
            format!(
                "上次惦记：{}",
                format_local_time(dt, &self.service.config.app.timezone)
            )
        } else {
            format!("上次惦记：{last_at}")
        };
        format!(
            "当前【克制主动惦记】状态：{state}（待跟进日记 {pending_followups} 条，{last_part}）。\n发送 /checkin on 开启，或 /checkin off 关闭。"
        )
    }

    fn handle_nick_cmd(
        &self,
        target: &PushTarget,
        sender_id: &str,
        sender_name: &str,
        rest_arg: &str,
    ) -> String {
        if !matches!(target.target_type, TargetType::Group | TargetType::Channel) {
            return "私聊无需认人，你平时直接告诉我怎么称呼你就行；在群聊里发送 /nick <昵称> 可设置你的群内专属称呼。".to_string();
        }
        let sid = sender_id.trim();
        if sid.is_empty() {
            return "未能识别当前发言人的成员 ID，暂时无法设置群内称呼。".to_string();
        }
        let clean = rest_arg.trim();
        let key = Self::member_label_key(target, sid);
        if clean.is_empty() {
            let cur = self
                .resolve_group_speaker_label(target, sid, sender_name)
                .unwrap_or_else(|| "未设置".to_string());
            return format!(
                "你在本群当前的识别称呼是：{cur}\n发送 /nick <新昵称> 可修改，发 /nick 清除 可恢复默认。"
            );
        }
        if matches!(
            clean.to_ascii_lowercase().as_str(),
            "清除" | "清空" | "重置" | "clear" | "reset"
        ) {
            return match self.service.store.set_session_label(&key, "") {
                Ok(_) => "已清除你的自定义群内称呼，将恢复默认识别。".to_string(),
                Err(e) => format!("清除称呼失败：{e}"),
            };
        }
        let nick = truncate_chars(clean, 20);
        match self.service.store.set_session_label(&key, &nick) {
            Ok(saved) => format!("记住啦！以后在这个群里我都认得你是「{saved}」。"),
            Err(e) => format!("保存称呼失败：{e}"),
        }
    }

    async fn handle_save_meme(
        &self,
        session_key: &str,
        tags_arg: &str,
        attachments: &[AttachmentInfo],
    ) -> String {
        let mut errors: Vec<String> = Vec::new();
        let images: Vec<ImageInput> = if !attachments.is_empty() {
            let (imgs, errs, _) = self.download_image_attachments(attachments, false).await;
            errors = errs;
            imgs
        } else {
            self.service.chat.get_recent_images(session_key)
        };

        if images.is_empty() {
            if !errors.is_empty() {
                return format!("图片下载失败，未能收藏：{}", errors[0]);
            }
            return "请带图片发送 /save [标签]，或在发图后 3 分钟内发 /save [标签] 收藏到斗图库。"
                .to_string();
        }

        let has_provider = self
            .service
            .store
            .get_active_provider()
            .ok()
            .flatten()
            .is_some();
        let mut saved_notes: Vec<String> = Vec::new();
        for img in images.into_iter().take(MAX_IMAGES_PER_MESSAGE) {
            let Ok(raw_bytes) = img.decode_bytes() else {
                errors.push("图片解码失败".to_string());
                continue;
            };
            let mut tags = tags_arg.trim().to_string();
            if tags.is_empty() && has_provider {
                if let Ok(auto_tags) = self.service.chat.tag_meme_image(&img).await {
                    tags = auto_tags;
                }
            }
            let store_bg = self.service.store.clone();
            let mime_bg = img.mime_type.clone();
            let fname_bg = img.filename.clone();
            let tags_bg = tags.clone();
            let skey_bg = session_key.to_string();
            let add_res = tokio::task::spawn_blocking(move || {
                store_bg.add_meme(&raw_bytes, &mime_bg, &fname_bg, &tags_bg, true, &skey_bg)
            })
            .await;
            match add_res {
                Ok(Ok((item, created))) => {
                    let act = if created {
                        "已收藏"
                    } else {
                        "已存在(已更新标签)"
                    };
                    let t_part = if !item.tags.is_empty() {
                        format!("（{}）", item.tags)
                    } else {
                        String::new()
                    };
                    saved_notes.push(format!("{act} #{}{t_part}", item.id));
                }
                Ok(Err(e)) => errors.push(e.to_string()),
                Err(e) => errors.push(e.to_string()),
            }
        }
        if saved_notes.is_empty() {
            return format!(
                "收藏失败：{}",
                errors.first().map(String::as_str).unwrap_or("未知错误")
            );
        }
        let mut msg = format!("表情包{}", saved_notes.join("；"));
        if !errors.is_empty() {
            msg.push_str(&format!("（另有 {} 张失败：{}）", errors.len(), errors[0]));
        }
        msg
    }

    async fn handle_draw_cmd(
        &self,
        session_key: &str,
        cmd_low: &str,
        prompt: &str,
        attachments: &[AttachmentInfo],
        out_meta: &mut ReplyMeta,
    ) -> String {
        let is_edit_only = EDIT_ONLY_CMDS.contains(&cmd_low);
        if prompt.trim().is_empty() {
            return if is_edit_only {
                "用法：带图发送 /edit <修改要求>，或在发图后 3 分钟内发 /edit <修改要求>"
                    .to_string()
            } else {
                "用法：/draw <画面描述>（带图发送可直接改图）".to_string()
            };
        }

        let mut source_images: Vec<ImageInput> = Vec::new();
        if !attachments.is_empty() {
            let (imgs, errs, _) = self.download_image_attachments(attachments, true).await;
            if imgs.is_empty() && !errs.is_empty() {
                return format!("参考图下载失败：{}", errs[0]);
            }
            source_images = imgs;
        } else if is_edit_only || should_recall_recent_image(prompt) {
            source_images = self.service.chat.get_recent_images(session_key);
        }

        if is_edit_only && source_images.is_empty() {
            return "没找到要改的图哦，请带图发 /edit <要求>，或发完图 3 分钟内再来改图。"
                .to_string();
        }

        match self
            .service
            .chat
            .draw_image(session_key, prompt, source_images)
            .await
        {
            Ok(reply) => {
                out_meta.meme_bytes = reply.meme_bytes;
                out_meta.meme_cache_key.clear();
                out_meta.is_generated_image = true;
                reply.text
            }
            Err(err) => match err.code.as_str() {
                "IMAGE_GEN_DISABLED" => {
                    "画图功能当前已关闭，请在 Web 控制台聊天设置里开启。".to_string()
                }
                "NO_IMAGE_PROVIDER" => {
                    "尚未配置支持画图的 OpenAI 兼容供应商，请先在 Web 控制台配置。".to_string()
                }
                "DAILY_IMAGE_LIMIT" => "今天画图额度用完啦，明天再画吧～".to_string(),
                "DAILY_TOKEN_LIMIT" => "今天全站 Token 预算已达上限，明天再来画吧～".to_string(),
                other => format!("画图失败：{}", truncate_chars(other, 200)),
            },
        }
    }

    fn build_status_text(&self) -> String {
        let enabled = self.service.get_enabled_sources();
        let targets = self.service.get_push_targets();
        let pending = self.service.store.count_pending_pushes().unwrap_or(0);
        let chat_s = self.service.store.get_chat_settings().unwrap_or_default();
        let active_p = self.service.store.get_active_provider().ok().flatten();
        let states = self.service.store.list_source_states().unwrap_or_default();

        let chat_desc = match (chat_s.enabled, active_p) {
            (true, Some(p)) => format!("已开启（{} / {}）", p.name, p.model),
            (true, None) => "已开启（未配置供应商）".to_string(),
            (false, _) => "已关闭".to_string(),
        };

        let mut lines = vec![
            format!(
                "监控运行中：启用 {} 个源 | 推送目标 {} 个 | 待重试 {} 条",
                enabled.len(),
                targets.len(),
                pending
            ),
            format!("AI 聊天：{chat_desc}"),
        ];
        for src in &enabled {
            let desc = match states.get(&src.name) {
                None => "尚未检查".to_string(),
                Some(st) if st.last_checked_at.is_none() => "尚未检查".to_string(),
                Some(st) if st.consecutive_errors > 0 => format!(
                    "异常(连续{}次) - {}",
                    st.consecutive_errors,
                    truncate_chars(st.last_error.as_deref().unwrap_or(""), 45)
                ),
                Some(st) => {
                    let ts = st
                        .last_success_at
                        .map(|d| format_local_time(d, &self.service.config.app.timezone))
                        .unwrap_or_else(|| "-".to_string());
                    format!("正常({ts}, {}ms)", st.last_duration_ms)
                }
            };
            lines.push(format!("• {}：{desc}", src.label));
        }
        truncate_chars(&lines.join("\n"), CHUNK_MAX_LEN)
    }

    fn build_models_text(&self) -> String {
        let providers = self.service.store.list_providers().unwrap_or_default();
        if providers.is_empty() {
            return "暂未配置任何模型供应商，请先在 Web 控制台添加。".to_string();
        }
        let mut lines = vec!["已配置的模型供应商：".to_string()];
        for p in providers {
            let cur = if p.is_active { " [当前]" } else { "" };
            let mut line = format!("• {}{} ({})：{}", p.name, cur, p.protocol, p.model);
            let extras: Vec<&str> = p
                .models
                .iter()
                .filter(|m| m.as_str() != p.model.as_str())
                .take(6)
                .map(String::as_str)
                .collect();
            if !extras.is_empty() {
                line.push_str(&format!(" | 备选：{}", extras.join(", ")));
            }
            lines.push(line);
        }
        truncate_chars(&lines.join("\n"), CHUNK_MAX_LEN)
    }

    fn handle_model_cmd(&self, rest_arg: &str) -> String {
        if rest_arg.trim().is_empty() {
            return match self.service.store.get_active_provider().ok().flatten() {
                Some(p) => format!(
                    "当前模型：{} / {}（协议：{}，思考：{}）",
                    p.name,
                    p.model,
                    p.protocol,
                    p.effective_thinking(None)
                ),
                None => "尚未启用任何模型供应商，请先在 Web 控制台添加。".to_string(),
            };
        }

        let need_tok = !self.service.config.qq.subscribe_token.trim().is_empty();
        let query = if need_tok {
            let parts: Vec<&str> = rest_arg.split_whitespace().collect();
            if parts.len() < 2 || !self.check_token(parts[parts.len() - 1]) {
                return "切换模型需要口令：/model <名称或模型ID> <口令>".to_string();
            }
            parts[..parts.len() - 1].join(" ")
        } else {
            rest_arg.trim().to_string()
        };

        let providers = self.service.store.list_providers().unwrap_or_default();
        if providers.is_empty() {
            return "尚未配置任何模型供应商，请先在 Web 控制台添加。".to_string();
        }

        // Priority 1: provider name match
        if let Some(p) = providers
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(&query))
        {
            if let Ok(Some(act)) = self.service.store.set_active_provider(p.id, None) {
                return format!("已切换到供应商：{} / {}", act.name, act.model);
            }
        }
        // Priority 2: provider default model or models list match
        for p in &providers {
            if p.model.eq_ignore_ascii_case(&query) {
                if let Ok(Some(act)) = self.service.store.set_active_provider(p.id, None) {
                    return format!("已切换到：{} / {}", act.name, act.model);
                }
            }
            if let Some(m) = p.models.iter().find(|m| m.eq_ignore_ascii_case(&query)) {
                if let Ok(Some(act)) = self.service.store.set_active_provider(p.id, Some(m)) {
                    return format!("已切换到：{} / {}", act.name, act.model);
                }
            }
        }
        // Priority 3: set model directly on active provider
        if let Some(cur) = providers.iter().find(|p| p.is_active).or(providers.first()) {
            if let Ok(Some(act)) = self.service.store.set_active_provider(cur.id, Some(&query)) {
                return format!("已将当前供应商 {} 的模型切换为：{}", act.name, act.model);
            }
        }
        "模型切换失败，请检查配置。".to_string()
    }

    async fn handle_weather_cmd(
        &self,
        target: &PushTarget,
        session_key: &str,
        raw_arg: &str,
    ) -> String {
        let existing = self
            .service
            .store
            .get_weather_subscription(session_key)
            .ok()
            .flatten();
        let tz_name = &self.service.config.app.timezone;
        let clean = raw_arg.trim();
        let low = clean.to_ascii_lowercase();

        // Query existing
        if clean.is_empty() || matches!(low.as_str(), "查" | "查询" | "now" | "status" | "状态")
        {
            let Some(sub) = existing else {
                return "你还没设置天气提醒呀，发 /weather 城市或区名 即可开启（例如：/weather 深圳南山区 每天 07:30 或 /weather+烟台莱山区）。".to_string();
            };
            match self
                .service
                .weather
                .fetch_weather(sub.latitude, sub.longitude, &sub.location_name, tz_name)
                .await
            {
                Ok(report) => {
                    let fb = format_weather_reply(
                        &report,
                        &sub.mode,
                        &sub.notify_time,
                        sub.enabled,
                        false,
                    );
                    return self
                        .service
                        .chat
                        .compose_weather_message(
                            session_key,
                            &report,
                            "query",
                            &sub.mode,
                            &sub.notify_time,
                            sub.enabled,
                            &fb,
                        )
                        .await;
                }
                Err(e) => return format!("查询 {} 天气失败：{e}", sub.location_name),
            }
        }

        // Disable
        if matches!(
            low.as_str(),
            "关闭" | "关" | "off" | "stop" | "取消" | "退订" | "关闭提醒"
        ) {
            let Some(sub) = existing.filter(|s| s.enabled) else {
                return "你这边本来就没开天气提醒呀，想开直接发 /weather 城市名 就行。".to_string();
            };
            let _ = self.service.store.update_weather_subscription(
                session_key,
                None,
                None,
                Some(false),
                None,
                None,
                None,
                None,
            );
            return format!(
                "好嘞，{} 的天气提醒已关闭，以后想开再发 /weather 开启 叫我。",
                sub.location_name
            );
        }

        // Re-enable
        if matches!(low.as_str(), "开启" | "开" | "on" | "恢复") {
            let Some(sub) = existing else {
                return "还没绑定过城市呢，直接发 /weather 城市名（如 /weather 烟台莱山区）就能开启。".to_string();
            };
            let updated = self
                .service
                .store
                .patch_weather_subscription(
                    session_key,
                    &WeatherSubPatch {
                        enabled: Some(true),
                        paused_until: Some(""),
                        ..Default::default()
                    },
                )
                .ok()
                .flatten()
                .unwrap_or(sub);
            let local_now = Utc::now().with_timezone(&get_zone(tz_name));
            let today_str = local_now.format("%Y-%m-%d").to_string();
            if local_now.format("%H:%M").to_string() >= updated.notify_time {
                let _ = self.service.store.mark_weather_checked(
                    session_key,
                    &today_str,
                    None,
                    &updated.last_summary,
                );
            }
            return format!(
                "好嘞，天气提醒已重新开启：{}。",
                format_weather_policy_summary(&updated, &today_str)
            );
        }

        // Parse arbitrary combo of [location] + [mode] + [weekdays] + [time]
        let mut parsed_mode: Option<&'static str> = None;
        let mut parsed_weekdays: Option<String> = None;
        let mut parsed_time: Option<String> = None;
        let mut loc_parts: Vec<String> = Vec::new();
        for tok in clean.split(|c: char| c.is_whitespace() || c == '+') {
            let t = tok.trim();
            if t.is_empty() {
                continue;
            }
            if parsed_mode.is_none() {
                if let Some(m) = normalize_weather_mode(t) {
                    parsed_mode = Some(m);
                    continue;
                }
            }
            if parsed_weekdays.is_none() {
                if let Some(wd) = parse_weather_cmd_weekdays(t) {
                    parsed_weekdays = Some(wd);
                    continue;
                }
            }
            if parsed_time.is_none() {
                if let Some(tm) = normalize_notify_time(t) {
                    parsed_time = Some(tm);
                    continue;
                }
            }
            loc_parts.push(t.to_string());
        }

        let loc_query = loc_parts.join(" ");
        if loc_query.is_empty() {
            let Some(sub) = existing else {
                return "请先告诉我城市或区名哦，例如：/weather 深圳南山区 每天 07:30".to_string();
            };
            if let Ok(Some(updated)) = self.service.store.patch_weather_subscription(
                session_key,
                &WeatherSubPatch {
                    mode: parsed_mode,
                    notify_time: parsed_time.as_deref(),
                    weekdays: parsed_weekdays.as_deref(),
                    enabled: Some(true),
                    ..Default::default()
                },
            ) {
                let local_now = Utc::now().with_timezone(&get_zone(tz_name));
                let today_str = local_now.format("%Y-%m-%d").to_string();
                if local_now.format("%H:%M").to_string() >= updated.notify_time {
                    let _ = self.service.store.mark_weather_checked(
                        session_key,
                        &today_str,
                        None,
                        &updated.last_summary,
                    );
                }
                return format!(
                    "已更新天气提醒：{}。",
                    format_weather_policy_summary(&updated, &today_str)
                );
            }
            return format!("更新 {} 天气提醒失败。", sub.location_name);
        }

        let geo = match self.service.weather.geocode_location(&loc_query).await {
            Ok(g) => g,
            Err(e) => return e.to_string(),
        };
        let report = match self
            .service
            .weather
            .fetch_weather(geo.latitude, geo.longitude, &geo.display_name, tz_name)
            .await
        {
            Ok(r) => r,
            Err(e) => return format!("获取 {} 天气失败：{e}", geo.display_name),
        };

        let mode = parsed_mode
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|e| e.mode.clone()))
            .unwrap_or_else(|| "rain_snow".to_string());
        let notify_time = parsed_time
            .or_else(|| existing.as_ref().map(|e| e.notify_time.clone()))
            .unwrap_or_else(|| "07:30".to_string());

        let mut sub = match self.service.store.upsert_weather_subscription(
            session_key,
            target.target_type.as_str(),
            &target.target_id,
            &loc_query,
            &geo.display_name,
            geo.latitude,
            geo.longitude,
            &mode,
            &notify_time,
            true,
        ) {
            Ok(s) => s,
            Err(e) => return format!("保存天气订阅失败：{e}"),
        };
        if let Some(ref wd) = parsed_weekdays {
            if let Ok(Some(patched)) = self.service.store.patch_weather_subscription(
                session_key,
                &WeatherSubPatch {
                    weekdays: Some(wd.as_str()),
                    ..Default::default()
                },
            ) {
                sub = patched;
            }
        }

        // Prevent duplicate push today if setup happens after notify_time
        let local_now = Utc::now().with_timezone(&get_zone(tz_name));
        let cur_hhmm = local_now.format("%H:%M").to_string();
        if cur_hhmm >= sub.notify_time {
            let today_str = local_now.format("%Y-%m-%d").to_string();
            let _ = self.service.store.mark_weather_checked(
                session_key,
                &today_str,
                None,
                &summarize_day(&report.today),
            );
        }

        let fb = format_weather_reply(&report, &sub.mode, &sub.notify_time, true, true);
        self.service
            .chat
            .compose_weather_message(
                session_key,
                &report,
                "setup",
                &sub.mode,
                &sub.notify_time,
                true,
                &fb,
            )
            .await
    }

    async fn handle_natural_chat(
        &self,
        session_key: &str,
        raw_text: &str,
        attachments: &[AttachmentInfo],
        settings: &crate::models::ChatSettings,
        out_meta: &mut ReplyMeta,
    ) -> String {
        let mut images = Vec::new();
        let mut note_prefix = String::new();
        let mut chat_text = raw_text.to_string();

        if !attachments.is_empty() {
            let (imgs, errs, extra_dropped) =
                self.download_image_attachments(attachments, true).await;
            images = imgs;
            if images.is_empty() {
                if raw_text.is_empty() {
                    if !errs.is_empty() {
                        return if settings.human_mode {
                            human_image_fail_reply(&errs[0]).to_string()
                        } else {
                            format!("图片处理失败：{}", errs[0])
                        };
                    }
                    return "当前仅支持文字和图片附件哦～".to_string();
                } else if !errs.is_empty() {
                    if settings.human_mode {
                        chat_text = format!("{raw_text}\n（注：附带的图片下载失败：{}）", errs[0]);
                    } else {
                        return format!("图片下载失败：{}", errs[0]);
                    }
                }
            } else {
                let mut notes = Vec::new();
                if !errs.is_empty() {
                    notes.push(format!("有 {} 张图没加载出来", errs.len()));
                }
                if extra_dropped > 0 {
                    notes.push(format!(
                        "单次最多看 {MAX_IMAGES_PER_MESSAGE} 张图，其余已忽略"
                    ));
                }
                if !notes.is_empty() {
                    note_prefix = format!("（{}）\n", notes.join("，"));
                }
            }
        }

        match self
            .service
            .chat
            .reply(session_key, &chat_text, images)
            .await
        {
            Ok(reply) => {
                out_meta.meme_id = reply.meme_id;
                out_meta.meme_bytes = reply.meme_bytes;
                out_meta.meme_cache_key = reply.meme_sha256;
                out_meta.is_generated_image = false;
                let mut bubbles = if reply.bubbles.is_empty() {
                    if reply.text.is_empty() {
                        Vec::new()
                    } else {
                        vec![reply.text.clone()]
                    }
                } else {
                    reply.bubbles
                };
                if !note_prefix.is_empty() && !bubbles.is_empty() {
                    bubbles[0] = format!("{note_prefix}{}", bubbles[0]);
                }
                let full_text = if !note_prefix.is_empty() {
                    format!("{note_prefix}{}", reply.text)
                } else {
                    reply.text
                };
                out_meta.bubbles = bubbles;
                full_text
            }
            Err(err) => match err.code.as_str() {
                "CHAT_DISABLED" => {
                    "AI 聊天功能当前已关闭，如需开启请在 Web 控制台设置。".to_string()
                }
                "NO_PROVIDER" => "还没配置 AI 模型供应商呢，先去 Web 控制台加一个吧。".to_string(),
                "DAILY_USER_LIMIT" => "今天咱俩聊得太嗨超次数啦，歇会儿明天再唠～".to_string(),
                "DAILY_TOKEN_LIMIT" => "今天全站 Token 预算用完了，明天再继续聊吧～".to_string(),
                other => {
                    if settings.human_mode {
                        format!(
                            "哎呀脑子卡壳了，稍后再找我唠（{}）",
                            truncate_chars(other, 120)
                        )
                    } else {
                        format!("调用模型失败：{}", truncate_chars(other, 260))
                    }
                }
            },
        }
    }

    async fn send_single_chunk(
        &self,
        target: &PushTarget,
        chunk: &str,
        msg_id: &str,
    ) -> Result<(), String> {
        let mid = if msg_id.is_empty() {
            None
        } else {
            Some(msg_id)
        };
        match self
            .service
            .qq_client
            .send_text(target, chunk, mid, None, None)
            .await
        {
            Ok(_) => Ok(()),
            Err(err)
                if self.service.config.qq.fallback_without_url
                    && err.looks_like_url_rejection() =>
            {
                let step1 = url_re().replace_all(chunk, "[链接已省略]");
                let safe = strip_all_domains_for_qq(&step1);
                self.service
                    .qq_client
                    .send_text(target, &safe, mid, None, None)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    async fn send_reply_safe(
        &self,
        target: &PushTarget,
        reply: &str,
        msg_id: &str,
        meta: ReplyMeta,
    ) {
        let has_meme = meta.meme_id.is_some() || meta.meme_bytes.is_some();
        let text_slot_cap = if has_meme { 2 } else { MAX_REPLY_CHUNKS };

        let parts: Vec<String> = if meta.bubbles.len() > 1 {
            let mut out = Vec::new();
            for b in &meta.bubbles {
                let plain = render_qq_plain_text(b);
                for p in split_qq_chunks(&plain, CHUNK_MAX_LEN, text_slot_cap) {
                    if out.len() < text_slot_cap {
                        out.push(p);
                    }
                }
            }
            out
        } else {
            let plain = render_qq_plain_text(reply);
            split_qq_chunks(&plain, CHUNK_MAX_LEN, text_slot_cap)
        };

        let mut sent_any_text = false;
        for (idx, part) in parts.iter().enumerate() {
            if idx > 0 && self.bubble_delay {
                let secs = (0.35 + (part.chars().count() as f64) * 0.035).clamp(0.45, 1.5);
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            }
            match self.send_single_chunk(target, part, msg_id).await {
                Ok(()) => sent_any_text = true,
                Err(err) => {
                    warn!(
                        "QQ reply chunk #{idx} failed for {}: {err}",
                        target.session_key()
                    );
                    break;
                }
            }
        }

        if has_meme {
            if sent_any_text && self.bubble_delay {
                tokio::time::sleep(Duration::from_millis(450)).await;
            }
            let mid = if msg_id.is_empty() {
                None
            } else {
                Some(msg_id)
            };
            let send_res = if let Some(meme_id) = meta.meme_id {
                if let Ok(Some(item)) = self.service.store.get_meme(meme_id) {
                    if item.enabled {
                        if let Ok(path) = self.service.store.get_meme_path(&item) {
                            let res = self
                                .service
                                .qq_client
                                .send_image_with_loader(
                                    target,
                                    None,
                                    Some(move || {
                                        let p = path.clone();
                                        async move {
                                            tokio::fs::read(&p)
                                                .await
                                                .map_err(|e| format!("读取本地表情包失败：{e}"))
                                        }
                                    }),
                                    &item.sha256,
                                    "",
                                    mid,
                                    None,
                                    None,
                                )
                                .await;
                            if res.is_ok() {
                                let _ = self.service.store.increment_meme_use(item.id);
                            }
                            res.map(|_| ()).map_err(|e| e.to_string())
                        } else {
                            Err("表情包路径非法".to_string())
                        }
                    } else {
                        Ok(())
                    }
                } else {
                    Ok(())
                }
            } else if let Some(raw_bytes) = meta.meme_bytes {
                self.service
                    .qq_client
                    .send_image_with_loader::<fn() -> std::future::Ready<Result<Vec<u8>, String>>, _>(
                        target,
                        Some(raw_bytes),
                        None,
                        &meta.meme_cache_key,
                        "",
                        mid,
                        None,
                        None,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            } else {
                Ok(())
            };

            if let Err(err) = send_res {
                warn!("QQ send_image failed for {}: {err}", target.session_key());
                if !sent_any_text {
                    let fb = if meta.is_generated_image {
                        "（图片已生成但没发出去，请稍后再试）"
                    } else {
                        "（本来想甩你一张表情包的，结果图没发出去）"
                    };
                    let _ = self.send_single_chunk(target, fb, msg_id).await;
                }
            }
        }
    }
}
