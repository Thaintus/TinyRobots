use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use chrono::{Duration, TimeZone, Utc};
use clap::Parser;
use rusqlite::Connection;
use serde_json::{json, Map};
use tempfile::TempDir;

use tinyrobots::assets::{get_asset, FrontendAssets};
use tinyrobots::cli::{Cli, Commands};
use tinyrobots::config::{load_config_with_env, ConfigError};
use tinyrobots::formatter::{format_event_message, format_latest_digest, format_local_time};
use tinyrobots::models::{
    affinity_tier, clamp_affinity, mask_api_key, normalize_meme_tags, Confidence, Product,
    PushTarget, ResetEvent, TargetType, Tier, DEFAULT_AFFINITY, DEFAULT_SYSTEM_PROMPT,
};
use tinyrobots::store::providers::{ProviderInput, UsageRecord};
use tinyrobots::store::Store;

fn sample_event(fp: &str, source: &str, tier: Tier, product: Product) -> ResetEvent {
    let mut extra = Map::new();
    extra.insert("target_at".to_string(), json!("2026-12-17T08:00:00+00:00"));
    ResetEvent {
        fingerprint: fp.to_string(),
        source_name: source.to_string(),
        source_label: format!("Label-{source}"),
        tier,
        product,
        title: "Codex 全员额度重置完成 https://x.com/thsottiaux/status/1234567890123456"
            .to_string(),
        summary: "所有 Plus/Pro 用户额度已重置。".to_string(),
        published_at: Utc.with_ymd_and_hms(2026, 12, 17, 2, 0, 0).unwrap(),
        url: "https://resetbeacon.com/e/1".to_string(),
        original_url: "https://x.com/thsottiaux/status/1234567890123456".to_string(),
        canonical_url: "https://x.com/thsottiaux/status/1234567890123456".to_string(),
        tweet_id: Some("1234567890123456".to_string()),
        author: "@thsottiaux".to_string(),
        event_kind: "completed".to_string(),
        scope: "全量额度".to_string(),
        confidence: Confidence::High,
        attribution: "Reset Beacon".to_string(),
        published_is_fallback: false,
        match_reasons: vec!["en_reset_everyone".to_string()],
        extra,
    }
}

#[test]
fn test_config_dotenv_interpolation_and_example_yaml() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.yaml");
    fs::write(
        tmp.path().join(".env"),
        r#"
# Comment line
export QQ_APP_ID="1906642135"
QQ_CLIENT_SECRET='super-secret'
QQ_C2C_OPENIDS=oid1, oid2
ADMIN_PASSWORD=my-admin-pw
EMPTY_VAR=
"#,
    )
    .unwrap();
    fs::write(
        &cfg_path,
        r#"
app:
  db_path: data/test.db
  tick_seconds: 2
  proxy: ""
behavior:
  quiet_hours: "23:30-07:00"
  min_confidence: high
qq:
  app_id: "${QQ_APP_ID}"
  client_secret: "${QQ_CLIENT_SECRET}"
  c2c_openids: "${QQ_C2C_OPENIDS}"
  max_messages_per_minute: 99
  webhook:
    path: "qq/hook"
web:
  port: 2087
  session_secret: "${EMPTY_VAR:-should_not_use_default}"
sources:
  - name: aihot_codex
    type: aihot
    url: https://aihot.virxact.com/api/v1/items
    interval_seconds: 20
    query: codex
"#,
    )
    .unwrap();

    let mut env_map = HashMap::new();
    env_map.insert(
        "HTTPS_PROXY".to_string(),
        "http://127.0.0.1:7890".to_string(),
    );
    // Pre-existing env must NOT be overwritten by .env
    env_map.insert("QQ_APP_ID".to_string(), "OVERRIDE_ID".to_string());

    let cfg = load_config_with_env(&cfg_path, &mut env_map).unwrap();
    assert_eq!(cfg.qq.app_id, "OVERRIDE_ID");
    assert_eq!(cfg.qq.client_secret, "super-secret");
    assert_eq!(cfg.qq.c2c_openids, vec!["oid1", "oid2"]);
    assert_eq!(cfg.qq.max_messages_per_minute, 20);
    assert_eq!(cfg.qq.webhook.path, "/qq/hook");
    assert_eq!(cfg.app.tick_seconds, 5);
    assert_eq!(cfg.app.proxy, "http://127.0.0.1:7890");
    assert_eq!(cfg.app.db_path, tmp.path().join("data/test.db"));
    assert_eq!(cfg.web.admin_password, "my-admin-pw");
    // Exact Python parity: explicitly empty env var overrides `:-default`
    assert_eq!(cfg.web.session_secret, "");
    assert_eq!(cfg.sources.len(), 1);
    // aihot minimum interval is clamped to 60s
    assert_eq!(cfg.sources[0].interval_seconds, 60);
    assert_eq!(
        cfg.sources[0].options.get("query").and_then(|v| v.as_str()),
        Some("codex")
    );
    assert!(cfg.behavior.quiet_window().unwrap().is_some());

    // Load real repo config.example.yaml (17 sources)
    let example_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config.example.yaml");
    let mut clean_env = HashMap::new();
    let ex_cfg = load_config_with_env(&example_path, &mut clean_env).unwrap();
    assert_eq!(ex_cfg.sources.len(), 17);
    assert_eq!(ex_cfg.app.timezone, "Asia/Shanghai");

    // Duplicate source name rejected
    let dup_path = tmp.path().join("dup.yaml");
    fs::write(
        &dup_path,
        "sources:\n  - name: s1\n    type: rss\n    url: https://a.test\n  - name: s1\n    type: rss\n    url: https://b.test\n",
    )
    .unwrap();
    assert!(matches!(
        load_config_with_env(&dup_path, &mut HashMap::new()),
        Err(ConfigError::Validation(_))
    ));
}

#[test]
fn test_formatter_and_model_helpers() {
    assert_eq!(mask_api_key(""), "");
    assert_eq!(mask_api_key("sk-1234567890abcdef"), "sk-123***cdef");
    assert_eq!(
        normalize_meme_tags("  #笑死，猫猫、 笑死; 摆烂\n无语 "),
        "笑死, 猫猫, 摆烂, 无语"
    );
    assert_eq!(clamp_affinity(-99), -50);
    assert_eq!(clamp_affinity(200), 100);
    assert_eq!(affinity_tier(DEFAULT_AFFINITY), ("guarded", "慢热有点拽"));
    assert_eq!(affinity_tier(-5), ("cold", "记仇冷脸"));
    assert_eq!(affinity_tier(85), ("close", "偏心护短"));

    let ev = sample_event("fp1", "resetbeacon_codex", Tier::Official, Product::Codex);
    let ts_str = format_local_time(ev.published_at, "Asia/Shanghai");
    assert_eq!(ts_str, "2026-12-17 10:00 (北京时间)");

    let omit_msg = format_event_message(&ev, "Asia/Shanghai", "omit");
    assert!(omit_msg.contains("【Codex 额度重置 · 权威】"));
    assert!(omit_msg.contains("• 状态："));
    assert!(omit_msg.contains("• 发布时间：2026-12-17 10:00 (北京时间)"));
    assert!(omit_msg.contains("• 参考：X 推文 ID 1234567890123456"));
    assert!(!omit_msg.contains("https://"));

    let raw_msg = format_event_message(&ev, "Asia/Shanghai", "raw");
    assert!(raw_msg.contains("• 参考：https://x.com/thsottiaux/status/1234567890123456"));
    assert!(!raw_msg.contains("resetbeacon.com"));

    let digest = format_latest_digest(&[ev], "Asia/Shanghai", "omit");
    assert!(digest.contains("最近 1 条重置记录："));
    assert!(digest.contains("• [Codex·权威·"));
    assert!(digest.contains("发布：2026-12-17 10:00 (北京时间)"));
    assert!(digest.contains("(推文 1234567890123456)"));
}

#[test]
fn test_store_all_15_tables_fts5_and_migrations() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("legacy.db");

    // 1. Seed a minimal legacy database missing all 33 additive migration columns
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE llm_providers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                protocol TEXT NOT NULL,
                base_url TEXT NOT NULL,
                api_key TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL,
                models_json TEXT NOT NULL DEFAULT '[]',
                extra_headers_json TEXT NOT NULL DEFAULT '{}',
                use_proxy INTEGER NOT NULL DEFAULT 0,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE chat_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL DEFAULT 1,
                system_prompt TEXT NOT NULL,
                temperature REAL NOT NULL DEFAULT 0.9,
                max_tokens INTEGER NOT NULL DEFAULT 1024,
                history_turns INTEGER NOT NULL DEFAULT 10,
                timeout_seconds REAL NOT NULL DEFAULT 45.0,
                inject_reset_context INTEGER NOT NULL DEFAULT 1,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE user_memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                fact TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(session_key, fact)
            );
            CREATE TABLE memory_cursor (
                session_key TEXT PRIMARY KEY,
                last_message_id INTEGER NOT NULL DEFAULT 0,
                last_curated_at TEXT NOT NULL DEFAULT '',
                active_days INTEGER NOT NULL DEFAULT 0,
                last_active_date TEXT NOT NULL DEFAULT '',
                total_user_turns INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE chat_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                provider_name TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL
            );
            INSERT INTO chat_messages (session_key, role, content, created_at)
            VALUES ('c2c:u1', 'user', '我特别喜欢吃烟台海鲜烧烤', '2026-12-10T08:00:00+00:00');
            ",
        )
        .unwrap();
    }

    // 2. Open via Rust Store -> must run all 33 ALTER TABLEs and rebuild FTS5 over pre-existing rows
    let store = Store::open(&db_path).unwrap();
    assert!(store.fts_enabled());
    assert_eq!(
        store.get_meta("chat_fts_trigram_v1").unwrap().as_deref(),
        Some("1")
    );

    // FTS5 trigram recall finds pre-existing Chinese message (3+ chars) AND 2-char INSTR fallback
    let r_fts = store
        .recall_history("c2c:u1", &["海鲜烧烤".to_string()], &HashSet::new(), 3, 4)
        .unwrap();
    assert_eq!(r_fts.messages.len(), 1);
    assert!(r_fts.messages[0].content.contains("烟台海鲜烧烤"));

    let r_short = store
        .recall_history("c2c:u1", &["烟台".to_string()], &HashSet::new(), 3, 4)
        .unwrap();
    assert_eq!(r_short.messages.len(), 1);

    // 3. Monitor: source_state, overrides, seen_events, subscribers, push_queue backoff & expiry
    let now = Utc.with_ymd_and_hms(2026, 12, 17, 3, 0, 0).unwrap();
    store
        .record_source_success(
            "s1",
            now,
            Some("etag-1"),
            Some("lm-1"),
            10,
            42,
            2,
            true,
            false,
        )
        .unwrap();
    store
        .record_source_success("s1", now, None, None, 0, 11, 0, false, true)
        .unwrap();
    let st = store.get_source_state("s1").unwrap();
    assert!(st.initialized);
    assert_eq!(st.etag.as_deref(), Some("etag-1"));
    assert_eq!(st.total_seen, 2);

    store.set_source_override("s1", false).unwrap();
    assert_eq!(
        store.get_source_overrides().unwrap().get("s1"),
        Some(&false)
    );

    let ev = sample_event("fp-a", "resetbeacon_codex", Tier::Official, Product::Codex);
    store.save_event(&ev, "queued", None, Some(now)).unwrap();
    assert!(store.has_fingerprint("fp-a").unwrap());
    assert!(store
        .find_duplicate_by_tweet_id("1234567890123456", Some("other_src"))
        .unwrap()
        .is_some());
    assert!(store
        .has_recent_alert(
            Product::Codex,
            Tier::Official,
            now - Duration::hours(6),
            true
        )
        .unwrap()
        .is_some());

    assert!(store.add_subscriber(TargetType::C2c, "u1", "老王").unwrap());
    assert!(!store.add_subscriber(TargetType::C2c, "u1", "").unwrap());
    let tgt = PushTarget::new(TargetType::C2c, "u1", "subscriber");
    assert!(store.enqueue_push("fp-a", &tgt, Some(now)).unwrap());
    assert_eq!(store.count_pending_pushes().unwrap(), 1);

    let due = store.fetch_due_pushes(Some(now), 10).unwrap();
    assert_eq!(due.len(), 1);
    let s_retry = store
        .mark_push_retry(due[0].queue_id, "timeout", 0, now, 2, 24.0, Some(now))
        .unwrap();
    assert_eq!(s_retry, "pending");
    let s_fail = store
        .mark_push_retry(
            due[0].queue_id,
            "timeout",
            1,
            now,
            2,
            24.0,
            Some(now + Duration::seconds(40)),
        )
        .unwrap();
    assert_eq!(s_fail, "failed");
    store.refresh_event_push_status("fp-a").unwrap();
    assert_eq!(
        store.count_events_by_status().unwrap().get("failed"),
        Some(&1)
    );

    // 4. Providers, thinking overrides, usage single-scan summary, chat_settings
    let mut mt = HashMap::new();
    mt.insert("glm-5.4".to_string(), "low".to_string());
    let prov = store
        .create_provider(&ProviderInput {
            name: "zhipu".to_string(),
            protocol: "openai".to_string(),
            base_url: "https://open.bigmodel.cn/api/coding/paas/v4/".to_string(),
            api_key: Some("sk-secret-key-9999".to_string()),
            clear_api_key: false,
            model: "glm-5.4".to_string(),
            models: vec!["glm-5.4".to_string(), "glm-4-flash".to_string()],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(true),
            thinking_effort: Some("medium".to_string()),
            model_thinking: Some(mt),
        })
        .unwrap();
    assert!(prov.is_active);
    assert_eq!(prov.effective_thinking(None), "low");
    assert_eq!(prov.effective_thinking(Some("glm-4-flash")), "medium");

    store
        .record_llm_usage(&UsageRecord {
            provider_id: Some(prov.id),
            provider_name: prov.name.clone(),
            model: "glm-5.4".to_string(),
            source: "chat".to_string(),
            thinking_effort: "low".to_string(),
            prompt_tokens: 100,
            completion_tokens: 50,
            reasoning_tokens: 5,
            total_tokens: 150,
            latency_ms: 820,
        })
        .unwrap();
    let usage = store
        .get_provider_usage_summary("Asia/Shanghai", Some(prov.id), None)
        .unwrap();
    assert_eq!(usage[&prov.id].total.total_tokens, 150);
    assert_eq!(usage[&prov.id].today.reasoning_tokens, 5);
    assert_eq!(
        store.get_today_total_tokens("Asia/Shanghai", None).unwrap(),
        150
    );

    let mut cs = store.get_chat_settings().unwrap();
    assert_eq!(cs.system_prompt, DEFAULT_SYSTEM_PROMPT);
    cs.debounce_seconds = 9.99; // should clamp to 8.0
    cs.daily_image_limit = 999; // should clamp to 200
    let saved_cs = store.save_chat_settings(&cs).unwrap();
    assert!((saved_cs.debounce_seconds - 8.0).abs() < 1e-6);
    assert_eq!(saved_cs.daily_image_limit, 200);

    // 5. Chat messages, memories, notes, /clear preserving familiarity & persona_note
    store
        .append_chat_message(
            "c2c:u1",
            "assistant",
            "嗯，烟台烧烤确实香",
            "zhipu",
            "glm-5.4",
            2000,
        )
        .unwrap();
    store
        .append_chat_message(
            "c2c:u1",
            "assistant",
            "☁️ 山东省·莱山区\n实况：晴 0°C\n\n别被太阳骗了，体感挺冷的。",
            "天气提醒",
            "weather",
            2000,
        )
        .unwrap();
    store.record_session_turn("c2c:u1", "2026-12-17").unwrap();
    store
        .update_session_notes(
            "c2c:u1",
            Some("正在聊烟台美食"),
            Some("技术老哥，爱吃海鲜"),
            Some(1),
            false,
            Some(42),
        )
        .unwrap();
    store
        .add_user_memory("c2c:u1", "爱吃海鲜烧烤", "fact", "", false, 20)
        .unwrap();
    store
        .add_user_memory(
            "c2c:u1",
            "本周上线新服务",
            "episode",
            "2026-12-17",
            true,
            20,
        )
        .unwrap();

    let remarks = store.list_recent_weather_remarks("c2c:u1", 3).unwrap();
    assert_eq!(remarks, vec!["别被太阳骗了，体感挺冷的。"]);

    let md = store
        .export_user_memories_markdown("c2c:u1", "老王", "Asia/Shanghai")
        .unwrap();
    assert!(md.contains("技术老哥，爱吃海鲜"));
    assert!(md.contains("爱吃海鲜烧烤"));
    assert!(md.contains("[2026-12-17] 本周上线新服务（待跟进）"));

    let cleared = store.clear_chat_history(Some("c2c:u1")).unwrap();
    assert_eq!(cleared, 3);
    let fam_after = store
        .get_session_familiarity("c2c:u1", "Asia/Shanghai", Some(0))
        .unwrap();
    assert_eq!(fam_after.persona_note, "技术老哥，爱吃海鲜");
    assert_eq!(fam_after.affinity, 42);
    assert_eq!(fam_after.rolling_summary, "");
    assert!(fam_after.total_user_turns >= 1);

    // 6. Memes: SHA-256 dedup, tag merge, disk persistence & cleanup
    let png = b"\x89PNG\r\n\x1a\nfake-png-bytes";
    let (m1, created1) = store
        .add_meme(png, "image/png", "cat.png", "猫猫, 笑死", true, "c2c:u1")
        .unwrap();
    assert!(created1);
    assert!(store.get_meme_path(&m1).unwrap().exists());
    let (m2, created2) = store
        .add_meme(png, "image/png", "cat2.png", "无语", true, "c2c:u1")
        .unwrap();
    assert!(!created2);
    assert_eq!(m1.id, m2.id);
    assert_eq!(m2.tags, "猫猫, 笑死, 无语");
    let found_memes = store
        .search_local_memes("猫猫", true, &HashSet::new(), 5)
        .unwrap();
    assert_eq!(found_memes.len(), 1);
    assert!(store.delete_meme(m1.id).unwrap());
    assert!(!store.get_meme_path(&m1).unwrap().exists());

    // 7. Weather subscriptions
    let wsub = store
        .upsert_weather_subscription(
            "c2c:u1",
            "c2c",
            "u1",
            "烟台莱山区",
            "山东省·莱山区",
            37.51,
            121.45,
            "daily",
            "07:00",
            true,
        )
        .unwrap();
    assert_eq!(wsub.mode, "daily");
    store
        .mark_weather_checked("c2c:u1", "2026-12-17", Some("2026-12-17"), "晴 -3~4°C")
        .unwrap();
    let wsub2 = store.get_weather_subscription("c2c:u1").unwrap().unwrap();
    assert_eq!(wsub2.last_notified_date, "2026-12-17");

    // 8. Daily state persistence & reroll
    let ds1 = store
        .get_or_create_daily_state("Asia/Shanghai", Some(now), false)
        .unwrap();
    let ds2 = store
        .get_or_create_daily_state("Asia/Shanghai", Some(now), false)
        .unwrap();
    assert_eq!(ds1.text, ds2.text);
    let ds_custom = store
        .set_daily_state("今天写 Rust 心情很好", "Asia/Shanghai", Some(now))
        .unwrap();
    assert!(ds_custom.custom);
    assert_eq!(ds_custom.text, "今天写 Rust 心情很好");

    store.close();
}

#[test]
fn test_cli_parsing_and_embedded_svelte_assets() {
    let cli = Cli::try_parse_from([
        "tinyrobots",
        "-c",
        "custom.yaml",
        "run",
        "--dry-run",
        "--mode",
        "webhook",
        "--no-web",
    ])
    .unwrap();
    assert_eq!(cli.config, PathBuf::from("custom.yaml"));
    assert!(matches!(
        cli.command,
        Commands::Run {
            dry_run: true,
            no_web: true,
            ..
        }
    ));

    let cli_latest = Cli::try_parse_from([
        "tinyrobots",
        "latest",
        "--product",
        "codex",
        "--limit",
        "5",
        "--urls",
    ])
    .unwrap();
    assert!(matches!(
        cli_latest.command,
        Commands::Latest {
            limit: 5,
            urls: true,
            ..
        }
    ));

    // Verify Svelte 5 production bundle is embedded into the Rust binary
    let (html_bytes, mime) = get_asset("/").expect("index.html must be embedded");
    assert!(mime.contains("text/html"));
    let html = String::from_utf8(html_bytes.into_owned()).unwrap();
    assert!(html.contains("坤坤 · QQ 机器人控制台"));
    assert!(FrontendAssets::iter().any(|p| p.ends_with(".js")));
    assert!(FrontendAssets::iter().any(|p| p.ends_with(".css")));
}
