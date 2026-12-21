use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::qq::commands::CommandHandler;
use crate::service::MonitorService;

pub const INTENT_GROUP_AND_C2C_EVENT: u64 = 1 << 25;
pub const INTENT_PUBLIC_GUILD_MESSAGES: u64 = 1 << 30;
const WS_MAX_CONCURRENT_TASKS: usize = 32;

pub struct QQWebSocketRunner {
    service: Arc<MonitorService>,
    commands: Arc<CommandHandler>,
    include_guild_intent: bool,
    dispatch_sem: Arc<Semaphore>,
}

impl QQWebSocketRunner {
    pub fn new(service: Arc<MonitorService>, include_guild_intent: bool) -> Self {
        let commands = Arc::new(CommandHandler::new(service.clone(), true, true));
        Self {
            service,
            commands,
            include_guild_intent,
            dispatch_sem: Arc::new(Semaphore::new(WS_MAX_CONCURRENT_TASKS)),
        }
    }

    fn intents(&self) -> u64 {
        let mut val = INTENT_GROUP_AND_C2C_EVENT;
        if self.include_guild_intent || !self.service.config.qq.channel_ids.is_empty() {
            val |= INTENT_PUBLIC_GUILD_MESSAGES;
        }
        val
    }

    pub async fn run(&self, mut stop_rx: watch::Receiver<bool>) {
        if !self.service.config.qq.has_credentials() {
            warn!("QQ Bot WebSocket 未启动：缺少 app_id / client_secret");
            return;
        }

        let mut session_id: Option<String> = None;
        let mut last_seq: Option<i64> = None;
        let mut backoff_secs: f64 = 2.0;
        let mut bg_tasks: JoinSet<()> = JoinSet::new();

        while !*stop_rx.borrow() {
            // Reap completed background command tasks
            while bg_tasks.try_join_next().is_some() {}

            let started = Instant::now();
            let res = self
                .connect_and_loop(&mut stop_rx, &mut session_id, &mut last_seq, &mut bg_tasks)
                .await;
            let elapsed = started.elapsed().as_secs_f64();

            if *stop_rx.borrow() {
                break;
            }

            match res {
                Ok(()) => {
                    if elapsed >= 15.0 {
                        backoff_secs = 2.0;
                        continue;
                    }
                }
                Err(err) => {
                    warn!("QQ WebSocket 会话断开（运行 {:.1}s）：{err}", elapsed);
                    if elapsed >= 15.0 {
                        backoff_secs = 2.0;
                    }
                }
            }

            let wait = Duration::from_secs_f64(backoff_secs);
            backoff_secs = (backoff_secs * 2.0).min(60.0);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop_rx.changed() => {}
            }
        }

        bg_tasks.abort_all();
        while bg_tasks.join_next().await.is_some() {}
        self.commands.close().await;
    }

    async fn connect_and_loop(
        &self,
        stop_rx: &mut watch::Receiver<bool>,
        session_id: &mut Option<String>,
        last_seq: &mut Option<i64>,
        bg_tasks: &mut JoinSet<()>,
    ) -> Result<(), String> {
        let gateway_url = self
            .service
            .qq_client
            .get_gateway_url()
            .await
            .map_err(|e| e.to_string())?;
        info!("Connecting to QQ Bot WebSocket gateway: {gateway_url}");

        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(4 * 1024 * 1024);
        ws_cfg.max_frame_size = Some(4 * 1024 * 1024);

        let (ws_stream, _) = tokio::time::timeout(
            Duration::from_secs(20),
            tokio_tungstenite::connect_async_with_config(&gateway_url, Some(ws_cfg), false),
        )
        .await
        .map_err(|_| "WebSocket connect timed out after 20s".to_string())?
        .map_err(|e| format!("WebSocket connect failed: {e}"))?;
        let (mut write, mut read) = ws_stream.split();

        // 1. Await Hello (op=10) within 15s
        let hello_frame = tokio::time::timeout(Duration::from_secs(15), read.next())
            .await
            .map_err(|_| "Timed out awaiting QQ WebSocket Hello (op=10)".to_string())?
            .ok_or_else(|| "QQ WebSocket closed before Hello".to_string())?
            .map_err(|e| format!("WebSocket read error: {e}"))?;
        let hello_val: Value = match hello_frame {
            Message::Text(txt) => serde_json::from_str(&txt).map_err(|e| e.to_string())?,
            Message::Binary(b) => serde_json::from_slice(&b).map_err(|e| e.to_string())?,
            other => return Err(format!("Unexpected Hello frame: {other:?}")),
        };
        let hb_ms = hello_val
            .get("d")
            .and_then(|d| d.get("heartbeat_interval"))
            .and_then(|v| v.as_u64())
            .unwrap_or(41_250);
        let hb_interval = Duration::from_millis(hb_ms.max(5_000));

        // 2. Send Resume (op=6) or Identify (op=2)
        let token = self
            .service
            .qq_client
            .get_token(false)
            .await
            .map_err(|e| e.to_string())?;
        let used_resume = session_id.is_some() && last_seq.is_some();
        let mut resumed_ok = false;
        let conn_started = Instant::now();
        let auth_payload = if let (Some(sid), Some(seq)) = (session_id.as_deref(), *last_seq) {
            json!({
                "op": 6,
                "d": {
                    "token": format!("QQBot {token}"),
                    "session_id": sid,
                    "seq": seq,
                }
            })
        } else {
            json!({
                "op": 2,
                "d": {
                    "token": format!("QQBot {token}"),
                    "intents": self.intents(),
                    "shard": [0, 1],
                    "properties": {
                        "$os": std::env::consts::OS,
                        "$browser": "TinyRobots-rs",
                        "$device": "TinyRobots-rs",
                    }
                }
            })
        };
        write
            .send(Message::Text(auth_payload.to_string().into()))
            .await
            .map_err(|e| format!("Send Identify/Resume failed: {e}"))?;

        let mut hb_ticker = tokio::time::interval(hb_interval);
        hb_ticker.tick().await; // consume immediate initial tick
        let mut missed_hb_acks: u32 = 0;

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        let _ = write.close().await;
                        return Ok(());
                    }
                }
                _ = hb_ticker.tick() => {
                    while bg_tasks.try_join_next().is_some() {}
                    if missed_hb_acks >= 2 {
                        return Err("QQ WebSocket heartbeat ACK timeout (missed 2 ACKs)".to_string());
                    }
                    missed_hb_acks += 1;
                    let hb = json!({"op": 1, "d": *last_seq});
                    write
                        .send(Message::Text(hb.to_string().into()))
                        .await
                        .map_err(|e| format!("Send heartbeat failed: {e}"))?;
                }
                maybe_msg = read.next() => {
                    let Some(frame_res) = maybe_msg else {
                        return Ok(());
                    };
                    let frame = frame_res.map_err(|e| format!("WebSocket recv error: {e}"))?;
                    let payload: Value = match frame {
                        Message::Text(txt) => match serde_json::from_str(&txt) {
                            Ok(v) => v,
                            Err(_) => continue,
                        },
                        Message::Binary(b) => match serde_json::from_slice(&b) {
                            Ok(v) => v,
                            Err(_) => continue,
                        },
                        Message::Ping(p) => {
                            let _ = write.send(Message::Pong(p)).await;
                            continue;
                        }
                        Message::Close(frame_opt) => {
                            if let Some(cf) = frame_opt {
                                let code: u16 = cf.code.into();
                                warn!(
                                    "QQ WebSocket closed by server (code={code}, reason={})",
                                    cf.reason
                                );
                                if matches!(code, 4004 | 4007 | 4009) {
                                    *session_id = None;
                                    *last_seq = None;
                                    if code == 4004 {
                                        self.service.qq_client.invalidate_token().await;
                                    }
                                }
                            }
                            if used_resume && !resumed_ok && conn_started.elapsed().as_secs() < 15 {
                                *session_id = None;
                                *last_seq = None;
                            }
                            return Ok(());
                        }
                        _ => continue,
                    };

                    if let Some(s) = payload.get("s").and_then(|v| v.as_i64()) {
                        *last_seq = Some(s);
                    }
                    let op = payload.get("op").and_then(|v| v.as_i64()).unwrap_or(-1);
                    match op {
                        11 => {
                            missed_hb_acks = 0;
                        }
                        7 => {
                            info!("QQ WebSocket received op=7 Reconnect");
                            return Ok(());
                        }
                        9 => {
                            let resumable = payload.get("d").and_then(|v| v.as_bool()).unwrap_or(false);
                            warn!("QQ WebSocket received op=9 Invalid Session (resumable={resumable})");
                            if !resumable {
                                *session_id = None;
                                *last_seq = None;
                                self.service.qq_client.invalidate_token().await;
                            }
                            return Ok(());
                        }
                        0 => {
                            let ev_t = payload.get("t").and_then(|v| v.as_str()).unwrap_or("");
                            if ev_t == "READY" {
                                if let Some(sid) = payload.get("d").and_then(|d| d.get("session_id")).and_then(|v| v.as_str()) {
                                    *session_id = Some(sid.to_string());
                                }
                                let bot_name = payload
                                    .get("d")
                                    .and_then(|d| d.get("user"))
                                    .and_then(|u| u.get("username"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("bot");
                                info!("QQ Bot WebSocket READY (bot={bot_name}, intents={})", self.intents());
                            } else if ev_t == "RESUMED" {
                                resumed_ok = true;
                                info!("QQ Bot WebSocket RESUMED");
                            } else {
                                while bg_tasks.try_join_next().is_some() {}
                                let cmds = self.commands.clone();
                                if let Ok(permit) = self.dispatch_sem.clone().try_acquire_owned() {
                                    bg_tasks.spawn(async move {
                                        let _permit = permit;
                                        cmds.handle_dispatch(payload).await;
                                    });
                                } else {
                                    warn!("QQ WS dispatch concurrency cap ({WS_MAX_CONCURRENT_TASKS}) reached; dropping burst event");
                                }
                            }
                        }
                        _ => {
                            debug!("Ignored QQ WS frame op={op}");
                        }
                    }
                }
            }
        }
    }
}
