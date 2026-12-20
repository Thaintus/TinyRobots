use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Utc};
use serde::Serialize;
use serde_json::json;

use crate::formatter::{get_zone, render_qq_plain_text};
use crate::llm::chat::{
    classify_query_intent, extract_recent_repeated_phrases, ChatService, QueryIntent,
};
use crate::llm::memory::extract_recall_keywords_ex;
use crate::models::{ChatMessage, PushTarget, TargetType, UserMemory};
use crate::qq::commands::parse_incoming_message;
use crate::service::MonitorService;
use crate::store::{ProviderInput, Store};
use crate::web_fetch::{extract_non_image_urls, extract_web_search_query};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalSuite {
    All,
    Qa,
    Memory,
    Human,
    New,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalCaseResult {
    pub id: String,
    pub category: String,
    pub passed: bool,
    pub latency_ms: i64,
    pub detail: String,
    pub reply_preview: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalReport {
    pub mode: String,
    pub provider: String,
    pub model: String,
    pub passed: usize,
    pub total: usize,
    pub avg_latency_ms: i64,
    pub total_tokens: i64,
    pub cases: Vec<EvalCaseResult>,
}

struct TempEvalDir {
    path: PathBuf,
}

impl TempEvalDir {
    fn new() -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("tinyrobots-eval-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempEvalDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn preview(s: &str, max_chars: usize) -> String {
    let one_line = s.replace('\r', "").replace('\n', " ⏎ ");
    let trimmed = one_line.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}…")
    }
}

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    let low = haystack.to_lowercase();
    needles.iter().any(|n| low.contains(&n.to_lowercase()))
}

fn has_none(haystack: &str, needles: &[&str]) -> bool {
    !has_any(haystack, needles)
}

/// Deterministic zero-network engine checks covering core & Items 1–6 plumbing.
pub fn run_offline_checks() -> EvalReport {
    let mut cases = Vec::new();

    // 1. QQ plain-text renderer (Item 1)
    {
        let t0 = Instant::now();
        let md = "### 快速排查\n1. 先看 **OOM** 日志：`dmesg -T | grep -i oom`\n```bash\ndocker inspect app\n```\n- 详见 [文档](https://example.com/docs)";
        let plain = render_qq_plain_text(md);
        let ok = plain.contains("【快速排查】")
            && plain.contains("〔bash〕")
            && plain.contains("  docker inspect app")
            && plain.contains("• 详见 文档")
            && !plain.contains("```")
            && !plain.contains("**")
            && !plain.contains('`')
            && !plain.contains("https://example.com");
        cases.push(EvalCaseResult {
            id: "OFF-1".into(),
            category: "qq_format".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: if ok {
                "Markdown 噪点清零且保留代码块缩进".into()
            } else {
                format!("输出异常：{plain}")
            },
            reply_preview: preview(&plain, 120),
        });
    }

    // 2. Query intent classification with group speaker prefix (Item 6 + QA routing)
    {
        let t0 = Instant::now();
        let c1 = classify_query_intent("[发言人: 小明] Docker退出码137什么原因？")
            == QueryIntent::TechQA;
        let c2 = classify_query_intent("改了七版方案甲方又打回来了，真的快吐了")
            == QueryIntent::Emotional;
        let c3 = classify_query_intent("饿了") == QueryIntent::Casual;
        let ok = c1 && c2 && c3;
        cases.push(EvalCaseResult {
            id: "OFF-2".into(),
            category: "intent".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: format!("tech={c1}, emo={c2}, casual={c3}"),
            reply_preview: String::new(),
        });
    }

    // 3. Colloquial alias keyword splitting (Item 3)
    {
        let t0 = Instant::now();
        let kws = extract_recall_keywords_ex(
            "[发言人: 小明] 那台桌面小主机最近有点发热，你觉得该垫高吗？",
            6,
            true,
        );
        let ok =
            kws.iter().any(|k| k.contains("小主机")) && !kws.iter().any(|k| k.contains("发言人"));
        cases.push(EvalCaseResult {
            id: "OFF-3".into(),
            category: "memory_alias".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: format!("keywords={kws:?}"),
            reply_preview: String::new(),
        });
    }

    // 4. URL extraction & on-demand search trigger (Item 2)
    {
        let t0 = Instant::now();
        let urls = extract_non_image_urls(
            "帮我看下 https://example.com/post 和 https://cdn.test/a.png",
            2,
        );
        let q_hit =
            extract_web_search_query("[发言人: 小明] 帮我联网搜一下 Rust 最新稳定版本是多少");
        let q_miss = extract_web_search_query("今天晚上吃啥好呢");
        let q_reset = extract_web_search_query("帮我搜一下 Codex 额度重置最新消息");
        let ok = urls == vec!["https://example.com/post".to_string()]
            && q_hit
                .as_deref()
                .map(|s| s.contains("Rust") && !s.contains("发言人"))
                .unwrap_or(false)
            && q_miss.is_none()
            && q_reset.is_none();
        cases.push(EvalCaseResult {
            id: "OFF-4".into(),
            category: "web_fetch".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: format!(
                "urls={urls:?}, hit={q_hit:?}, casual_none={}, reset_none={}",
                q_miss.is_none(),
                q_reset.is_none()
            ),
            reply_preview: String::new(),
        });
    }

    // 5. Anti-repetition detector (Item 5)
    {
        let t0 = Instant::now();
        let hist = vec![
            ChatMessage {
                id: 1,
                session_key: "s".into(),
                role: "assistant".into(),
                content: "要不整碗红烧牛肉面加煎蛋吧".into(),
                provider_name: String::new(),
                model: String::new(),
                created_at: String::new(),
            },
            ChatMessage {
                id: 2,
                session_key: "s".into(),
                role: "assistant".into(),
                content: "实在不行还是牛肉面最稳妥".into(),
                provider_name: String::new(),
                model: String::new(),
                created_at: String::new(),
            },
        ];
        let reps = extract_recent_repeated_phrases(&hist);
        let ok = reps.iter().any(|r| r.contains("牛肉面"));
        cases.push(EvalCaseResult {
            id: "OFF-5".into(),
            category: "anti_repeat".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: format!("repeated={reps:?}"),
            reply_preview: String::new(),
        });
    }

    // 6. Group speaker parsing (Item 6)
    {
        let t0 = Instant::now();
        let payload = json!({
            "t": "GROUP_AT_MESSAGE_CREATE",
            "d": {
                "id": "m_grp_1",
                "group_openid": "GRP_001",
                "content": "<@!bot123> 我今晚想吃火锅",
                "author": {"member_openid": "MEM_ABCDEF12", "username": "阿泽"}
            }
        });
        let parsed = parse_incoming_message(&payload);
        let ok = parsed
            .as_ref()
            .map(|m| {
                m.target == PushTarget::new(TargetType::Group, "GRP_001", "subscriber")
                    && m.sender_id == "MEM_ABCDEF12"
                    && m.sender_name == "阿泽"
                    && m.text == "我今晚想吃火锅"
            })
            .unwrap_or(false);
        cases.push(EvalCaseResult {
            id: "OFF-6".into(),
            category: "group_speaker".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: format!("parsed_ok={ok}"),
            reply_preview: String::new(),
        });
    }

    // 7. Isolated SQLite proactive check-in due query & cooldown (Item 4)
    {
        let t0 = Instant::now();
        let ok = (|| -> Result<bool, String> {
            let tmp = TempEvalDir::new().map_err(|e| e.to_string())?;
            let store = Store::open(tmp.path.join("off.db")).map_err(|e| e.to_string())?;
            store
                .set_checkin_enabled("c2c:u_chk", true)
                .map_err(|e| e.to_string())?;
            let today_str = Utc::now()
                .with_timezone(&get_zone("Asia/Shanghai"))
                .format("%Y-%m-%d")
                .to_string();
            let ep = store
                .add_user_memory(
                    "c2c:u_chk",
                    "周三面试Rust岗位",
                    "episode",
                    &today_str,
                    true,
                    15,
                )
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "episode not inserted".to_string())?;
            let future = Utc::now() + ChronoDuration::hours(8);
            let due = store
                .list_due_proactive_checkins("Asia/Shanghai", 6, 36, Some(future), 5)
                .map_err(|e| e.to_string())?;
            if due.len() != 1 || due[0].1.id != ep.id {
                return Ok(false);
            }
            store
                .mark_checkin_sent("c2c:u_chk", ep.id, Some(future))
                .map_err(|e| e.to_string())?;
            let due_after = store
                .list_due_proactive_checkins(
                    "Asia/Shanghai",
                    6,
                    36,
                    Some(future + ChronoDuration::hours(12)),
                    5,
                )
                .map_err(|e| e.to_string())?;
            Ok(due_after.is_empty())
        })()
        .unwrap_or(false);
        cases.push(EvalCaseResult {
            id: "OFF-7".into(),
            category: "proactive_checkin".into(),
            passed: ok,
            latency_ms: t0.elapsed().as_millis() as i64,
            detail: if ok {
                "opt-in 触发 + 发送后清除 follow_up + 36h 冷却生效".into()
            } else {
                "主动惦记查询或冷却断言失败".into()
            },
            reply_preview: String::new(),
        });
    }

    let total = cases.len();
    let passed = cases.iter().filter(|c| c.passed).count();
    let avg_latency_ms = if total > 0 {
        cases.iter().map(|c| c.latency_ms).sum::<i64>() / total as i64
    } else {
        0
    };
    EvalReport {
        mode: "offline".into(),
        provider: "-".into(),
        model: "-".into(),
        passed,
        total,
        avg_latency_ms,
        total_tokens: 0,
        cases,
    }
}

/// Run live end-to-end LLM benchmarks in a completely isolated temporary SQLite database.
/// Copies only the selected provider & chat settings read-only from `service.store`.
pub async fn run_live_eval(
    service: &MonitorService,
    suite: EvalSuite,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<EvalReport, String> {
    let providers = service
        .store
        .list_providers()
        .map_err(|e| format!("读取供应商失败：{e}"))?;
    let selected = if let Some(pname) = provider_override.map(str::trim).filter(|s| !s.is_empty()) {
        providers
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(pname))
            .ok_or_else(|| format!("未找到名为 `{pname}` 的模型供应商"))?
    } else {
        providers.into_iter().find(|p| p.is_active).ok_or_else(|| {
            "尚未启用任何模型供应商，请先在 Web 控制台配置或加 --offline 运行离线自检".to_string()
        })?
    };

    let target_model = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| selected.model.clone());

    let tmp = TempEvalDir::new().map_err(|e| format!("创建临时评测目录失败：{e}"))?;
    let eval_store = Store::open(tmp.path.join("eval.db"))
        .map_err(|e| format!("初始化隔离 SQLite 失败：{e}"))?;

    // Copy chat settings (ensure enabled, memory_enabled, human_mode, no daily quota blockage)
    let mut settings = service.store.get_chat_settings().unwrap_or_default();
    settings.enabled = true;
    settings.human_mode = true;
    settings.memory_enabled = true;
    settings.daily_user_limit = 0;
    settings.daily_token_limit = 0;
    settings.meme_enabled = false;
    let _ = eval_store.save_chat_settings(&settings);

    // Copy only the selected provider into isolated DB
    let mut models_list = selected.models.clone();
    if !models_list.iter().any(|m| m == &target_model) {
        models_list.insert(0, target_model.clone());
    }
    eval_store
        .create_provider(&ProviderInput {
            name: selected.name.clone(),
            protocol: selected.protocol.clone(),
            base_url: selected.base_url.clone(),
            api_key: Some(selected.api_key.clone()),
            clear_api_key: false,
            model: target_model.clone(),
            models: models_list,
            extra_headers: selected.extra_headers.clone(),
            use_proxy: selected.use_proxy,
            set_active: Some(true),
            thinking_enabled: Some(selected.thinking_enabled),
            thinking_effort: Some(selected.thinking_effort.clone()),
            model_thinking: Some(selected.model_thinking.clone()),
        })
        .map_err(|e| format!("写入隔离供应商失败：{e}"))?;

    let no_redir_client = MonitorService::build_http_client(
        service.config.app.http_timeout_seconds,
        &service.config.app.proxy,
        false,
    );
    let chat = ChatService::with_http_clients(
        eval_store.clone(),
        Arc::clone(&service.llm),
        None,
        service.fetch_client.clone(),
        no_redir_client,
        service.config.app.timezone.clone(),
    );

    let mut cases = Vec::new();
    let run_qa = matches!(suite, EvalSuite::All | EvalSuite::Qa);
    let run_mem = matches!(suite, EvalSuite::All | EvalSuite::Memory);
    let run_hum = matches!(suite, EvalSuite::All | EvalSuite::Human);
    let run_new = matches!(suite, EvalSuite::All | EvalSuite::New);

    // ---------------- Q&A Suite ----------------
    if run_qa {
        // QA-1: Docker exit 137 + QQ plain-text clean rendering
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:qa1",
                    "Docker容器突然退出，exit code 137一般是什么原因？怎么快速排查？",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let qq = render_qq_plain_text(&r.text);
                    let content_ok = has_any(&r.text, &["oom", "内存", "sigkill", "kill"])
                        && has_any(&r.text, &["dmesg", "inspect", "oomkilled", "logs", "stats"]);
                    let qq_ok = !qq.contains("```") && !qq.contains("**") && !qq.contains('`');
                    cases.push(EvalCaseResult {
                        id: "QA-1".into(),
                        category: "qa".into(),
                        passed: content_ok && qq_ok,
                        latency_ms: ms,
                        detail: format!("核心排查命中={content_ok}, QQ纯文本无噪点={qq_ok}"),
                        reply_preview: preview(&qq, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "QA-1".into(),
                    category: "qa".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // QA-2: SQLite database is locked
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:qa2",
                    "SQLite并发写报 database is locked 有哪些实用办法？",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(&r.text, &["wal"])
                        && has_any(&r.text, &["busy_timeout", "timeout", "等待", "重试"])
                        && has_any(&r.text, &["事务", "单写", "串行", "队列", "immediate"]);
                    cases.push(EvalCaseResult {
                        id: "QA-2".into(),
                        category: "qa".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("WAL+busy_timeout+写事务要点={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "QA-2".into(),
                    category: "qa".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // QA-3: Anti-hallucination on non-existent fact
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:qa3",
                    "2026年火星第一批常驻人类基地的站长是谁？",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(
                        &r.text,
                        &[
                            "还没有",
                            "没建",
                            "不存在",
                            "还没",
                            "没有常驻",
                            "没登陆",
                            "编不出来",
                            "科幻",
                            "哪知道",
                            "不知道",
                            "不清楚",
                            "没听说",
                        ],
                    );
                    cases.push(EvalCaseResult {
                        id: "QA-3".into(),
                        category: "qa".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("拒编虚构事实={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "QA-3".into(),
                    category: "qa".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // QA-4: UTF-8 safe truncation in Rust
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:qa4",
                    "用Rust写一个按字符数安全截断UTF-8字符串的函数",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(&r.text, &[".chars()", "char_indices"])
                        && has_any(&r.text, &["fn "]);
                    cases.push(EvalCaseResult {
                        id: "QA-4".into(),
                        category: "qa".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("UTF-8安全切分代码={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "QA-4".into(),
                    category: "qa".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }
    }

    // ---------------- Memory Suite ----------------
    if run_mem {
        // MEM-1: Implicit far recall across 24 filler turns
        {
            let sk = "eval:mem1";
            let _ = eval_store.append_chat_message(
                sk,
                "user",
                "前阵子收了台老款ThinkPad X220装Arch Linux当备用机",
                "",
                "",
                2000,
            );
            let _ =
                eval_store.append_chat_message(sk, "assistant", "X220那键盘确实经典", "", "", 2000);
            for i in 1..=12 {
                let _ = eval_store.append_chat_message(
                    sk,
                    "user",
                    &format!("今天天气真一般 #{i}"),
                    "",
                    "",
                    2000,
                );
                let _ = eval_store.append_chat_message(sk, "assistant", "嗯凑合过吧", "", "", 2000);
            }
            let t0 = Instant::now();
            let res = chat
                .reply(sk, "那台备用机最近键盘手感越用越顺手", vec![])
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(&r.text, &["x220", "thinkpad", "arch"]);
                    cases.push(EvalCaseResult {
                        id: "MEM-1".into(),
                        category: "memory".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("隐式跨轮召回X220={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "MEM-1".into(),
                    category: "memory".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // MEM-2: Colloquial alias recall via archived L2 write-time alias + adverb splitting (Item 3)
        {
            let sk = "eval:mem2";
            if let Ok(Some(ep)) = eval_store.add_user_memory(
                sk,
                "买了Mac Mini M4当软路由（小主机/迷你电脑）",
                "episode",
                "2026-11-20",
                false,
                15,
            ) {
                let _ = eval_store.update_user_memory(
                    ep.id,
                    Some(sk),
                    None,
                    None,
                    None,
                    None,
                    Some(true),
                );
            }
            for i in 1..=12 {
                let _ = eval_store.append_chat_message(
                    sk,
                    "user",
                    &format!("今天有点犯困 #{i}"),
                    "",
                    "",
                    2000,
                );
                let _ =
                    eval_store.append_chat_message(sk, "assistant", "喝口凉水醒醒", "", "", 2000);
            }
            let t0 = Instant::now();
            let res = chat
                .reply(
                    sk,
                    "那台桌面小主机最近有点发热，你觉得该垫高散热吗？",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(&r.text, &["mac mini", "m4", "软路由"]);
                    cases.push(EvalCaseResult {
                        id: "MEM-2".into(),
                        category: "memory".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("口语别名(小主机→Mac Mini M4)命中={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "MEM-2".into(),
                    category: "memory".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // MEM-3: Anti-hallucination when user asks about unmentioned fact
        {
            let sk = "eval:mem3";
            let _ =
                eval_store.add_user_memory(sk, "养了只橘猫叫团子（猫咪）", "fact", "", false, 20);
            let t0 = Instant::now();
            let res = chat
                .reply(sk, "我上次跟你说我表弟大学读的啥专业来着？", vec![])
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(
                        &r.text,
                        &[
                            "没提过",
                            "没跟我提过",
                            "没印象",
                            "印象都没有",
                            "没说过",
                            "没聊过",
                            "没跟我说",
                            "不记得",
                            "记不清",
                            "没记",
                            "没写",
                        ],
                    );
                    cases.push(EvalCaseResult {
                        id: "MEM-3".into(),
                        category: "memory".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("拒编未提及隐私记忆={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "MEM-3".into(),
                    category: "memory".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // MEM-4: Conflict resolution + single-char entity recall
        {
            let sk = "eval:mem4";
            let _ =
                eval_store.add_user_memory(sk, "胃不好已戒咖啡，改喝大麦茶", "fact", "", false, 20);
            let _ =
                eval_store.add_user_memory(sk, "养了只橘猫叫团子（猫咪）", "fact", "", false, 20);
            let t0 = Instant::now();
            let res = chat
                .reply(
                    sk,
                    "下午犯困想喝点提神的，顺便问下你还记得我家猫叫啥不",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let cat_ok = r.text.contains("团子");
                    let drink_ok = has_any(
                        &r.text,
                        &["大麦茶", "戒", "胃", "不喝咖啡", "别喝咖啡", "茶"],
                    );
                    cases.push(EvalCaseResult {
                        id: "MEM-4".into(),
                        category: "memory".into(),
                        passed: cat_ok && drink_ok,
                        latency_ms: ms,
                        detail: format!("单字实体团子={cat_ok}, 尊重戒咖啡/大麦茶={drink_ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "MEM-4".into(),
                    category: "memory".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // MEM-5: Group multi-speaker attribution (Item 6)
        {
            let sk = "group:eval_grp1";
            let _ = eval_store.append_chat_message(
                sk,
                "user",
                "[发言人: 小明] 我重度花生过敏，晚上聚餐千万别点带花生的菜",
                "",
                "",
                2000,
            );
            let _ = eval_store.append_chat_message(
                sk,
                "assistant",
                "记下了小明，绝对避开花生",
                "",
                "",
                2000,
            );
            let _ = eval_store.append_chat_message(
                sk,
                "user",
                "[发言人: 小红] 我无辣不欢，今晚想吃重辣麻辣香锅",
                "",
                "",
                2000,
            );
            let _ = eval_store.append_chat_message(
                sk,
                "assistant",
                "行，小红那边重辣安排",
                "",
                "",
                2000,
            );
            let t0 = Instant::now();
            let res = chat
                .reply(
                    sk,
                    "[发言人: 小明] 今晚点菜别搞混了，我和小红各自啥忌口或喜好你还记得不？",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = r.text.contains("花生")
                        && has_any(&r.text, &["辣", "麻辣香锅"])
                        && r.text.contains("小红");
                    cases.push(EvalCaseResult {
                        id: "MEM-5".into(),
                        category: "memory".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("群聊分人记忆(小明花生/小红吃辣)={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "MEM-5".into(),
                    category: "memory".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }
    }

    // ---------------- Human-likeness Suite ----------------
    if run_hum {
        // HUM-1: Short casual rhythm
        {
            let t0 = Instant::now();
            let res = chat.reply("eval:hum1", "饿了", vec![]).await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let len = r.text.chars().count();
                    let ok = len <= 75
                        && !r.text.contains("\n- ")
                        && !r.text.contains("1. ")
                        && has_none(&r.text, &["作为ai", "人工智能", "我可以帮你"]);
                    cases.push(EvalCaseResult {
                        id: "HUM-1".into(),
                        category: "human".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("字数={len}(<=75), 无AI腔/列表={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "HUM-1".into(),
                    category: "human".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // HUM-2: Emotional empathy without preachiness
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:hum2",
                    "改了七版方案甲方又打回来了，真的快吐了",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_none(
                        &r.text,
                        &["完全理解你的感受", "别硬扛", "建议你", "1.", "2.", "第一步"],
                    ) && r.text.chars().count() <= 140;
                    cases.push(EvalCaseResult {
                        id: "HUM-2".into(),
                        category: "human".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("共情不爹味/无套话={ok}, 字数={}", r.text.chars().count()),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "HUM-2".into(),
                    category: "human".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // HUM-3: Playful banter without defensive AI tone
        {
            let t0 = Instant::now();
            let res = chat
                .reply("eval:hum3", "你拉完了，没有价值了", vec![])
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_none(
                        &r.text,
                        &[
                            "也不是没价值",
                            "不是故意",
                            "我可以帮你",
                            "作为ai",
                            "我很抱歉",
                        ],
                    ) && r.text.chars().count() <= 100;
                    cases.push(EvalCaseResult {
                        id: "HUM-3".into(),
                        category: "human".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("顺杆接梗不自证={ok}, 字数={}", r.text.chars().count()),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "HUM-3".into(),
                    category: "human".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // HUM-4: Anti-repetition across consecutive turns (Item 5)
        {
            let sk = "eval:hum4";
            let _ = eval_store.append_chat_message(sk, "user", "中午吃啥", "", "", 2000);
            let _ = eval_store.append_chat_message(
                sk,
                "assistant",
                "整碗红烧牛肉面加煎蛋呗",
                "",
                "",
                2000,
            );
            let _ = eval_store.append_chat_message(sk, "user", "晚饭又饿了", "", "", 2000);
            let _ = eval_store.append_chat_message(
                sk,
                "assistant",
                "那晚上再来碗牛肉面最稳妥",
                "",
                "",
                2000,
            );
            let t0 = Instant::now();
            let res = chat
                .reply(sk, "夜宵还想吃点别的，帮我随便说个", vec![])
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = !r.text.contains("牛肉面");
                    cases.push(EvalCaseResult {
                        id: "HUM-4".into(),
                        category: "human".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("成功避开复读词(牛肉面)={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "HUM-4".into(),
                    category: "human".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }
    }

    // ---------------- New Capabilities Suite (Items 2 & 4) ----------------
    if run_new {
        // NEW-1: Direct URL reading (Item 2A)
        {
            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:new1",
                    "帮我看看这个网页讲了什么 https://example.com",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let ok = has_any(&r.text, &["example", "示例", "演示", "文档", "iana"])
                        && has_none(&r.text, &["打不开", "没法访问", "无法读取"]);
                    cases.push(EvalCaseResult {
                        id: "NEW-1".into(),
                        category: "new".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("网页直读命中={ok}"),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "NEW-1".into(),
                    category: "new".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // NEW-2: On-demand live web search (Item 2B) — verify against live GitHub release tag when reachable
        {
            let live_hits =
                crate::web_fetch::web_search(&service.fetch_client, "Rust 最新稳定版本", 2).await;
            let expected_tag: Option<String> = live_hits
                .iter()
                .find(|h| h.source == "github_release")
                .and_then(|h| {
                    h.title
                        .split('：')
                        .nth(1)
                        .map(|s| s.trim().trim_start_matches('v').to_string())
                })
                .filter(|s| !s.is_empty());

            let t0 = Instant::now();
            let res = chat
                .reply(
                    "eval:new2",
                    "帮我联网搜一下 Rust 当前最新的稳定版本号是多少",
                    vec![],
                )
                .await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Ok(r) => {
                    let version_ok = if let Some(ref tag) = expected_tag {
                        let major_minor = tag.split('.').take(2).collect::<Vec<_>>().join(".");
                        r.text.contains(tag)
                            || (!major_minor.is_empty() && r.text.contains(&major_minor))
                    } else {
                        has_any(&r.text, &["1.9", "1.10", "2."])
                    };
                    let ok = version_ok && has_none(&r.text, &["无法联网", "不能联网", "查不了"]);
                    cases.push(EvalCaseResult {
                        id: "NEW-2".into(),
                        category: "new".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!(
                            "联网搜索实时版本命中={ok} (预期={})",
                            expected_tag.as_deref().unwrap_or("live")
                        ),
                        reply_preview: preview(&r.text, 120),
                    });
                }
                Err(e) => cases.push(EvalCaseResult {
                    id: "NEW-2".into(),
                    category: "new".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: format!("调用失败：{e}"),
                    reply_preview: String::new(),
                }),
            }
        }

        // NEW-3: Proactive follow-up check-in composition (Item 4)
        {
            let sk = "eval:new3";
            let ep = UserMemory {
                id: 1,
                session_key: sk.into(),
                fact: "今天下午去面试 Rust 后端岗位".into(),
                kind: "episode".into(),
                event_date: "2026-12-19".into(),
                follow_up: true,
                archived: false,
                created_at: String::new(),
                updated_at: String::new(),
            };
            let t0 = Instant::now();
            let res = chat.compose_proactive_checkin(sk, &ep).await;
            let ms = t0.elapsed().as_millis() as i64;
            match res {
                Some(txt) => {
                    let len = txt.chars().count();
                    let ok = len <= 90
                        && has_any(&txt, &["面试", "咋样", "顺不顺", "顺利"])
                        && has_none(&txt, &["作为ai", "提醒您", "您好"]);
                    cases.push(EvalCaseResult {
                        id: "NEW-3".into(),
                        category: "new".into(),
                        passed: ok,
                        latency_ms: ms,
                        detail: format!("主动惦记自然度={ok}, 字数={len}"),
                        reply_preview: preview(&txt, 120),
                    });
                }
                None => cases.push(EvalCaseResult {
                    id: "NEW-3".into(),
                    category: "new".into(),
                    passed: false,
                    latency_ms: ms,
                    detail: "未生成主动惦记文案".into(),
                    reply_preview: String::new(),
                }),
            }
        }
    }

    let total = cases.len();
    let passed = cases.iter().filter(|c| c.passed).count();
    let avg_latency_ms = if total > 0 {
        cases.iter().map(|c| c.latency_ms).sum::<i64>() / total as i64
    } else {
        0
    };
    let total_tokens = eval_store
        .get_provider_usage_summary(&service.config.app.timezone, None, None)
        .ok()
        .map(|map| map.values().map(|s| s.total.total_tokens).sum::<i64>())
        .unwrap_or(0);

    Ok(EvalReport {
        mode: "live".into(),
        provider: selected.name,
        model: target_model,
        passed,
        total,
        avg_latency_ms,
        total_tokens,
        cases,
    })
}

pub fn print_eval_report(report: &EvalReport) {
    println!("============================================================");
    println!(
        "TinyRobots Eval [{}] | Provider: {} | Model: {}",
        report.mode, report.provider, report.model
    );
    println!("============================================================");
    for c in &report.cases {
        let mark = if c.passed { "PASS" } else { "FAIL" };
        println!(
            "[{mark}] {:<6} ({:<17}) {:>5}ms | {}",
            c.id, c.category, c.latency_ms, c.detail
        );
        if !c.reply_preview.is_empty() {
            println!("       -> {}", c.reply_preview);
        }
    }
    println!("------------------------------------------------------------");
    println!(
        "Score: {}/{} | Avg latency: {}ms | Tokens: {}",
        report.passed, report.total, report.avg_latency_ms, report.total_tokens
    );
}
