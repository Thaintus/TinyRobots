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
                                "content": "{\"title_zh\":\"不如我这几天每天都重置一次吧。\",\"summary_zh\":\"不如我这几天每天都重置一次吧。另外，圣诞快乐 Chubby。\",\"reset_at_utc\":\"2026-12-28T00:00:00Z\",\"reset_qualifier\":\"at\"}"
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

    let ev_pub = Utc.with_ymd_and_hms(2026, 12, 27, 1, 21, 52).unwrap();
    let mut ev_extra = Map::new();
    // Simulate upstream Reset Beacon null target_at; LLM reset_at_utc must still be saved and cached
    ev_extra.insert("target_at".into(), Value::Null);
    let ev = ResetEvent {
        fingerprint: "resetbeacon_codex:bi1".into(),
        source_name: "resetbeacon_codex".into(),
        source_label: "Reset Beacon (Codex 专源)".into(),
        tier: Tier::Official,
        product: Product::Codex,
        title: "How about I reset every single day for a few days.".into(),
        summary: "How about I reset every single day for a few days. Also, merry Christmas Chubby. https://t.co/abc123".into(),
        published_at: ev_pub,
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
        extra: ev_extra,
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
    assert!(sent[0].starts_with("【Codex 额度重置 · 权威】\n"));
    assert!(sent[0].contains("• 状态：官方意向/预告（全量额度）\n• 发布时间：2026-12-27 09:21 (北京时间)\n• 重置时间：2026-12-28 08:00 (北京时间)\n\n"));
    // Smart dedup merges summary that subsumes title into a single clean 内容 block (no 4x repetition!)
    assert!(sent[0].contains("• 内容：不如我这几天每天都重置一次吧。另外，圣诞快乐 Chubby。\n  （How about I reset every single day for a few days. Also, merry Christmas Chubby.）"));
    assert!(!sent[0].contains("• 补充："), "subsumed summary must not emit redundant 补充: {}", sent[0]);
    assert!(!sent[0].contains("t.co/abc123"));
    assert!(sent[0].contains("• 原帖：https://x.com/thsottiaux/status/2136713824992731588"));
    assert!(!sent[0].contains("resetbeacon.com"));
    assert!(sent[1].contains("• 原帖：x[.]com/thsottiaux/status/2136713824992731588"));
    // Target 2 must ALSO receive cached LLM reset_at + reset_qualifier ("at", no " 前")
    assert!(sent[2].contains("• 重置时间：2026-12-28 08:00 (北京时间)"));
    assert!(!sent[2].contains("08:00 前"));
    assert!(sent[2].contains("• 原帖：https://x.com/thsottiaux/status/2136713824992731588"));

    // Verify translation + reset_at were persisted into SQLite seen_events.extra_json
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
    assert_eq!(
        saved.extra.get("reset_at").and_then(|v| v.as_str()),
        Some("2026-12-28T00:00:00Z")
    );
    assert_eq!(
        saved.extra.get("reset_qualifier").and_then(|v| v.as_str()),
        Some("at")
    );

    // 4. Timezone-aware reset time extraction & Beijing time conversion across real-world events
    use tinyrobots::formatter::{
        extract_reset_time_from_text, format_reset_time_display, resolve_event_reset_time,
        ResetTimeQualifier,
    };

    // Case A: Tweet published 2026-12-27 01:21:52 UTC (= 2026-12-26 17:21 PST -> Dec 26 in California!)
    // "Tomorrow ... Lands by 4pm PST." -> Dec 27 16:00 PST = 2026-12-28 00:00 UTC = 2026-12-28 08:00 前 (北京时间)
    let pub_a = Utc.with_ymd_and_hms(2026, 12, 27, 1, 21, 52).unwrap();
    let res_a = extract_reset_time_from_text(
        "Plus reset got a bit stuck, but done now. Tomorrow there is another one to celebrate the holidays. Lands by 4pm PST.",
        pub_a,
    )
    .expect("must extract PST tomorrow reset time");
    assert_eq!(res_a.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_a, "Asia/Shanghai"),
        "2026-12-28 08:00 前 (北京时间)"
    );

    // Case B: "Second reset landing tomorrow by 4pm PST." at 2026-12-25 22:49:48 UTC (= Dec 25 14:49 PST)
    let pub_b = Utc.with_ymd_and_hms(2026, 12, 25, 22, 49, 48).unwrap();
    let res_b = extract_reset_time_from_text("Second reset landing tomorrow by 4pm PST.", pub_b)
        .expect("case B");
    assert_eq!(
        format_reset_time_display(res_b, "Asia/Shanghai"),
        "2026-12-27 08:00 前 (北京时间)"
    );

    // Case C: "Reset lands before 1pm PST today." at 2026-12-25 19:39:35 UTC (= Dec 25 11:39 PST)
    let pub_c = Utc.with_ymd_and_hms(2026, 12, 25, 19, 39, 35).unwrap();
    let res_c = extract_reset_time_from_text("Reset lands before 1pm PST today.", pub_c)
        .expect("case C");
    assert_eq!(
        format_reset_time_display(res_c, "Asia/Shanghai"),
        "2026-12-26 05:00 前 (北京时间)"
    );

    // Case D: AIHOT Chinese "下一次 Codex 重置将在太平洋时间下午 4 点进行！" at 2026-12-26 11:41:08 UTC (= Dec 26 03:41 PST)
    let pub_d = Utc.with_ymd_and_hms(2026, 12, 26, 11, 41, 8).unwrap();
    let res_d =
        extract_reset_time_from_text("下一次 Codex 重置将在太平洋时间下午 4 点进行！", pub_d)
            .expect("case D");
    assert_eq!(res_d.qualifier, ResetTimeQualifier::At);
    assert_eq!(
        format_reset_time_display(res_d, "Asia/Shanghai"),
        "2026-12-27 08:00 (北京时间)"
    );

    // Case E: "Tweet went out at 11:11. Reset lands by 8pm PST." ignores 11:11 and resolves 8pm PST
    let pub_e = Utc.with_ymd_and_hms(2026, 12, 11, 21, 0, 18).unwrap();
    let res_e = extract_reset_time_from_text(
        "It's December 11. Tweet went out at 11:11. Reset lands by 8pm PST. Enjoy.（备注：Fulfilled by the reset on 2026-12-11.）",
        pub_e,
    )
    .expect("case E");
    assert_eq!(
        format_reset_time_display(res_e, "Asia/Shanghai"),
        "2026-12-12 12:00 前 (北京时间)"
    );

    // Case F: Summer DST PT ("by 4pm PT today" in July -> PDT = UTC-7 -> 07:00 Beijing Time)
    let pub_f = Utc.with_ymd_and_hms(2026, 7, 10, 18, 0, 0).unwrap();
    let res_f = extract_reset_time_from_text("Reset lands by 4pm PT today.", pub_f).expect("case F");
    assert_eq!(
        format_reset_time_display(res_f, "Asia/Shanghai"),
        "2026-07-11 07:00 前 (北京时间)"
    );

    // Case G: Relative duration ("Reset landing in 2 hours")
    let pub_g = Utc.with_ymd_and_hms(2026, 12, 27, 2, 0, 0).unwrap();
    let res_g = extract_reset_time_from_text("Reset landing in 2 hours!", pub_g).expect("case G");
    assert_eq!(
        format_reset_time_display(res_g, "Asia/Shanghai"),
        "2026-12-27 12:00 (北京时间)"
    );

    // Case H: Non-reset posts without explicit reset timestamp must return None (no false positives)
    assert!(extract_reset_time_from_text("How about I reset every single day for a few days.", pub_a).is_none());
    assert!(extract_reset_time_from_text("昨天重置之后有张重置卡今天早上 7 点过期", pub_a).is_none());
    assert!(extract_reset_time_from_text("跑了两次5小时限额，现在就剩16%周限额量了", pub_a).is_none());

    // Case I: Full formatted message clearly separates 发布时间 and 重置时间 in 3 clean visual blocks
    let mut ev_sched = ev.clone();
    ev_sched.extra.clear();
    ev_sched.published_at = pub_a;
    ev_sched.event_kind = "scheduled".into();
    ev_sched.title = "Tomorrow there is another one to celebrate the holidays.".into();
    ev_sched.summary = "Plus reset got a bit stuck, but done now. Tomorrow there is another one to celebrate the holidays. Lands by 4pm PST.".into();
    ev_sched.extra.insert("title_zh".into(), json!("明天还有一波，庆祝节日。"));
    assert!(resolve_event_reset_time(&ev_sched).is_some());
    let formatted_sched = format_event_message(&ev_sched, "Asia/Shanghai", "raw");
    assert!(formatted_sched.starts_with("【Codex 额度重置 · 权威】\n"));
    assert!(formatted_sched.contains("• 发布时间：2026-12-27 09:21 (北京时间)\n• 重置时间：2026-12-28 08:00 前 (北京时间)\n\n"));
    // When only title has Chinese translation (summary_zh absent), title_zh is preserved rather than dropped
    assert!(formatted_sched.contains("• 内容：明天还有一波，庆祝节日。\n  （Tomorrow there is another one to celebrate the holidays.）"));
    assert!(formatted_sched.contains("• 补充：Plus reset got a bit stuck"));
    assert!(formatted_sched.contains("• 原帖：https://x.com/thsottiaux/status/2136713824992731588"));

    // Distinct Chinese note in summary (AIHOT style) keeps both 内容 + 补充 cleanly
    let mut ev_sup = ev_sched.clone();
    ev_sup.event_kind = "in_progress".into();
    ev_sup.extra.clear();
    ev_sup.title = "今天太平洋时间下午4点，有人的手指按了下去。".into();
    ev_sup.summary = "重置（方式未说明）有进展，尚未确认启动".into();
    ev_sup.extra.insert("title_en".into(), json!("At 4pm PST today, something was pressed."));
    let formatted_sup = format_event_message(&ev_sup, "Asia/Shanghai", "raw");
    assert!(formatted_sup.starts_with("【Codex 额度重置 · 权威】\n"));
    assert!(formatted_sup.contains("• 内容：今天太平洋时间下午4点，有人的手指按了下去。\n  （At 4pm PST today, something was pressed.）"));
    assert!(formatted_sup.contains("• 补充：重置（方式未说明）有进展，尚未确认启动"));

    // Case J: Adversarial audit regressions (boundaries, midnight/evening, explicit dates, completed events, consumption phrasing)
    // 1. No ASCII TZ substring false positives inside English words
    assert!(extract_reset_time_from_text("Codex reset 5:00 done", pub_a).is_none());
    assert!(extract_reset_time_from_text("Tweet 11:11 posted", pub_a).is_none());
    assert!(extract_reset_time_from_text("GPT 明天早上 7 点聊聊", pub_a).is_none());
    assert!(extract_reset_time_from_text("Reset coming this afternoon PT", pub_a).is_none());
    assert!(extract_reset_time_from_text("Check https://t.co/abc4pmPST for updates", pub_a).is_none());

    // 2. Seconds in UTC clock + explicit date overriding distant "Today's reset..."
    let res_sec = extract_reset_time_from_text("Reset at 16:05:00 UTC today.", pub_c)
        .expect("UTC with seconds");
    assert_eq!(
        format_reset_time_display(res_sec, "Asia/Shanghai"),
        "2026-12-26 00:05 (北京时间)"
    );
    let res_exp = extract_reset_time_from_text(
        "Today's reset is complete! Next reset lands on Dec 30 at 4pm PST.",
        pub_a,
    )
    .expect("explicit Dec 30 overrides Today");
    assert_eq!(
        format_reset_time_display(res_exp, "Asia/Shanghai"),
        "2026-12-31 08:00 (北京时间)"
    );

    // 3. Midnight / tonight / Chinese 今晚 & 晚上 12 点
    let res_mid = extract_reset_time_from_text("Reset lands by midnight PST tonight.", pub_c)
        .expect("midnight PST tonight");
    assert_eq!(res_mid.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_mid, "Asia/Shanghai"),
        "2026-12-26 16:00 前 (北京时间)"
    );
    let res_zh_tonight = extract_reset_time_from_text("太平洋时间今晚 8 点重置", pub_c)
        .expect("zh 今晚 8 点");
    assert_eq!(
        format_reset_time_display(res_zh_tonight, "Asia/Shanghai"),
        "2026-12-26 12:00 (北京时间)"
    );
    let res_zh_mid = extract_reset_time_from_text("北京时间晚上 12 点刷新额度", pub_c)
        .expect("zh 晚上 12 点");
    assert_eq!(
        format_reset_time_display(res_zh_mid, "Asia/Shanghai"),
        "2026-12-27 00:00 (北京时间)"
    );

    // 4. "Confirmed by Tibo at 4pm PST" must be At (not Before)
    let res_by_author =
        extract_reset_time_from_text("Confirmed by Tibo at 4pm PST today.", pub_c)
            .expect("confirmed by author");
    assert_eq!(res_by_author.qualifier, ResetTimeQualifier::At);

    // 5. Fragment title vs full summary context ("Tomorrow" in summary wins over fragment title)
    let mut ev_frag = ev_sched.clone();
    ev_frag.title = "Lands by 4pm PST.".into();
    ev_frag.summary = "Plus reset stuck. Tomorrow there is another one. Lands by 4pm PST.".into();
    let res_frag = resolve_event_reset_time(&ev_frag).expect("fragment title falls back to summary");
    assert_eq!(
        format_reset_time_display(res_frag, "Asia/Shanghai"),
        "2026-12-28 08:00 前 (北京时间)"
    );

    // 6. Completed event: resolved_at wins over target_at; without resolved_at, no roll-forward
    let mut ev_done = ev_sched.clone();
    ev_done.event_kind = "completed".into();
    ev_done.extra.clear();
    ev_done
        .extra
        .insert("target_at".into(), json!("2026-12-28T00:00:00Z"));
    ev_done
        .extra
        .insert("resolved_at".into(), json!("2026-12-27T23:15:00Z"));
    let res_done = resolve_event_reset_time(&ev_done).expect("completed resolved_at");
    assert_eq!(res_done.qualifier, ResetTimeQualifier::Completed);
    assert_eq!(
        format_reset_time_display(res_done, "Asia/Shanghai"),
        "2026-12-28 07:15 (北京时间)"
    );

    let mut ev_done_no_ts = ev_sched.clone();
    ev_done_no_ts.event_kind = "completed".into();
    ev_done_no_ts.extra.clear();
    ev_done_no_ts.published_at = Utc.with_ymd_and_hms(2026, 12, 25, 22, 0, 0).unwrap(); // 14:00 PST
    ev_done_no_ts.title = "The 1pm PST reset just landed!".into();
    ev_done_no_ts.summary = "The 1pm PST reset just landed!".into();
    assert!(resolve_event_reset_time(&ev_done_no_ts).is_none());

    // 7. Consumption phrasing, spaced Chinese minutes, 4点100%, yesterday
    assert!(extract_reset_time_from_text("Hit the 5-hour limit in 30 minutes", pub_a).is_none());
    assert!(extract_reset_time_from_text("5小时内限额用完了", pub_a).is_none());
    assert!(extract_reset_time_from_text("Yesterday's 4pm PST reset got delayed", pub_a).is_none());
    let res_zh_min =
        extract_reset_time_from_text("太平洋时间下午 4 点 30 分前重置", pub_d).expect("zh min");
    assert_eq!(
        format_reset_time_display(res_zh_min, "Asia/Shanghai"),
        "2026-12-27 08:30 前 (北京时间)"
    );
    let res_zh_pct =
        extract_reset_time_from_text("太平洋时间下午 4点100% 恢复", pub_d).expect("zh pct");
    assert_eq!(
        format_reset_time_display(res_zh_pct, "Asia/Shanghai"),
        "2026-12-27 08:00 (北京时间)"
    );

    // Case K: Pass 2 audit regressions
    // 1. target_at + "by 4pm PST" preserves " 前" via infer_before_qualifier
    let mut ev_target_by = ev_sched.clone();
    ev_target_by.extra.clear();
    ev_target_by
        .extra
        .insert("target_at".into(), json!("2026-12-28T00:00:00Z"));
    ev_target_by.title = "Lands by 4pm PST.".into();
    ev_target_by.summary = "Lands by 4pm PST.".into();
    let res_target_by = resolve_event_reset_time(&ev_target_by).expect("target_at + by 4pm");
    assert_eq!(res_target_by.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_target_by, "Asia/Shanghai"),
        "2026-12-28 08:00 前 (北京时间)"
    );

    // 2. Chinese calendar date before TZ overrides today/pre_ctx
    let pub_k = Utc.with_ymd_and_hms(2026, 12, 26, 3, 0, 0).unwrap(); // 2026-12-26 11:00 BJT
    let res_zh_date_pre = extract_reset_time_from_text(
        "今日公告：12 月 29 日北京时间上午 10 点重置",
        pub_k,
    )
    .expect("zh date before TZ");
    assert_eq!(
        format_reset_time_display(res_zh_date_pre, "Asia/Shanghai"),
        "2026-12-29 10:00 (北京时间)"
    );
    let res_zh_pt_date = extract_reset_time_from_text(
        "Codex 将于 12 月 28 日太平洋时间下午 4 点重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("zh PT date before TZ");
    assert_eq!(
        format_reset_time_display(res_zh_pt_date, "Asia/Shanghai"),
        "2026-12-29 08:00 (北京时间)"
    );

    // 3. 今晚 before 预计/最晚 resolves PM / midnight accurately
    let res_tonight_pre = extract_reset_time_from_text("今晚预计北京时间 8 点重置", pub_k)
        .expect("今晚预计 8 点");
    assert_eq!(
        format_reset_time_display(res_tonight_pre, "Asia/Shanghai"),
        "2026-12-26 20:00 (北京时间)"
    );
    let res_tonight_mid = extract_reset_time_from_text(
        "今晚预计北京时间 12 点重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 7, 0, 0).unwrap(), // 15:00 BJT
    )
    .expect("今晚预计 12 点");
    assert_eq!(
        format_reset_time_display(res_tonight_mid, "Asia/Shanghai"),
        "2026-12-27 00:00 (北京时间)"
    );

    // 4. ZH_REL_RE digit boundary ("120分钟后" = +120m, "120小时后" = None) + multi-match clause scoping
    let res_120m = extract_reset_time_from_text("预计 120 分钟后重置", pub_g).expect("120 min");
    assert_eq!(
        format_reset_time_display(res_120m, "Asia/Shanghai"),
        "2026-12-27 12:00 (北京时间)"
    );
    assert!(extract_reset_time_from_text("预计 120 小时后重置", pub_g).is_none());
    let res_two_clause_en = extract_reset_time_from_text(
        "Hit my 5-hour limit in 30 minutes, glad a reset is landing in 2 hours",
        pub_g,
    )
    .expect("second clause EN rel");
    assert_eq!(
        format_reset_time_display(res_two_clause_en, "Asia/Shanghai"),
        "2026-12-27 12:00 (北京时间)"
    );
    let res_two_clause_zh = extract_reset_time_from_text(
        "30分钟内就用爆了，官方说预计2小时后重置",
        pub_g,
    )
    .expect("second clause ZH rel");
    assert_eq!(
        format_reset_time_display(res_two_clause_zh, "Asia/Shanghai"),
        "2026-12-27 12:00 (北京时间)"
    );

    // 5. ISO YYYY-MM-DD date in detect_explicit_date_near
    let res_iso = extract_reset_time_from_text(
        "Scheduled Codex quota reset: 2026-12-28 16:00 UTC",
        Utc.with_ymd_and_hms(2026, 12, 26, 10, 0, 0).unwrap(),
    )
    .expect("ISO date + UTC");
    assert_eq!(
        format_reset_time_display(res_iso, "Asia/Shanghai"),
        "2026-12-29 00:00 (北京时间)"
    );

    // 6. Non-adjacent "Today ... by midnight PST" bumps to end of today (tomorrow 00:00 PST)
    let res_today_mid = extract_reset_time_from_text(
        "Today we will push another reset by midnight PST.",
        Utc.with_ymd_and_hms(2026, 12, 25, 11, 0, 0).unwrap(), // 03:00 PST
    )
    .expect("non-adjacent today midnight");
    assert_eq!(res_today_mid.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_today_mid, "Asia/Shanghai"),
        "2026-12-26 16:00 前 (北京时间)"
    );

    // 7. Chinese bare minutes without "分" ("下午 4 点 30 前重置")
    let res_bare_min =
        extract_reset_time_from_text("太平洋时间下午 4 点 30 前重置", pub_d).expect("bare min");
    assert_eq!(res_bare_min.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_bare_min, "Asia/Shanghai"),
        "2026-12-27 08:30 前 (北京时间)"
    );

    // Case L: Pass 3 audit regressions
    // 1. ZH_REL_RE after Chinese punctuation without spaces + multi-line newline boundaries
    for text in [
        "30分钟内就用爆了，预计2小时后重置",
        "额度用完了，2小时后重置",
        "Hit my 5-hour limit in 30 minutes\nReset landing in 2 hours",
        "30分钟内就用爆了\n官方说预计2小时后重置",
    ] {
        let r = extract_reset_time_from_text(text, pub_g).expect(text);
        assert_eq!(
            format_reset_time_display(r, "Asia/Shanghai"),
            "2026-12-27 12:00 (北京时间)",
            "case: {text}"
        );
    }

    // 2. Bilingual no-space CJK before ASCII clock preserves day/date context
    let res_cn_en_day = extract_reset_time_from_text(
        "明天4pm PST重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("明天4pm PST");
    assert_eq!(
        format_reset_time_display(res_cn_en_day, "Asia/Shanghai"),
        "2026-12-28 08:00 (北京时间)"
    );
    let res_cn_en_date = extract_reset_time_from_text(
        "将于12月28日16:00 UTC重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 10, 0, 0).unwrap(),
    )
    .expect("12月28日16:00 UTC");
    assert_eq!(
        format_reset_time_display(res_cn_en_date, "Asia/Shanghai"),
        "2026-12-29 00:00 (北京时间)"
    );

    // 3. ZH_BARE_MIN_RE rejects spaced %, counters, dates, durations, decimals
    for text in [
        "太平洋时间下午 4 点 50 % 恢复",
        "太平洋时间下午 4 点 10 个账号全部重置",
        "太平洋时间下午 4 点 24小时额度重置",
        "太平洋时间下午 4 点 30.5% 恢复",
    ] {
        let r = extract_reset_time_from_text(text, pub_d).expect(text);
        assert_eq!(
            format_reset_time_display(r, "Asia/Shanghai"),
            "2026-12-27 08:00 (北京时间)",
            "must not parse bare counter as minutes: {text}"
        );
    }
    let res_date_after_zh = extract_reset_time_from_text(
        "北京时间下午 4 点 12月28日重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 3, 0, 0).unwrap(),
    )
    .expect("zh date after clock");
    assert_eq!(
        format_reset_time_display(res_date_after_zh, "Asia/Shanghai"),
        "2026-12-28 16:00 (北京时间)"
    );

    // 4. Pre-date beats post-date and post does not cross sentence boundaries
    let res_pre_wins_en = extract_reset_time_from_text(
        "Dec 28 at 4pm PST; next reset Dec 30 at 4pm PST",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("pre date beats post date EN");
    assert_eq!(
        format_reset_time_display(res_pre_wins_en, "Asia/Shanghai"),
        "2026-12-29 08:00 (北京时间)"
    );
    let res_pre_wins_zh = extract_reset_time_from_text(
        "12月28日太平洋时间下午4点重置，下次12月30日",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("pre date beats post date ZH");
    assert_eq!(
        format_reset_time_display(res_pre_wins_zh, "Asia/Shanghai"),
        "2026-12-29 08:00 (北京时间)"
    );
    let res_no_cross = extract_reset_time_from_text(
        "Today's reset lands at 4pm PST. Next wave on Dec 30.",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("today not overridden by next sentence Dec 30");
    assert_eq!(
        format_reset_time_display(res_no_cross, "Asia/Shanghai"),
        "2026-12-27 08:00 (北京时间)"
    );
    let res_dec_dot = extract_reset_time_from_text(
        "Next reset lands Dec. 30 at 4pm PST.",
        Utc.with_ymd_and_hms(2026, 12, 26, 18, 0, 0).unwrap(),
    )
    .expect("abbreviated Dec. 30 preserved");
    assert_eq!(
        format_reset_time_display(res_dec_dot, "Asia/Shanghai"),
        "2026-12-31 08:00 (北京时间)"
    );

    // 5. infer_before_qualifier ignores "by 2 hours" / "by 50%" deltas
    let mut ev_delta = ev_target_by.clone();
    ev_delta.title = "Reset delayed by 2 hours, new time 6pm PST.".into();
    ev_delta.summary = "Quota limits increased by 50%, scheduled reset at 6pm PST.".into();
    let res_delta = resolve_event_reset_time(&ev_delta).expect("delta target_at");
    assert_eq!(res_delta.qualifier, ResetTimeQualifier::At);

    // 6. 24-hour midnight ("0 点" / "00:00") with 今晚 / tonight / today bumps to end of day
    let res_zh_zero = extract_reset_time_from_text(
        "今晚预计北京时间 0 点重置",
        Utc.with_ymd_and_hms(2026, 12, 26, 7, 0, 0).unwrap(), // 15:00 BJT
    )
    .expect("今晚 0 点");
    assert_eq!(
        format_reset_time_display(res_zh_zero, "Asia/Shanghai"),
        "2026-12-27 00:00 (北京时间)"
    );
    let res_en_zero = extract_reset_time_from_text(
        "Reset lands by 00:00 UTC tonight.",
        Utc.with_ymd_and_hms(2026, 12, 25, 4, 0, 0).unwrap(),
    )
    .expect("00:00 UTC tonight");
    assert_eq!(res_en_zero.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_en_zero, "Asia/Shanghai"),
        "2026-12-26 08:00 前 (北京时间)"
    );

    // Case M: Pass 4 audit regressions
    // 1. Sentence split before digit-starting next sentence (". 2nd", ". 100%", ". 2026-12-30")
    let res_dot_digit1 = extract_reset_time_from_text(
        "Quota resets at 4pm PST. 2nd wave Dec 30.",
        Utc.with_ymd_and_hms(2026, 12, 28, 16, 0, 0).unwrap(), // 08:00 PST
    )
    .expect(". 2nd splits sentence");
    assert_eq!(
        format_reset_time_display(res_dot_digit1, "Asia/Shanghai"),
        "2026-12-29 08:00 (北京时间)"
    );
    let res_dot_digit2 = extract_reset_time_from_text(
        "Dec 28 done. 100% quota resets at 4pm PST.",
        Utc.with_ymd_and_hms(2026, 12, 29, 16, 0, 0).unwrap(), // 08:00 PST
    )
    .expect(". 100% drops old Dec 28");
    assert_eq!(
        format_reset_time_display(res_dot_digit2, "Asia/Shanghai"),
        "2026-12-30 08:00 (北京时间)"
    );
    let res_dot_digit3 = extract_reset_time_from_text(
        "Hit my 5-hour limit in 30 mins. 100% quota resets in 2 hours.",
        pub_g,
    )
    .expect(". 100% splits consumption clause");
    assert_eq!(
        format_reset_time_display(res_dot_digit3, "Asia/Shanghai"),
        "2026-12-27 12:00 (北京时间)"
    );

    // 2. 今天/今日 + 0 点 / 00:00 after midnight bumps to tomorrow 00:00
    let res_today_zero = extract_reset_time_from_text(
        "今天重置预计北京时间 0 点前完成",
        Utc.with_ymd_and_hms(2026, 12, 28, 6, 0, 0).unwrap(), // 14:00 BJT
    )
    .expect("今天 0 点");
    assert_eq!(res_today_zero.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_today_zero, "Asia/Shanghai"),
        "2026-12-29 00:00 前 (北京时间)"
    );
    let res_today_zero_am = extract_reset_time_from_text(
        "今日额度将于北京时间 00:00 前重置",
        Utc.with_ymd_and_hms(2026, 12, 27, 19, 0, 0).unwrap(), // Dec 28 03:00 BJT
    )
    .expect("今日 00:00 at 03:00 BJT");
    assert_eq!(
        format_reset_time_display(res_today_zero_am, "Asia/Shanghai"),
        "2026-12-29 00:00 前 (北京时间)"
    );

    // 3. ZH_BARE_MIN_RE + min1 reject attached ASCII tokens ("20x", "30min"), "30分钟"/"90分钟", and newlines
    for text in [
        "北京时间下午4点 20x 额度重置",
        "北京时间下午4点 30min 内生效",
        "重置时间：北京时间下午4点\n20x 套餐额度同步恢复",
        "重置时间：北京时间下午4点\n30分钟内生效",
        "北京时间下午4点 30分钟内生效",
        "重置时间：北京时间下午4点\n90分钟内生效",
        "北京时间下午4点 90分钟内生效",
    ] {
        let r = extract_reset_time_from_text(
            text,
            Utc.with_ymd_and_hms(2026, 12, 28, 2, 0, 0).unwrap(), // 10:00 BJT
        )
        .expect(text);
        assert_eq!(
            format_reset_time_display(r, "Asia/Shanghai"),
            "2026-12-28 16:00 (北京时间)",
            "must not parse attached ASCII/newline as minutes: {text}"
        );
    }

    // 4. Real AIHOT IT之家 headline using "最迟北京时间明日 8 时落地"
    let res_zuichi = extract_reset_time_from_text(
        "OpenAI 宣布第二次重置用户额度，最迟北京时间明日 8 时落地",
        Utc.with_ymd_and_hms(2026, 12, 25, 23, 24, 27).unwrap(), // Dec 26 07:24 BJT
    )
    .expect("最迟北京时间明日 8 时");
    assert_eq!(res_zuichi.qualifier, ResetTimeQualifier::Before);
    assert_eq!(
        format_reset_time_display(res_zuichi, "Asia/Shanghai"),
        "2026-12-27 08:00 前 (北京时间)"
    );
}

#[tokio::test]
async fn test_resetbeacon_retroactive_fulfilled_same_source_tweet_and_age_suppression() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let stage = Arc::new(AtomicUsize::new(1));
    let st = stage.clone();
    let app = Router::new().route(
        "/rb_retro",
        get(move || {
            let cur = st.load(Ordering::SeqCst);
            async move {
                let now = Utc::now();
                let items = if cur == 1 {
                    vec![json!({
                        "id": "2136547424890200433",
                        "phase": "official_intent",
                        "eventKind": "scheduled",
                        "status": "active",
                        "scope": "all",
                        "operativeSentence": "Reset lands before 1pm PST today.",
                        "announcedAt": (now - ChronoDuration::hours(2)).to_rfc3339(),
                        "sources": [{"url": "https://x.com/thsottiaux/status/2136547424890200433"}]
                    })]
                } else {
                    vec![
                        // 1. Same record retroactively marked fulfilledBy (fingerprint would otherwise mutate!)
                        json!({
                            "id": "2136547424890200433",
                            "phase": "official_intent",
                            "eventKind": "scheduled",
                            "status": "completed",
                            "fulfilledBy": "completion:2136595292728484104:2136547424890200433",
                            "scope": "all",
                            "operativeSentence": "Reset lands before 1pm PST today.",
                            "announcedAt": (now - ChronoDuration::hours(2)).to_rfc3339(),
                            "sources": [{"url": "https://x.com/thsottiaux/status/2136547424890200433"}]
                        }),
                        // 2. Same-source synthetic completion record reusing already-pushed tweet_id
                        json!({
                            "id": "completion:2136547424890200433:old",
                            "phase": "action_claimed",
                            "eventKind": "completed",
                            "status": "completed",
                            "scope": "all",
                            "operativeSentence": "Mostly propagated.",
                            "announcedAt": (now - ChronoDuration::hours(1)).to_rfc3339(),
                            "sources": [{"url": "https://x.com/thsottiaux/status/2136547424890200433"}]
                        }),
                        // 3. Brand-new tweet_id but 30h old -> suppressed by 24h max_event_age_hours
                        json!({
                            "id": "2136595292728484104",
                            "phase": "action_claimed",
                            "eventKind": "completed",
                            "status": "completed",
                            "scope": "all",
                            "operativeSentence": "Old 30h backfill.",
                            "announcedAt": (now - ChronoDuration::hours(30)).to_rfc3339(),
                            "sources": [{"url": "https://x.com/thsottiaux/status/2136595292728484104"}]
                        }),
                    ]
                };
                Json(json!({ "items": items }))
            }
        }),
    );

    let base = spawn_mock_server(app).await;
    let tmp = TempDir::new().unwrap();
    let mut rb_opts = Map::new();
    rb_opts.insert("notify_on_status_change".into(), json!(true));
    rb_opts.insert(
        "include_event_kinds".into(),
        json!(["scheduled", "completed"]),
    );
    let src = SourceConfig {
        name: "resetbeacon_codex".into(),
        label: "Reset Beacon".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rb_retro"),
        options: rb_opts,
    };
    let mut cfg = make_config(&tmp, vec![src], format!("{base}/token"));
    cfg.behavior.max_event_age_hours = 24.0;
    let store = Store::open(&cfg.app.db_path).unwrap();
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
        Arc::new(tinyrobots::weather::WeatherClient::new(hc.clone())),
        Arc::new(tinyrobots::meme_sources::RemoteMemeClient::new(hc)),
        Arc::new(NoopChatBackend),
    );

    // Stage 1: initial active scheduled tweet accepted once
    let s1 = svc.poll_once(true, false, true, None).await;
    assert_eq!(s1.new_events, 1);

    // Stage 2: fulfilledBy skipped, same-source synthetic completion dup_tweet suppressed, 30h backfill too_old suppressed
    stage.store(2, Ordering::SeqCst);
    let s2 = svc.poll_once(true, false, true, None).await;
    assert_eq!(s2.new_events, 0, "no retroactive/duplicate alerts allowed");
    assert_eq!(s2.suppressed, 2, "same-source dup_tweet + 30h too_old must both be suppressed");
}

#[tokio::test]
async fn test_http_530_retry_problem_json_and_html_error_summary() {
    use tinyrobots::fetchers::summarize_http_error_body;

    // 1. RFC 9457 Cloudflare Tunnel 530 JSON extracts clean title + detail instead of long URL prefix
    let cf_json = br#"{"type":"https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-1xxx-errors/error-1033/","title":"Error 1033: Cloudflare Tunnel error","status":530,"detail":"The host is unreachable."}"#;
    let sum_cf = summarize_http_error_body(cf_json);
    assert_eq!(
        sum_cf,
        "Error 1033: Cloudflare Tunnel error — The host is unreachable."
    );
    assert!(!sum_cf.contains("developers.cloudflare.com"));

    // 2. HTML CDN error page extracts decoded <title> cleanly
    let html_err = b"<!DOCTYPE html><html><head><TITLE>502 Bad Gateway &amp; Origin Down</TITLE></head><body>oops</body></html>";
    assert_eq!(
        summarize_http_error_body(html_err),
        "502 Bad Gateway & Origin Down"
    );

    // 3. Single transient HTTP 530 recovers transparently on the automatic 2nd attempt,
    //    while persistent HTTP 530 surfaces clean readable reason instead of raw JSON.
    let flaky_hits = Arc::new(Mutex::new(0usize));
    let fh_c = flaky_hits.clone();
    let app = Router::new()
        .route(
            "/flaky_530",
            get(move || {
                let fh = fh_c.clone();
                async move {
                    let mut n = fh.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        (
                            StatusCode::from_u16(530).unwrap(),
                            cf_json.as_slice(),
                        )
                            .into_response()
                    } else {
                        Json(json!({
                            "items": [{
                                "id": "2138000000000000530",
                                "phase": "action_claimed",
                                "eventKind": "completed",
                                "status": "completed",
                                "operativeSentence": "Codex reset done.",
                                "announcedAt": Utc::now().to_rfc3339()
                            }]
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route(
            "/hard_530",
            get(move || async move {
                (StatusCode::from_u16(530).unwrap(), cf_json.as_slice()).into_response()
            }),
        );
    let base = spawn_mock_server(app).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    let src_flaky = SourceConfig {
        name: "rb_530_flaky".into(),
        label: "RB 530".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/flaky_530"),
        options: Map::new(),
    };
    let ok_res = fetch_source(&hc, &src_flaky, None, false, 10.0).await;
    assert!(
        ok_res.error.is_none(),
        "transient HTTP 530 should recover on retry, got: {:?}",
        ok_res.error
    );
    assert_eq!(ok_res.events.len(), 1);
    assert_eq!(*flaky_hits.lock().unwrap(), 2);

    let mut src_hard = src_flaky;
    src_hard.url = format!("{base}/hard_530");
    let err_res = fetch_source(&hc, &src_hard, None, false, 10.0).await;
    let err_msg = err_res.error.expect("persistent 530 must report error");
    assert_eq!(
        err_msg,
        "HTTP 530: Error 1033: Cloudflare Tunnel error — The host is unreachable."
    );
}
