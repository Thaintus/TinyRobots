use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::header;
use axum::response::{Html, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::chat_hook::{ChatBackend, ChatBackendError, ChatReplyData};
use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, WebSettings, WebhookSettings,
};
use tinyrobots::eval::run_offline_checks;
use tinyrobots::formatter::render_qq_plain_text;
use tinyrobots::llm::chat::{extract_recent_repeated_phrases, ChatService};
use tinyrobots::llm::memory::extract_recall_keywords_ex;
use tinyrobots::llm::LLMClient;
use tinyrobots::media::ImageInput;
use tinyrobots::meme_sources::RemoteMemeClient;
use tinyrobots::models::{ChatMessage, PushTarget, TargetType, UserMemory};
use tinyrobots::qq::client::QQBotClient;
use tinyrobots::qq::commands::{parse_incoming_message, CommandHandler, ReplyMeta};
use tinyrobots::service::MonitorService;
use tinyrobots::store::{ProviderInput, Store};
use tinyrobots::weather::{WeatherClient, WeatherReport};
use tinyrobots::web_fetch::{
    extract_non_image_urls, extract_web_search_query, fetch_url_summary, html_to_readable_text,
    parse_bing_rss_items, parse_ddg_lite_hits,
};

async fn spawn_mock_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn base_config(tmp: &TempDir) -> Config {
    Config {
        app: AppSettings {
            db_path: tmp.path().join("items1to7.db"),
            timezone: "Asia/Shanghai".to_string(),
            ..Default::default()
        },
        behavior: BehaviorSettings::default(),
        qq: QQSettings {
            enabled: true,
            mode: "websocket".to_string(),
            app_id: "1001".to_string(),
            client_secret: "secret_for_tests_1234567890".to_string(),
            dry_run: true,
            webhook: WebhookSettings::default(),
            ..Default::default()
        },
        web: WebSettings::default(),
        sources: vec![],
        config_path: tmp.path().join("config.yaml"),
    }
}

struct RecordingChatBackend {
    seen_inputs: Mutex<Vec<(String, String)>>,
    reply_text: String,
    checkin_reply: Option<String>,
}

impl RecordingChatBackend {
    fn new(reply_text: &str, checkin_reply: Option<&str>) -> Self {
        Self {
            seen_inputs: Mutex::new(Vec::new()),
            reply_text: reply_text.to_string(),
            checkin_reply: checkin_reply.map(str::to_string),
        }
    }
}

#[async_trait]
impl ChatBackend for RecordingChatBackend {
    async fn reply(
        &self,
        session_key: &str,
        user_text: &str,
        _images: Vec<ImageInput>,
    ) -> Result<ChatReplyData, ChatBackendError> {
        self.seen_inputs
            .lock()
            .unwrap()
            .push((session_key.to_string(), user_text.to_string()));
        Ok(ChatReplyData {
            text: self.reply_text.clone(),
            bubbles: vec![self.reply_text.clone()],
            provider_name: "mock".into(),
            model: "mock-1".into(),
            ..Default::default()
        })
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

    async fn compose_proactive_checkin(
        &self,
        _session_key: &str,
        _episode: &UserMemory,
    ) -> Option<String> {
        self.checkin_reply.clone()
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

#[test]
fn test_item1_qq_plain_text_formatting() {
    let md = concat!(
        "### **排查 OOM 退出码 137**\n",
        "- 第一步看 `dmesg -T | grep -i oom` 和 __oom_killed__\n",
        "- 参考 [官方说明](https://docs.docker.com/engine/oom) 了解 `memory_limit_bytes`\n",
        "```bash\n",
        "docker inspect --format='{{.State.OOMKilled}}' my_app\n",
        "```\n",
        "---\n",
        "今天最低 -1~2°C，保留 snake_case_ident 不乱改。"
    );
    let out = render_qq_plain_text(md);
    assert!(out.contains("【排查 OOM 退出码 137】"), "got: {out}");
    assert!(out.contains("• 第一步看 dmesg -T | grep -i oom 和 oom_killed"));
    assert!(out.contains("• 参考 官方说明 了解 memory_limit_bytes"));
    assert!(out.contains("〔bash〕"));
    assert!(out.contains("  docker inspect --format='{{.State.OOMKilled}}' my_app"));
    assert!(out.contains("────────"));
    assert!(out.contains("-1~2°C"));
    assert!(out.contains("snake_case_ident"));
    assert!(!out.contains("```"));
    assert!(!out.contains("**"));
    assert!(!out.contains('`'));
    assert!(!out.contains("https://docs.docker.com"));
}

#[tokio::test]
async fn test_item1_qq_delivery_strips_markdown_only_for_qq() {
    let sent_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sb = sent_bodies.clone();
    let mock_qq = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token": "tok_1", "expires_in": 7200})) }),
        )
        .route(
            "/v2/users/{uid}/messages",
            post({
                let sb = sb.clone();
                move |Json(body): Json<Value>| {
                    let sb = sb.clone();
                    async move {
                        if let Some(c) = body.get("content").and_then(|v| v.as_str()) {
                            sb.lock().unwrap().push(c.to_string());
                        }
                        Json(json!({"id": "qq_msg_1"}))
                    }
                }
            }),
        );
    let qq_base = spawn_mock_server(mock_qq).await;
    let tmp = TempDir::new().unwrap();
    let mut cfg = base_config(&tmp);
    cfg.qq.dry_run = false;
    cfg.qq.token_url = format!("{qq_base}/token");
    let store = Store::open(&cfg.app.db_path).unwrap();
    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(qq_base),
    ));
    let chat = Arc::new(RecordingChatBackend::new(
        "### **测试标题**\n用 `cargo test` 验证：\n```sh\ncargo test\n```",
        None,
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store,
        hc.clone(),
        qq,
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        chat,
    ));
    let cmd = Arc::new(CommandHandler::new(svc, false, false));
    cmd.handle_dispatch(json!({
        "t": "C2C_MESSAGE_CREATE",
        "d": {
            "id": "m_fmt_1",
            "content": "怎么跑测试",
            "author": {"user_openid": "U_FMT"}
        }
    }))
    .await;

    let sent = sent_bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("【测试标题】"), "sent: {}", sent[0]);
    assert!(sent[0].contains("〔sh〕"));
    assert!(!sent[0].contains("```"));
    assert!(!sent[0].contains("**"));
    assert!(!sent[0].contains('`'));
}

#[tokio::test]
async fn test_item2_url_reader_ssrf_parsers_and_chat_injection() {
    // 1. URL extraction filters out image URLs & trims Chinese punctuation
    let urls = extract_non_image_urls(
        "帮我看看 https://example.com/article?id=1，还有 https://cdn.test/pic.png。",
        2,
    );
    assert_eq!(urls, vec!["https://example.com/article?id=1".to_string()]);

    // 2. Search trigger rules
    assert_eq!(
        extract_web_search_query("帮我联网搜一下 Rust 最新稳定版本是多少").as_deref(),
        Some("Rust 最新稳定版本")
    );
    assert!(extract_web_search_query("今天晚上吃啥好").is_none());
    assert!(extract_web_search_query("帮我搜一下 Codex 额度重置").is_none());
    assert!(extract_web_search_query("帮我看看 https://example.com").is_none());

    // 3. HTML extraction & RSS/DDG parsers
    let (title, body) = html_to_readable_text(
        "<html><head><title>Rust &amp; SQLite</title><style>body{color:red}</style></head>\
         <body><script>alert(1)</script><article><h1>Title</h1><p>Fast &lt;1ms&gt; queries.</p></article></body></html>",
        500,
    );
    assert_eq!(title, "Rust & SQLite");
    assert!(body.contains("Fast <1ms> queries.") && !body.contains("alert(1)"));

    let rss = r#"<?xml version="1.0"?><rss><channel><item><title>Rust 1.100.1</title><link>https://blog.rust-lang.org/</link><description>Stable release</description></item></channel></rss>"#;
    let bing_hits = parse_bing_rss_items(rss, 3);
    assert_eq!(bing_hits.len(), 1);
    assert_eq!(bing_hits[0].title, "Rust 1.100.1");

    let ddg_html = r#"<a rel="nofollow" href="https://example.org" class='result-link'>Example Org</a><td class='result-snippet'>Clean &amp; fast snippet</td>"#;
    let ddg_hits = parse_ddg_lite_hits(ddg_html, 3);
    assert_eq!(ddg_hits.len(), 1);
    assert_eq!(ddg_hits[0].snippet, "Clean & fast snippet");

    // 4. SSRF rejects localhost & private IP when skip_ssrf=false
    let no_redir = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    assert!(
        fetch_url_summary(&no_redir, "http://127.0.0.1:8080/a", 5.0, false)
            .await
            .is_err()
    );
    assert!(
        fetch_url_summary(&no_redir, "http://localhost/admin", 5.0, false)
            .await
            .is_err()
    );
    assert!(
        fetch_url_summary(&no_redir, "http://169.254.169.254/latest", 5.0, false)
            .await
            .is_err()
    );

    // 5. End-to-end mock web page + mock OpenAI LLM verifying page summary injection
    let captured_sys: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let cap = captured_sys.clone();
    let mock_app = Router::new()
        .route("/go", get(|| async { Redirect::temporary("/article") }))
        .route(
            "/article",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    Html("<html><head><title>TinyRobots Bench</title></head><body><p>Memory dropped to 6 MiB.</p></body></html>"),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post({
                let cap = cap.clone();
                move |Json(body): Json<Value>| {
                    let cap = cap.clone();
                    async move {
                        if let Some(sys) = body["messages"][0]["content"].as_str() {
                            *cap.lock().unwrap() = sys.to_string();
                        }
                        Json(json!({
                            "model": "mock-llm",
                            "choices": [{"message": {"role": "assistant", "content": "这篇写的是内存降到了 6 MiB"}}],
                            "usage": {"prompt_tokens": 50, "completion_tokens": 12, "total_tokens": 62}
                        }))
                    }
                }
            }),
        );
    let base = spawn_mock_server(mock_app).await;
    let summary = fetch_url_summary(&no_redir, &format!("{base}/go"), 5.0, true)
        .await
        .unwrap();
    assert_eq!(summary.title, "TinyRobots Bench");
    assert!(summary.excerpt.contains("Memory dropped to 6 MiB"));

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("chat_url.db")).unwrap();
    store
        .create_provider(&ProviderInput {
            name: "mock".into(),
            protocol: "openai".into(),
            base_url: format!("{base}/v1"),
            api_key: Some("sk-test".into()),
            clear_api_key: false,
            model: "mock-llm".into(),
            models: vec!["mock-llm".into()],
            extra_headers: Default::default(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("off".into()),
            model_thinking: None,
        })
        .unwrap();
    let llm = Arc::new(LLMClient::new(""));
    let hc = Client::builder().no_proxy().build().unwrap();
    let chat = ChatService::with_http_clients(store, llm, None, hc, no_redir, "Asia/Shanghai")
        .with_skip_ssrf_for_test(true);

    let reply = chat
        .reply("c2c:u_url", &format!("帮我看看这个链接 {base}/go"), vec![])
        .await
        .unwrap();
    assert!(reply.text.contains("6 MiB"));
    let sys = captured_sys.lock().unwrap().clone();
    assert!(
        sys.contains("用户分享的网页正文参考")
            && sys.contains("TinyRobots Bench")
            && sys.contains("Memory dropped to 6 MiB"),
        "expected injected summary in system prompt, got: {sys}"
    );
}

#[test]
fn test_item3_colloquial_alias_splitting_and_fts_recall() {
    let kws =
        extract_recall_keywords_ex("那台桌面小主机最近有点发热，你觉得该垫高散热吗？", 6, true);
    assert!(
        kws.iter().any(|k| k.contains("小主机")),
        "expected 小主机 in {kws:?}"
    );

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("alias.db")).unwrap();
    store
        .add_user_memory(
            "c2c:u_alias",
            "买了Mac Mini M4当软路由（小主机/迷你电脑）",
            "episode",
            "2026-12-01",
            false,
            15,
        )
        .unwrap();
    let recalled = store
        .recall_history("c2c:u_alias", &kws, &std::collections::HashSet::new(), 5, 5)
        .unwrap();
    assert!(
        recalled
            .episodes
            .iter()
            .any(|m| m.fact.contains("Mac Mini M4")),
        "expected Mac Mini M4 recalled via alias 小主机, got {:?}",
        recalled.episodes
    );
}

#[tokio::test]
async fn test_item4_proactive_checkin_commands_and_scheduler() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = base_config(&tmp);
    cfg.behavior.quiet_hours = "23:00-07:00".to_string();
    let store = Store::open(&cfg.app.db_path).unwrap();
    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::new(cfg.qq.clone(), cfg.app.timezone.clone()));
    let chat = Arc::new(RecordingChatBackend::new(
        "ok",
        Some("今天面试咋样，没被拷打太狠吧"),
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        hc.clone(),
        qq,
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        chat,
    ));
    let cmd = CommandHandler::new(svc.clone(), false, false);
    let tgt = PushTarget::new(TargetType::C2c, "U_CHK", "subscriber");
    let sk = tgt.session_key();
    let mut meta = ReplyMeta::default();

    // Default OFF
    let r0 = cmd.handle_command(&tgt, "/checkin", &[], &mut meta).await;
    assert!(r0.contains("未开启"));
    // Enable ON
    let r1 = cmd
        .handle_command(&tgt, "/checkin on", &[], &mut meta)
        .await;
    assert!(r1.contains("已开启"));

    // Add a pending follow_up episode dated today (Asia/Shanghai)
    let today_str = Utc::now()
        .with_timezone(&tinyrobots::formatter::get_zone("Asia/Shanghai"))
        .format("%Y-%m-%d")
        .to_string();
    let ep = store
        .add_user_memory(
            &sk,
            "今天下午面试 Rust 岗位",
            "episode",
            &today_str,
            true,
            15,
        )
        .unwrap()
        .unwrap();

    // Nighttime (03:00 Beijing = 19:00 UTC prev day) -> skipped
    let future_day = (Utc::now() + ChronoDuration::days(1)).date_naive();
    let night_utc = Utc.from_utc_datetime(&future_day.and_hms_opt(19, 0, 0).unwrap());
    assert_eq!(
        svc.check_proactive_checkins(Some(night_utc), true, false)
            .await,
        0
    );

    // Daytime 8h+ after episode (14:30 Beijing = 06:30 UTC on next day) -> sends 1 proactive check-in!
    let send_utc = Utc.from_utc_datetime(&future_day.and_hms_opt(6, 30, 0).unwrap());
    let sent = svc
        .check_proactive_checkins(Some(send_utc), true, true)
        .await;
    assert_eq!(sent, 1);

    // Verify follow_up cleared & check-in logged to chat_messages
    let mems = store
        .list_user_memories(&sk, Some("episode"), true, 20)
        .unwrap();
    let ep_after = mems.into_iter().find(|m| m.id == ep.id).unwrap();
    assert!(!ep_after.follow_up);
    let hist = store.get_chat_history(&sk, 5).unwrap();
    assert!(hist.iter().any(|m| m.content.contains("面试咋样")));

    // Add another follow_up episode -> blocked by 36h cooldown 24h later
    store
        .add_user_memory(&sk, "明天复查胃镜", "episode", &today_str, true, 15)
        .unwrap();
    let too_soon = send_utc + ChronoDuration::hours(24);
    assert_eq!(
        svc.check_proactive_checkins(Some(too_soon), true, true)
            .await,
        0
    );

    // Disable OFF
    let r2 = cmd
        .handle_command(&tgt, "/checkin off", &[], &mut meta)
        .await;
    assert!(r2.contains("已关闭"));
}

#[test]
fn test_item5_anti_repetition_and_daily_state_variety() {
    let repeated_hist = vec![
        ChatMessage {
            id: 1,
            session_key: "s".into(),
            role: "assistant".into(),
            content: "要不晚上整碗红烧牛肉面加煎蛋".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: String::new(),
        },
        ChatMessage {
            id: 2,
            session_key: "s".into(),
            role: "assistant".into(),
            content: "实在想不到还是牛肉面最香".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: String::new(),
        },
    ];
    let reps = extract_recent_repeated_phrases(&repeated_hist);
    assert!(
        reps.iter().any(|r| r.contains("牛肉面")),
        "expected 牛肉面 in {reps:?}"
    );

    let varied_hist = vec![
        ChatMessage {
            id: 1,
            session_key: "s".into(),
            role: "assistant".into(),
            content: "刚伸了个大懒腰".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: String::new(),
        },
        ChatMessage {
            id: 2,
            session_key: "s".into(),
            role: "assistant".into(),
            content: "窗外起风了感觉要降温".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: String::new(),
        },
    ];
    assert!(extract_recent_repeated_phrases(&varied_hist).is_empty());

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("daily.db")).unwrap();
    let mut distinct = std::collections::HashSet::new();
    for _ in 0..25 {
        let ds = store
            .get_or_create_daily_state("Asia/Shanghai", None, true)
            .unwrap();
        distinct.insert(ds.text);
    }
    assert!(
        distinct.len() >= 10,
        "expected rich daily_state variety, got only {}",
        distinct.len()
    );
}

#[tokio::test]
async fn test_item6_group_speaker_parsing_nick_and_debounce_isolation() {
    // 1. Parse GROUP_AT_MESSAGE_CREATE & AT_MESSAGE_CREATE sender fields
    let parsed_grp = parse_incoming_message(&json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "gm1",
            "group_openid": "G100",
            "content": "<@!bot> 我不吃香菜",
            "author": {"member_openid": "OPENID_AAA111", "username": "老王"}
        }
    }))
    .unwrap();
    assert_eq!(parsed_grp.sender_id, "OPENID_AAA111");
    assert_eq!(parsed_grp.sender_name, "老王");
    assert_eq!(parsed_grp.text, "我不吃香菜");

    // 2. /nick command + debounce isolation between two group speakers
    let tmp = TempDir::new().unwrap();
    let cfg = base_config(&tmp);
    let store = Store::open(&cfg.app.db_path).unwrap();
    let mut settings = store.get_chat_settings().unwrap();
    settings.debounce_seconds = 0.08;
    store.save_chat_settings(&settings).unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::new(cfg.qq.clone(), cfg.app.timezone.clone()));
    let chat = Arc::new(RecordingChatBackend::new("记下啦", None));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        hc.clone(),
        qq,
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        chat.clone(),
    ));
    let cmd = Arc::new(CommandHandler::new(svc, false, true));

    let grp_tgt = PushTarget::new(TargetType::Group, "G100", "subscriber");
    let c2c_tgt = PushTarget::new(TargetType::C2c, "U1", "subscriber");
    let mut meta = ReplyMeta::default();

    // C2C /nick does not overwrite admin remark
    let r_c2c = cmd
        .handle_command_with_sender(&c2c_tgt, "/nick 老板", &[], "U1", "", false, &mut meta)
        .await;
    assert!(r_c2c.contains("私聊无需认人"));

    // Group /nick saves member nickname without polluting chat_sessions
    let r_nick = cmd
        .handle_command_with_sender(
            &grp_tgt,
            "/nick 小明",
            &[],
            "OPENID_AAA111",
            "",
            false,
            &mut meta,
        )
        .await;
    assert!(r_nick.contains("小明"));
    assert!(store.list_chat_sessions().unwrap().is_empty());

    // Two different members send messages inside the same debounce window
    cmd.handle_dispatch(json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "gm_deb_1",
            "group_openid": "G100",
            "content": "我花生过敏",
            "author": {"member_openid": "OPENID_AAA111"}
        }
    }))
    .await;
    cmd.handle_dispatch(json!({
        "t": "GROUP_AT_MESSAGE_CREATE",
        "d": {
            "id": "gm_deb_2",
            "group_openid": "G100",
            "content": "我超爱吃辣",
            "author": {"member_openid": "OPENID_BBB222", "username": "小红"}
        }
    }))
    .await;

    tokio::time::sleep(std::time::Duration::from_millis(220)).await;

    let inputs = chat.seen_inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1, "expected 1 debounced batch");
    assert_eq!(inputs[0].0, "group:G100");
    assert!(
        inputs[0].1.contains("[发言人: 小明] 我花生过敏")
            && inputs[0].1.contains("[发言人: 小红] 我超爱吃辣"),
        "expected preserved multi-speaker tags, got: {}",
        inputs[0].1
    );
}

#[test]
fn test_item7_offline_eval_suite_all_pass() {
    let report = run_offline_checks();
    assert_eq!(report.total, 10);
    assert_eq!(
        report.passed, report.total,
        "offline eval had failures: {:?}",
        report.cases
    );
}
