use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use reqwest::Client;
use serde_json::{json, Map, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::chat_hook::NoopChatBackend;
use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, SourceConfig, WebSettings, WebhookSettings,
};
use tinyrobots::fetchers::fetch_source;
use tinyrobots::formatter::{format_event_message, strip_all_domains_for_qq};
use tinyrobots::matcher::infer_event_kind;
use tinyrobots::meme_sources::RemoteMemeClient;
use tinyrobots::models::{Confidence, Product, PushTarget, ResetEvent, TargetType, Tier};
use tinyrobots::qq::client::QQBotClient;
use tinyrobots::service::MonitorService;
use tinyrobots::store::Store;
use tinyrobots::weather::WeatherClient;

async fn spawn_mock_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn make_config(tmp: &TempDir, sources: Vec<SourceConfig>, qq_token_url: String) -> Config {
    Config {
        app: AppSettings {
            db_path: tmp.path().join("stability.db"),
            timezone: "Asia/Shanghai".to_string(),
            http_timeout_seconds: 10.0,
            ..Default::default()
        },
        behavior: BehaviorSettings {
            seed_on_first_run: false,
            max_event_age_hours: 72.0,
            min_confidence: Confidence::Medium,
            community_cooldown_hours: 12.0,
            community_self_cooldown_hours: 3.0,
            quiet_hours: String::new(),
            max_push_retries: 5,
            retry_window_hours: 24.0,
        },
        qq: QQSettings {
            enabled: true,
            dry_run: false,
            app_id: "1001".to_string(),
            client_secret: "stability_test_secret_123456".to_string(),
            token_url: qq_token_url,
            mode: "websocket".to_string(),
            url_mode: "omit".to_string(),
            fallback_without_url: true,
            webhook: WebhookSettings::default(),
            ..Default::default()
        },
        web: WebSettings::default(),
        sources,
        config_path: tmp.path().join("config.yaml"),
    }
}

#[tokio::test]
async fn test_schema_anomaly_guard_catches_silent_zero_match() {
    // Upstream returns 12 items whose eventKind doesn't match include_event_kinds -> MUST report Schema anomaly!
    let app = Router::new().route(
        "/rb_drift",
        get(|| async {
            let items: Vec<Value> = (0..12)
                .map(|i| {
                    json!({
                        "id": format!("21300000000000000{i:02}"),
                        "phase": "action_claimed",
                        "eventKind": "renamed_unknown_kind",
                        "status": "completed",
                        "summary": "Reset landed.",
                        "announcedAt": Utc::now().to_rfc3339()
                    })
                })
                .collect();
            Json(json!({ "items": items }))
        }),
    );
    let base = spawn_mock_server(app).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let mut opts = Map::new();
    opts.insert(
        "include_event_kinds".into(),
        json!(["scheduled", "completed"]),
    );
    let src = SourceConfig {
        name: "resetbeacon_codex".into(),
        label: "ResetBeacon".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rb_drift"),
        options: opts,
    };
    let res = fetch_source(&client, &src, None, false, 10.0).await;
    let err = res
        .error
        .expect("expected schema anomaly error when raw_count=12 and matched=0");
    assert!(
        err.contains("Schema anomaly") && err.contains("12"),
        "unexpected error: {err}"
    );
    assert_eq!(res.raw_count, 12);
}

#[tokio::test]
async fn test_transient_503_auto_retry_and_stale_etag_recovery() {
    let hits = Arc::new(Mutex::new(0usize));
    let seen_inm = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let h = hits.clone();
    let inm = seen_inm.clone();

    let app = Router::new()
        .route(
            "/flaky_503",
            get({
                let h = h.clone();
                move || {
                    let h = h.clone();
                    async move {
                        let mut c = h.lock().unwrap();
                        *c += 1;
                        if *c == 1 {
                            return (StatusCode::SERVICE_UNAVAILABLE, "temporary 503")
                                .into_response();
                        }
                        Json(json!({
                            "items": [{
                                "id": "2135000000000000001",
                                "phase": "action_claimed",
                                "eventKind": "completed",
                                "status": "completed",
                                "operativeSentence": "Reset landed.",
                                "announcedAt": Utc::now().to_rfc3339(),
                                "sources": [{"url": "https://x.com/thsottiaux/status/2135000000000000001"}]
                            }]
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route(
            "/etag_heal",
            get({
                let inm = inm.clone();
                move |headers: HeaderMap| {
                    let inm = inm.clone();
                    async move {
                        let val = headers
                            .get("if-none-match")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        inm.lock().unwrap().push(val);
                        Json(json!({
                            "items": [{
                                "id": "2135000000000000002",
                                "phase": "action_claimed",
                                "eventKind": "completed",
                                "status": "completed",
                                "operativeSentence": "Reset landed.",
                                "announcedAt": Utc::now().to_rfc3339()
                            }]
                        }))
                    }
                }
            }),
        );
    let base = spawn_mock_server(app).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    // 1. Single transient 503 recovers transparently on the automatic 2nd attempt
    let src_flaky = SourceConfig {
        name: "rb_flaky".into(),
        label: "RB".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/flaky_503"),
        options: Map::new(),
    };
    let res = fetch_source(&hc, &src_flaky, None, false, 10.0).await;
    assert!(
        res.error.is_none(),
        "expected retry recovery, got: {:?}",
        res.error
    );
    assert_eq!(res.events.len(), 1);
    assert_eq!(*hits.lock().unwrap(), 2);

    // 2. Source with consecutive_errors >= 2 automatically bypasses stale ETag validator in poll_once
    let tmp = TempDir::new().unwrap();
    let src_heal = SourceConfig {
        name: "rb_heal".into(),
        label: "RB".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/etag_heal"),
        options: Map::new(),
    };
    let cfg = make_config(&tmp, vec![src_heal], format!("{base}/token"));
    let svc = MonitorService::new(cfg).unwrap();
    svc.store
        .record_source_success(
            "rb_heal",
            Utc::now(),
            Some("\"stale-etag\""),
            None,
            1,
            10,
            0,
            true,
            false,
        )
        .unwrap();
    svc.store
        .record_source_error("rb_heal", Utc::now(), "err1", 10)
        .unwrap();
    svc.store
        .record_source_error("rb_heal", Utc::now(), "err2", 10)
        .unwrap();

    let summary = svc.poll_once(true, false, true, None).await;
    assert_eq!(summary.sources_failed, 0);
    let recorded_inm = seen_inm.lock().unwrap().clone();
    assert_eq!(
        recorded_inm,
        vec![None],
        "stale ETag should be bypassed when consecutive_errors >= 2"
    );
}

#[tokio::test]
async fn test_dual_codex_sources_dedup_event_kind_inference_and_push_retry_recovery() {
    let qq_fail_first = Arc::new(Mutex::new(true));
    let sent_messages = Arc::new(Mutex::new(Vec::<String>::new()));
    let qf = qq_fail_first.clone();
    let sm = sent_messages.clone();

    let evidence_stage = Arc::new(Mutex::new(1usize));
    let es = evidence_stage.clone();

    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token": "tok_stab", "expires_in": 7200})) }),
        )
        .route(
            "/v2/users/{uid}/messages",
            post({
                let qf = qf.clone();
                let sm = sm.clone();
                move |Json(body): Json<Value>| {
                    let qf = qf.clone();
                    let sm = sm.clone();
                    async move {
                        let content = body
                            .get("content")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let mut fail = qf.lock().unwrap();
                        if *fail {
                            *fail = false;
                            return (
                                StatusCode::BAD_GATEWAY,
                                format!("上游临时异常：{}", "网关超时重试测试".repeat(30)),
                            )
                                .into_response();
                        }
                        sm.lock().unwrap().push(content);
                        Json(json!({"id": "qq_ok_1"})).into_response()
                    }
                }
            }),
        )
        .route(
            "/rb_history",
            get(|| async {
                Json(json!({
                    "items": [
                        {
                            "id": "2136000000000000001",
                            "phase": "official_intent",
                            "eventKind": "scheduled",
                            "status": "active",
                            "scope": "all",
                            "operativeSentence": "Reset landing tomorrow by 4pm PST.",
                            "summaryFull": "OK fine. Reset landing tomorrow by 4pm PST. pic.twitter.com/tEHTZRENg4",
                            "announcedAt": Utc::now().to_rfc3339(),
                            "sources": [{"url": "https://x.com/thsottiaux/status/2136000000000000001"}]
                        },
                        {
                            "id": "2136000000000000099",
                            "phase": "official_intent",
                            "eventKind": "scheduled",
                            "status": "missed",
                            "summary": "Old missed window",
                            "announcedAt": Utc::now().to_rfc3339()
                        }
                    ]
                }))
            }),
        )
        .route(
            "/rb_evidence",
            get({
                let es = es.clone();
                move || {
                    let es = es.clone();
                    async move {
                        let st = *es.lock().unwrap();
                        let mut items = vec![
                            json!({
                                "sourceId": "2136000000000000001",
                                "authorHandle": "thsottiaux",
                                "sourceTimestamp": Utc::now().to_rfc3339(),
                                "sourceUrl": "https://x.com/thsottiaux/status/2136000000000000001",
                                "textFull": "OK fine. Reset landing tomorrow by 4pm PST. https://t.co/abc"
                            }),
                            json!({
                                "sourceId": "2136000000000000003",
                                "authorHandle": "thsottiaux",
                                "sourceTimestamp": Utc::now().to_rfc3339(),
                                "sourceUrl": "https://x.com/thsottiaux/status/2136000000000000003",
                                "textFull": "🤐"
                            }),
                        ];
                        if st >= 2 {
                            items.insert(
                                0,
                                json!({
                                    "sourceId": "2136000000000000002",
                                    "authorHandle": "thsottiaux",
                                    "sourceTimestamp": Utc::now().to_rfc3339(),
                                    "sourceUrl": "https://x.com/thsottiaux/status/2136000000000000002",
                                    "textFull": "Back to 100%. What will you do this weekend? https://t.co/xyz"
                                }),
                            );
                        }
                        Json(json!({ "items": items }))
                    }
                }
            }),
        );

    let base = spawn_mock_server(app).await;
    let tmp = TempDir::new().unwrap();

    let mut rb_opts = Map::new();
    rb_opts.insert(
        "include_event_kinds".into(),
        json!(["intent", "scheduled", "completed"]),
    );
    let src_rb = SourceConfig {
        name: "resetbeacon_codex".into(),
        label: "Reset Beacon (Codex 专源)".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rb_history"),
        options: rb_opts,
    };

    let mut ev_opts = Map::new();
    ev_opts.insert("default_product".into(), json!("codex"));
    ev_opts.insert("items_path".into(), json!("items"));
    ev_opts.insert("id_field".into(), json!("sourceId"));
    ev_opts.insert("title_field".into(), json!("textFull"));
    ev_opts.insert("summary_field".into(), json!("textFull"));
    ev_opts.insert("url_field".into(), json!("sourceUrl"));
    ev_opts.insert("time_field".into(), json!("sourceTimestamp"));
    ev_opts.insert("author_field".into(), json!("authorHandle"));
    ev_opts.insert("attribution".into(), json!("Reset Beacon"));
    ev_opts.insert("skip_keyword_filter".into(), json!(false));
    let src_ev = SourceConfig {
        name: "resetbeacon_x_evidence".into(),
        label: "Tibo 官方推文流 (Reset Beacon)".into(),
        source_type: "json_api".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rb_evidence"),
        options: ev_opts,
    };

    let cfg = make_config(&tmp, vec![src_rb, src_ev], format!("{base}/token"));
    let store = Store::open(&cfg.app.db_path).unwrap();
    store
        .add_subscriber(TargetType::C2c, "U_OWNER", "我")
        .unwrap();
    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(base.clone()),
    ));
    let svc = MonitorService::with_components(
        cfg,
        store.clone(),
        hc.clone(),
        qq,
        Arc::new(WeatherClient::new(hc.clone())),
        Arc::new(RemoteMemeClient::new(hc)),
        Arc::new(NoopChatBackend),
    );

    // Poll 1: Both sources see tweet 2136...001 -> resetbeacon_codex wins, evidence suppressed (dup_tweet).
    // Also QQ returns long UTF-8 502 error on 1st attempt -> MUST NOT panic, event stays queued for 30s retry!
    let s1 = svc.poll_once(true, false, false, None).await;
    assert_eq!(s1.new_events, 1, "only 1 unique event should be accepted");
    assert_eq!(
        s1.suppressed, 1,
        "evidence duplicate tweet should be suppressed"
    );
    assert_eq!(s1.queued, 1);
    assert_eq!(s1.failed_pushes, 1);
    assert_eq!(store.count_pending_pushes().unwrap(), 1);

    // Flush retry 45s later -> QQ returns 200 -> delivered cleanly without naked pic.twitter.com!
    let mut retry_summary = tinyrobots::models::PollSummary::default();
    svc.flush_push_queue(
        &mut retry_summary,
        false,
        Utc::now() + ChronoDuration::seconds(45),
    )
    .await;
    assert_eq!(retry_summary.sent, 1);
    assert_eq!(store.count_pending_pushes().unwrap(), 0);
    {
        let msgs = sent_messages.lock().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].contains("计划重置"), "got: {}", msgs[0]);
        assert!(
            !msgs[0].contains("pic.twitter.com"),
            "naked pic.twitter.com must be stripped in omit mode: {}",
            msgs[0]
        );
    }

    // Poll 2: Tibo tweets "Back to 100%." -> ONLY in evidence feed -> inferred as completed & pushed immediately!
    *evidence_stage.lock().unwrap() = 2;
    let s2 = svc.poll_once(true, false, false, None).await;
    assert_eq!(s2.new_events, 1);
    assert_eq!(s2.sent, 1);
    {
        let msgs = sent_messages.lock().unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(msgs[1].contains("已完成重置"), "got: {}", msgs[1]);
        assert!(msgs[1].contains("Back to 100%"), "got: {}", msgs[1]);
        assert!(msgs[1].contains("@thsottiaux"), "got: {}", msgs[1]);
        assert!(!msgs[1].contains("https://t.co/"), "got: {}", msgs[1]);
    }

    // Latest events list must contain 2 distinct tweets with no duplicates
    let latest = store
        .get_latest_events(Some(Product::Codex), 10, false)
        .unwrap();
    assert_eq!(latest.len(), 2);
}

#[tokio::test]
async fn test_qq_url_rejection_fallback_works_even_in_omit_mode_and_quiet_hours_hold() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let c = calls.clone();

    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token": "tok_url", "expires_in": 7200})) }),
        )
        .route(
            "/v2/users/{uid}/messages",
            post({
                let c = c.clone();
                move |Json(body): Json<Value>| {
                    let c = c.clone();
                    async move {
                        let content = body["content"].as_str().unwrap_or("").to_string();
                        let mut g = c.lock().unwrap();
                        g.push(content.clone());
                        if content.contains("status.openai.com") {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"code": 40054005, "message": "不允许包含URL"})),
                            )
                                .into_response();
                        }
                        Json(json!({"id": "qq_url_ok"})).into_response()
                    }
                }
            }),
        );
    let base = spawn_mock_server(app).await;
    let hc = Client::builder().no_proxy().build().unwrap();
    let qset = QQSettings {
        enabled: true,
        dry_run: false,
        app_id: "1001".into(),
        client_secret: "sec".into(),
        token_url: format!("{base}/token"),
        url_mode: "omit".into(),
        fallback_without_url: true,
        ..Default::default()
    };
    let qq = QQBotClient::with_client(qset, "Asia/Shanghai".into(), hc.clone(), Some(base.clone()));
    let tgt = PushTarget::new(TargetType::C2c, "U_URL", "subscriber");
    let ev = ResetEvent {
        fingerprint: "test:url1".into(),
        source_name: "test".into(),
        source_label: "Test".into(),
        tier: Tier::Official,
        product: Product::Codex,
        title: "Reset complete (see status.openai.com for details, GPT-6.3 ready)".into(),
        summary: String::new(),
        published_at: Utc::now(),
        url: String::new(),
        original_url: String::new(),
        canonical_url: String::new(),
        tweet_id: Some("2137000000000000001".into()),
        author: "@thsottiaux".into(),
        event_kind: "completed".into(),
        scope: "全量额度".into(),
        confidence: Confidence::High,
        attribution: "Reset Beacon".into(),
        published_is_fallback: false,
        match_reasons: vec![],
        extra: Map::new(),
    };

    // Even under url_mode="omit", QQ code=40054005 triggers domain-scrubbed retry while preserving "GPT-6.3"
    qq.send_event(&tgt, &ev, None).await.unwrap();
    let sent = calls.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert!(!sent[1].contains("status.openai.com"));
    assert!(
        sent[1].contains("GPT-6.3"),
        "version numbers must NOT be scrubbed: {}",
        sent[1]
    );

    // Verify strip_all_domains_for_qq & infer_event_kind directly
    assert_eq!(
        strip_all_domains_for_qq("Check status.openai.com and GPT-6.3 / v1.100.1"),
        "Check [链接已省略] and GPT-6.3 / v1.100.1"
    );
    assert_eq!(
        infer_event_kind("Back to 100%. What will you do?"),
        "completed"
    );
    assert_eq!(
        infer_event_kind("Reset landing tomorrow by 4pm PST."),
        "scheduled"
    );
    assert_eq!(infer_event_kind("Reset is rolling out now"), "rolling_out");

    // Verify format_event_message strips pic.twitter.com even before QQ fallback
    let mut ev2 = ev.clone();
    ev2.title = "Reset lands by 8pm PST. pic.twitter.com/tEHTZRENg4".into();
    let fmt = format_event_message(&ev2, "Asia/Shanghai", "omit");
    assert!(!fmt.contains("pic.twitter.com"));

    // Verify quiet_hours holds queued push and releases after quiet window ends
    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp, vec![], format!("{base}/token"));
    cfg.behavior.quiet_hours = "23:00-07:00".into();
    let store = Store::open(&cfg.app.db_path).unwrap();
    let svc = MonitorService::new(cfg).unwrap();
    let quiet_t = Utc.with_ymd_and_hms(2026, 12, 20, 17, 0, 0).unwrap(); // 01:00 Beijing
    let awake_t = Utc.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap(); // 07:30 Beijing
    store
        .save_event_and_enqueue(&ev, &[tgt], Some(quiet_t))
        .unwrap();
    let mut sum_q = tinyrobots::models::PollSummary::default();
    svc.flush_push_queue(&mut sum_q, true, quiet_t).await;
    assert_eq!(sum_q.dry_run_sent, 0);
    assert_eq!(store.count_pending_pushes().unwrap(), 1);

    let mut sum_a = tinyrobots::models::PollSummary::default();
    svc.flush_push_queue(&mut sum_a, true, awake_t).await;
    assert_eq!(sum_a.dry_run_sent, 1);
    assert_eq!(store.count_pending_pushes().unwrap(), 0);
}

#[tokio::test]
async fn test_bilingual_reset_translation_and_original_url_fallback() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tinyrobots::formatter::{
        defang_urls_for_qq, event_original_post_url, needs_zh_translation,
    };
    use tinyrobots::store::providers::ProviderInput;

    // 1. Language detection heuristic
    assert!(needs_zh_translation(
        "How about I reset every single day for a few days."
    ));
    assert!(needs_zh_translation(
        "Reset lands before 1pm PST today.（备注：已确认）"
    ));
    assert!(!needs_zh_translation("Antigravity 重置 Gemini 配额"));
    assert!(!needs_zh_translation("Antigravity Gemini 3 Pro 额度重置"));
    assert!(!needs_zh_translation("Codex 额度重置动态"));

    // 2. Defanging preserves versions while neutralizing domains
    assert_eq!(
        defang_urls_for_qq(
            "参考：https://x.com/thsottiaux/status/2136713824992731588 (GPT-6.3)"
        ),
        "参考：x[.]com/thsottiaux/status/2136713824992731588 (GPT-6.3)"
    );

    // 3. End-to-end flush_push_queue: 1 LLM translation shared across 2 targets + original URL
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let qq_sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let reject_raw_first = Arc::new(AtomicUsize::new(1));

    let lc = llm_calls.clone();
    let qs = qq_sent.clone();
    let rr = reject_raw_first.clone();
    let app = Router::new()
        .route(
            "/token",
            post(|| async { Json(json!({"access_token": "tok_bi", "expires_in": 7200})) }),
        )
        .route(
            "/v1/chat/completions",
            post(move || {
                let lc = lc.clone();
                async move {
                    lc.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "model": "gpt-test",
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "{\"title_zh\":\"不如我这几天每天都重置一次吧。\",\"summary_zh\":\"不如我这几天每天都重置一次吧。另外，圣诞快乐 Chubby。\"}"
                            }
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 30, "total_tokens": 80}
                    }))
                }
            }),
        )
        .route(
            "/v2/users/{oid}/messages",
            post(move |Json(body): Json<Value>| {
                let qs = qs.clone();
                let rr = rr.clone();
                async move {
                    let content = body
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    qs.lock().unwrap().push(content.clone());
                    // Reject the very first raw https:// URL call with 40054005 to prove defang fallback
                    if content.contains("https://") && rr.load(Ordering::SeqCst) > 0 {
                        rr.fetch_sub(1, Ordering::SeqCst);
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"code": 40054005, "message": "not allow url"})),
                        )
                    } else {
                        (StatusCode::OK, Json(json!({"id": "ok_bi"})))
                    }
                }
            }),
        );
    let base = spawn_mock_server(app).await;
    let tmp = TempDir::new().unwrap();
    let mut cfg = make_config(&tmp, vec![], format!("{base}/token"));
    cfg.qq.dry_run = false;
    cfg.qq.app_id = "1001".into();
    cfg.qq.client_secret = "sec".into();
    cfg.qq.url_mode = "raw".into();
    cfg.qq.fallback_without_url = true;

    let store = Store::open(&cfg.app.db_path).unwrap();
    store
        .create_provider(&ProviderInput {
            name: "MockLLM".into(),
            protocol: "openai".into(),
            base_url: format!("{base}/v1"),
            api_key: Some("sk-test".into()),
            clear_api_key: false,
            model: "gpt-test".into(),
            models: vec!["gpt-test".into()],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("medium".into()),
            model_thinking: None,
        })
        .unwrap();

    let hc = Client::builder().no_proxy().build().unwrap();
    let qq = Arc::new(QQBotClient::with_client(
        cfg.qq.clone(),
        cfg.app.timezone.clone(),
        hc.clone(),
        Some(base.clone()),
    ));
    let weather = Arc::new(tinyrobots::weather::WeatherClient::new(hc.clone()));
    let remote_memes = Arc::new(tinyrobots::meme_sources::RemoteMemeClient::new(hc.clone()));
    let llm = Arc::new(tinyrobots::llm::LLMClient::with_clients(
        "",
        hc.clone(),
        hc.clone(),
        None,
        None,
    ));
    let chat_svc = Arc::new(tinyrobots::llm::chat::ChatService::with_http_clients(
        store.clone(),
        llm,
        Some(remote_memes.clone()),
        hc.clone(),
        hc.clone(),
        cfg.app.timezone.clone(),
    ));
    let svc = MonitorService::with_components(
        cfg,
        store.clone(),
        hc,
        qq,
        weather,
        remote_memes,
        chat_svc,
    );

    let ev = ResetEvent {
        fingerprint: "resetbeacon_codex:bi1".into(),
        source_name: "resetbeacon_codex".into(),
        source_label: "Reset Beacon (Codex 专源)".into(),
        tier: Tier::Official,
        product: Product::Codex,
        title: "How about I reset every single day for a few days.".into(),
        summary: "How about I reset every single day for a few days. Also, merry Christmas Chubby. https://t.co/abc123".into(),
        published_at: Utc::now(),
        url: "https://resetbeacon.com/evidence/83c25ef0/".into(),
        original_url: "https://x.com/thsottiaux/status/2136713824992731588".into(),
        canonical_url: "https://x.com/thsottiaux/status/2136713824992731588".into(),
        tweet_id: Some("2136713824992731588".into()),
        author: "@thsottiaux".into(),
        event_kind: "intent".into(),
        scope: "全量额度".into(),
        confidence: Confidence::High,
        attribution: "Reset Beacon".into(),
        published_is_fallback: false,
        match_reasons: vec!["dedicated_tracker".into()],
        extra: Map::new(),
    };
    assert_eq!(
        event_original_post_url(&ev).as_deref(),
        Some("https://x.com/thsottiaux/status/2136713824992731588")
    );

    let t1 = PushTarget::new(TargetType::C2c, "U1", "subscriber");
    let t2 = PushTarget::new(TargetType::C2c, "U2", "subscriber");
    store
        .save_event_and_enqueue(&ev, &[t1, t2], Some(Utc::now()))
        .unwrap();

    let mut summary = tinyrobots::models::PollSummary::default();
    svc.flush_push_queue(&mut summary, false, Utc::now()).await;
    assert_eq!(summary.sent, 2);
    assert_eq!(
        llm_calls.load(Ordering::SeqCst),
        1,
        "must translate once per unique fingerprint across all targets"
    );

    let sent = qq_sent.lock().unwrap().clone();
    // Target 1: attempt 1 (raw URL -> rejected 40054005) + attempt 2 (defanged URL -> OK)
    // Target 2: attempt 1 (raw URL -> OK)
    assert_eq!(sent.len(), 3);
    assert!(sent[0].contains("标题：不如我这几天每天都重置一次吧。"));
    assert!(sent[0].contains("（原文：How about I reset every single day for a few days.）"));
    assert!(sent[0].contains("摘要：不如我这几天每天都重置一次吧。另外，圣诞快乐 Chubby。"));
    assert!(sent[0].contains("（原文：How about I reset every single day for a few days. Also, merry Christmas Chubby.）"));
    assert!(!sent[0].contains("t.co/abc123"));
    assert!(sent[0].contains("参考：https://x.com/thsottiaux/status/2136713824992731588"));
    assert!(!sent[0].contains("resetbeacon.com"));
    assert!(sent[1].contains("参考：x[.]com/thsottiaux/status/2136713824992731588"));
    assert!(sent[2].contains("参考：https://x.com/thsottiaux/status/2136713824992731588"));

    // Verify translation was persisted into SQLite seen_events.extra_json
    let stored = store.get_latest_events(None, 5, false).unwrap();
    let saved = stored
        .iter()
        .find(|e| e.fingerprint == "resetbeacon_codex:bi1")
        .expect("saved event");
    assert_eq!(
        saved.extra.get("title_zh").and_then(|v| v.as_str()),
        Some("不如我这几天每天都重置一次吧。")
    );
    assert_eq!(
        saved.extra.get("summary_zh").and_then(|v| v.as_str()),
        Some("不如我这几天每天都重置一次吧。另外，圣诞快乐 Chubby。")
    );
}
