use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, TimeZone, Utc};
use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, SourceConfig, WebSettings, WebhookSettings,
};
use tinyrobots::llm::chat::{infer_turn_mood_shift, ChatService};
use tinyrobots::llm::tools::{run_chat_with_tools, ToolDef};
use tinyrobots::llm::{ChatTurnMessage, LLMClient};
use tinyrobots::meme_sources::RemoteMemeClient;
use tinyrobots::models::{LLMProvider, ProactiveKind, PushTarget, TargetType, Tier};
use tinyrobots::qq::client::QQBotClient;
use tinyrobots::qq::commands::{AttachmentInfo, CommandHandler, ReplyMeta};
use tinyrobots::reminders::{compute_next_fire_at, parse_reminder_spec};
use tinyrobots::service::MonitorService;
use tinyrobots::store::extras::{cosine_similarity, decode_embedding_blob, encode_embedding_blob};
use tinyrobots::store::{CustomToolInput, ProviderInput, Store};
use tinyrobots::weather::{WeatherClient, WeatherEndpoints};
use tinyrobots::web::create_web_app;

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
            db_path: tmp.path().join("tinyrobots.db"),
            log_level: "WARN".to_string(),
            timezone: "Asia/Shanghai".to_string(),
            tick_seconds: 15,
            max_concurrency: 4,
            http_timeout_seconds: 10.0,
            proxy: String::new(),
        },
        behavior: BehaviorSettings::default(),
        qq: QQSettings {
            enabled: true,
            dry_run: true,
            app_id: String::new(),
            client_secret: String::new(),
            sandbox: false,
            token_url: "https://api.bot.qq.com/app/getAppAccessToken".to_string(),
            mode: "websocket".to_string(),
            c2c_openids: Vec::new(),
            group_openids: Vec::new(),
            channel_ids: Vec::new(),
            allow_self_subscribe: true,
            subscribe_token: String::new(),
            url_mode: "omit".to_string(),
            fallback_without_url: true,
            use_wakeup_on_active_c2c: false,
            max_messages_per_minute: 20,
            webhook: WebhookSettings::default(),
        },
        web: WebSettings {
            enabled: true,
            host: "127.0.0.1".to_string(),
            port: 0,
            admin_password: "test-password-123".to_string(),
            session_secret: "test-secret-xyz".to_string(),
            ssl_certfile: String::new(),
            ssl_keyfile: String::new(),
            session_ttl_hours: 24,
        },
        sources: Vec::new(),
        config_path: tmp.path().join("config.yaml"),
    }
}

fn prov_input(name: &str, protocol: &str, base_url: &str, model: &str) -> ProviderInput {
    ProviderInput {
        name: name.to_string(),
        protocol: protocol.to_string(),
        base_url: base_url.to_string(),
        api_key: Some("sk-test-key".to_string()),
        clear_api_key: false,
        model: model.to_string(),
        models: vec![model.to_string()],
        extra_headers: HashMap::new(),
        use_proxy: false,
        set_active: Some(true),
        thinking_enabled: Some(false),
        thinking_effort: Some("medium".to_string()),
        model_thinking: Some(HashMap::new()),
    }
}

#[tokio::test]
async fn test_item1_reminders_parser_passive_msg_id_recurring_and_quota_guard() {
    let now = Utc.with_ymd_and_hms(2026, 12, 26, 2, 0, 0).unwrap(); // 10:00 CST (Saturday)

    let p1 = parse_reminder_spec("20分钟后 拿快递", "Asia/Shanghai", now).unwrap();
    assert_eq!(p1.content, "拿快递");
    assert_eq!(p1.fire_at, now + Duration::minutes(20));
    assert!(p1.repeat_rule.is_empty());

    let p2 = parse_reminder_spec("半小时后 喝水", "Asia/Shanghai", now).unwrap();
    assert_eq!(p2.content, "喝水");
    assert_eq!(p2.fire_at, now + Duration::minutes(30));

    let p3 = parse_reminder_spec("每周五 17:00 写周报", "Asia/Shanghai", now).unwrap();
    assert_eq!(p3.content, "写周报");
    assert_eq!(p3.repeat_rule, "weekly:5");
    assert_eq!(p3.notify_time, "17:00");
    assert!(p3.fire_at > now);

    let next_fri = compute_next_fire_at("weekly:5", "17:00", p3.fire_at, "Asia/Shanghai").unwrap();
    assert_eq!((next_fri - p3.fire_at).num_days(), 7);

    // Mock QQ API capturing passive vs proactive message sends
    let sent_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent_c = sent_payloads.clone();
    let mock_qq = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({ "access_token": "tok_test", "expires_in": 7200 })) }),
        )
        .route(
            "/v2/users/{oid}/messages",
            post(move |Json(body): Json<Value>| {
                let s = sent_c.clone();
                async move {
                    s.lock().unwrap().push(body);
                    Json(json!({ "id": "sent_ok" }))
                }
            }),
        );
    let qq_base = spawn_server(mock_qq).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp);
    cfg.qq.dry_run = false;
    cfg.qq.app_id = "123456".to_string();
    cfg.qq.client_secret = "secret".to_string();
    cfg.qq.token_url = format!("{qq_base}/token");
    let store = Store::open(&cfg.app.db_path).unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(qq_base.clone()),
    ));
    let weather = Arc::new(WeatherClient::new(hc.clone()));
    let rm = Arc::new(RemoteMemeClient::new(hc.clone()));
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = Arc::new(ChatService::new(
        store.clone(),
        llm,
        Some(rm.clone()),
        "Asia/Shanghai",
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store.clone(),
        hc,
        qq,
        weather,
        rm,
        chat,
    ));

    let skey = "c2c:u_rem";
    // Record incoming QQ passive msg_id
    store
        .record_session_last_msg(skey, "PASSIVE_MSG_42", now)
        .unwrap();
    // Create short reminder 15 min ahead -> should bind passive reply_msg_id!
    let rem_short = store
        .create_reminder(
            skey,
            "c2c",
            "u_rem",
            "拿快递",
            now + Duration::minutes(15),
            "",
            "",
            Some(now),
        )
        .unwrap();
    assert_eq!(rem_short.reply_msg_id, "PASSIVE_MSG_42");

    // Fire short reminder at now + 16 min -> must use passive msg_id and burn ZERO proactive quota!
    let fire_t = now + Duration::minutes(16);
    let fired = svc.check_due_reminders(Some(fire_t), false).await;
    assert_eq!(fired, 1);
    {
        let logs = sent_payloads.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0]["msg_id"].as_str(), Some("PASSIVE_MSG_42"));
        assert!(logs[0]["content"].as_str().unwrap().contains("拿快递"));
    }
    assert_eq!(
        store.get_proactive_count_today(skey, "2026-12-26"),
        0,
        "passive reminder must not consume proactive quota"
    );
    // Should be recorded in chat history too
    let hist = store.get_chat_history(skey, 10).unwrap();
    assert!(hist.iter().any(|m| m.model == "reminder" && m.content.contains("拿快递")));

    // Recurring reminder advances fire_at instead of marking fired
    let rec = store
        .create_reminder(
            skey,
            "c2c",
            "u_rem",
            "吃维生素",
            now + Duration::hours(2),
            "daily",
            "12:00",
            Some(now),
        )
        .unwrap();
    let fired2 = svc
        .check_due_reminders(Some(now + Duration::hours(2) + Duration::seconds(10)), false)
        .await;
    assert_eq!(fired2, 1);
    let pending_after = store.list_reminders(Some(skey), true, 10).unwrap();
    assert_eq!(pending_after.len(), 1);
    assert_eq!(pending_after[0].id, rec.id);
    assert_ne!(pending_after[0].fire_at, rec.fire_at);

    // Unified proactive quota priority check (limit = 4: Reset > Reminder > Weather > Checkin)
    let q_skey = "c2c:u_quota";
    let day = "2026-12-26";
    assert!(store.allow_proactive_push(q_skey, day, ProactiveKind::Checkin, 4));
    assert!(store.allow_proactive_push(q_skey, day, ProactiveKind::Weather, 4));
    store.increment_proactive_count_today(q_skey, day); // 1
    assert!(store.allow_proactive_push(q_skey, day, ProactiveKind::Checkin, 4)); // 1+2 < 4
    store.increment_proactive_count_today(q_skey, day); // 2
    assert!(
        !store.allow_proactive_push(q_skey, day, ProactiveKind::Checkin, 4),
        "Checkin must yield at used=2 to reserve 2 slots for Weather + Reminder/Reset"
    );
    assert!(store.allow_proactive_push(q_skey, day, ProactiveKind::Weather, 4)); // 2+1 < 4
    store.increment_proactive_count_today(q_skey, day); // 3
    assert!(
        !store.allow_proactive_push(q_skey, day, ProactiveKind::Weather, 4),
        "Weather must reserve last slot for Reminder/Reset"
    );
    assert!(store.allow_proactive_push(q_skey, day, ProactiveKind::Reminder, 4));
    store.increment_proactive_count_today(q_skey, day); // 4
    assert!(!store.allow_proactive_push(q_skey, day, ProactiveKind::Reminder, 4));
    assert!(
        store.allow_proactive_push(q_skey, day, ProactiveKind::Reset, 4),
        "Reset alerts must always pass priority guard"
    );

    // CommandHandler /remind add, list, cancel
    let handler = CommandHandler::new(svc.clone(), false, false);
    let target = PushTarget::new(TargetType::C2c, "u_cmd", "subscriber");
    let mut meta = ReplyMeta::default();
    let r_add = handler
        .handle_command(&target, "/remind 30分钟后 取外卖", &[], &mut meta)
        .await;
    assert!(r_add.contains("取外卖"), "got: {r_add}");
    let r_ls = handler
        .handle_command(&target, "/remind 列表", &[], &mut meta)
        .await;
    assert!(r_ls.contains("取外卖"), "got: {r_ls}");
    let r_cancel = handler
        .handle_command(&target, "/remind 取消 外卖", &[], &mut meta)
        .await;
    assert!(r_cancel.contains("已取消"), "got: {r_cancel}");
}

#[tokio::test]
async fn test_item2_native_tool_calling_all_protocols_fallback_and_custom_webhook() {
    let openai_step = Arc::new(Mutex::new(0usize));
    let openai_step_c = openai_step.clone();
    let ant_step = Arc::new(Mutex::new(0usize));
    let ant_step_c = ant_step.clone();
    let gem_step = Arc::new(Mutex::new(0usize));
    let gem_step_c = gem_step.clone();
    let resp_step = Arc::new(Mutex::new(0usize));
    let resp_step_c = resp_step.clone();
    let webhook_hits = Arc::new(Mutex::new(0usize));
    let wh_c = webhook_hits.clone();

    let mock_server = Router::new()
        // Custom webhook tool endpoint
        .route(
            "/webhook/vps",
            get(move || {
                let h = wh_c.clone();
                async move {
                    *h.lock().unwrap() += 1;
                    Json(json!({ "cpu": "7%", "ram": "3.5MiB", "status": "healthy" }))
                }
            }),
        )
        // Mock weather endpoints
        .route(
            "/nominatim",
            get(|| async {
                Json(json!([{
                    "lat": "36.0671",
                    "lon": "120.3826",
                    "class": "boundary",
                    "addresstype": "city_district",
                    "name": "市南区",
                    "address": {"province": "山东省", "city": "青岛市", "city_district": "市南区", "country_code": "cn"}
                }]))
            }),
        )
        .route(
            "/forecast",
            get(|| async {
                Json(json!({
                    "current": {
                        "temperature_2m": 11.5,
                        "apparent_temperature": 9.8,
                        "relative_humidity_2m": 60,
                        "weather_code": 0,
                        "wind_speed_10m": 10.0
                    },
                    "daily": {
                        "time": ["2026-12-26", "2026-12-27"],
                        "weather_code": [0, 3],
                        "temperature_2m_max": [14.0, 12.0],
                        "temperature_2m_min": [6.0, 5.0],
                        "precipitation_probability_max": [5, 20],
                        "precipitation_sum": [0.0, 0.0],
                        "wind_speed_10m_max": [14.0, 16.0]
                    }
                }))
            }),
        )
        // OpenAI Chat Completions with 2-round tool call
        .route(
            "/oa/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let st = openai_step_c.clone();
                async move {
                    let mut n = st.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        assert!(body.get("tools").is_some(), "tools schema must be sent");
                        Json(json!({
                            "model": "gpt-tool",
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [
                                        {
                                            "id": "call_w1",
                                            "type": "function",
                                            "function": {
                                                "name": "get_weather",
                                                "arguments": "{\"location\":\"青岛市南区\"}"
                                            }
                                        },
                                        {
                                            "id": "call_vps",
                                            "type": "function",
                                            "function": {
                                                "name": "check_vps",
                                                "arguments": "{}"
                                            }
                                        }
                                    ]
                                }
                            }],
                            "usage": {"prompt_tokens": 20, "completion_tokens": 15, "total_tokens": 35}
                        }))
                    } else {
                        let msgs = body["messages"].as_array().unwrap();
                        let tool_txt: String = msgs
                            .iter()
                            .filter(|m| m["role"] == "tool")
                            .filter_map(|m| m["content"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        assert!(tool_txt.contains("市南区"), "weather result missing: {tool_txt}");
                        assert!(tool_txt.contains("3.5MiB"), "webhook result missing: {tool_txt}");
                        Json(json!({
                            "model": "gpt-tool",
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "青岛市南区现在 11.5°C 晴天，服务器内存才 3.5MiB 稳得很！"
                                }
                            }],
                            "usage": {"prompt_tokens": 40, "completion_tokens": 20, "total_tokens": 60}
                        }))
                    }
                }
            }),
        )
        // OpenAI provider that rejects `tools` -> must auto-fallback cleanly to plain chat()
        .route(
            "/notools/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                if body.get("tools").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "error": { "message": "This model does not support tools parameter" } })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "model": "legacy-model",
                        "choices": [{"message": {"role": "assistant", "content": "降级纯文本回复成功"}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                    })),
                )
            }),
        )
        // OpenAI Responses API tool call
        .route(
            "/resp/v1/responses",
            post(move |Json(body): Json<Value>| {
                let st = resp_step_c.clone();
                async move {
                    let mut n = st.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        Json(json!({
                            "model": "gpt-5.4",
                            "output": [{
                                "type": "function_call",
                                "call_id": "rc_1",
                                "name": "ping_tool",
                                "arguments": "{\"k\":\"v\"}"
                            }],
                            "usage": {"input_tokens": 12, "output_tokens": 8, "total_tokens": 20}
                        }))
                    } else {
                        let has_out = body["input"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|x| x["type"] == "function_call_output" && x["output"] == "PONG_OK");
                        assert!(has_out);
                        Json(json!({
                            "model": "gpt-5.4",
                            "output_text": "Responses 工具调用完成",
                            "usage": {"input_tokens": 20, "output_tokens": 10, "total_tokens": 30}
                        }))
                    }
                }
            }),
        )
        // Anthropic tool_use
        .route(
            "/ant/v1/messages",
            post(move |Json(body): Json<Value>| {
                let st = ant_step_c.clone();
                async move {
                    let mut n = st.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        Json(json!({
                            "model": "claude-sonnet",
                            "content": [{
                                "type": "tool_use",
                                "id": "tu_1",
                                "name": "ping_tool",
                                "input": {}
                            }],
                            "usage": {"input_tokens": 10, "output_tokens": 5}
                        }))
                    } else {
                        assert!(body["messages"].to_string().contains("PONG_OK"));
                        Json(json!({
                            "model": "claude-sonnet",
                            "content": [{"type": "text", "text": "Anthropic 工具调用完成"}],
                            "usage": {"input_tokens": 15, "output_tokens": 8}
                        }))
                    }
                }
            }),
        )
        // Gemini functionCall
        .route(
            "/gem/v1beta/models/{m}",
            post(move |Json(body): Json<Value>| {
                let st = gem_step_c.clone();
                async move {
                    let mut n = st.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        Json(json!({
                            "modelVersion": "gemini-2.5-flash",
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{
                                        "functionCall": { "name": "ping_tool", "args": {} }
                                    }]
                                }
                            }]
                        }))
                    } else {
                        assert!(body["contents"].to_string().contains("PONG_OK"));
                        Json(json!({
                            "modelVersion": "gemini-2.5-flash",
                            "candidates": [{
                                "content": {
                                    "role": "model",
                                    "parts": [{ "text": "Gemini 工具调用完成" }]
                                }
                            }]
                        }))
                    }
                }
            }),
        );
    let base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("t.db")).unwrap();
    store
        .create_provider(&prov_input("OA", "openai", &format!("{base}/oa/v1"), "gpt-tool"))
        .unwrap();
    store
        .upsert_custom_tool(&CustomToolInput {
            name: "check_vps".to_string(),
            description: "查询服务器健康状态".to_string(),
            method: "GET".to_string(),
            url: format!("{base}/webhook/vps"),
            headers: HashMap::new(),
            params_schema: json!({"type": "object", "properties": {}}),
            enabled: true,
        })
        .unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let weather = Arc::new(WeatherClient::with_endpoints(
        hc.clone(),
        WeatherEndpoints {
            nominatim_url: format!("{base}/nominatim"),
            geocode_url: format!("{base}/unused"),
            forecast_url: format!("{base}/forecast"),
        },
    ));
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = ChatService::with_http_clients(
        store.clone(),
        llm.clone(),
        None,
        hc.clone(),
        hc.clone(),
        "Asia/Shanghai",
    )
    .with_weather(weather)
    .with_skip_ssrf_for_test(true);

    let rep = chat
        .reply("c2c:u_tool", "帮我查下青岛市南区天气顺便看看服务器状态", vec![])
        .await
        .unwrap();
    assert!(rep.text.contains("11.5°C"));
    assert!(rep.text.contains("3.5MiB"));
    assert_eq!(*webhook_hits.lock().unwrap(), 1);
    assert_eq!(rep.total_tokens, Some(95));

    // Verify automatic graceful fallback when provider rejects `tools`
    let no_tools_prov = LLMProvider {
        id: 2,
        name: "NoTools".into(),
        protocol: "openai".into(),
        base_url: format!("{base}/notools/v1"),
        api_key: "sk-x".into(),
        model: "legacy-model".into(),
        models: vec!["legacy-model".into()],
        extra_headers: HashMap::new(),
        use_proxy: false,
        is_active: false,
        created_at: String::new(),
        updated_at: String::new(),
        thinking_enabled: false,
        thinking_effort: "medium".into(),
        model_thinking: HashMap::new(),
        last_quota: None,
        fallback_enabled: true,
        priority: 100,
    };
    let ping_def = vec![ToolDef {
        name: "ping_tool".into(),
        description: "ping".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let (fb_rep, fb_tools) = run_chat_with_tools(
        &llm,
        &no_tools_prov,
        &[ChatTurnMessage::new("user", "你好")],
        &[],
        "sys",
        0.5,
        256,
        10.0,
        &ping_def,
        |_| async { "PONG_OK".to_string() },
    )
    .await
    .unwrap();
    assert_eq!(fb_rep.text, "降级纯文本回复成功");
    assert!(fb_tools.is_empty());

    // Verify Responses, Anthropic & Gemini native tool loops
    for (proto, url_path, model_name, expected) in [
        ("openai_responses", format!("{base}/resp/v1"), "gpt-5.4", "Responses 工具调用完成"),
        ("anthropic", format!("{base}/ant/v1"), "claude-sonnet", "Anthropic 工具调用完成"),
        ("gemini", format!("{base}/gem"), "gemini-2.5-flash", "Gemini 工具调用完成"),
    ] {
        let mut p = no_tools_prov.clone();
        p.protocol = proto.into();
        p.base_url = url_path;
        p.model = model_name.into();
        let (r, names) = run_chat_with_tools(
            &llm,
            &p,
            &[ChatTurnMessage::new("user", "ping")],
            &[],
            "sys",
            0.3,
            256,
            10.0,
            &ping_def,
            |_| async { "PONG_OK".to_string() },
        )
        .await
        .unwrap();
        assert_eq!(r.text, expected);
        assert_eq!(names, vec!["ping_tool".to_string()]);
    }
}

#[tokio::test]
async fn test_item3_hybrid_vector_rrf_sleep_time_reflection_and_conflict_extraction() {
    // 1. Pure-Rust BLOB encode/decode + cosine math
    let v1 = vec![0.8_f32, 0.6, 0.0];
    let v2 = vec![0.8_f32, 0.59, 0.05];
    let v3 = vec![0.0_f32, 0.0, 1.0];
    let decoded = decode_embedding_blob(&encode_embedding_blob(&v1));
    assert_eq!(decoded, v1);
    assert!(cosine_similarity(&v1, &v2) > 0.99);
    assert!(cosine_similarity(&v1, &v3) < 0.01);

    let seen_sys = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_sys_c = seen_sys.clone();
    let mock_server = Router::new()
        .route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let inputs = body["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, val)| {
                        let s = val.as_str().unwrap_or("");
                        // Give semantically similar vectors to "车厘子" and "水果" despite 0 lexical overlap!
                        let emb = if s.contains("车厘子") || s.contains("水果") {
                            vec![0.95, 0.30, 0.05]
                        } else {
                            vec![0.05, 0.10, 0.99]
                        };
                        json!({ "index": idx, "embedding": emb })
                    })
                    .collect();
                Json(json!({ "data": data }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let sc = seen_sys_c.clone();
                async move {
                    let sys = body["messages"][0]["content"].as_str().unwrap_or("").to_string();
                    let user_msg = body["messages"]
                        .as_array()
                        .and_then(|a| a.last())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("");
                    if sys.contains("夜间记忆反思") {
                        return Json(json!({
                            "model": "mock-gpt",
                            "choices": [{"message": {"role": "assistant", "content": "{\"persona_note\":\"TA最近沉迷折腾Rust，爱吃车厘子，相处很融洽。\",\"slang_add\":[\"薄纱坤坤\"]}"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                        }));
                    }
                    if sys.contains("精简记忆提取器") {
                        return Json(json!({
                            "model": "mock-gpt",
                            "choices": [{"message": {"role": "assistant", "content": "[{\"replace\":\"写Java后端\",\"with\":\"转写Rust后端\"}]"}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                        }));
                    }
                    sc.lock().unwrap().push(sys);
                    let reply = if user_msg.contains("水果") {
                        "你上次买的是车厘子嘛！"
                    } else {
                        "收到收到"
                    };
                    Json(json!({
                        "model": "mock-gpt",
                        "choices": [{"message": {"role": "assistant", "content": reply}}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                    }))
                }
            }),
        );
    let base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("t.db")).unwrap();
    let prov = store
        .create_provider(&prov_input("Mock", "openai", &format!("{base}/v1"), "mock-gpt"))
        .unwrap();
    let mut cfg = store.get_chat_settings().unwrap();
    cfg.embedding_model = "text-embedding-3-small".to_string();
    cfg.tool_calling_enabled = false;
    store.save_chat_settings(&cfg).unwrap();

    let skey = "c2c:u_mem";
    // Add an archived episode containing "车厘子" (so it's NOT in top active L2, MUST be found via L3 vector RRF!)
    let ep = store
        .add_user_memory(skey, "周末网购了五斤智利车厘子", "episode", "2026-11-01", false, 20)
        .unwrap()
        .unwrap();
    store
        .update_user_memory(ep.id, Some(skey), None, None, None, None, Some(true))
        .unwrap();
    // Seed an older fact to test conflict replacement
    store
        .add_user_memory(skey, "写Java后端", "fact", "", false, 20)
        .unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = ChatService::new(store.clone(), llm, None, "Asia/Shanghai");

    // Backfill embeddings via mock /v1/embeddings
    let embedded_n = chat.backfill_session_embeddings(skey).await;
    assert!(embedded_n >= 2);

    // Query with ZERO lexical overlap ("上次买的那种水果叫啥") -> vector RRF retrieves "车厘子"!
    let _rep = chat.reply(skey, "我上次买的那种水果叫啥来着？", vec![]).await.unwrap();
    {
        let prompts = seen_sys.lock().unwrap();
        assert!(
            prompts.last().unwrap().contains("车厘子"),
            "Hybrid vector RRF must inject semantic match into system prompt: {}",
            prompts.last().unwrap()
        );
    }

    // Conflict-aware fast extraction replaces "写Java后端" -> "转写Rust后端"
    let extracted = chat
        .extract_and_save_memories(skey, "我现在不写Java了，转写Rust后端了", "可以呀", &prov)
        .await;
    assert!(extracted.iter().any(|s| s.contains("Rust")));
    let facts = store.list_user_memories(skey, Some("fact"), false, 20).unwrap();
    assert!(facts.iter().any(|m| m.fact == "转写Rust后端"));
    assert!(
        !facts.iter().any(|m| m.fact == "写Java后端"),
        "Conflicting old fact must be replaced in place"
    );

    // Seed 4 chat messages then run Sleep-Time Night Reflection
    for i in 0..4 {
        let _ = store.append_chat_message(skey, if i % 2 == 0 { "user" } else { "assistant" }, "今天又薄纱坤坤了", "", "", 200);
    }
    let refl = chat.run_night_reflection(skey, true).await.unwrap();
    assert_eq!(refl["persona_updated"], json!(true));
    assert_eq!(refl["slang_added"], json!(1));
    let notes = store.get_session_notes(skey).unwrap();
    assert!(notes.persona_note.contains("车厘子"));
    assert!(notes.slang.contains(&"薄纱坤坤".to_string()));
}

#[tokio::test]
async fn test_item4_short_term_mood_decay_shared_slang_and_typing_delay_setting() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("t.db")).unwrap();
    let skey = "c2c:u_mood";

    assert_eq!(infer_turn_mood_shift("你真厉害棒棒的"), Some("小得意开心"));
    assert_eq!(infer_turn_mood_shift("滚，真笨"), Some("被怼有点小脾气"));
    assert_eq!(infer_turn_mood_shift("好困啊今天想摸鱼"), Some("犯困摸鱼"));
    assert_eq!(infer_turn_mood_shift("Rust 报错了怎么排查"), Some("认真专注"));

    let t0 = Utc.with_ymd_and_hms(2026, 12, 26, 4, 0, 0).unwrap();
    store.update_session_mood(skey, "小得意开心", Some(t0)).unwrap();
    let (m_now, _) = store.get_active_session_mood(skey, Some(t0 + Duration::hours(2)));
    assert_eq!(m_now, "小得意开心");
    // Decays after 4 hours!
    let (m_later, _) = store.get_active_session_mood(skey, Some(t0 + Duration::hours(5)));
    assert!(m_later.is_empty(), "mood must decay after 4h");

    // Shared slang persistence & deduplication
    let saved_slang = store
        .set_session_slang(skey, &["薄纱坤坤".into(), "文武双全".into(), "薄纱坤坤".into()])
        .unwrap();
    assert_eq!(saved_slang.len(), 2);
    assert_eq!(store.get_session_slang(skey), vec!["薄纱坤坤", "文武双全"]);

    // Verify typing_delay_enabled persists in ChatSettings
    let mut cs = store.get_chat_settings().unwrap();
    assert!(cs.typing_delay_enabled);
    cs.typing_delay_enabled = false;
    let saved_cs = store.save_chat_settings(&cs).unwrap();
    assert!(!saved_cs.typing_delay_enabled);
}

#[tokio::test]
async fn test_item5_qq_voice_stt_and_on_demand_tts_with_fallback() {
    let voice_uploaded = Arc::new(Mutex::new(Vec::<Value>::new()));
    let vu_c = voice_uploaded.clone();
    let mock_server = Router::new()
        .route("/audio/ok.mp3", get(|| async { ([("content-type", "audio/mpeg")], b"FAKE_MP3_BYTES".to_vec()) }))
        .route("/audio/qq.silk", get(|| async { ([("content-type", "application/octet-stream")], b"\x02#!SILK_V3_DATA".to_vec()) }))
        .route(
            "/v1/audio/transcriptions",
            post(|body: axum::body::Bytes| async move {
                let raw = String::from_utf8_lossy(&body);
                if raw.contains("SILK_V3") {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "error": { "message": "unsupported audio format silk" } })));
                }
                (StatusCode::OK, Json(json!({ "text": "明天帮我看看天气怎么样" })))
            }),
        )
        .route(
            "/v1/audio/speech",
            post(|| async { ([("content-type", "audio/mpeg")], b"TTS_AUDIO_DATA".to_vec()) }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or("");
                let txt = if last.contains("明天帮我看看天气") {
                    "听懂你的语音啦，明天天气我帮你盯着！"
                } else {
                    "哈哈收到啦，用语音回你！"
                };
                Json(json!({
                    "model": "gpt-voice",
                    "choices": [{"message": {"role": "assistant", "content": txt}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                }))
            }),
        )
        .route("/token", post(|| async { Json(json!({ "access_token": "tok", "expires_in": 7200 })) }))
        .route(
            "/v2/users/{oid}/files",
            post(move |Json(body): Json<Value>| {
                let v = vu_c.clone();
                async move {
                    v.lock().unwrap().push(body);
                    Json(json!({ "file_info": "VOICE_FILE_INFO_99", "ttl": 3600 }))
                }
            }),
        )
        .route(
            "/v2/users/{oid}/messages",
            post(|| async { Json(json!({ "id": "ok" })) }),
        );
    let base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp);
    cfg.qq.dry_run = false;
    cfg.qq.app_id = "111".into();
    cfg.qq.client_secret = "sec".into();
    cfg.qq.token_url = format!("{base}/token");

    let store = Store::open(&cfg.app.db_path).unwrap();
    store
        .create_provider(&prov_input("OA", "openai", &format!("{base}/v1"), "gpt-voice"))
        .unwrap();
    let mut cs = store.get_chat_settings().unwrap();
    cs.voice_stt_enabled = true;
    cs.voice_tts_enabled = true;
    cs.tool_calling_enabled = false;
    store.save_chat_settings(&cs).unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(base.clone()),
    ));
    let weather = Arc::new(WeatherClient::new(hc.clone()));
    let rm = Arc::new(RemoteMemeClient::new(hc.clone()));
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = Arc::new(ChatService::new(store.clone(), llm.clone(), Some(rm.clone()), "Asia/Shanghai"));
    let svc = Arc::new(MonitorService::with_components(cfg, store.clone(), hc.clone(), qq.clone(), weather, rm, chat));
    // Note: MonitorService::with_components constructs its own LLMClient; make sure handler uses a server-accessible URL (already 127.0.0.1 which reqwest allows for LLM base_url).
    let handler = CommandHandler::new(svc.clone(), false, false).with_skip_ssrf_for_test(true);

    let target = PushTarget::new(TargetType::C2c, "u_voice", "subscriber");
    let mut meta = ReplyMeta::default();

    // 1. Incoming MP3 voice attachment -> STT -> natural chat reply
    let rep = handler
        .handle_command(
            &target,
            "",
            &[AttachmentInfo {
                url: format!("{base}/audio/ok.mp3"),
                content_type: "audio/mpeg".into(),
                filename: "voice.mp3".into(),
                size: 14,
            }],
            &mut meta,
        )
        .await;
    assert!(rep.contains("听懂你的语音啦"), "got: {rep}");

    // 2. Incoming SILK voice when upstream doesn't support silk -> honest friendly explanation
    let rep_silk = handler
        .handle_command(
            &target,
            "",
            &[AttachmentInfo {
                url: format!("{base}/audio/qq.silk"),
                content_type: "application/octet-stream".into(),
                filename: "msg.silk".into(),
                size: 15,
            }],
            &mut meta,
        )
        .await;
    assert!(rep_silk.contains("SILK"), "got: {rep_silk}");

    // 3. On-demand /voice TTS -> produces voice_bytes & uploads file_type=3 via QQBotClient::send_voice
    let mut vmeta = ReplyMeta::default();
    let vrep = handler
        .handle_command(&target, "/voice 说句好听的", &[], &mut vmeta)
        .await;
    assert!(vrep.contains("用语音回你"), "got: {vrep}");
    assert_eq!(vmeta.voice_bytes.as_deref(), Some(b"TTS_AUDIO_DATA".as_slice()));

    qq.send_voice(&target, vmeta.voice_bytes.as_deref().unwrap(), Some("m1"), Some(false))
        .await
        .unwrap();
    let uploads = voice_uploaded.lock().unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0]["file_type"], json!(3));
}

#[tokio::test]
async fn test_item6_read_later_bookmarks_command_natural_save_and_fts_search() {
    let mock_server = Router::new()
        .route(
            "/article",
            get(|| async {
                (
                    [("content-type", "text/html; charset=utf-8")],
                    "<html><head><title>Rust musl 交叉编译部署指南</title></head><body><p>使用 lto=thin 与 musl-gcc 可以产出 12MB 静态二进制文件，内存仅占 3.5MiB。</p></body></html>",
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let sys = body["messages"][0]["content"].as_str().unwrap_or("");
                let reply = if sys.contains("收藏过的相关网页笔记") && sys.contains("lto=thin") {
                    "你之前存的那篇说用 lto=thin 配合 musl-gcc！"
                } else {
                    "好嘞，帮存进稍后看了！"
                };
                Json(json!({
                    "model": "mock-gpt",
                    "choices": [{"message": {"role": "assistant", "content": reply}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
                }))
            }),
        );
    let base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let cfg = make_config(&tmp);
    let store = Store::open(&cfg.app.db_path).unwrap();
    store
        .create_provider(&prov_input("Mock", "openai", &format!("{base}/v1"), "mock-gpt"))
        .unwrap();
    let mut cs = store.get_chat_settings().unwrap();
    cs.tool_calling_enabled = false;
    store.save_chat_settings(&cs).unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = Arc::new(
        ChatService::with_http_clients(
            store.clone(),
            llm,
            None,
            hc.clone(),
            hc.clone(),
            "Asia/Shanghai",
        )
        .with_skip_ssrf_for_test(true),
    );
    let skey = "c2c:u_bm";

    // Natural chat bookmark save fallback
    let rep1 = chat
        .reply(skey, &format!("帮我收藏这个链接 {base}/article 以后看"), vec![])
        .await
        .unwrap();
    assert!(rep1.text.contains("稍后看"));

    // Verify FTS5 trigram search finds it cleanly
    let found = store
        .search_bookmarks(Some(skey), "交叉编译", None, 5)
        .unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].title.contains("交叉编译"));
    assert!(found[0].summary.contains("lto=thin"));

    // Explicit recall later injects saved bookmark into system prompt!
    let rep2 = chat
        .reply(skey, "我之前发你的那篇交叉编译文章里写的啥参数？", vec![])
        .await
        .unwrap();
    assert!(rep2.text.contains("lto=thin"), "got: {}", rep2.text);

    // /bookmark command list, search, delete
    let svc = Arc::new(MonitorService::with_components(
        cfg.clone(),
        store.clone(),
        hc.clone(),
        Arc::new(QQBotClient::new(cfg.qq, "Asia/Shanghai".into())),
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        chat,
    ));
    let handler = CommandHandler::new(svc, false, false).with_skip_ssrf_for_test(true);
    let target = PushTarget::new(TargetType::C2c, "u_bm", "subscriber");
    let mut meta = ReplyMeta::default();
    let ls = handler.handle_command(&target, "/bookmark", &[], &mut meta).await;
    assert!(ls.contains("交叉编译"), "got: {ls}");
    // Cross-session delete isolation: another user cannot delete u_bm's bookmark
    let other_target = PushTarget::new(TargetType::C2c, "u_other", "subscriber");
    let del_other = handler
        .handle_command(&other_target, &format!("/bookmark 删 {}", found[0].id), &[], &mut meta)
        .await;
    assert!(del_other.contains("未找到"), "cross-session delete must fail: {del_other}");
    let del = handler
        .handle_command(&target, &format!("/bookmark 删 {}", found[0].id), &[], &mut meta)
        .await;
    assert!(del.contains("已删除"), "got: {del}");
}

#[tokio::test]
async fn test_item7_failover_chain_hot_backup_custom_sources_and_failure_alerts() {
    let primary_hits = Arc::new(Mutex::new(0usize));
    let p_hits_c = primary_hits.clone();
    let backup_hits = Arc::new(Mutex::new(0usize));
    let b_hits_c = backup_hits.clone();
    let qq_alerts = Arc::new(Mutex::new(Vec::<String>::new()));
    let qqa_c = qq_alerts.clone();

    let mock_server = Router::new()
        .route(
            "/primary/v1/chat/completions",
            post(move || {
                let ph = p_hits_c.clone();
                async move {
                    *ph.lock().unwrap() += 1;
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": { "message": "Rate limit exceeded" } })),
                    )
                }
            }),
        )
        .route(
            "/bad400/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": { "message": "Invalid prompt parameter" } })),
                )
            }),
        )
        .route(
            "/backup/v1/chat/completions",
            post(move || {
                let bh = b_hits_c.clone();
                async move {
                    *bh.lock().unwrap() += 1;
                    Json(json!({
                        "model": "glm-backup",
                        "choices": [{"message": {"role": "assistant", "content": "备用模型无缝接管成功！"}}],
                        "usage": {"prompt_tokens": 12, "completion_tokens": 14, "total_tokens": 26}
                    }))
                }
            }),
        )
        .route(
            "/broken_official",
            get(|| async { (StatusCode::BAD_GATEWAY, "upstream dead") }),
        )
        .route(
            "/token",
            post(|| async { Json(json!({ "access_token": "tok", "expires_in": 7200 })) }),
        )
        .route(
            "/v2/users/{oid}/messages",
            post(move |Json(body): Json<Value>| {
                let qa = qqa_c.clone();
                async move {
                    qa.lock()
                        .unwrap()
                        .push(body["content"].as_str().unwrap_or("").to_string());
                    Json(json!({ "id": "alert_ok" }))
                }
            }),
        );
    let base = spawn_server(mock_server).await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp);
    cfg.qq.dry_run = false;
    cfg.qq.app_id = "123".into();
    cfg.qq.client_secret = "sec".into();
    cfg.qq.token_url = format!("{base}/token");
    cfg.qq.c2c_openids = vec!["owner_1".into()];
    cfg.sources.push(SourceConfig {
        name: "official_broken".into(),
        label: "权威测试源".into(),
        source_type: "json_api".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 15,
        url: format!("{base}/broken_official"),
        options: serde_json::Map::new(),
    });

    let store = Store::open(&cfg.app.db_path).unwrap();
    let p_primary = store
        .create_provider(&prov_input(
            "Primary429",
            "openai",
            &format!("{base}/primary/v1"),
            "gpt-main",
        ))
        .unwrap();
    let mut backup_in = prov_input("BackupGLM", "openai", &format!("{base}/backup/v1"), "glm-backup");
    backup_in.set_active = Some(false);
    let p_backup = store.create_provider(&backup_in).unwrap();
    store
        .update_provider_failover(p_backup.id, Some(true), Some(10))
        .unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let llm = Arc::new(LLMClient::for_tests(hc.clone(), hc.clone()));
    let chat = Arc::new(ChatService::new(store.clone(), llm.clone(), None, "Asia/Shanghai"));

    // 1. Automatic failover on HTTP 429
    let rep = chat.reply("c2c:u_fb", "测试主备切换", vec![]).await.unwrap();
    assert_eq!(rep.text, "备用模型无缝接管成功！");
    assert_eq!(rep.provider_name, "BackupGLM");
    assert_eq!(*primary_hits.lock().unwrap(), 1);
    assert_eq!(*backup_hits.lock().unwrap(), 1);
    let fo_meta = store.get_meta("last_llm_failover").unwrap().unwrap();
    assert!(fo_meta.contains("Primary429") && fo_meta.contains("BackupGLM"));

    // 2. Non-retryable HTTP 400 must NOT trigger failover
    let mut bad_in = prov_input("Bad400", "openai", &format!("{base}/bad400/v1"), "bad-m");
    bad_in.set_active = Some(true);
    let _p_bad = store.create_provider(&bad_in).unwrap();
    let err400 = chat.reply("c2c:u_fb", "测试400不切换", vec![]).await;
    assert!(err400.is_err());
    assert_eq!(*backup_hits.lock().unwrap(), 1, "400 must not burn backup provider");
    let _ = store.set_active_provider(p_primary.id, None);

    // 3. SQLite VACUUM INTO online hot backup + rolling retention + path traversal rejection
    let b1 = store.create_hot_backup("Asia/Shanghai", 2).unwrap();
    assert!(b1.size_bytes > 0);
    let backup_path = store.resolve_backup_path(&b1.filename).unwrap();
    // Open the backup as an independent SQLite DB and confirm data integrity
    let restored = Store::open(&backup_path).unwrap();
    assert!(restored.get_provider(p_backup.id).unwrap().is_some());
    assert!(store.resolve_backup_path("../tinyrobots.db").is_err());

    // 4. Consecutive failure owner alert on official source (silent for first 4, fires on 5th, silent on 6th due to 12h cooldown)
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(base.clone()),
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg.clone(),
        store.clone(),
        hc.clone(),
        qq,
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        chat,
    ));
    for _ in 0..4 {
        let _ = svc.poll_once(true, false, false, None).await;
    }
    assert_eq!(
        qq_alerts.lock().unwrap().len(),
        0,
        "Transient failures below streak=5 must not spam owner alerts"
    );
    for _ in 0..2 {
        let _ = svc.poll_once(true, false, false, None).await;
    }
    {
        let alerts = qq_alerts.lock().unwrap();
        assert_eq!(
            alerts.len(),
            1,
            "Must alert exactly once at streak=5 and respect 12h cooldown"
        );
        assert!(alerts[0].contains("监控源故障告警"));
        assert!(alerts[0].contains("权威测试源"));
    }

    // 5. Web API end-to-end tests: SSRF rejection on custom source, CRUD for sources/backups/reminders/tools/failover
    let app = create_web_app(svc.clone(), false);
    let web1 = spawn_server(app).await;
    let auth = "Bearer test-password-123";
    let api = Client::builder().no_proxy().build().unwrap();

    // SSRF block: localhost URL rejected when skip_ssrf_for_test=false
    let ssrf_resp = api
        .post(format!("{web1}/api/monitor/sources"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "evil_local",
            "label": "Evil",
            "source_type": "rss",
            "tier": "community",
            "url": "http://127.0.0.1:9999/feed.xml",
            "enabled": true,
            "interval_seconds": 60
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ssrf_resp.status(), StatusCode::BAD_REQUEST);

    // SSRF block on custom webhook tool creation too
    let tool_ssrf = api
        .post(format!("{web1}/api/chat/tools"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "local_tool",
            "description": "bad",
            "method": "GET",
            "url": "http://127.0.0.1:8080/secret",
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(tool_ssrf.status(), StatusCode::BAD_REQUEST);

    // Custom source / tool / failover / reminder / backup CRUD with skip_ssrf_for_test=true
    let svc_test = Arc::new(
        MonitorService::with_components(
            cfg.clone(),
            store.clone(),
            Client::builder().no_proxy().build().unwrap(),
            Arc::new(QQBotClient::new(cfg.qq.clone(), "Asia/Shanghai".into())),
            Arc::new(WeatherClient::new(Client::builder().no_proxy().build().unwrap())),
            Arc::new(RemoteMemeClient::new(Client::builder().no_proxy().build().unwrap())),
            svc.chat.clone(),
        )
        .with_skip_ssrf_for_test(true),
    );
    let web2 = spawn_server(create_web_app(svc_test, false)).await;

    let add_src = api
        .post(format!("{web2}/api/monitor/sources"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "my_custom_rss",
            "label": "自定义RSS",
            "source_type": "rss",
            "tier": "community",
            "url": "https://example.com/feed.xml",
            "enabled": true,
            "interval_seconds": 120
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_src.status(), StatusCode::OK);

    // PATCH provider failover settings
    let fo_patch = api
        .patch(format!("{web2}/api/providers/{}/failover", p_backup.id))
        .header("Authorization", auth)
        .json(&json!({ "fallback_enabled": true, "priority": 5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(fo_patch.status(), StatusCode::OK);
    let fo_json: Value = fo_patch.json().await.unwrap();
    assert_eq!(fo_json["provider"]["priority"], json!(5));

    // POST / GET / DELETE reminders via Web API
    let rem_post = api
        .post(format!("{web2}/api/reminders"))
        .header("Authorization", auth)
        .json(&json!({ "session_key": "c2c:owner_1", "spec": "明天 08:30 吃早饭" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rem_post.status(), StatusCode::OK);
    let rem_val: Value = rem_post.json().await.unwrap();
    assert!(rem_val["reminder"].get("has_passive_reply").is_some());
    assert!(rem_val["reminder"].get("notify_time").is_some());
    let rem_id = rem_val["reminder"]["id"].as_i64().unwrap();
    let rem_del = api
        .delete(format!("{web2}/api/reminders/{rem_id}"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(rem_del.status(), StatusCode::OK);

    // POST / GET / DELETE custom webhook tool via Web API (verify sensitive Authorization header masking!)
    let tool_post = api
        .post(format!("{web2}/api/chat/tools"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "status_hook",
            "description": "查询状态",
            "method": "GET",
            "url": "https://example.com/status",
            "headers": { "Authorization": "Bearer super_secret_token_999" },
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(tool_post.status(), StatusCode::OK);
    let tool_created: Value = tool_post.json().await.unwrap();
    let masked_auth = tool_created["tool"]["headers"]["Authorization"]
        .as_str()
        .unwrap();
    assert!(
        !masked_auth.contains("super_secret_token_999"),
        "Secret header must be masked in API response: {masked_auth}"
    );
    let tool_id = tool_created["tool"]["id"].as_i64().unwrap();
    let tool_list: Value = api
        .get(format!("{web2}/api/chat/tools"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tool_list["tools"].as_array().unwrap().len(), 1);
    assert!(
        !tool_list["tools"][0]["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .contains("super_secret_token_999")
    );
    let tool_del = api
        .delete(format!("{web2}/api/chat/tools/{tool_id}"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(tool_del.status(), StatusCode::OK);

    // Create + download SQLite hot backup via Web API (verify Cache-Control: private, no-store)
    let mk_bak = api
        .post(format!("{web2}/api/monitor/backups"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(mk_bak.status(), StatusCode::OK);
    let mk_val: Value = mk_bak.json().await.unwrap();
    let fname = mk_val["backup"]["filename"].as_str().unwrap();

    let dl_bak = api
        .get(format!("{web2}/api/monitor/backups/{fname}"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(dl_bak.status(), StatusCode::OK);
    assert_eq!(
        dl_bak
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert!(
        dl_bak.headers().get("content-encoding").is_none(),
        "Binary backup download must omit non-standard Content-Encoding header"
    );
    let dl_bytes = dl_bak.bytes().await.unwrap();
    assert!(
        dl_bytes.starts_with(b"SQLite format 3\0"),
        "Downloaded backup must be a valid SQLite 3 file"
    );

    // Verify reserved custom source name "order" rejected and duplicate returns 409 Conflict
    let order_src = api
        .post(format!("{web2}/api/monitor/sources"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "order",
            "label": "Reserved",
            "source_type": "rss",
            "tier": "community",
            "url": "https://example.com/order.xml",
            "enabled": true,
            "interval_seconds": 120
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(order_src.status(), StatusCode::BAD_REQUEST);

    let dup_src = api
        .post(format!("{web2}/api/monitor/sources"))
        .header("Authorization", auth)
        .json(&json!({
            "name": "my_custom_rss",
            "label": "Duplicate",
            "source_type": "rss",
            "tier": "community",
            "url": "https://example.com/dup.xml",
            "enabled": true,
            "interval_seconds": 120
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_src.status(), StatusCode::CONFLICT);

    // Verify embedding_provider_id can be set and explicitly cleared back to null via PUT /api/chat/settings
    let set_emb = api
        .put(format!("{web2}/api/chat/settings"))
        .header("Authorization", auth)
        .json(&json!({ "embedding_provider_id": p_backup.id }))
        .send()
        .await
        .unwrap();
    assert_eq!(set_emb.status(), StatusCode::OK);
    let set_emb_v: Value = set_emb.json().await.unwrap();
    assert_eq!(set_emb_v["settings"]["embedding_provider_id"], json!(p_backup.id));

    let clr_emb = api
        .put(format!("{web2}/api/chat/settings"))
        .header("Authorization", auth)
        .json(&json!({ "embedding_provider_id": null }))
        .send()
        .await
        .unwrap();
    assert_eq!(clr_emb.status(), StatusCode::OK);
    let clr_emb_v: Value = clr_emb.json().await.unwrap();
    assert_eq!(clr_emb_v["settings"]["embedding_provider_id"], Value::Null);

    // Overview exposes custom source, backups, and last_failover
    let ov: Value = api
        .get(format!("{web2}/api/monitor/overview"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ov["backups"].as_array().unwrap().iter().any(|b| b["filename"] == fname));
    assert_eq!(ov["last_failover"]["from"], json!("Primary429"));
    assert_eq!(ov["last_failover"]["to"], json!("BackupGLM"));
    assert!(ov["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "my_custom_rss" && s["is_custom"] == json!(true)));

    // Delete custom source
    let del_src = api
        .delete(format!("{web2}/api/monitor/sources/my_custom_rss"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(del_src.status(), StatusCode::OK);

    // Built-in config source cannot be deleted via API
    let del_builtin = api
        .delete(format!("{web2}/api/monitor/sources/official_broken"))
        .header("Authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(del_builtin.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_audit_regressions_reminders_ssrf_mood_and_stale_embeddings() {
    use tinyrobots::media::{is_disallowed_ip_host, is_ip_global};
    // 1. Compound durations, midnight wrap, general Chinese numerals, one-shot weekday & no-space Chinese
    let now = Utc.with_ymd_and_hms(2026, 12, 26, 2, 0, 0).unwrap(); // 2026-12-26 10:00 CST (Saturday)

    let c1 = parse_reminder_spec("1小时30分钟后 开会", "Asia/Shanghai", now).unwrap();
    assert_eq!(c1.content, "开会");
    assert_eq!(c1.fire_at, now + Duration::minutes(90));

    let c2 = parse_reminder_spec("1天2小时后 交房租", "Asia/Shanghai", now).unwrap();
    assert_eq!(c2.content, "交房租");
    assert_eq!(c2.fire_at, now + Duration::hours(26));

    let c3 = parse_reminder_spec("二十五分钟后 喝水", "Asia/Shanghai", now).unwrap();
    assert_eq!(c3.content, "喝水");
    assert_eq!(c3.fire_at, now + Duration::minutes(25));

    let c4 = parse_reminder_spec("今晚12点 抢票", "Asia/Shanghai", now).unwrap();
    assert_eq!(c4.content, "抢票");
    // 2026-12-27 00:00 CST == 2026-12-26 16:00 UTC
    assert_eq!(c4.fire_at, Utc.with_ymd_and_hms(2026, 12, 26, 16, 0, 0).unwrap());

    let c5 = parse_reminder_spec("下周一 09:00 晨会", "Asia/Shanghai", now).unwrap();
    assert_eq!(c5.content, "晨会");
    // Next Monday is 2026-12-28 09:00 CST == 2026-12-28 01:00 UTC
    assert_eq!(c5.fire_at, Utc.with_ymd_and_hms(2026, 12, 28, 1, 0, 0).unwrap());

    let c6 = parse_reminder_spec("明早8点半打卡", "Asia/Shanghai", now).unwrap();
    assert_eq!(c6.content, "打卡");
    assert_eq!(c6.fire_at, Utc.with_ymd_and_hms(2026, 12, 27, 0, 30, 0).unwrap());

    // Pass-2 regressions: greedy Chinese numeral minute capture, past "本周X", recurring midnight rollover
    let c7 = parse_reminder_spec("今晚8点一起吃火锅", "Asia/Shanghai", now).unwrap();
    assert_eq!(c7.content, "一起吃火锅");
    assert_eq!(c7.fire_at, Utc.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap());

    let c8 = parse_reminder_spec("明早9点一下班拿快递", "Asia/Shanghai", now).unwrap();
    assert_eq!(c8.content, "一下班拿快递");
    assert_eq!(c8.fire_at, Utc.with_ymd_and_hms(2026, 12, 27, 1, 0, 0).unwrap());

    assert!(
        parse_reminder_spec("本周一 09:00 开会", "Asia/Shanghai", now).is_err(),
        "Explicit current-week past weekday must not silently wrap to next week"
    );

    let c9 = parse_reminder_spec("每周五 晚上12点 打卡", "Asia/Shanghai", now).unwrap();
    assert_eq!(c9.repeat_rule, "weekly:6");
    assert_eq!(c9.notify_time, "00:00");

    // 2. Fail-closed SSRF checks: internal suffixes, Teredo, 6to4, unresolvable host
    assert!(!is_ip_global("2001::1".parse().unwrap()));
    assert!(!is_ip_global("2002:c000:0204::1".parse().unwrap()));
    assert!(is_disallowed_ip_host("metadata.google.internal").await);
    assert!(is_disallowed_ip_host("printer.local").await);
    assert!(is_disallowed_ip_host("foo.localhost").await);

    // 3. Mood does NOT false-trigger on technical compounds like "回滚" or "垃圾回收"
    assert_ne!(infer_turn_mood_shift("请帮我回滚这个提交"), Some("被怼有点小脾气"));
    assert_ne!(infer_turn_mood_shift("Java 垃圾回收机制"), Some("被怼有点小脾气"));

    // 4. Updating memory fact clears stale embedding BLOB so it gets re-embedded
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("reg.db")).unwrap();
    let m = store
        .add_user_memory("c2c:u1", "老习惯", "fact", "", false, 20)
        .unwrap()
        .unwrap();
    store.set_memory_embedding(m.id, &[0.1, 0.9]).unwrap();
    assert!(store.list_memories_missing_embedding("c2c:u1", 10).unwrap().is_empty());
    store
        .update_user_memory(m.id, Some("c2c:u1"), Some("新习惯"), None, None, None, None)
        .unwrap();
    let missing = store.list_memories_missing_embedding("c2c:u1", 10).unwrap();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].0, m.id);

    // 5. Reminder failure backoff exhausts after 3 attempts instead of infinite retry starvation
    let r = store
        .create_reminder("c2c:u1", "c2c", "u1", "测试重试", now, "", "", Some(now))
        .unwrap();
    assert!(!store.record_reminder_failure(r.id, now, 3, None).unwrap());
    // Immediately after 1st failure, backoff (5m) keeps it out of due queue!
    assert!(store.fetch_due_reminders(now + Duration::minutes(1), 10).unwrap().is_empty());
    // After 6m it's due again; 2nd failure sets 15m backoff; 3rd exhausts & marks failed
    assert_eq!(store.fetch_due_reminders(now + Duration::minutes(6), 10).unwrap().len(), 1);
    assert!(!store.record_reminder_failure(r.id, now + Duration::minutes(6), 3, None).unwrap());
    assert!(store.record_reminder_failure(r.id, now + Duration::minutes(22), 3, None).unwrap());
    assert!(store.list_reminders(Some("c2c:u1"), true, 10).unwrap().is_empty());
}
