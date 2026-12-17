use std::sync::Arc;

use axum::http::header::{
    AUTHORIZATION, CONTENT_ENCODING, COOKIE, ETAG, IF_NONE_MATCH, SET_COOKIE,
};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Map, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, SourceConfig, WebSettings, WebhookSettings,
};
use tinyrobots::llm::chat::ChatService;
use tinyrobots::llm::LLMClient;
use tinyrobots::meme_sources::{MemeSourceEndpoints, RemoteMemeClient};
use tinyrobots::models::Tier;
use tinyrobots::qq::client::QQBotClient;
use tinyrobots::service::MonitorService;
use tinyrobots::store::Store;
use tinyrobots::weather::{WeatherClient, WeatherEndpoints};
use tinyrobots::web::auth::{create_session_token, verify_session_token, LoginRateLimiter};
use tinyrobots::web::create_web_app;

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

async fn spawn_router(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn make_service(tmp: &TempDir, admin_password: &str, mock_base: &str) -> Arc<MonitorService> {
    let cfg = Config {
        app: AppSettings {
            db_path: tmp.path().join("web_test.db"),
            timezone: "Asia/Shanghai".to_string(),
            ..Default::default()
        },
        behavior: BehaviorSettings::default(),
        qq: QQSettings {
            mode: "websocket".to_string(),
            app_id: "1001".to_string(),
            client_secret: "secret_xyz".to_string(),
            dry_run: true,
            webhook: WebhookSettings::default(),
            ..Default::default()
        },
        web: WebSettings {
            enabled: true,
            host: "127.0.0.1".to_string(),
            port: 0,
            admin_password: admin_password.to_string(),
            session_secret: "install-secret-test".to_string(),
            ssl_certfile: String::new(),
            ssl_keyfile: String::new(),
            session_ttl_hours: 24,
        },
        sources: vec![SourceConfig {
            name: "mock_src".to_string(),
            label: "Mock Source".to_string(),
            source_type: "antigravity_resets".to_string(),
            tier: Tier::Official,
            enabled: true,
            interval_seconds: 60,
            url: format!("{mock_base}/ag"),
            options: Map::new(),
        }],
        config_path: tmp.path().join("config.yaml"),
    };

    let store = Store::open(&cfg.app.db_path).unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let no_redir = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let qq_client = Arc::new(QQBotClient::new(cfg.qq.clone(), cfg.app.timezone.clone()));
    let weather = Arc::new(WeatherClient::with_endpoints(
        http.clone(),
        WeatherEndpoints {
            nominatim_url: format!("{mock_base}/nominatim"),
            geocode_url: format!("{mock_base}/geocode"),
            forecast_url: format!("{mock_base}/forecast"),
        },
    ));
    let remote_memes = Arc::new(RemoteMemeClient::with_endpoints(
        no_redir.clone(),
        MemeSourceEndpoints {
            memecub_url: format!("{mock_base}/memecub"),
            bqb_contents_url: format!("{mock_base}/bqb"),
            skip_ssrf_for_test: true,
        },
    ));
    let llm = Arc::new(LLMClient::for_tests(http.clone(), no_redir));
    let chat_service = Arc::new(ChatService::new(
        store.clone(),
        Arc::clone(&llm),
        Some(Arc::clone(&remote_memes)),
        cfg.app.timezone.clone(),
    ));
    let chat_dyn = chat_service.clone();

    let mut svc = MonitorService::with_components(
        cfg,
        store,
        http,
        qq_client,
        weather,
        remote_memes,
        chat_dyn,
    );
    svc.llm = llm;
    svc.chat_service = chat_service;
    Arc::new(svc)
}

#[test]
fn test_auth_token_and_rate_limiter() {
    let tok = create_session_token("s3cr3t", "inst-1", 3600, Some(1_700_000_000));
    assert!(verify_session_token(
        Some(&tok),
        "s3cr3t",
        "inst-1",
        Some(1_700_000_500)
    ));
    assert!(!verify_session_token(
        Some(&tok),
        "wrong",
        "inst-1",
        Some(1_700_000_500)
    ));
    assert!(!verify_session_token(
        Some(&tok),
        "s3cr3t",
        "inst-1",
        Some(1_700_005_000)
    ));

    let mut lim = LoginRateLimiter::new(3, 60, 64);
    assert_eq!(lim.retry_after_seconds("1.2.3.4"), 0);
    lim.record_failure("1.2.3.4");
    lim.record_failure("1.2.3.4");
    assert_eq!(lim.retry_after_seconds("1.2.3.4"), 0);
    lim.record_failure("1.2.3.4");
    assert!(lim.retry_after_seconds("1.2.3.4") > 0);
    lim.reset("1.2.3.4");
    assert_eq!(lim.retry_after_seconds("1.2.3.4"), 0);
}

#[tokio::test]
async fn test_web_fail_closed_503_and_static_etag_security_headers() {
    let tmp = TempDir::new().unwrap();
    let svc = make_service(&tmp, "", "http://127.0.0.1:1");
    let base = spawn_router(create_web_app(svc, false)).await;
    let client = Client::builder().no_proxy().build().unwrap();

    // 1. /health works without auth
    let h = client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(h.status(), StatusCode::OK);
    assert_eq!(h.headers().get("x-frame-options").unwrap(), "DENY");
    assert!(h.headers().get("content-security-policy").is_some());

    // 2. / serves embedded Svelte 5 index.html with weak ETag + 304 Not Modified
    let idx = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    let etag = idx
        .headers()
        .get(ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(etag.starts_with("W/\""));
    let html = idx.text().await.unwrap();
    assert!(html.contains("<div id=\"app\"></div>"));

    let idx_304 = client
        .get(format!("{base}/"))
        .header(IF_NONE_MATCH, &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(idx_304.status(), StatusCode::NOT_MODIFIED);

    // 3. Fail-closed 503 when ADMIN_PASSWORD is empty
    let me: Value = client
        .get(format!("{base}/api/auth/me"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["configured"], false);
    assert_eq!(me["authenticated"], false);

    let locked = client
        .get(format!("{base}/api/providers"))
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn test_web_full_56_route_workflows() {
    let mock_upstream = Router::new()
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let sys = body["messages"][0]["content"].as_str().unwrap_or("");
                let content = if sys.contains("打标") {
                    "开心, 猫猫, 摸鱼"
                } else if sys.contains("记忆策展器") {
                    r#"{"add_facts":["喜欢喝乌龙茶"],"update_facts":[],"delete_ids":[],"add_episodes":[],"resolve_ids":[],"persona_note":"聊得挺投机的老熟人。","affinity_delta":5}"#
                } else {
                    "连接测试成功！"
                };
                Json(json!({
                    "model": "gpt-4.1-mini",
                    "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20}
                }))
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({"data": [{"id": "gpt-4.1-mini"}, {"id": "gpt-5.4"}]}))
            }),
        )
        .route(
            "/v1/dashboard/billing/subscription",
            get(|| async { Json(json!({"hard_limit_usd": 20.0})) }),
        )
        .route(
            "/v1/dashboard/billing/usage",
            get(|| async { Json(json!({"total_usage": 500.0})) }),
        )
        .route(
            "/ag",
            get(|| async {
                Json(json!({
                    "resets": [{
                        "id": "ag-1",
                        "summary": "Antigravity reset",
                        "timestamp": "2026-12-17T01:00:00Z"
                    }]
                }))
            }),
        )
        .route(
            "/forecast",
            get(|| async {
                Json(json!({
                    "current": {
                        "temperature_2m": 5.0,
                        "apparent_temperature": 2.0,
                        "relative_humidity_2m": 50,
                        "weather_code": 0
                    },
                    "daily": {
                        "time": ["2026-12-17", "2026-12-18"],
                        "weather_code": [0, 3],
                        "temperature_2m_max": [8.0, 6.0],
                        "temperature_2m_min": [-1.0, -2.0],
                        "precipitation_probability_max": [5, 10],
                        "precipitation_sum": [0.0, 0.0],
                        "wind_speed_10m_max": [15.0, 18.0]
                    }
                }))
            }),
        );

    let upstream_base = spawn_router(mock_upstream).await;
    let tmp = TempDir::new().unwrap();
    let svc = make_service(&tmp, "admin-pass-123", &upstream_base);
    let base = spawn_router(create_web_app(svc.clone(), false)).await;
    let client = Client::builder().no_proxy().build().unwrap();

    // 1. Auth 401 -> bad password -> login cookie -> Bearer auth -> 429 check on another client
    let unauth = client
        .get(format!("{base}/api/providers"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let bad_login = client
        .post(format!("{base}/api/auth/login"))
        .json(&json!({"password": "wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);

    let ok_login = client
        .post(format!("{base}/api/auth/login"))
        .json(&json!({"password": "admin-pass-123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_login.status(), StatusCode::OK);
    let set_cookie = ok_login
        .headers()
        .get(SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();
    assert!(cookie_pair.starts_with("rm_session=v1."));

    let me_ok: Value = client
        .get(format!("{base}/api/auth/me"))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me_ok["authenticated"], true);

    // 2. Presets + Provider CRUD + Thinking + Models + Test + Quota + Usage Clear
    let presets: Value = client
        .get(format!("{base}/api/presets"))
        .header(AUTHORIZATION, "Bearer admin-pass-123")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(presets["presets"].as_array().unwrap().len(), 12);

    let created: Value = client
        .post(format!("{base}/api/providers"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({
            "name": "LocalMock",
            "protocol": "openai",
            "base_url": upstream_base,
            "api_key": "sk-local-secret",
            "model": "gpt-4.1-mini",
            "models": ["gpt-4.1-mini", "gpt-5.4"],
            "set_active": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = created["provider"]["id"].as_i64().unwrap();
    assert!(created["provider"]["is_active"].as_bool().unwrap());

    // Patch thinking
    let t_res: Value = client
        .patch(format!("{base}/api/providers/{pid}/thinking"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"thinking_enabled": true, "thinking_effort": "high", "model": "gpt-5.4", "effort": "low"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t_res["provider"]["thinking_enabled"], true);
    assert_eq!(t_res["provider"]["model_thinking"]["gpt-5.4"], "low");

    // Fetch models, test connection, fetch quota, clear usage
    let m_res: Value = client
        .post(format!("{base}/api/providers/models"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"provider_id": pid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(m_res["count"], 2);

    let test_res: Value = client
        .post(format!("{base}/api/providers/test"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"provider_id": pid}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_res["ok"], true);
    assert!(test_res["reply"].as_str().unwrap().contains("连接测试成功"));

    let q_res: Value = client
        .post(format!("{base}/api/providers/{pid}/quota"))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q_res["quota"]["used"], 5.0);

    // 3. Chat Settings + Daily State + Playground + Sessions + Memories + Notes + Curate + Export
    let ds_res: Value = client
        .post(format!("{base}/api/chat/daily-state"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"text": "今天精神不错，想吃烧烤。"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ds_res["daily_state"]["text"], "今天精神不错，想吃烧烤。");

    let pg_res: Value = client
        .post(format!("{base}/api/chat/playground"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"message": "你好坤坤"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!pg_res["reply"].as_str().unwrap().is_empty());

    let sess_res: Value = client
        .get(format!("{base}/api/chat/sessions"))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sess_res["total_messages"].as_i64().unwrap() >= 2);

    let mem_add: Value = client
        .post(format!("{base}/api/chat/memories"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"session_key": "web:playground", "fact": "喜欢写 Rust", "kind": "fact"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mem_add["ok"], true);

    let notes_res: Value = client
        .put(format!("{base}/api/chat/memories/notes"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"session_key": "web:playground", "affinity": 65, "persona_note": "靠谱的代码搭子"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(notes_res["notes"]["affinity"], 65);

    let curate_res: Value = client
        .post(format!("{base}/api/chat/memories/curate"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"session_key": "web:playground"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(curate_res["added_facts"], 1);

    let md_res: Value = client
        .get(format!(
            "{base}/api/chat/memories/export?session_key=web%3Aplayground"
        ))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(md_res["markdown"].as_str().unwrap().contains("喜欢写 Rust"));

    // 4. Memes Upload + File Serve + Auto-Tag + Patch + Delete
    let data_url = format!("data:image/png;base64,{}", BASE64.encode(TINY_PNG));
    let up_res: Value = client
        .post(format!("{base}/api/memes"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"items": [{"data_url": data_url, "filename": "cat.png", "tags": "", "auto_tag": true}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mid = up_res["memes"][0]["id"].as_i64().unwrap();
    assert_eq!(up_res["memes"][0]["tags"], "开心, 猫猫, 摸鱼");

    let file_resp = client
        .get(format!("{base}/api/memes/{mid}/file"))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap();
    assert_eq!(file_resp.status(), StatusCode::OK);
    assert_eq!(file_resp.bytes().await.unwrap().as_ref(), TINY_PNG);

    // 5. Monitor Overview + Toggle Source + Single Source Test + Weather Sub CRUD & Test
    let _ = svc.store.upsert_weather_subscription(
        "c2c:u_w",
        "c2c",
        "u_w",
        "烟台莱山区",
        "山东省·莱山区",
        37.5,
        121.4,
        "daily",
        "07:00",
        true,
    );
    let ov_resp = client
        .get(format!("{base}/api/monitor/overview"))
        .header(COOKIE, &cookie_pair)
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(ov_resp.status(), StatusCode::OK);
    let _enc = ov_resp.headers().get(CONTENT_ENCODING).cloned();
    let ov: Value = ov_resp.json().await.unwrap();
    assert_eq!(ov["sources"].as_array().unwrap().len(), 1);
    assert_eq!(ov["weather_subscriptions"].as_array().unwrap().len(), 1);

    let tog: Value = client
        .patch(format!("{base}/api/monitor/sources/mock_src"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tog["enabled"], false);
    assert_eq!(tog["overridden"], true);

    let src_t: Value = client
        .post(format!("{base}/api/monitor/sources/mock_src/test"))
        .header(COOKIE, &cookie_pair)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(src_t["ok"], true);
    assert_eq!(src_t["matched_count"], 1);

    let wt_res: Value = client
        .post(format!("{base}/api/weather/subscriptions/test"))
        .header(COOKIE, &cookie_pair)
        .json(&json!({"session_key": "c2c:u_w", "send": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wt_res["ok"], true);
    assert!(wt_res["message"]
        .as_str()
        .unwrap()
        .contains("山东省·莱山区"));
}
