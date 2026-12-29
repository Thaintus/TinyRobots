use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{Duration, Utc};
use ed25519_dalek::Signer;
use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, WebSettings, WebhookSettings,
};
use tinyrobots::llm::chat::{
    extract_draw_directive, extract_meme_directive, ChatService, QueryIntent,
};
use tinyrobots::llm::protocols::normalize_turn_messages;
use tinyrobots::llm::quirks::gemini_thinking_config;
use tinyrobots::llm::{ChatTurnMessage, LLMClient};
use tinyrobots::media::{parse_data_url_image, MAX_IMAGE_BYTES};
use tinyrobots::meme_sources::{MemeSourceEndpoints, RemoteMemeClient};
use tinyrobots::models::{
    Confidence, Product, PushTarget, ResetEvent, TargetType, Tier, UserMemory,
};
use tinyrobots::qq::commands::{is_instant_command, CommandHandler, ReplyMeta};
use tinyrobots::qq::crypto::derive_signing_key;
use tinyrobots::qq::webhook_bot::create_standalone_webhook_app;
use tinyrobots::service::MonitorService;
use tinyrobots::store::{ProviderInput, Store, UsageRecord};
use tinyrobots::weather::{simplify_cn_place, WeatherClient, WeatherEndpoints};
use tinyrobots::web::create_web_app;
use tinyrobots::web_fetch::{extract_web_search_query, html_to_readable_text, parse_ddg_lite_hits};

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

async fn spawn_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn make_config(tmp: &TempDir) -> Config {
    Config {
        app: AppSettings {
            db_path: tmp.path().join("audit.db"),
            timezone: "Asia/Shanghai".to_string(),
            ..Default::default()
        },
        behavior: BehaviorSettings::default(),
        qq: QQSettings {
            mode: "websocket".to_string(),
            app_id: "1001".to_string(),
            client_secret: "audit_test_secret_ed25519".to_string(),
            dry_run: true,
            subscribe_token: "tok123".to_string(),
            webhook: WebhookSettings::default(),
            ..Default::default()
        },
        web: WebSettings {
            enabled: true,
            admin_password: "admin-pass-123".to_string(),
            ..Default::default()
        },
        sources: vec![],
        config_path: tmp.path().join("config.yaml"),
    }
}

#[tokio::test]
async fn test_bearer_rate_limit_csrf_and_memecub_error_mapping() {
    // Mock upstream MemeCub returning 401 so we verify the Web API maps it to 502 (not 401!)
    let mc_mock = Router::new().route(
        "/search",
        get(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad key"}))) }),
    );
    let mc_base = spawn_server(mc_mock).await;

    let tmp = TempDir::new().unwrap();
    let cfg = make_config(&tmp);
    let store = Store::open(&cfg.app.db_path).unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(tinyrobots::qq::client::QQBotClient::new(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
    ));
    let weather = Arc::new(WeatherClient::new(http.clone()));
    let remote_memes = Arc::new(RemoteMemeClient::with_endpoints(
        http.clone(),
        MemeSourceEndpoints {
            memecub_url: format!("{mc_base}/search"),
            bqb_contents_url: format!("{mc_base}/bqb"),
            skip_ssrf_for_test: true,
        },
    ));
    let llm = Arc::new(LLMClient::for_tests(http.clone(), http.clone()));
    let chat = Arc::new(ChatService::new(
        store.clone(),
        llm,
        Some(remote_memes.clone()),
        "Asia/Shanghai",
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        http.clone(),
        qq,
        weather,
        remote_memes,
        chat,
    ));
    let app = create_web_app(svc, false);
    let base = spawn_server(app).await;

    // 1. CSRF middleware blocks cross-site mutating requests with 403
    let csrf_sfs = http
        .post(format!("{base}/api/chat/memories"))
        .header("Authorization", "Bearer admin-pass-123")
        .header("Sec-Fetch-Site", "cross-site")
        .json(&json!({"session_key": "c2c:u1", "fact": "爱喝茶", "kind": "fact"}))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_sfs.status(), StatusCode::FORBIDDEN);

    let csrf_origin = http
        .post(format!("{base}/api/chat/memories"))
        .header("Authorization", "Bearer admin-pass-123")
        .header("Origin", "https://evil.attacker.example")
        .json(&json!({"session_key": "c2c:u1", "fact": "爱喝茶", "kind": "fact"}))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_origin.status(), StatusCode::FORBIDDEN);

    // 2. Non-ASCII / malformed event_date rejected with 400
    let bad_date = http
        .post(format!("{base}/api/chat/memories"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "session_key": "c2c:u1",
            "fact": "周三去体检",
            "kind": "episode",
            "event_date": "十二月二十日"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_date.status(), StatusCode::BAD_REQUEST);

    // 3. checkin_enabled round-trip via PUT /api/chat/memories/notes -> GET /api/chat/memories
    let put_notes = http
        .put(format!("{base}/api/chat/memories/notes"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "session_key": "c2c:u1",
            "checkin_enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_notes.status(), StatusCode::OK);
    let get_mem: Value = http
        .get(format!("{base}/api/chat/memories?session_key=c2c%3Au1"))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_mem["familiarity"]["checkin_enabled"], true);

    // 4. Upstream MemeCub 401 maps to 502 Bad Gateway (never logs out admin with 401!)
    let mc_resp = http
        .get(format!(
            "{base}/api/memes/remote/memecub/search?q=%E7%8C%AB"
        ))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap();
    assert_eq!(mc_resp.status(), StatusCode::BAD_GATEWAY);

    // 5. Provider update validates non-empty name/model
    let created: Value = http
        .post(format!("{base}/api/providers"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "name": "P1",
            "protocol": "openai",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-4.1-mini"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = created["provider"]["id"].as_i64().unwrap();
    let empty_name = http
        .put(format!("{base}/api/providers/{pid}"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "name": "   ",
            "protocol": "openai",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-4.1-mini"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_name.status(), StatusCode::BAD_REQUEST);

    // 6. Bearer brute-force attempts get rate-limited to 429 (H1)
    let mut saw_429 = false;
    for _ in 0..10 {
        let r = http
            .get(format!("{base}/api/providers"))
            .header("Authorization", "Bearer wrong-password")
            .send()
            .await
            .unwrap();
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_429 = true;
            break;
        }
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(saw_429, "repeated bad Bearer tokens must trigger 429");
}

#[tokio::test]
async fn test_turn_normalization_gemini_thinking_and_clear_quota_persistence() {
    // 1. Consecutive assistant turns & leading assistant turn normalized safely (H3)
    let raw = vec![
        ChatTurnMessage::new("assistant", "早安天气提醒"),
        ChatTurnMessage::new("assistant", "顺嘴问一句面试咋样"),
        ChatTurnMessage::new("user", "挺顺的！"),
        ChatTurnMessage::new("user", "刚吃完饭"),
    ];
    let norm = normalize_turn_messages(&raw);
    assert_eq!(norm.len(), 3);
    assert_eq!(norm[0].role, "user");
    assert_eq!(norm[1].role, "assistant");
    assert!(norm[1].content.contains("早安天气提醒"));
    assert!(norm[1].content.contains("顺嘴问一句面试咋样"));
    assert_eq!(norm[2].role, "user");
    assert!(norm[2].content.contains("挺顺的！"));
    assert!(norm[2].content.contains("刚吃完饭"));

    // 2. Gemini 2.5 Pro "off" uses minimum budget 128 (never 0) and bumps maxOutputTokens (H8)
    let cfg_pro_off = gemini_thinking_config("gemini-2.5-pro", "off").unwrap();
    assert_eq!(cfg_pro_off["thinkingBudget"], 128);
    let cfg_flash_off = gemini_thinking_config("gemini-2.5-flash", "off").unwrap();
    assert_eq!(cfg_flash_off["thinkingBudget"], 0);

    let captured_gem = Arc::new(Mutex::new(Vec::<Value>::new()));
    let cg = captured_gem.clone();
    let mock_llm = Router::new()
        .route(
            "/v1beta/models/{model_action}",
            post({
                let cg = cg.clone();
                move |Json(body): Json<Value>| {
                    let cg = cg.clone();
                    async move {
                        cg.lock().unwrap().push(body);
                        Json(json!({
                            "candidates": [{"content": {"parts": [{"text": "ok!"}]}}]
                        }))
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{"message": {"content": "哈哈收到"}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                }))
            }),
        );
    let llm_base = spawn_server(mock_llm).await;

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("t.db")).unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let llm = Arc::new(LLMClient::for_tests(http.clone(), http.clone()));

    let gem_prov = store
        .create_provider(&ProviderInput {
            name: "Gem".into(),
            protocol: "gemini".into(),
            base_url: llm_base.clone(),
            api_key: Some("k".into()),
            clear_api_key: false,
            model: "gemini-2.5-flash".into(),
            models: vec![],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(false),
            thinking_enabled: Some(true),
            thinking_effort: Some("medium".into()),
            model_thinking: None,
        })
        .unwrap();
    let _ = llm
        .chat(
            &gem_prov,
            &raw,
            &[],
            "sys",
            0.5,
            512, // smaller than 2048 budget -> must auto-bump!
            10.0,
        )
        .await
        .unwrap();
    {
        let bodies = captured_gem.lock().unwrap();
        let req = &bodies[0];
        let max_out = req["generationConfig"]["maxOutputTokens"].as_i64().unwrap();
        assert!(
            max_out >= 2048 + 512,
            "Gemini thinking must bump maxOutputTokens, got {max_out}"
        );
        assert_eq!(req["contents"][0]["role"], "user");
        assert_eq!(req["contents"][1]["role"], "model");
        assert_eq!(req["contents"][2]["role"], "user");
    }

    // 3. /clear MUST NOT reset daily user turn limit (H5)
    store
        .create_provider(&ProviderInput {
            name: "OAI".into(),
            protocol: "openai".into(),
            base_url: format!("{llm_base}/v1"),
            api_key: Some("k".into()),
            clear_api_key: false,
            model: "gpt-4.1-mini".into(),
            models: vec![],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("medium".into()),
            model_thinking: None,
        })
        .unwrap();
    let mut s = store.get_chat_settings().unwrap();
    s.daily_user_limit = 2;
    s.memory_enabled = false;
    s.meme_enabled = false;
    store.save_chat_settings(&s).unwrap();

    let chat = ChatService::new(store.clone(), llm, None, "Asia/Shanghai");
    chat.reply("c2c:quota_u", "第1句", vec![]).await.unwrap();
    chat.reply("c2c:quota_u", "第2句", vec![]).await.unwrap();
    // User tries to bypass quota via /clear
    store.clear_chat_history(Some("c2c:quota_u")).unwrap();
    let err = chat
        .reply("c2c:quota_u", "第3句", vec![])
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "DAILY_USER_LIMIT");

    // 4. Non-ASCII event_date in DB does NOT panic build_system_prompt (H2)
    let bad_ep = UserMemory {
        id: 1,
        session_key: "c2c:u".into(),
        fact: "测试事件".into(),
        kind: "episode".into(),
        event_date: "一二三x".into(), // 10 bytes, non-ASCII!
        follow_up: false,
        archived: false,
        created_at: String::new(),
        updated_at: String::new(),
    };
    let sys = chat.build_system_prompt(
        "base",
        false,
        false,
        None,
        true,
        QueryIntent::Casual,
        false,
        false,
        false,
        "",
        false,
        "",
        &[],
        "",
        None,
        "",
        &[],
        &[bad_ep],
        "",
        None,
        false,
        &[],
        &[],
        &[],
        None,
        &[],
        false,
        false,
        false,
        false,
    );
    assert!(sys.contains("[一二三x]"));

    // 5. Tightened [MEME] / [DRAW] directive regexes don't eat normal brackets (L5)
    let valid_ids: HashSet<i64> = [7].into_iter().collect();
    let (txt1, mid, _) =
        extract_meme_directive("结构体 [MemeItem] 挺好用 [MEME:7]", Some(&valid_ids), false);
    assert_eq!(mid, Some(7));
    assert!(txt1.contains("[MemeItem]"));
    let (txt2, dp, _) = extract_draw_directive("参考 [drawing] 规范 [DRAW:小猫]", true);
    assert_eq!(dp, "小猫");
    assert!(txt2.contains("[drawing]"));
}

#[test]
fn test_web_fetch_html_ddg_and_search_guards() {
    // Self-closing <svg/> + separate <nav> & <footer> + truncated unclosed <script> (H7)
    let html = r#"
        <html><head><title>测试页面</title></head>
        <body>
            <nav>顶部菜单</nav>
            <svg class="icon" />
            <p>这是真正的文章正文内容。</p>
            <svg><path d="M0 0"/></svg>
            <footer>底部版权</footer>
            <script>var leak_should_never_appear = 12345;
    "#;
    let (title, excerpt) = html_to_readable_text(html, 500);
    assert_eq!(title, "测试页面");
    assert!(excerpt.contains("这是真正的文章正文内容"));
    assert!(!excerpt.contains("顶部菜单"));
    assert!(!excerpt.contains("底部版权"));
    assert!(!excerpt.contains("leak_should_never_appear"));

    // DDG Lite snippet alignment when first link has no snippet (H7)
    let ddg_html = r#"
        <table>
            <tr><td><a class="result-link" href="https://ad.example/">广告无摘要</a></td></tr>
            <tr><td><a class="result-link" href="https://real.example/">真正结果</a></td></tr>
            <tr><td class="result-snippet">这是真正结果的摘要说明</td></tr>
        </table>
    "#;
    let hits = parse_ddg_lite_hits(ddg_html, 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "真正结果");
    assert_eq!(hits[0].snippet, "这是真正结果的摘要说明");

    // Past-tense/memory reference must not trigger live web search (M7)
    assert!(extract_web_search_query("昨天帮我搜一下那个资料还记得吗").is_none());
    assert!(extract_web_search_query("帮我搜一下之前聊过的那家店").is_none());
    assert!(extract_web_search_query("帮我搜一下 Rust 最新稳定版本号").is_some());
}

#[tokio::test]
async fn test_weather_overseas_cn_geocode_simplify_and_remark_guards() {
    let mock = Router::new().route(
        "/nominatim",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            let q = params.get("q").map(String::as_str).unwrap_or("");
            let cc = params.get("countrycodes").map(String::as_str).unwrap_or("");
            if q == "东京" && cc == "cn" {
                // Non-admin street match inside China
                Json(json!([{
                    "name": "东京大道",
                    "class": "highway",
                    "addresstype": "road",
                    "lat": "34.81",
                    "lon": "114.31",
                    "address": {"province": "河南省", "city": "开封市", "country_code": "cn"}
                }]))
            } else if q == "东京" {
                // Global pass returns actual Tokyo
                Json(json!([{
                    "name": "東京都",
                    "class": "boundary",
                    "addresstype": "province",
                    "lat": "35.6762",
                    "lon": "139.6503",
                    "address": {"state": "東京都", "country_code": "jp"}
                }]))
            } else {
                Json(json!([]))
            }
        }),
    );
    let base = spawn_server(mock).await;
    let http = Client::builder().no_proxy().build().unwrap();
    let wc = WeatherClient::with_endpoints(
        http,
        WeatherEndpoints {
            nominatim_url: format!("{base}/nominatim"),
            geocode_url: format!("{base}/geocode"),
            forecast_url: format!("{base}/forecast"),
        },
    );

    let tokyo = wc.geocode_location("东京").await.unwrap();
    assert_eq!(tokyo.country_code, "JP");
    assert!((tokyo.latitude - 35.6762).abs() < 0.01);

    // simplify_cn_place fixes (M5)
    assert_eq!(simplify_cn_place("浙江省杭州市余杭区"), "余杭");
    assert_eq!(simplify_cn_place("上海市浦东新区"), "浦东新区");
    assert_eq!(simplify_cn_place("成都市·高新区"), "高新区");
    assert_eq!(simplify_cn_place("成都·高新区"), "成都 高新区");

    // Weather remark dedup ignores non-forecast replies (M5)
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("w.db")).unwrap();
    store
        .append_chat_message(
            "c2c:u1",
            "assistant",
            "你还没设置天气提醒呀",
            "天气",
            "weather",
            100,
        )
        .unwrap();
    store
        .append_chat_message(
            "c2c:u1",
            "assistant",
            "☀️ 烟台市·莱山区\n实况：晴 10.0°C\n今天：晴 5~12°C\n\n风有点凉记得加外套。",
            "天气提醒",
            "weather",
            100,
        )
        .unwrap();
    let remarks = store.list_recent_weather_remarks("c2c:u1", 5).unwrap();
    assert_eq!(remarks.len(), 1);
    assert!(remarks[0].contains("风有点凉"));
}

#[tokio::test]
async fn test_meme_concurrency_magic_bytes_checkin_prune_and_qq_guards() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("m.db")).unwrap();

    // 1. Spoofed non-image rejected by magic byte check (M3)
    let spoof_data_url = format!(
        "data:image/png;base64,{}",
        BASE64.encode(b"<html><body>not an image</body></html>")
    );
    assert!(parse_data_url_image(&spoof_data_url, "evil.png", MAX_IMAGE_BYTES).is_err());
    assert!(store
        .add_meme(
            b"<html>not png</html>",
            "image/png",
            "evil.png",
            "test",
            true,
            ""
        )
        .is_err());

    // 2. Concurrent identical add_meme never fails or deletes live file (H4)
    let mut handles = Vec::new();
    for i in 0..6 {
        let s = store.clone();
        handles.push(std::thread::spawn(move || {
            s.add_meme(
                TINY_PNG,
                "image/png",
                "same.png",
                &format!("标签{i}"),
                true,
                "web:admin",
            )
        }));
    }
    let mut first_item = None;
    for h in handles {
        let (item, _) = h.join().unwrap().unwrap();
        first_item = Some(item);
    }
    let meme = first_item.unwrap();
    assert!(store.get_meme_path(&meme).unwrap().exists());

    // 3. Local meme search ranks multi-keyword hits higher (M10)
    let mut png2 = TINY_PNG.to_vec();
    png2.push(0x00);
    let mut png3 = TINY_PNG.to_vec();
    png3.push(0x01);
    let (m_one, _) = store
        .add_meme(&png2, "image/png", "a.png", "猫猫", true, "")
        .unwrap();
    let (m_two, _) = store
        .add_meme(&png3, "image/png", "b.png", "猫猫, 摆烂", true, "")
        .unwrap();
    let ranked = store
        .search_local_memes("猫猫 摆烂", true, &HashSet::new(), 5)
        .unwrap();
    assert_eq!(ranked[0].id, m_two.id);
    assert!(ranked.iter().any(|m| m.id == m_one.id));

    // 4. Proactive check-in SQL does NOT starve behind sessions with no follow-up episodes (M4)
    let old_ts = Utc::now() - Duration::hours(12);
    for i in 0..6 {
        let sk = format!("c2c:empty_{i}");
        store.set_checkin_enabled(&sk, true).unwrap();
    }
    store.set_checkin_enabled("c2c:has_ep", true).unwrap();
    let today_str = Utc::now().format("%Y-%m-%d").to_string();
    store
        .add_user_memory(
            "c2c:has_ep",
            "今天去复查牙齿",
            "episode",
            &today_str,
            true,
            10,
        )
        .unwrap();
    let due = store
        .list_due_proactive_checkins("Asia/Shanghai", 1, 1, Some(old_ts + Duration::hours(12)), 2)
        .unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].0, "c2c:has_ep");

    // 5. Operational row pruning removes old rows and preserves recent rows (M8)
    let old_dt = Utc::now() - Duration::days(200);
    let ev_old = ResetEvent {
        fingerprint: "fp_old_sup".into(),
        source_name: "src".into(),
        source_label: "Src".into(),
        tier: Tier::Community,
        product: Product::Codex,
        title: "old".into(),
        summary: String::new(),
        url: String::new(),
        original_url: String::new(),
        canonical_url: String::new(),
        tweet_id: None,
        author: String::new(),
        event_kind: String::new(),
        scope: String::new(),
        confidence: Confidence::High,
        attribution: String::new(),
        published_at: old_dt,
        published_is_fallback: false,
        match_reasons: vec![],
        extra: Default::default(),
    };
    store
        .save_event(&ev_old, "suppressed", Some("too_old"), Some(old_dt))
        .unwrap();
    store
        .record_llm_usage(&UsageRecord {
            provider_id: None,
            provider_name: "P".into(),
            model: "m".into(),
            source: "chat".into(),
            thinking_effort: "off".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            reasoning_tokens: 0,
            total_tokens: 2,
            latency_ms: 10,
        })
        .unwrap();
    let (_pq, seen_del, _usage_del) = store.prune_old_operational_rows(None).unwrap();
    assert_eq!(seen_del, 1);

    // 6. Webhook rejects stale X-Signature-Timestamp replay (>300s) even with valid Ed25519 sig (M9)
    let cfg = make_config(&tmp);
    let secret = cfg.qq.client_secret.clone();
    let svc = Arc::new(MonitorService::new(cfg).unwrap());
    let wh_base = spawn_server(create_standalone_webhook_app(svc.clone())).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    let body_bytes = br#"{"op":0,"t":"FRIEND_ADD","d":{"openid":"u1"}}"#;
    let stale_ts = (Utc::now().timestamp() - 600).to_string();
    let mut to_sign = stale_ts.as_bytes().to_vec();
    to_sign.extend_from_slice(body_bytes);
    let sig_hex = hex::encode(
        derive_signing_key(&secret)
            .unwrap()
            .sign(&to_sign)
            .to_bytes(),
    );
    let resp = hc
        .post(format!("{wh_base}/qq/webhook"))
        .header("X-Signature-Ed25519", &sig_hex)
        .header("X-Signature-Timestamp", &stale_ts)
        .body(Bytes::from_static(body_bytes))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 7. Non-slash Chinese chat sentences are NOT hijacked as commands (M11)
    assert!(!is_instant_command("最近 有点累不想加班", false));
    assert!(!is_instant_command("状态 不太好头疼", false));
    assert!(!is_instant_command("检查 一下这段代码哪里错了", false));
    assert!(!is_instant_command("帮助 我看看这个日志", false));
    assert!(is_instant_command("状态", false));
    assert!(is_instant_command("最近", false));
    assert!(is_instant_command("最新 codex", false));

    let cmd = CommandHandler::new(svc, false, false);
    let tgt = PushTarget::new(TargetType::C2c, "u_chat", "subscriber");
    let mut meta = ReplyMeta::default();
    // Since no provider is configured, natural chat returns NO_PROVIDER notice (NOT /status or /latest!)
    let rep = cmd
        .handle_command(&tgt, "状态 不太好有点感冒", &[], &mut meta)
        .await;
    assert!(
        !rep.contains("监控运行中"),
        "natural chat was hijacked by /status: {rep}"
    );
}

#[tokio::test]
async fn test_ponytail_pass2_net_caps_batch_seed_and_body_limits() {
    use tinyrobots::net::{bytes_capped, json_capped};

    // 1. bytes_capped exact-cap boundary (Content-Length & chunked) + json_capped truncation guard
    let exact_json = r#"{"ok":true}"#; // 11 bytes
    let over_json = r#"{"ok":true} "#; // 12 bytes
    let net_mock = Router::new()
        .route("/exact", get(move || async move { exact_json }))
        .route("/over", get(move || async move { over_json }))
        .route(
            "/chunked_exact",
            get(|| async {
                let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                    Ok(Bytes::from_static(br#"{"ok":"#)),
                    Ok(Bytes::from_static(br#"true}"#)),
                ];
                axum::body::Body::from_stream(futures_util::stream::iter(chunks))
            }),
        )
        .route(
            "/chunked_over",
            get(|| async {
                let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
                    Ok(Bytes::from_static(br#"{"ok":"#)),
                    Ok(Bytes::from_static(br#"true}!"#)),
                ];
                axum::body::Body::from_stream(futures_util::stream::iter(chunks))
            }),
        );
    let net_base = spawn_server(net_mock).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    let (b1, t1) = bytes_capped(
        hc.get(format!("{net_base}/exact")).send().await.unwrap(),
        exact_json.len(),
    )
    .await
    .unwrap();
    assert_eq!(b1, exact_json.as_bytes());
    assert!(!t1, "exact Content-Length == cap must not be truncated");

    let (b2, t2) = bytes_capped(
        hc.get(format!("{net_base}/over")).send().await.unwrap(),
        exact_json.len(),
    )
    .await
    .unwrap();
    assert_eq!(b2.len(), exact_json.len());
    assert!(t2, "Content-Length > cap must report truncated");

    let (b3, t3) = bytes_capped(
        hc.get(format!("{net_base}/chunked_exact"))
            .send()
            .await
            .unwrap(),
        exact_json.len(),
    )
    .await
    .unwrap();
    assert_eq!(b3, exact_json.as_bytes());
    assert!(!t3, "chunked body == cap must not be truncated");

    let (b4, t4) = bytes_capped(
        hc.get(format!("{net_base}/chunked_over"))
            .send()
            .await
            .unwrap(),
        exact_json.len(),
    )
    .await
    .unwrap();
    assert_eq!(b4.len(), exact_json.len());
    assert!(t4, "chunked body > cap must report truncated");

    let parsed_exact: Option<Value> = json_capped(
        hc.get(format!("{net_base}/exact")).send().await.unwrap(),
        exact_json.len(),
    )
    .await;
    assert_eq!(parsed_exact, Some(json!({"ok": true})));

    let parsed_over: Option<Value> = json_capped(
        hc.get(format!("{net_base}/over")).send().await.unwrap(),
        exact_json.len(),
    )
    .await;
    assert!(
        parsed_over.is_none(),
        "json_capped must reject truncated responses even when prefix is valid JSON"
    );

    // 2. seed_events_batch accurately counts only newly inserted rows (ignoring duplicates)
    let tmp = TempDir::new().unwrap();
    let cfg = make_config(&tmp);
    let store = Store::open(&cfg.app.db_path).unwrap();
    let now = Utc::now();
    let make_ev = |id: &str| ResetEvent {
        fingerprint: format!("fp-{id}"),
        source_name: "src".into(),
        source_label: "Src".into(),
        tier: Tier::Official,
        product: Product::Codex,
        title: format!("Reset {id}"),
        summary: "ok".into(),
        published_at: now,
        url: format!("https://example.com/{id}"),
        original_url: format!("https://example.com/{id}"),
        canonical_url: format!("https://example.com/{id}"),
        tweet_id: None,
        author: "official".into(),
        event_kind: "completed".into(),
        scope: "global".into(),
        confidence: Confidence::High,
        attribution: "official".into(),
        published_is_fallback: false,
        match_reasons: vec![],
        extra: serde_json::Map::new(),
    };
    let ev1 = make_ev("1");
    let ev2 = make_ev("2");
    // Duplicate ev1 inside same batch -> should count (2, 0), not (3, 0)
    let inserted = store
        .seed_events_batch(&[ev1.clone(), ev1.clone(), ev2.clone()], now)
        .unwrap();
    assert_eq!(inserted, (2, 0));
    // Re-seeding existing events -> should count (0, 0)
    let inserted_again = store.seed_events_batch(&[ev1, ev2], now).unwrap();
    assert_eq!(inserted_again, (0, 0));

    // 3. Route-scoped DefaultBodyLimit precedence: /api/auth/login (64 KiB) vs /api/memes (28 MiB)
    let svc = Arc::new(MonitorService::new(cfg).unwrap());
    let web_base = spawn_server(create_web_app(svc, false)).await;
    let oversized_login = format!(r#"{{"password":"{}"}}"#, "a".repeat(70 * 1024));
    let login_resp = hc
        .post(format!("{web_base}/api/auth/login"))
        .header("content-type", "application/json")
        .body(oversized_login)
        .send()
        .await
        .unwrap();
    assert_eq!(
        login_resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "/api/auth/login must enforce 64 KiB body limit"
    );

    // Authenticate first, then send a >1.2 MiB JSON body to /api/memes to verify the 28 MiB route cap
    // overrides the 1 MiB outer router limit (returns 400 validation error, NOT 413!)
    let ok_login = hc
        .post(format!("{web_base}/api/auth/login"))
        .json(&json!({"password": "admin-pass-123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_login.status(), StatusCode::OK);
    let cookie = ok_login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let big_memes_body = format!(r#"{{"items":[],"pad":"{}"}}"#, "x".repeat(1200 * 1024));
    let memes_resp = hc
        .post(format!("{web_base}/api/memes"))
        .header(reqwest::header::COOKIE, &cookie)
        .header("content-type", "application/json")
        .body(big_memes_body)
        .send()
        .await
        .unwrap();
    assert_ne!(
        memes_resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "/api/memes must override global 1 MiB body limit with 28 MiB"
    );
    assert_eq!(memes_resp.status(), StatusCode::BAD_REQUEST);

    // 4. RFC 9110 weak ETag matching on `/` and `/api/memes/{id}/file` (Pass 3 fix)
    let idx_ok = hc.get(format!("{web_base}/")).send().await.unwrap();
    if let Some(etag) = idx_ok
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
    {
        let strong_form = etag.strip_prefix("W/").unwrap_or(etag);
        let idx_304 = hc
            .get(format!("{web_base}/"))
            .header(reqwest::header::IF_NONE_MATCH, strong_form)
            .send()
            .await
            .unwrap();
        assert_eq!(
            idx_304.status(),
            StatusCode::NOT_MODIFIED,
            "strong ETag form must match weak index ETag"
        );
    }

    let (meme_item, _) = store
        .add_meme(TINY_PNG, "image/png", "e.png", "test", true, "")
        .unwrap();
    let meme_ok = hc
        .get(format!("{web_base}/api/memes/{}/file", meme_item.id))
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(meme_ok.status(), StatusCode::OK);
    let meme_etag = meme_ok
        .headers()
        .get(reqwest::header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let weak_form = format!("W/{meme_etag}");
    let meme_304 = hc
        .get(format!("{web_base}/api/memes/{}/file", meme_item.id))
        .header(reqwest::header::COOKIE, &cookie)
        .header(reqwest::header::IF_NONE_MATCH, &weak_form)
        .send()
        .await
        .unwrap();
    assert_eq!(
        meme_304.status(),
        StatusCode::NOT_MODIFIED,
        "proxy-weakened If-None-Match (W/\"...\") must match strong meme ETag"
    );

    // 5. ChineseBQB GhContentEntry tolerates explicit JSON nulls in category & item listings (Pass 3 fix)
    let bqb_mock = Router::new()
        .route(
            "/contents",
            get(|| async {
                Json(json!([
                    {"type": "dir", "name": "001_CatBQB", "size": null, "download_url": null},
                    {"type": null, "name": null, "size": null, "download_url": null}
                ]))
            }),
        )
        .route(
            "/contents/{cat}",
            get(|| async {
                Json(json!([
                    {"type": "file", "name": "ok.png", "size": null, "download_url": "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/001_CatBQB/ok.png"},
                    {"type": "submodule", "name": "sub", "size": null, "download_url": null}
                ]))
            }),
        );
    let bqb_base = spawn_server(bqb_mock).await;
    let rm = RemoteMemeClient::with_endpoints(
        hc.clone(),
        MemeSourceEndpoints {
            memecub_url: format!("{bqb_base}/unused"),
            bqb_contents_url: format!("{bqb_base}/contents"),
            skip_ssrf_for_test: true,
        },
    );
    let cats = rm.list_bqb_categories(true).await.unwrap();
    assert_eq!(cats.len(), 1);
    let (items, total) = rm
        .list_bqb_items("001_CatBQB", "", 10, 0, false, true)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(items[0].filename, "ok.png");
}

#[tokio::test]
async fn test_natural_language_weather_policy_weekdays_pause_and_scheduler() {
    use chrono::TimeZone;
    use tinyrobots::llm::chat::{
        extract_weather_set_directive, should_inject_weather_context, WeatherSetDirective,
    };
    use tinyrobots::models::ChatMessage;
    use tinyrobots::weather::{
        normalize_paused_until, normalize_weather_weekdays, weather_weekdays_contains,
        weather_weekdays_label,
    };

    // 1. Weekday & pause helper normalization / labels
    assert_eq!(
        normalize_weather_weekdays("工作日").as_deref(),
        Some("1,2,3,4,5")
    );
    assert_eq!(
        normalize_weather_weekdays("周一三五").as_deref(),
        Some("1,3,5")
    );
    assert_eq!(
        normalize_weather_weekdays("1,2,4,5,6,7").as_deref(),
        Some("1,2,4,5,6,7")
    );
    assert_eq!(weather_weekdays_label("1,2,3,4,5"), "工作日");
    assert_eq!(weather_weekdays_label("6,7"), "仅周末");
    assert_eq!(weather_weekdays_label("1,2,4,5,6,7"), "除周三外每天");
    assert_eq!(weather_weekdays_label("1,3,5"), "周一、三、五");
    assert!(weather_weekdays_contains("1,2,3,4,5", chrono::Weekday::Mon));
    assert!(!weather_weekdays_contains(
        "1,2,3,4,5",
        chrono::Weekday::Sat
    ));
    assert!(!weather_weekdays_contains(
        "1,2,3,4,5",
        chrono::Weekday::Sun
    ));
    assert_eq!(
        normalize_paused_until("2026-12-25").as_deref(),
        Some("2026-12-25")
    );
    assert_eq!(normalize_paused_until("").as_deref(), Some(""));
    assert!(normalize_paused_until("not-a-date").is_none());

    // 2. Directive extraction (both string and JSON array weekdays, plus stripping)
    let (clean1, dir1) = extract_weather_set_directive(
        r#"行，周末撤掉，只留工作日的早报。[WEATHER_SET:{"weekdays":[1,2,3,4,5]}]"#,
    );
    assert_eq!(clean1, "行，周末撤掉，只留工作日的早报。");
    assert_eq!(
        dir1,
        Some(WeatherSetDirective {
            weekdays: Some("1,2,3,4,5".to_string()),
            ..Default::default()
        })
    );
    let (clean2, dir2) = extract_weather_set_directive("好的 [WEATHER_SET:invalid]");
    assert_eq!(clean2, "好的");
    assert!(dir2.is_none());

    // 3. Context trigger gating (zero overhead on unrelated chat, works on direct & follow-up)
    assert!(should_inject_weather_context(
        "以后周六周天别给我发天气了",
        &[]
    ));
    assert!(!should_inject_weather_context("周末去哪玩啊", &[]));
    let recent_weather = vec![ChatMessage {
        id: 1,
        session_key: "c2c:u1".into(),
        role: "assistant".into(),
        content: "☀️ 山东省·莱山区\n实况：晴 1°C".into(),
        provider_name: "天气提醒".into(),
        model: "weather".into(),
        created_at: "2026-12-20T00:00:00Z".into(),
    }];
    assert!(should_inject_weather_context(
        "以后周末别发了",
        &recent_weather
    ));

    // 4. End-to-end natural chat directive execution + scheduler weekday/pause enforcement
    let llm_replies = Arc::new(Mutex::new(std::collections::VecDeque::from([
        r#"行，周末撤掉，只留工作日的早报。[WEATHER_SET:{"weekdays":"1,2,3,4,5"}]"#.to_string(),
        r#"好嘞，明天先停一天。[WEATHER_SET:{"paused_until":"2099-12-22"}]"#.to_string(),
        r#"行，换成朝阳区早上八点半，仅雨雪提醒。[WEATHER_SET:{"location":"北京朝阳区","mode":"rain_snow","notify_time":"08:30","weekdays":"1,2,3,4,5,6,7","paused_until":""}]"#.to_string(),
    ])));
    let llm_replies_c = llm_replies.clone();
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_prompts_c = seen_prompts.clone();

    let mock_server = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let q = llm_replies_c.clone();
                let sp = seen_prompts_c.clone();
                async move {
                    let sys = body["messages"][0]["content"].as_str().unwrap_or("");
                    if sys.contains("[天气感想规则]") {
                        return Json(json!({
                            "model": "mock-gpt",
                            "choices": [{"message": {"role": "assistant", "content": "今天挺晴朗，正常穿衣就行。"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                        }));
                    }
                    sp.lock().unwrap().push(sys.to_string());
                    let txt = q
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| "好嘞".to_string());
                    Json(json!({
                        "model": "mock-gpt",
                        "choices": [{"message": {"role": "assistant", "content": txt}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                    }))
                }
            }),
        )
        .route(
            "/nominatim",
            get(|| async {
                Json(json!([{
                    "lat": "39.9219",
                    "lon": "116.4435",
                    "class": "boundary",
                    "addresstype": "city_district",
                    "name": "朝阳区",
                    "address": {"city": "北京市", "city_district": "朝阳区", "country_code": "cn"}
                }]))
            }),
        )
        .route(
            "/forecast",
            get(|| async {
                Json(json!({
                    "current": {
                        "temperature_2m": 3.0,
                        "apparent_temperature": 0.5,
                        "relative_humidity_2m": 55,
                        "weather_code": 0,
                        "wind_speed_10m": 8.0
                    },
                    "daily": {
                        "time": ["2026-12-21", "2026-12-22"],
                        "weather_code": [0, 0],
                        "temperature_2m_max": [6.0, 5.0],
                        "temperature_2m_min": [-1.0, -2.0],
                        "precipitation_probability_max": [5, 10],
                        "precipitation_sum": [0.0, 0.0],
                        "wind_speed_10m_max": [12.0, 10.0]
                    }
                }))
            }),
        );
    let mock_base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let cfg = make_config(&tmp);
    let store = Store::open(&cfg.app.db_path).unwrap();
    store
        .create_provider(&ProviderInput {
            name: "Mock".into(),
            protocol: "openai".into(),
            base_url: format!("{mock_base}/v1"),
            api_key: Some("sk-test".into()),
            clear_api_key: false,
            model: "mock-gpt".into(),
            models: vec!["mock-gpt".into()],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("off".into()),
            model_thinking: Some(HashMap::new()),
        })
        .unwrap();

    let skey = "c2c:u_weather";
    store
        .upsert_weather_subscription(
            skey,
            "c2c",
            "u_weather",
            "烟台莱山区",
            "山东省·莱山区",
            37.51,
            121.44,
            "daily",
            "07:00",
            true,
        )
        .unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let weather = Arc::new(WeatherClient::with_endpoints(
        hc.clone(),
        WeatherEndpoints {
            nominatim_url: format!("{mock_base}/nominatim"),
            geocode_url: format!("{mock_base}/unused"),
            forecast_url: format!("{mock_base}/forecast"),
        },
    ));
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = Arc::new(
        ChatService::new(store.clone(), llm, None, "Asia/Shanghai").with_weather(weather.clone()),
    );

    // Turn 1: "以后周六周天别给我发天气了" -> updates weekdays to 1,2,3,4,5
    let rep1 = chat
        .reply(skey, "以后周六周天别给我发天气了", vec![])
        .await
        .unwrap();
    assert!(!rep1.text.contains("WEATHER_SET"));
    assert!(rep1.text.contains("工作日"), "reply={}", rep1.text);
    assert!(
        seen_prompts.lock().unwrap()[0].contains("WEATHER_SET"),
        "weather policy block must be injected into system prompt"
    );
    let sub1 = store.get_weather_subscription(skey).unwrap().unwrap();
    assert_eq!(sub1.weekdays, "1,2,3,4,5");

    // Verify scheduler skips Sunday 2026-12-20 07:05 CST, sends Monday 2026-12-21 07:05 CST
    let qq = Arc::new(tinyrobots::qq::client::QQBotClient::new(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
    ));
    let rm = Arc::new(RemoteMemeClient::new(hc.clone()));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        hc.clone(),
        qq,
        weather.clone(),
        rm,
        chat.clone(),
    ));
    // Clear last_checked_date so we can deterministically test Sunday -> Monday transitions
    let _ = store.mark_weather_checked(skey, "", None, "");

    let sun_utc = Utc.with_ymd_and_hms(2026, 12, 19, 23, 5, 0).unwrap(); // 2026-12-20 07:05 Asia/Shanghai (Sun)
    let st_sun = svc
        .check_weather_reminders(Some(sun_utc), true, false)
        .await;
    assert_eq!(
        st_sun.sent, 0,
        "Sunday must be skipped for workday schedule"
    );
    assert_eq!(st_sun.skipped, 1);

    let mon_utc = Utc.with_ymd_and_hms(2026, 12, 20, 23, 5, 0).unwrap(); // 2026-12-21 07:05 Asia/Shanghai (Mon)
                                                                         // Reset 60s throttle via force=false? No, wait: tick throttle blocks <60s; test with fresh MonitorService or pass time!
                                                                         // Use fresh svc sharing same store so Instant throttle doesn't suppress second test tick
    let svc2 = Arc::new(MonitorService::with_components(
        make_config(&tmp),
        store.clone(),
        hc.clone(),
        Arc::new(tinyrobots::qq::client::QQBotClient::new(
            make_config(&tmp).qq,
            "Asia/Shanghai".into(),
        )),
        weather.clone(),
        Arc::new(RemoteMemeClient::new(hc.clone())),
        chat.clone(),
    ));
    let st_mon = svc2
        .check_weather_reminders(Some(mon_utc), true, false)
        .await;
    assert_eq!(st_mon.sent, 1, "Monday must send for workday schedule");

    // Turn 2: "明天先暂停一天" -> sets paused_until=2099-12-22
    let rep2 = chat.reply(skey, "明天先暂停一天", vec![]).await.unwrap();
    assert!(rep2.text.contains("2099-12-22"), "reply={}", rep2.text);
    let sub2 = store.get_weather_subscription(skey).unwrap().unwrap();
    assert_eq!(sub2.paused_until, "2099-12-22");
    let _ = store.mark_weather_checked(skey, "2099-12-21", None, "");

    let tue_utc = Utc.with_ymd_and_hms(2099, 12, 21, 23, 5, 0).unwrap(); // 2099-12-22 07:05 (paused)
    let svc3 = Arc::new(MonitorService::with_components(
        make_config(&tmp),
        store.clone(),
        hc.clone(),
        Arc::new(tinyrobots::qq::client::QQBotClient::new(
            make_config(&tmp).qq,
            "Asia/Shanghai".into(),
        )),
        weather.clone(),
        Arc::new(RemoteMemeClient::new(hc.clone())),
        chat.clone(),
    ));
    let st_tue = svc3
        .check_weather_reminders(Some(tue_utc), true, false)
        .await;
    assert_eq!(st_tue.sent, 0, "Paused date must be skipped");
    assert_eq!(st_tue.skipped, 1);

    let wed_utc = Utc.with_ymd_and_hms(2099, 12, 22, 23, 5, 0).unwrap(); // 2099-12-23 07:05 (resumed!)
    let svc4 = Arc::new(MonitorService::with_components(
        make_config(&tmp),
        store.clone(),
        hc.clone(),
        Arc::new(tinyrobots::qq::client::QQBotClient::new(
            make_config(&tmp).qq,
            "Asia/Shanghai".into(),
        )),
        weather.clone(),
        Arc::new(RemoteMemeClient::new(hc.clone())),
        chat.clone(),
    ));
    let st_wed = svc4
        .check_weather_reminders(Some(wed_utc), true, false)
        .await;
    assert_eq!(
        st_wed.sent, 1,
        "Day after paused_until must resume automatically"
    );

    // Turn 3: relocate + mode + time + clear pause via natural chat
    let rep3 = chat
        .reply(skey, "我搬去北京朝阳区了，改成早上8点半仅雨雪提醒", vec![])
        .await
        .unwrap();
    assert!(rep3.text.contains("朝阳区"), "reply={}", rep3.text);
    let sub3 = store.get_weather_subscription(skey).unwrap().unwrap();
    assert_eq!(sub3.location_name, "北京市·朝阳区");
    assert_eq!(sub3.mode, "rain_snow");
    assert_eq!(sub3.notify_time, "08:30");
    assert_eq!(sub3.weekdays, "1,2,3,4,5,6,7");
    assert_eq!(sub3.paused_until, "");
}

#[tokio::test]
async fn test_monitor_source_order_persistence_and_reset() {
    use tinyrobots::config::SourceConfig;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp);
    cfg.sources = vec![
        SourceConfig {
            name: "src_a".into(),
            label: "Source A".into(),
            source_type: "rss".into(),
            tier: Tier::Official,
            enabled: true,
            interval_seconds: 60,
            url: "https://example.invalid/a".into(),
            options: Default::default(),
        },
        SourceConfig {
            name: "src_b".into(),
            label: "Source B".into(),
            source_type: "rss".into(),
            tier: Tier::Community,
            enabled: false,
            interval_seconds: 120,
            url: "https://example.invalid/b".into(),
            options: Default::default(),
        },
        SourceConfig {
            name: "src_c".into(),
            label: "Source C".into(),
            source_type: "rss".into(),
            tier: Tier::Official,
            enabled: true,
            interval_seconds: 180,
            url: "https://example.invalid/c".into(),
            options: Default::default(),
        },
    ];
    let store = Store::open(&cfg.app.db_path).unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(tinyrobots::qq::client::QQBotClient::new(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
    ));
    let weather = Arc::new(WeatherClient::new(http.clone()));
    let remote_memes = Arc::new(RemoteMemeClient::new(http.clone()));
    let llm = Arc::new(LLMClient::for_tests(http.clone(), http.clone()));
    let chat = Arc::new(ChatService::new(
        store.clone(),
        llm,
        Some(remote_memes.clone()),
        "Asia/Shanghai",
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        http.clone(),
        qq,
        weather,
        remote_memes,
        chat,
    ));
    let base = spawn_server(create_web_app(svc, false)).await;

    // 1. Unauthenticated PUT rejected with 401
    let unauth = http
        .put(format!("{base}/api/monitor/sources/order"))
        .json(&json!({"order": ["src_c", "src_a", "src_b"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Default overview order matches config order
    let ov0: Value = http
        .get(format!("{base}/api/monitor/overview"))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names0: Vec<&str> = ov0["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names0, vec!["src_a", "src_b", "src_c"]);
    assert_eq!(ov0["source_order_custom"], Value::Bool(false));

    // 3. Save custom order (including duplicates & unknown names -> sanitized + missing appended)
    let put_res: Value = http
        .put(format!("{base}/api/monitor/sources/order"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({"order": ["unknown_x", "src_c", "src_c", "src_a"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_res["ok"], Value::Bool(true));
    assert_eq!(put_res["source_order_custom"], Value::Bool(true));
    assert_eq!(put_res["order"], json!(["src_c", "src_a", "src_b"]));

    // 4. Subsequent overview reflects persisted custom order
    let ov1: Value = http
        .get(format!("{base}/api/monitor/overview"))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names1: Vec<&str> = ov1["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names1, vec!["src_c", "src_a", "src_b"]);
    assert_eq!(ov1["source_order_custom"], Value::Bool(true));

    // 5. Empty order resets back to default config order
    let reset_res: Value = http
        .put(format!("{base}/api/monitor/sources/order"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({"order": []}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reset_res["ok"], Value::Bool(true));
    assert_eq!(reset_res["source_order_custom"], Value::Bool(false));
    assert_eq!(reset_res["order"], json!(["src_a", "src_b", "src_c"]));
    assert!(store.get_source_order().unwrap().is_empty());
}

#[tokio::test]
async fn test_ponytail_pass3_bilingual_url_html_reminders_embeddings_and_web_security() {
    use tinyrobots::formatter::{
        defang_urls_for_qq, needs_zh_translation, strip_all_domains_for_qq,
    };
    use tinyrobots::matcher::normalize_url;
    use tinyrobots::reminders::parse_reminder_spec;
    use tinyrobots::store::extras::{
        cosine_similarity, cosine_similarity_blob, encode_embedding_blob,
    };

    // 1. URL defang & strip boundaries: preserve filenames/methods, catch CJK-adjacent & multiple URLs
    let code_sample = "检查 Cargo.toml 里 s.to_string() 和 v.contains()，版本 GPT-6.3";
    assert_eq!(defang_urls_for_qq(code_sample), code_sample);
    assert_eq!(strip_all_domains_for_qq(code_sample), code_sample);

    let multi_url = "看https://x.com/thsottiaux/status/123，和访问openai.com/blog（别漏）";
    let defanged = defang_urls_for_qq(multi_url);
    assert!(defanged.contains("x[.]com/thsottiaux/status/123"));
    assert!(defanged.contains("openai[.]com/blog"));
    assert!(defanged.contains("，和访问"));
    assert!(defanged.ends_with("（别漏）"));
    let stripped = strip_all_domains_for_qq(multi_url);
    assert!(!stripped.contains("x.com"));
    assert!(!stripped.contains("openai.com"));
    assert!(stripped.contains("（别漏）"));

    // 2. Bilingual translation heuristic: preserve multi-model Chinese titles, catch English & mixed prose
    assert!(!needs_zh_translation(
        "Antigravity Claude Opus 4.5 / Gemini 3 Pro 额度重置"
    ));
    assert!(!needs_zh_translation(
        "OpenAI Codex CLI 和 ChatGPT Plus 每周额度重置"
    ));
    assert!(!needs_zh_translation(
        "Codex Plus 和 Pro 的 GPT-5.3-Codex 每周额度已重置"
    ));
    assert!(needs_zh_translation(
        "How about I reset every single day for a few days."
    ));
    assert!(needs_zh_translation(
        "快讯：We have reset all weekly quota limits for ChatGPT Plus users today"
    ));

    // 3. normalize_url preserves meaningful query params (?topic=, ?status=, ?tab=) while stripping tracking
    assert_eq!(
        normalize_url("https://forum.example.com/t?topic=42&utm_source=x&s=20&fbclid=abc"),
        "https://forum.example.com/t?topic=42"
    );
    assert_eq!(
        normalize_url("https://status.example.com/incidents?status=open&tab=2&si=xyz"),
        "https://status.example.com/incidents?status=open&tab=2"
    );

    // 4. Streaming HTML5 raw-text extractor handles `<` comparisons, `"<script>"`, `"<!--"` inside script/style/nav
    let nasty_html = r#"<!doctype html><html><head>
        <script>
            for (var i = 0; i < n; i++) {
                var a = "<script>";
                var b = "<!-- unclosed comment in js";
                var c = "</scriptx>";
            }
        </script>
        <style>.a > .b { content: "<style>"; } /* <!-- */</style>
        <title>Real Page Title</title>
    </head><body>
        <nav><script>if (x < y) { f('</nav>'); }</script><a href="/">NavNoise</a></nav>
        <main><p>Hello World &amp; 你好世界</p></main>
    </body></html>"#;
    let (title, excerpt) = html_to_readable_text(nasty_html, 500);
    assert_eq!(title, "Real Page Title");
    assert!(
        excerpt.contains("Hello World & 你好世界"),
        "excerpt={excerpt}"
    );
    assert!(!excerpt.contains("NavNoise"), "nav leaked: {excerpt}");
    assert!(!excerpt.contains("unclosed"), "script leaked: {excerpt}");

    // 5. Reminder shorthand without space before HH:MM
    let now = Utc::now();
    let parsed_daily = parse_reminder_spec("每天08:30吃维生素", "Asia/Shanghai", now).unwrap();
    assert_eq!(parsed_daily.repeat_rule, "daily");
    assert_eq!(parsed_daily.notify_time, "08:30");
    assert_eq!(parsed_daily.content, "吃维生素");

    let parsed_once = parse_reminder_spec("18:30买菜", "Asia/Shanghai", now).unwrap();
    assert_eq!(parsed_once.repeat_rule, "");
    assert_eq!(parsed_once.content, "买菜");

    // 6. Zero-alloc cosine_similarity_blob matches cosine_similarity & rejects invalid lengths
    let v1 = vec![0.3f32, -0.4, 0.85, 0.12];
    let v2 = vec![0.25f32, 0.1, 0.9, -0.05];
    let blob = encode_embedding_blob(&v2);
    let expected = cosine_similarity(&v1, &v2);
    let actual = cosine_similarity_blob(&v1, &blob);
    assert!((expected - actual).abs() < 1e-6);
    assert_eq!(cosine_similarity_blob(&v1, &[1, 2, 3]), 0.0);

    // 7. Web API: sensitive extra_headers masked on GET, preserved on PUT and on probe (/models),
    //    and streaming backup download returns intact SQLite bytes with Content-Length + Cache-Control.
    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp);
    cfg.qq.dry_run = true;
    let store = Store::open(&cfg.app.db_path).unwrap();
    let http = Client::builder().no_proxy().build().unwrap();

    // Mock upstream that verifies the real unmasked X-Api-Token header reaches it on /models
    let captured_hdr: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cap_clone = captured_hdr.clone();
    let upstream = Router::new().route(
        "/v1/models",
        get(move |headers: axum::http::HeaderMap| {
            let cap = cap_clone.clone();
            async move {
                let tok = headers
                    .get("x-api-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                *cap.lock().unwrap() = tok;
                Json(json!({ "data": [{"id": "gpt-test"}] }))
            }
        }),
    );
    let upstream_base = spawn_server(upstream).await;

    let qq = Arc::new(tinyrobots::qq::client::QQBotClient::new(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
    ));
    let weather = Arc::new(WeatherClient::new(http.clone()));
    let remote_memes = Arc::new(RemoteMemeClient::new(http.clone()));
    let llm = Arc::new(LLMClient::for_tests(http.clone(), http.clone()));
    let chat = Arc::new(ChatService::new(
        store.clone(),
        llm,
        Some(remote_memes.clone()),
        "Asia/Shanghai",
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        http.clone(),
        qq,
        weather,
        remote_memes,
        chat,
    ));
    let web_base = spawn_server(create_web_app(svc, false)).await;

    // 7a. Create provider with sensitive extra_header
    let mut hdrs = HashMap::new();
    hdrs.insert("X-Api-Token".to_string(), "super-secret-header-9999".to_string());
    hdrs.insert("X-Tenant".to_string(), "team-alpha".to_string());
    let create_res: Value = http
        .post(format!("{web_base}/api/providers"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "name": "HeaderTest",
            "protocol": "openai",
            "base_url": format!("{upstream_base}/v1"),
            "api_key": "sk-test-1234567890",
            "model": "gpt-test",
            "extra_headers": hdrs,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = create_res["provider"]["id"].as_i64().unwrap();
    let masked_tok = create_res["provider"]["extra_headers"]["X-Api-Token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        masked_tok.contains("***") && masked_tok != "super-secret-header-9999",
        "sensitive extra_header must be masked: {masked_tok}"
    );
    assert_eq!(
        create_res["provider"]["extra_headers"]["X-Tenant"].as_str(),
        Some("team-alpha")
    );

    // 7b. Probing /api/providers/models with UI's masked header must unmask & forward real secret
    let probe_res = http
        .post(format!("{web_base}/api/providers/models"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "provider_id": pid,
            "protocol": "openai",
            "base_url": format!("{upstream_base}/v1"),
            "extra_headers": { "X-Api-Token": masked_tok, "X-Tenant": "team-alpha" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(probe_res.status(), StatusCode::OK);
    assert_eq!(
        captured_hdr.lock().unwrap().as_deref(),
        Some("super-secret-header-9999")
    );

    // 7c. PUT provider submitting masked placeholder preserves real value in SQLite
    let put_res = http
        .put(format!("{web_base}/api/providers/{pid}"))
        .header("Authorization", "Bearer admin-pass-123")
        .json(&json!({
            "name": "HeaderTestRenamed",
            "protocol": "openai",
            "base_url": format!("{upstream_base}/v1"),
            "model": "gpt-test",
            "extra_headers": { "X-Api-Token": masked_tok, "X-Tenant": "team-beta" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let stored_after = store.get_provider(pid).unwrap().unwrap();
    assert_eq!(
        stored_after.extra_headers.get("X-Api-Token").map(String::as_str),
        Some("super-secret-header-9999")
    );
    assert_eq!(
        stored_after.extra_headers.get("X-Tenant").map(String::as_str),
        Some("team-beta")
    );

    // 7d. Streaming SQLite backup download returns intact header + Content-Length + private no-store
    let bkp_create: Value = http
        .post(format!("{web_base}/api/monitor/backups"))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let bkp_name = bkp_create["backup"]["filename"].as_str().unwrap();
    let bkp_dl = http
        .get(format!("{web_base}/api/monitor/backups/{bkp_name}"))
        .header("Authorization", "Bearer admin-pass-123")
        .send()
        .await
        .unwrap();
    assert_eq!(bkp_dl.status(), StatusCode::OK);
    assert_eq!(
        bkp_dl
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let cl: usize = bkp_dl
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .unwrap();
    let bkp_bytes = bkp_dl.bytes().await.unwrap();
    assert_eq!(bkp_bytes.len(), cl);
    assert!(bkp_bytes.starts_with(b"SQLite format 3\0"));
}

#[test]
fn test_ponytail_perf_cache_coherency_and_control_tag_strip() {
    use tinyrobots::llm::chat::strip_internal_control_tags;

    // 1. Control tag stripping handles all internal directives including REMINDER_SET,
    //    fullwidth colons, and max_tokens-truncated trailing tags without closing ']'.
    let raw = "明天记得带伞 **别淋湿了** [MEME:cat] [DRAW：下雨] [WEATHER_SET:{\"mode\":\"daily\"}] [REMINDER_SET:{\"action\":\"add\",\"spec\":\"明天8点 带伞\"}]";
    assert_eq!(strip_internal_control_tags(raw), "明天记得带伞 别淋湿了");
    assert_eq!(
        strip_internal_control_tags("今天降温注意保暖 [MEME:瑟瑟发抖"),
        "今天降温注意保暖"
    );
    assert_eq!(
        strip_internal_control_tags("气温 10~20°C [正常括号保留]"),
        "气温 10~20°C [正常括号保留]"
    );

    // 2. ChatSettings Arc cache: hit reuses same Arc allocation, save updates atomically,
    //    and delete_provider invalidates stale memory_provider_id / embedding_provider_id.
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("cache_test.db")).unwrap();

    let s1 = store.get_chat_settings_arc().unwrap();
    let s2 = store.get_chat_settings_arc().unwrap();
    assert!(
        Arc::ptr_eq(&s1, &s2),
        "repeated get_chat_settings_arc must return the same Arc without re-querying SQLite"
    );

    let p = store
        .create_provider(&ProviderInput {
            name: "CacheProv".into(),
            protocol: "openai".into(),
            base_url: "https://example.invalid/v1".into(),
            api_key: Some("sk-cache".into()),
            clear_api_key: false,
            model: "gpt-test".into(),
            models: vec!["gpt-test".into()],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("off".into()),
            model_thinking: None,
        })
        .unwrap();

    let mut next = (*s1).clone();
    next.system_prompt = "Custom Cached Persona".into();
    next.memory_provider_id = Some(p.id);
    next.embedding_provider_id = Some(p.id);
    let saved = store.save_chat_settings(&next).unwrap();
    assert_eq!(saved.system_prompt, "Custom Cached Persona");
    assert_eq!(saved.memory_provider_id, Some(p.id));

    let s3 = store.get_chat_settings_arc().unwrap();
    assert!(!Arc::ptr_eq(&s1, &s3));
    assert_eq!(s3.system_prompt, "Custom Cached Persona");
    assert_eq!(s3.memory_provider_id, Some(p.id));
    assert_eq!(s3.embedding_provider_id, Some(p.id));

    // Deleting referenced provider must invalidate cache so callers immediately see NULL ids
    assert!(store.delete_provider(p.id).unwrap());
    let s4 = store.get_chat_settings_arc().unwrap();
    assert!(!Arc::ptr_eq(&s3, &s4));
    assert_eq!(s4.memory_provider_id, None);
    assert_eq!(s4.embedding_provider_id, None);
    assert_eq!(s4.system_prompt, "Custom Cached Persona");
}
