use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{TimeZone, Utc};
use ed25519_dalek::Signer;
use reqwest::Client;
use serde_json::{json, Map, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::chat_hook::NoopChatBackend;
use tinyrobots::config::{
    AppSettings, BehaviorSettings, Config, QQSettings, SourceConfig, WebSettings, WebhookSettings,
};
use tinyrobots::fetchers::fetch_source;
use tinyrobots::matcher::{extract_tweet_id, match_reset_announcement, normalize_url, strip_html};
use tinyrobots::media::{
    detect_image_mime, extract_gif_first_frame, is_ip_global, looks_like_image_attachment,
};
use tinyrobots::meme_sources::{MemeSourceEndpoints, RemoteMemeClient};
use tinyrobots::models::{Confidence, Product, PushTarget, TargetType, Tier};
use tinyrobots::qq::client::QQBotClient;
use tinyrobots::qq::commands::{
    decode_qq_faces, is_instant_command, split_qq_chunks, CommandHandler, ReplyMeta,
};
use tinyrobots::qq::crypto::{
    derive_signing_key, sign_webhook_validation, verify_webhook_signature,
};
use tinyrobots::qq::webhook_bot::create_standalone_webhook_app;
use tinyrobots::service::MonitorService;
use tinyrobots::store::Store;
use tinyrobots::weather::{
    default_weather_remark, normalize_notify_time, normalize_weather_mode, summarize_day,
    DayForecast, WeatherClient, WeatherEndpoints,
};

async fn spawn_mock_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn test_config(tmp: &TempDir, sources: Vec<SourceConfig>) -> Config {
    Config {
        app: AppSettings {
            db_path: tmp.path().join("test.db"),
            timezone: "Asia/Shanghai".to_string(),
            ..Default::default()
        },
        behavior: BehaviorSettings::default(),
        qq: QQSettings {
            mode: "websocket".to_string(),
            app_id: "1001".to_string(),
            client_secret: "test_secret_key_for_ed25519".to_string(),
            dry_run: true,
            subscribe_token: "tok123".to_string(),
            webhook: WebhookSettings::default(),
            ..Default::default()
        },
        web: WebSettings::default(),
        sources,
        config_path: tmp.path().join("config.yaml"),
    }
}

#[test]
fn test_matcher_rules_and_url_normalization() {
    // 1. Official & community positive matches
    let m1 = match_reset_announcement(
        "We are resetting Codex usage limits for everyone now",
        "",
        Tier::Official,
        None,
    );
    assert!(m1.matched && m1.product == Product::Codex && m1.confidence == Confidence::High);

    let m2 = match_reset_announcement(
        "反重力全员额度已经重置了！",
        "大家实测已回满",
        Tier::Community,
        None,
    );
    assert!(m2.matched && m2.product == Product::Antigravity && m2.confidence == Confidence::High);

    let m3 = match_reset_announcement(
        "Codex 和 Antigravity 今天都重置额度了",
        "",
        Tier::Community,
        None,
    );
    assert!(m3.matched && m3.product == Product::Both);

    // 2. Reject technical false positives, questions, promos, and rants (exact parity with Python test_matcher.py)
    let tech = match_reset_announcement(
        "Codex CLI bug: git reset --hard wipes untracked files",
        "",
        Tier::Community,
        None,
    );
    assert!(!tech.matched);
    assert!(
        !match_reset_announcement(
            "Antigravity 如何重置密码和重置配置？",
            "",
            Tier::Community,
            None
        )
        .matched
    );
    assert!(
        match_reset_announcement(
            "Codex 又重置了？实测额度已经回满了！",
            "Plus 账号刚刚看已到账",
            Tier::Community,
            None
        )
        .matched
    );
    assert!(
        !match_reset_announcement("昨天重置的 Codex 额度用光了", "", Tier::Community, None).matched
    );

    let promo = match_reset_announcement(
        "Codex 额度重置公益站中转站 1:1 充值注册送",
        "",
        Tier::Community,
        None,
    );
    assert!(!promo.matched);

    let q = match_reset_announcement("请问 Codex 额度什么时候重置？", "", Tier::Community, None);
    assert!(!q.matched);

    let rant =
        match_reset_announcement("Antigravity 额度用完了掉得太快", "", Tier::Community, None);
    assert!(!rant.matched);

    // 2b. Official Tibo shorthand phrases (Dec 19 & Dec 20 real tweets)
    let tibo_sched = match_reset_announcement(
        "OK fine. Reset landing tomorrow by 4pm PST. Merry GPT-6.3 Astra.",
        "",
        Tier::Official,
        Some(Product::Codex),
    );
    assert!(
        tibo_sched.matched
            && tibo_sched.product == Product::Codex
            && tibo_sched.confidence == Confidence::High
    );
    let tibo_done = match_reset_announcement(
        "Back to 100%. What will you do this weekend?",
        "",
        Tier::Official,
        Some(Product::Codex),
    );
    assert!(
        tibo_done.matched
            && tibo_done.product == Product::Codex
            && tibo_done.confidence == Confidence::High
    );
    // "Back to 100%" must NOT false-positive on Community feeds
    assert!(
        !match_reset_announcement(
            "My laptop battery is back to 100% after replacing it",
            "",
            Tier::Community,
            Some(Product::Codex),
        )
        .matched
    );
    // Casual non-reset Tibo tweets must NOT match
    for casual in [
        "🤐",
        "What do you mean 6.3 Astra is cooked.",
        "Interesting",
        "Try harder",
    ] {
        assert!(
            !match_reset_announcement(casual, "", Tier::Official, Some(Product::Codex)).matched,
            "unexpected match for casual tweet: {casual}"
        );
    }

    // 3. Tweet ID & URL canonicalization
    assert_eq!(
        extract_tweet_id(&["https://fxtwitter.com/thsottiaux/status/1987654321098765?s=20"]),
        Some("1987654321098765".to_string())
    );
    assert_eq!(
        normalize_url(
            "https://mobile.twitter.com/thsottiaux/status/123/?utm_source=x&a=1&s=20#frag"
        ),
        "https://x.com/thsottiaux/status/123?a=1"
    );
    assert_eq!(
        strip_html("<p>Hello &amp; <b>World</b></p>"),
        "Hello & World"
    );
}

#[test]
fn test_media_ssrf_and_gif_frame1() {
    assert!(!is_ip_global("127.0.0.1".parse().unwrap()));
    assert!(!is_ip_global("10.0.0.1".parse().unwrap()));
    assert!(!is_ip_global("100.64.0.1".parse().unwrap())); // CGNAT
    assert!(!is_ip_global("169.254.169.254".parse().unwrap())); // IMDS
    assert!(!is_ip_global("::ffff:127.0.0.1".parse().unwrap()));
    assert!(is_ip_global("8.8.8.8".parse().unwrap()));

    assert!(looks_like_image_attachment(
        "",
        "a.png",
        "https://example.com/x"
    ));
    assert!(looks_like_image_attachment(
        "",
        "",
        "https://multimedia.nt.qq.com.cn/download?x=1"
    ));
    assert!(!looks_like_image_attachment(
        "application/pdf",
        "a.pdf",
        "https://example.com/a.pdf"
    ));

    // Minimal valid 2-frame GIF89a -> extract_gif_first_frame returns valid 1-frame GIF ending with 0x3B
    let mut gif = Vec::new();
    gif.extend_from_slice(b"GIF89a");
    gif.extend_from_slice(&[1, 0, 1, 0, 0x00, 0, 0]); // LSD (no GCT)
    gif.push(0x2C); // frame 1 image descriptor
    gif.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0, 0]);
    gif.extend_from_slice(&[2, 2, 0x4C, 0x01, 0x00]); // LZW min + subblock + terminator
    gif.extend_from_slice(&[
        0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0x00, 0x3B,
    ]); // frame 2
    let frame1 = extract_gif_first_frame(&gif).unwrap();
    assert!(frame1.starts_with(b"GIF89a"));
    assert_eq!(*frame1.last().unwrap(), 0x3B);
    assert!(frame1.len() < gif.len());
    assert_eq!(detect_image_mime(&frame1, "", ""), Some("image/gif"));
}

#[tokio::test]
async fn test_all_6_fetchers_and_service_dedup_and_quiet_hours() {
    let app = Router::new()
        .route(
            "/ag",
            get(|headers: HeaderMap| async move {
                if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some("\"v1\"") {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let mut h = HeaderMap::new();
                h.insert("etag", "\"v1\"".parse().unwrap());
                (
                    h,
                    Json(json!({
                        "resets": [{
                            "id": "ag1",
                            "timestamp": Utc::now().to_rfc3339(),
                            "models": ["Gemini 3 Pro"],
                            "summary": {"zh-CN": "Antigravity 全员重置"},
                            "tweetId": "111222333444555",
                            "url": "https://x.com/_mohansolo/status/111222333444555",
                            "authorHandle": "@_mohansolo",
                            "judgeSummary": {"consensus": "unanimous"}
                        }]
                    })),
                )
                    .into_response()
            }),
        )
        .route(
            "/rb",
            get(|| async {
                Json(json!({
                    "items": [
                        {
                            "id": "rb1",
                            "phase": "action_claimed",
                            "eventKind": "completed",
                            "status": "resolved",
                            "scope": "all",
                            "operativeSentence": "Reset landed.",
                            "summary": "All users reset",
                            "announcedAt": Utc::now().to_rfc3339(),
                            "sources": [{"url": "https://x.com/thsottiaux/status/999888777666555"}]
                        },
                        {
                            "id": "rb_sched",
                            "phase": "official_intent",
                            "eventKind": "scheduled",
                            "status": "fulfilled",
                            "fulfilledBy": "rb1",
                            "operativeSentence": "Reset lands by 8pm PST.",
                            "announcedAt": Utc::now().to_rfc3339()
                        },
                        {
                            "id": "rb_policy",
                            "phase": "action_claimed",
                            "eventKind": "policy_change",
                            "status": "recorded",
                            "summary": "3X usage in paid plans",
                            "announcedAt": Utc::now().to_rfc3339()
                        },
                        {
                            "id": "rb_missed",
                            "phase": "official_intent",
                            "eventKind": "scheduled",
                            "status": "missed",
                            "summary": "Expired scheduled window",
                            "announcedAt": Utc::now().to_rfc3339()
                        }
                    ]
                }))
            }),
        )
        .route(
            "/aihot",
            get(|headers: HeaderMap| async move {
                // Mirror real aihot.news 2.0 contract: reject uncompressed requests with HTTP 406
                let ae = headers
                    .get("accept-encoding")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if !ae.to_ascii_lowercase().contains("gzip") {
                    return (
                        StatusCode::NOT_ACCEPTABLE,
                        Json(json!({"code": "compression_required"})),
                    );
                }
                let ua = headers
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(
                    ua.starts_with("aihot-api/2.0.0"),
                    "expected AIHOT 2.0 User-Agent, got: {ua}"
                );
                (
                    StatusCode::OK,
                    Json(json!({
                        "schemaVersion": 1,
                        "items": [{
                            "id": "ah1",
                            "title": "Codex 全员额度已经重置了",
                            "summary": "实测全员已回满",
                            "publishedAt": null,
                            "discoveredAt": Utc::now().to_rfc3339(),
                            "links": {
                                "aihot": "https://aihot.news/items/ah1",
                                "original": "https://x.com/thsottiaux/status/999888777666555"
                            },
                            "source": {"name": "X"}
                        }]
                    })),
                )
            })
            .layer(tower_http::compression::CompressionLayer::new()),
        )
        .route(
            "/api/v1/codex-resets/recent",
            get(|headers: HeaderMap, uri: axum::http::Uri| async move {
                assert!(
                    uri.query().is_none(),
                    "dedicated resets endpoint must not append /items query params: {uri}"
                );
                let ae = headers
                    .get("accept-encoding")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if !ae.to_ascii_lowercase().contains("gzip") {
                    return (
                        StatusCode::NOT_ACCEPTABLE,
                        Json(json!({"code": "compression_required"})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "schemaVersion": 1,
                        "timezone": "Asia/Shanghai",
                        "count": 2,
                        "events": [
                            {
                                "id": "reset-2136995950824673692-2-1",
                                "type": "direct_reset",
                                "status": "announced",
                                "title": "重置（方式未说明）有进展，尚未确认启动",
                                "scope": "",
                                "createdAt": "2026-12-27T09:21:52.000+08:00",
                                "updatedAt": "2026-12-28T08:04:56.000+08:00",
                                "confirmedAt": null,
                                "presentation": {
                                    "phase": "in_progress",
                                    "audienceZh": "所有人",
                                    "productsZh": "Codex"
                                },
                                "schedule": {
                                    "precision": "deadline",
                                    "from": "2026-12-28T08:00:00.000+08:00",
                                    "through": "2026-12-28T08:00:00.000+08:00",
                                    "label": "北京时间预计 12月28日 08:00 前"
                                },
                                "posts": [
                                    {
                                        "id": "2136995950824673692",
                                        "author": "thsottiaux",
                                        "publishedAt": "2026-12-27T09:21:52.000+08:00",
                                        "text": "明天还有一次，庆祝节日。",
                                        "originalText": "Tomorrow there is another one to celebrate the holidays.",
                                        "url": "https://x.com/thsottiaux/status/2136995950824673692"
                                    },
                                    {
                                        "id": "2137338978378641753",
                                        "author": "thsottiaux",
                                        "publishedAt": "2026-12-28T08:04:56.000+08:00",
                                        "text": "今天太平洋时间下午4点，有人的手指按了下去。",
                                        "originalText": "At 4pm PST today, something was pressed.",
                                        "fullText": "今天太平洋时间下午4点，有人的手指按了下去。全世界要花10-15分钟才会注意到。",
                                        "fullOriginalText": "At 4pm PST today, something was pressed. It takes 10-15 minutes for the world to notice.",
                                        "url": "https://x.com/thsottiaux/status/2137338978378641753"
                                    }
                                ],
                                "url": "https://aihot.news/codex-reset"
                            },
                            {
                                "id": "banked-old-2065225362544726371",
                                "type": "reset_credit",
                                "status": "confirmed",
                                "title": "重置卡已核实部分账户到账",
                                "scope": "",
                                "createdAt": "2026-06-12T08:11:11.000+08:00",
                                "updatedAt": "2026-12-27T16:54:10.138+08:00",
                                "confirmedAt": null,
                                "schedule": {
                                    "precision": "deadline",
                                    "through": "2026-06-13T08:00:00.000+08:00"
                                },
                                "posts": [{
                                    "id": "2065468501750649006",
                                    "author": "thsottiaux",
                                    "publishedAt": "2026-06-13T00:17:20.000+08:00",
                                    "text": "旧重置卡发放记录",
                                    "originalText": "旧重置卡发放记录（原文）",
                                    "url": "https://x.com/thsottiaux/status/2065468501750649006"
                                }],
                                "url": "https://aihot.news/codex-reset"
                            },
                            {
                                "id": "reset-coarse-date-1",
                                "type": "direct_reset",
                                "status": "announced",
                                "title": "额度重置预计明天生效",
                                "scope": "",
                                "createdAt": "2026-12-28T09:00:00.000+08:00",
                                "schedule": {
                                    "precision": "date",
                                    "from": "2026-12-28T15:00:00.000+08:00",
                                    "through": "2026-12-29T15:00:00.000+08:00"
                                },
                                "posts": [{
                                    "id": "2137399999999999999",
                                    "author": "thsottiaux",
                                    "publishedAt": "2026-12-28T09:00:00.000+08:00",
                                    "text": "",
                                    "originalText": "Another reset coming soon!",
                                    "url": "https://x.com/thsottiaux/status/2137399999999999999"
                                }],
                                "url": "https://aihot.news/codex-reset"
                            }
                        ]
                    })),
                )
            })
            .layer(tower_http::compression::CompressionLayer::new()),
        )
        .route(
            "/rss",
            get(|| async {
                format!(
                    r#"<?xml version="1.0"?>
<!DOCTYPE feed [<!ENTITY xxe "evil">]>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>atom-1</id>
    <title>Codex quota has been reset for everyone</title>
    <link rel="alternate" href="https://status.openai.com/incidents/1"/>
    <updated>{}</updated>
    <summary>&lt;b&gt;All paid users reset&lt;/b&gt;</summary>
  </entry>
</feed>"#,
                    Utc::now().to_rfc3339()
                )
            }),
        )
        .route(
            "/v2ex",
            get(|| async {
                Json(json!([{
                    "id": 99881,
                    "title": "反重力额度又重置了！",
                    "content": "大家快看已回满",
                    "created": Utc::now().timestamp(),
                    "member": {"username": "tester"},
                    "node": {"title": "分享发现"}
                }]))
            }),
        )
        .route(
            "/japi",
            get(|| async {
                Json(json!({
                    "data": {
                        "list": [{
                            "id": "j1",
                            "title": "Codex quota reset",
                            "summary": {"zh-CN": "全员额度重置"},
                            "timestamp": Utc::now().to_rfc3339(),
                            "url": "https://codexreset.in/1"
                        }]
                    }
                }))
            }),
        );

    let base = spawn_mock_server(app).await;
    let client = Client::builder().no_proxy().build().unwrap();

    // 1. Test ETag/304 on antigravity_resets
    let s_ag = SourceConfig {
        name: "antigravity_resets".into(),
        label: "AG".into(),
        source_type: "antigravity_resets".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/ag"),
        options: Map::new(),
    };
    let r1 = fetch_source(&client, &s_ag, None, true, 10.0).await;
    assert!(r1.error.is_none() && r1.events.len() == 1 && r1.etag.as_deref() == Some("\"v1\""));
    let st_with_etag = tinyrobots::models::SourceState {
        etag: r1.etag.clone(),
        ..tinyrobots::models::SourceState::empty("antigravity_resets")
    };
    let r2 = fetch_source(&client, &s_ag, Some(&st_with_etag), true, 10.0).await;
    assert!(r2.not_modified);

    // 2. Test ResetBeacon eventKind (NOT phase!) + include_event_kinds + missed/fulfilledBy filter
    let mut rb_opts = Map::new();
    rb_opts.insert(
        "include_event_kinds".into(),
        json!(["intent", "scheduled", "completed"]),
    );
    let s_rb = SourceConfig {
        name: "resetbeacon".into(),
        label: "RB".into(),
        source_type: "resetbeacon".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rb"),
        options: rb_opts.clone(),
    };
    let r_rb = fetch_source(&client, &s_rb, None, false, 10.0).await;
    // Retroactively fulfilled (`fulfilledBy`) and missed items are filtered by default
    assert_eq!(r_rb.events.len(), 1);
    assert_eq!(
        r_rb.events[0].fingerprint,
        "resetbeacon:rb1:completed:resolved"
    );
    assert_eq!(r_rb.events[0].title, "Reset landed.");

    // Opting into include_fulfilled keeps the stable fingerprint without :kind:status
    rb_opts.insert("include_fulfilled".into(), json!(true));
    let s_rb_inc = SourceConfig {
        options: rb_opts,
        ..s_rb.clone()
    };
    let r_rb_inc = fetch_source(&client, &s_rb_inc, None, false, 10.0).await;
    assert_eq!(r_rb_inc.events.len(), 2);
    assert_eq!(r_rb_inc.events[1].fingerprint, "resetbeacon:rb_sched");

    let s_ah = SourceConfig {
        name: "aihot_codex".into(),
        label: "AIHOT".into(),
        source_type: "aihot".into(),
        tier: Tier::Community,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/aihot"),
        options: Map::new(),
    };
    let r_ah = fetch_source(&client, &s_ah, None, false, 10.0).await;
    assert!(r_ah.error.is_none(), "aihot gzip error: {:?}", r_ah.error);
    assert_eq!(r_ah.events.len(), 1);
    assert!(r_ah.events[0].published_is_fallback);
    assert_eq!(r_ah.events[0].tweet_id.as_deref(), Some("999888777666555"));
    assert_eq!(r_ah.events[0].url, "https://aihot.news/items/ah1");

    // 2b. Test legacy virxact host rewrite + AIHOT 2.0 dedicated resets tracker (gzip + bilingual + schedule)
    assert_eq!(
        tinyrobots::fetchers::aihot::normalize_source_url(
            "https://aihot.virxact.com/api/v1/items?q=codex"
        )
        .as_ref(),
        "https://aihot.news/api/v1/items?q=codex"
    );
    assert_eq!(
        tinyrobots::fetchers::aihot::normalize_source_url("https://example.com/api/v1/items")
            .as_ref(),
        "https://example.com/api/v1/items"
    );

    let s_ah_resets = SourceConfig {
        name: "aihot_codex_resets".into(),
        label: "AIHOT Codex 重置监控".into(),
        source_type: "aihot".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 600,
        url: format!("{base}/api/v1/codex-resets/recent"),
        options: Map::new(),
    };
    let r_ah_resets = fetch_source(&client, &s_ah_resets, None, false, 10.0).await;
    assert!(
        r_ah_resets.error.is_none(),
        "aihot resets error: {:?}",
        r_ah_resets.error
    );
    assert_eq!(r_ah_resets.events.len(), 3);
    let ev0 = &r_ah_resets.events[0];
    // Picks newest post (2026-12-28 08:04) even when out of order
    assert_eq!(
        ev0.fingerprint,
        "aihot_codex_resets:reset-2136995950824673692-2-1:2137338978378641753"
    );
    assert_eq!(ev0.product, Product::Codex);
    assert_eq!(ev0.author, "@thsottiaux");
    assert_eq!(ev0.tweet_id.as_deref(), Some("2137338978378641753"));
    assert_eq!(ev0.event_kind, "in_progress");
    assert_eq!(ev0.scope, "所有人 · Codex");
    assert_eq!(
        ev0.extra.get("title_en").and_then(|v| v.as_str()),
        Some("At 4pm PST today, something was pressed.")
    );
    assert_eq!(
        ev0.extra.get("summary_en").and_then(|v| v.as_str()),
        Some("At 4pm PST today, something was pressed. It takes 10-15 minutes for the world to notice.")
    );
    assert_eq!(
        tinyrobots::formatter::resolve_event_reset_time(ev0)
            .map(|r| tinyrobots::formatter::format_reset_time_display(r, "Asia/Shanghai"))
            .as_deref(),
        Some("2026-12-28 08:00 前 (北京时间)")
    );
    // Confirmed event with confirmedAt:null must NOT leak stale pre-completion deadline,
    // and Chinese originalText must NOT populate title_en.
    let ev1 = &r_ah_resets.events[1];
    assert_eq!(ev1.event_kind, "credit_granted");
    assert_eq!(
        tinyrobots::formatter::format_local_time(ev1.published_at, "Asia/Shanghai"),
        "2026-06-13 00:17 (北京时间)"
    );
    assert!(ev1.extra.get("target_at").is_none());
    assert!(ev1.extra.get("title_en").is_none());
    assert!(tinyrobots::formatter::resolve_event_reset_time(ev1).is_none());
    // Coarse precision=="date" schedule must NOT fabricate HH:MM target_at, and English-only post falls back cleanly
    let ev2 = &r_ah_resets.events[2];
    assert_eq!(ev2.title, "Another reset coming soon!");
    assert!(ev2.extra.get("target_at").is_none());
    assert!(ev2.extra.get("title_en").is_none());
    assert!(tinyrobots::formatter::resolve_event_reset_time(ev2).is_none());

    let s_rss = SourceConfig {
        name: "openai_status".into(),
        label: "Status".into(),
        source_type: "rss".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/rss"),
        options: Map::new(),
    };
    let r_rss = fetch_source(&client, &s_rss, None, false, 10.0).await;
    assert_eq!(r_rss.events.len(), 1);
    assert_eq!(r_rss.events[0].summary, "All paid users reset");

    let s_v2 = SourceConfig {
        name: "v2ex".into(),
        label: "V2EX".into(),
        source_type: "v2ex".into(),
        tier: Tier::Community,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/v2ex"),
        options: Map::new(),
    };
    let r_v2 = fetch_source(&client, &s_v2, None, false, 10.0).await;
    assert_eq!(r_v2.events.len(), 1);

    let mut jopts = Map::new();
    jopts.insert("items_path".into(), json!("data.list"));
    jopts.insert("skip_keyword_filter".into(), json!(true));
    jopts.insert("default_product".into(), json!("codex"));
    let s_japi = SourceConfig {
        name: "japi".into(),
        label: "JAPI".into(),
        source_type: "json_api".into(),
        tier: Tier::Official,
        enabled: true,
        interval_seconds: 60,
        url: format!("{base}/japi"),
        options: jopts,
    };
    let r_japi = fetch_source(&client, &s_japi, None, false, 10.0).await;
    assert_eq!(r_japi.events.len(), 1);
    assert_eq!(r_japi.events[0].summary, "全员额度重置");

    // 3. MonitorService official-over-community cross-source dedup & quiet hours
    let tmp = TempDir::new().unwrap();
    let mut cfg = test_config(&tmp, vec![s_ah, s_rb]); // community listed before official on purpose
    cfg.behavior.seed_on_first_run = false;
    cfg.behavior.quiet_hours = "23:00-07:00".to_string();
    let svc = MonitorService::new(cfg).unwrap();
    assert!(svc.is_in_quiet_hours(Some(Utc.with_ymd_and_hms(2026, 12, 17, 16, 0, 0).unwrap()))); // 00:00 Beijing
    assert!(!svc.is_in_quiet_hours(Some(Utc.with_ymd_and_hms(2026, 12, 17, 4, 0, 0).unwrap()))); // 12:00 Beijing

    let summary = svc.poll_once(true, false, true, None).await;
    // Official resetbeacon (1 active/completed item; fulfilledBy skipped) runs first; community aihot sharing tweet_id 999888777666555 gets suppressed!
    assert_eq!(summary.new_events, 1);
    assert_eq!(summary.suppressed, 1);
}

#[tokio::test]
async fn test_qq_ed25519_webhook_client_and_commands() {
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, vec![]);
    let secret = cfg.qq.client_secret.clone();

    // 1. Ed25519 op=13 validation + webhook HTTP endpoints
    let svc = Arc::new(MonitorService::new(cfg).unwrap());
    let wh_app = create_standalone_webhook_app(svc.clone());
    let wh_base = spawn_mock_server(wh_app).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    let op13 = hc
        .post(format!("{wh_base}/qq/webhook"))
        .json(&json!({"op": 13, "d": {"plain_token": "pt_abc", "event_ts": "1730000000"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(op13.status(), StatusCode::OK);
    let op13_json: Value = op13.json().await.unwrap();
    assert_eq!(
        op13_json["signature"].as_str().unwrap(),
        sign_webhook_validation(&secret, "1730000000", "pt_abc").unwrap()
    );

    // Invalid signature -> 401
    let bad = hc
        .post(format!("{wh_base}/qq/webhook"))
        .header("X-Signature-Ed25519", "00".repeat(64))
        .header("X-Signature-Timestamp", "1730000000")
        .json(&json!({"op": 0, "t": "C2C_MESSAGE_CREATE", "d": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

    // Valid signature -> 200 {"op":12,"d":0}
    let body_bytes = br#"{"op":0,"t":"FRIEND_ADD","d":{"openid":"u1"}}"#;
    let ts_str = Utc::now().timestamp().to_string();
    let ts = ts_str.as_str();
    let mut to_sign = ts.as_bytes().to_vec();
    to_sign.extend_from_slice(body_bytes);
    let sig_hex = hex::encode(
        derive_signing_key(&secret)
            .unwrap()
            .sign(&to_sign)
            .to_bytes(),
    );
    assert!(verify_webhook_signature(&secret, &sig_hex, ts, body_bytes));

    let good = hc
        .post(format!("{wh_base}/qq/webhook"))
        .header("X-Signature-Ed25519", &sig_hex)
        .header("X-Signature-Timestamp", ts)
        .body(Bytes::from_static(body_bytes))
        .send()
        .await
        .unwrap();
    assert_eq!(good.status(), StatusCode::OK);
    let good_json: Value = good.json().await.unwrap();
    assert_eq!(good_json, json!({"op": 12, "d": 0}));

    // 2. QQBotClient: Token caching, 401 refresh retry, URL rejection fallback, media cache hit & stale retry
    let state_counter = Arc::new(Mutex::new((0usize, 0usize, 0usize))); // (token_calls, msg_calls, upload_calls)
    let sc = state_counter.clone();
    let qq_mock = Router::new()
        .route(
            "/app/getAppAccessToken",
            post({
                let sc = sc.clone();
                move || {
                    let sc = sc.clone();
                    async move {
                        let mut g = sc.lock().unwrap();
                        g.0 += 1;
                        Json(json!({"access_token": format!("tok_{}", g.0), "expires_in": 7200}))
                    }
                }
            }),
        )
        .route(
            "/v2/users/{uid}/files",
            post({
                let sc = sc.clone();
                move || {
                    let sc = sc.clone();
                    async move {
                        let mut g = sc.lock().unwrap();
                        g.2 += 1;
                        Json(json!({"file_info": format!("fi_{}", g.2), "ttl": 3600}))
                    }
                }
            }),
        )
        .route(
            "/v2/users/{uid}/messages",
            post({
                let sc = sc.clone();
                move |headers: HeaderMap, Json(body): Json<Value>| {
                    let sc = sc.clone();
                    async move {
                        let mut g = sc.lock().unwrap();
                        g.1 += 1;
                        if g.1 == 1 {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(json!({"message": "expired"})),
                            )
                                .into_response();
                        }
                        if body.get("msg_type").and_then(|v| v.as_i64()) == Some(7)
                            && body["media"]["file_info"].as_str() == Some("fi_1")
                            && g.1 == 4
                        {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({"code": 40001, "message": "expired file_info"})),
                            )
                                .into_response();
                        }
                        let _ = headers.get("authorization");
                        Json(json!({"id": format!("sent_{}", g.1)})).into_response()
                    }
                }
            }),
        );
    let qq_base = spawn_mock_server(qq_mock).await;
    let mut qset = QQSettings {
        app_id: "1001".into(),
        client_secret: "sec".into(),
        token_url: format!("{qq_base}/app/getAppAccessToken"),
        dry_run: false,
        ..Default::default()
    };
    qset.enabled = true;
    let qq_client =
        QQBotClient::with_client(qset, "Asia/Shanghai".into(), hc.clone(), Some(qq_base));
    let tgt = PushTarget::new(TargetType::C2c, "u1", "subscriber");
    // 1st call hits 401 -> refreshes token -> succeeds
    let res = qq_client
        .send_text(&tgt, "hi", Some("m1"), None, None)
        .await
        .unwrap();
    assert_eq!(res["id"], "sent_2");
    assert_eq!(state_counter.lock().unwrap().0, 2);

    // Media upload caches fi_1; second call reuses cache; third simulates stale cache rejection and re-uploads fi_2
    let loader_hits = Arc::new(Mutex::new(0usize));
    let lh = loader_hits.clone();
    let loader = move || {
        let lh = lh.clone();
        async move {
            *lh.lock().unwrap() += 1;
            Ok(b"\x89PNG\r\n\x1a\n123456".to_vec())
        }
    };
    qq_client
        .send_image_with_loader(
            &tgt,
            None,
            Some(loader.clone()),
            "sha_k1",
            "",
            Some("m2"),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(*loader_hits.lock().unwrap(), 1);
    // g.1 == 4 returns 400 expired file_info on cached fi_1 -> retries with fresh upload fi_2!
    qq_client
        .send_image_with_loader(
            &tgt,
            None,
            Some(loader),
            "sha_k1",
            "",
            Some("m3"),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(state_counter.lock().unwrap().2, 2);

    // 3. Command helpers & interactive commands
    let face_ext = BASE64.encode(r#"{"text":"/微笑"}"#);
    assert_eq!(
        decode_qq_faces(&format!(r#"早啊 <faceType=1,faceId="1",ext="{face_ext}">"#)),
        "早啊 [表情:微笑]"
    );
    assert!(is_instant_command("/help", false));
    assert!(!is_instant_command("", true));
    assert!(is_instant_command("/save 猫猫", true));
    assert_eq!(split_qq_chunks(&"啊".repeat(2000), 950, 3).len(), 3);

    let cmd = CommandHandler::new(svc.clone(), false, false);
    let mut meta = ReplyMeta::default();
    let r_sub = cmd.handle_command(&tgt, "/subscribe", &[], &mut meta).await;
    assert!(r_sub.contains("订阅成功"));
    let r_chk_bad = cmd
        .handle_command(&tgt, "/check wrong", &[], &mut meta)
        .await;
    assert!(r_chk_bad.contains("口令不正确"));
    let r_chk_ok = cmd
        .handle_command(&tgt, "/check tok123", &[], &mut meta)
        .await;
    assert!(r_chk_ok.contains("手动拉取完成"));
    let r_unk = cmd.handle_command(&tgt, "/typo_cmd", &[], &mut meta).await;
    assert!(r_unk.contains("未识别的指令"));
}

#[tokio::test]
async fn test_weather_and_remote_memes_ssrf_and_cooldown() {
    let weather_state = Arc::new(Mutex::new((0i32, 10i32, 0.0f64))); // (code, prob, mm)
    let ws = weather_state.clone();
    let bqb_403 = Arc::new(Mutex::new(false));
    let b403 = bqb_403.clone();
    let mc_429 = Arc::new(Mutex::new(false));
    let m429 = mc_429.clone();

    let mock = Router::new()
        .route(
            "/nominatim",
            get(|| async {
                Json(json!([{
                    "name": "莱山区",
                    "class": "boundary",
                    "addresstype": "district",
                    "lat": "37.513",
                    "lon": "121.448",
                    "address": {"province": "山东省", "city": "烟台市", "district": "莱山区", "country_code": "cn"}
                }]))
            }),
        )
        .route(
            "/forecast",
            get({
                let ws = ws.clone();
                move || {
                    let ws = ws.clone();
                    async move {
                        let (code, prob, mm) = *ws.lock().unwrap();
                        Json(json!({
                            "current": {"temperature_2m": 0.4, "apparent_temperature": 0.0, "relative_humidity_2m": 65, "weather_code": code, "wind_speed_10m": 12.0},
                            "daily": {
                                "time": ["2026-12-17", "2026-12-18"],
                                "weather_code": [code, 3],
                                "temperature_2m_max": [3.0, 2.0],
                                "temperature_2m_min": [-0.2, -2.0],
                                "precipitation_probability_max": [prob, 10],
                                "precipitation_sum": [mm, 0.0],
                                "wind_speed_10m_max": [18.0, 14.0]
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            "/memecub",
            get({
                let m429 = m429.clone();
                move |Query(_q): Query<std::collections::HashMap<String, String>>| {
                    let m429 = m429.clone();
                    async move {
                        if *m429.lock().unwrap() {
                            return StatusCode::TOO_MANY_REQUESTS.into_response();
                        }
                        Json(json!({"data": [{"url": "https://memecub.com/img/cat.png", "title": "[猫猫] 笑死", "kind": "meme", "size": 2048}]})).into_response()
                    }
                }
            }),
        )
        .route(
            "/bqb",
            get({
                let b403 = b403.clone();
                move || {
                    let b403 = b403.clone();
                    async move {
                        if *b403.lock().unwrap() {
                            return (StatusCode::FORBIDDEN, "API rate limit exceeded").into_response();
                        }
                        Json(json!([{"type": "dir", "name": "001_PandaHead_熊猫头BQB"}])).into_response()
                    }
                }
            }),
        );

    let base = spawn_mock_server(mock).await;
    let hc = Client::builder().no_proxy().build().unwrap();

    // 1. Weather geocoding, negative-zero, apparent 0.0°C, and daily fallback variety
    assert_eq!(normalize_weather_mode("仅雨雪"), Some("rain_snow"));
    assert_eq!(normalize_notify_time("8点半").as_deref(), Some("08:30"));
    assert_eq!(normalize_notify_time("25:00"), None);

    let wclient = Arc::new(WeatherClient::with_endpoints(
        hc.clone(),
        WeatherEndpoints {
            nominatim_url: format!("{base}/nominatim"),
            geocode_url: format!("{base}/geocode_404"),
            forecast_url: format!("{base}/forecast"),
        },
    ));
    let geo = wclient.geocode_location("烟台莱山区").await.unwrap();
    assert_eq!(geo.display_name, "烟台市·莱山区");
    let rep = wclient
        .fetch_weather(
            geo.latitude,
            geo.longitude,
            &geo.display_name,
            "Asia/Shanghai",
        )
        .await
        .unwrap();
    assert!((rep.apparent_temp - 0.0).abs() < 1e-6);
    assert!(!summarize_day(&rep.today).contains("-0"));

    // Daily fallback remarks vary across dates
    let mut distinct = std::collections::HashSet::new();
    for d in 10..17 {
        let mut r = rep.clone();
        r.today = DayForecast {
            date: format!("2026-12-{d}"),
            weather_code: 3,
            label: "阴".into(),
            emoji: "☁️".into(),
            temp_max: 2.0,
            temp_min: -4.0,
            precip_prob: 0,
            precip_mm: 0.0,
            wind_max: 12.0,
        };
        distinct.insert(default_weather_remark(&r, "push", ""));
    }
    assert!(distinct.len() >= 3);

    // 2. Weather command & scheduler skip -> rain push
    let tmp = TempDir::new().unwrap();
    let cfg = test_config(&tmp, vec![]);
    let store = Store::open(&cfg.app.db_path).unwrap();
    let qq = Arc::new(QQBotClient::new(cfg.qq.clone(), cfg.app.timezone.clone()));
    let memes = Arc::new(RemoteMemeClient::with_endpoints(
        hc.clone(),
        MemeSourceEndpoints {
            memecub_url: format!("{base}/memecub"),
            bqb_contents_url: format!("{base}/bqb"),
            skip_ssrf_for_test: false,
        },
    ));
    let svc = Arc::new(MonitorService::with_components(
        cfg,
        store,
        hc.clone(),
        qq,
        wclient,
        memes.clone(),
        Arc::new(NoopChatBackend),
    ));
    let cmd = CommandHandler::new(svc.clone(), false, false);
    let tgt = PushTarget::new(TargetType::C2c, "u1", "subscriber");
    let mut meta = ReplyMeta::default();
    let w_reply = cmd
        .handle_command(&tgt, "/weather+烟台莱山区 仅雨雪 07:30", &[], &mut meta)
        .await;
    assert!(w_reply.contains("烟台市·莱山区"));
    assert_eq!(
        svc.store
            .list_recent_weather_remarks("c2c:u1", 3)
            .unwrap()
            .len(),
        1
    );

    // Clear day in rain_snow mode -> skipped
    svc.store
        .mark_weather_checked("c2c:u1", "", None, "")
        .unwrap();
    let morning = Utc.with_ymd_and_hms(2026, 12, 17, 0, 0, 0).unwrap();
    let st1 = svc.check_weather_reminders(Some(morning), true, true).await;
    assert_eq!(st1.skipped, 1);
    assert_eq!(st1.sent, 0);

    // Flip to rainy -> pushed & logged
    *weather_state.lock().unwrap() = (63, 85, 10.2);
    svc.store
        .mark_weather_checked("c2c:u1", "", None, "")
        .unwrap();
    let st2 = svc.check_weather_reminders(Some(morning), true, true).await;
    assert_eq!(st2.sent, 1);

    // 3. MemeCub search + 429 cooldown + ChineseBQB stale fallback + unapproved domain 403
    let items = memes
        .search_memecub("猫猫", "k1", 10, 120, "", 5.0)
        .await
        .unwrap();
    assert_eq!(items.len(), 1);
    *mc_429.lock().unwrap() = true;
    let err429 = memes
        .search_memecub("狗子", "k1", 10, 120, "", 5.0)
        .await
        .unwrap_err();
    assert_eq!(err429.status_code, 429);
    assert!(memes.get_memecub_cooldown_seconds("k1") > 0);

    let cats = memes.list_bqb_categories(false).await.unwrap();
    assert_eq!(cats.len(), 1);
    *bqb_403.lock().unwrap() = true;
    // Refresh hits 403 rate limit -> gracefully returns stale cached categories!
    let stale_cats = memes.list_bqb_categories(true).await.unwrap();
    assert_eq!(stale_cats.len(), 1);

    // Unapproved domain blocked with 403
    let ssrf_err = memes
        .download_remote_image("https://evil.example.com/x.png", "x.png", 1024, 5.0)
        .await
        .unwrap_err();
    assert_eq!(ssrf_err.status_code, 403);
}
