use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::routing::post;
use axum::{Json, Router};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::llm::chat::{
    classify_query_intent, pick_emotion_fallback_meme_excluding, ChatService, QueryIntent,
};
use tinyrobots::llm::memory::{
    annotate_history_timestamps, classify_recall_intent, extract_persona_name,
    extract_recall_keywords_ex, format_time_gap_hint, is_near_duplicate_fact,
    should_curate_immediately, RecallIntent,
};
use tinyrobots::llm::LLMClient;
use tinyrobots::models::{ChatMessage, MemeItem};
use tinyrobots::store::{ProviderInput, Store};

async fn spawn_mock_llm(
    bodies: Arc<Mutex<Vec<Value>>>,
    responder: impl Fn(&Value, usize) -> Value + Send + Sync + 'static,
) -> String {
    let responder = Arc::new(responder);
    let counter = Arc::new(Mutex::new(0usize));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let bodies = bodies.clone();
            let responder = responder.clone();
            let counter = counter.clone();
            async move {
                let idx = {
                    let mut c = counter.lock().unwrap();
                    let cur = *c;
                    *c += 1;
                    cur
                };
                bodies.lock().unwrap().push(body.clone());
                Json(responder(&body, idx))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

#[test]
fn test_query_intent_and_recall_classification() {
    // Tech Q&A
    assert_eq!(
        classify_query_intent("Docker 容器退出码 137 是什么原因？怎么快速排查和解决？"),
        QueryIntent::TechQA
    );
    assert_eq!(
        classify_query_intent("Nginx 的 502 Bad Gateway 和 504 Gateway Timeout 到底有啥区别？"),
        QueryIntent::TechQA
    );
    assert_eq!(
        classify_query_intent("Rust 2.3.1 版本的 async trait 有哪些新增语法？"),
        QueryIntent::TechQA
    );
    assert_eq!(
        classify_query_intent("SQLite 多线程并发写老报 database is locked，有什么实用办法？"),
        QueryIntent::TechQA
    );
    assert_eq!(
        classify_query_intent("看看这段报错：\n```rust\nlet x = 1;\n```"),
        QueryIntent::TechQA
    );

    // Personal statement mentioning tech word stays Casual (not TechQA)
    assert_eq!(
        classify_query_intent("记住我下周三要去面试Rust后端岗位"),
        QueryIntent::Casual
    );

    // Emotional venting
    assert_eq!(
        classify_query_intent("今天被需求方改了五版方案，加班到现在头都要炸了，真的吐了"),
        QueryIntent::Emotional
    );

    // General FactualQA vs Casual
    assert_eq!(
        classify_query_intent("无糖乌龙茶和东方树叶在工艺上有什么区别？"),
        QueryIntent::FactualQA
    );
    assert_eq!(classify_query_intent("饿了"), QueryIntent::Casual);
    assert_eq!(
        classify_query_intent("你觉得上班摸鱼到底算不算缺德？"),
        QueryIntent::Casual
    );

    // Recall intents
    assert_eq!(
        classify_recall_intent("我上次跟你说我最喜欢的电影是哪部来着？", false),
        RecallIntent::Explicit
    );
    assert_eq!(
        classify_recall_intent(
            "海风小馆的招牌菜是啥？另外我那把Keychron键盘是什么轴的？",
            false
        ),
        RecallIntent::Explicit
    );
    assert_eq!(
        classify_recall_intent("海风小馆周末还营业吗？", false),
        RecallIntent::Implicit
    );
    assert_eq!(
        classify_recall_intent("影之刃零出新试玩了！", false),
        RecallIntent::Implicit
    );
    assert_eq!(classify_recall_intent("饿了", false), RecallIntent::None);
    assert_eq!(
        classify_recall_intent("Docker 容器退出码 137 是什么原因？", true),
        RecallIntent::None
    );

    // Keyword extraction across CJK/ASCII boundaries and 1-char explicit entities
    let kws1 = extract_recall_keywords_ex(
        "海风小馆的招牌菜是啥？另外我那把Keychron键盘是什么轴的？",
        6,
        true,
    );
    assert!(kws1.iter().any(|k| k == "Keychron"), "got {kws1:?}");
    assert!(kws1.iter().any(|k| k == "海风小馆"), "got {kws1:?}");
    assert!(kws1.iter().any(|k| k == "键盘"), "got {kws1:?}");

    let kws2 = extract_recall_keywords_ex("我之前说我猫叫啥来着？", 6, true);
    assert!(kws2.iter().any(|k| k == "猫"), "got {kws2:?}");

    let kws3 = extract_recall_keywords_ex("我上次跟你说我最喜欢的电影是哪部来着？", 6, true);
    assert!(kws3.iter().any(|k| k == "电影"), "got {kws3:?}");

    // Immediate curation triggers
    assert!(should_curate_immediately(
        "记住我乳糖不耐受绝对不能喝牛奶，爱喝冰美式"
    ));
    assert!(should_curate_immediately(
        "对了，我最近胃不好彻底戒咖啡了，以后只喝乌龙茶"
    ));
    assert!(!should_curate_immediately("饿了"));
    assert!(!should_curate_immediately("今天天气怎么样"));

    // Near-duplicate fact dedup
    assert!(is_near_duplicate_fact(
        "已戒咖啡（胃不好）",
        "因胃不好彻底戒掉咖啡"
    ));
    assert!(is_near_duplicate_fact("已戒咖啡（胃不好）", "胃不好"));
    assert!(!is_near_duplicate_fact("喜欢喝咖啡", "不喜欢喝咖啡"));
    assert!(!is_near_duplicate_fact(
        "已戒咖啡（胃不好）",
        "只喝无糖乌龙茶"
    ));
    assert!(!is_near_duplicate_fact(
        "养了只橘猫叫团子",
        "乳糖不耐受，绝对不喝牛奶"
    ));

    // Persona name extraction
    assert_eq!(
        extract_persona_name("你是用户的 QQ 熟人“坤坤”，平时一起摸鱼"),
        "坤坤"
    );
    assert_eq!(
        extract_persona_name("你是用户的朋友「小橘」，性格开朗"),
        "小橘"
    );
    assert_eq!(extract_persona_name("你是一个简洁友善的聊天伙伴"), "我");
}

#[test]
fn test_time_gap_and_history_timestamp_annotations() {
    let now = Utc.with_ymd_and_hms(2026, 12, 19, 4, 0, 0).unwrap();
    // < 30 min -> empty
    assert!(format_time_gap_hint(
        "Asia/Shanghai",
        Some("2026-12-19T03:45:00+00:00"),
        Some(now),
        true,
        true
    )
    .is_empty());

    // 2 days gap + follow-up + casual opener
    let gap2d = format_time_gap_hint(
        "Asia/Shanghai",
        Some("2026-12-17T04:00:00+00:00"),
        Some(now),
        true,
        true,
    );
    assert!(gap2d.contains("2 天"), "got {gap2d}");
    assert!(gap2d.contains("待跟进"), "got {gap2d}");

    // Multi-day history gets timestamp tags only on jumps
    let history = vec![
        ChatMessage {
            id: 1,
            session_key: "c2c:u".into(),
            role: "user".into(),
            content: "前天聊的代码".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: "2026-12-17T02:00:00+00:00".into(),
        },
        ChatMessage {
            id: 2,
            session_key: "c2c:u".into(),
            role: "assistant".into(),
            content: "好的收到".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: "2026-12-17T02:01:00+00:00".into(),
        },
        ChatMessage {
            id: 3,
            session_key: "c2c:u".into(),
            role: "user".into(),
            content: "今天早上好".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: "2026-12-19T01:00:00+00:00".into(),
        },
    ];
    let annotated = annotate_history_timestamps(&history, "Asia/Shanghai", 0, Some(now));
    assert!(
        annotated[0].content.starts_with("[2天前 12-17 10:00] "),
        "got {}",
        annotated[0].content
    );
    assert!(!annotated[1].content.starts_with('['));
    assert!(
        annotated[2].content.starts_with("[12-19 09:00] "),
        "got {}",
        annotated[2].content
    );

    let stale_only = vec![
        ChatMessage {
            id: 10,
            session_key: "c2c:u".into(),
            role: "user".into(),
            content: "今晚 Redis 报错好烦".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: "2026-12-16T15:00:00+00:00".into(),
        },
        ChatMessage {
            id: 11,
            session_key: "c2c:u".into(),
            role: "assistant".into(),
            content: "先睡吧".into(),
            provider_name: String::new(),
            model: String::new(),
            created_at: "2026-12-16T15:01:00+00:00".into(),
        },
    ];
    let stale_ann = annotate_history_timestamps(&stale_only, "Asia/Shanghai", 0, Some(now));
    assert!(
        stale_ann[0].content.starts_with("[3天前 12-16 23:00] "),
        "got {}",
        stale_ann[0].content
    );
}

#[test]
fn test_hybrid_fts5_recall_bm25_pairing_and_archived_facts() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("recall_eval.db")).unwrap();
    let sk = "c2c:eval";

    // Archived fact should still be recallable!
    let mem = store
        .add_user_memory(sk, "曾经在深圳南山工作过三年", "fact", "", false, 20)
        .unwrap()
        .unwrap();
    store
        .update_user_memory(mem.id, Some(sk), None, None, None, None, Some(true))
        .unwrap();

    // Seed old substantive messages + weather noise + filler messages
    store
        .append_chat_message(
            sk,
            "user",
            "我前阵子买了把 Keychron K8 机械键盘，红轴打字可舒服了",
            "",
            "",
            2000,
        )
        .unwrap();
    store
        .append_chat_message(sk, "assistant", "红轴确实省力，敲代码不累手", "", "", 2000)
        .unwrap();
    store
        .append_chat_message(
            sk,
            "user",
            "我表弟在威海开了家海鲜大排档叫海风小馆，招牌是蒜蓉生蚝",
            "",
            "",
            2000,
        )
        .unwrap();
    store
        .append_chat_message(
            sk,
            "assistant",
            "记着了，下次去威海找他蹭蒜蓉生蚝",
            "",
            "",
            2000,
        )
        .unwrap();
    store
        .append_chat_message(sk, "user", "我家里养了只橘猫叫团子", "", "", 2000)
        .unwrap();
    store
        .append_chat_message(sk, "assistant", "橘猫团子肯定胖乎乎的", "", "", 2000)
        .unwrap();
    // Weather noise containing a word shouldn't beat real hits
    store
        .append_chat_message(
            sk,
            "assistant",
            "☁️ 威海·海风小馆附近\n实况：阴 2°C\n今天：阴 0~4°C",
            "",
            "",
            2000,
        )
        .unwrap();
    for i in 0..22 {
        store
            .append_chat_message(sk, "user", &format!("日常闲聊水消息 {i}"), "", "", 2000)
            .unwrap();
    }

    let recent = store.get_chat_history(sk, 20).unwrap();
    let excl: HashSet<i64> = recent.iter().map(|m| m.id).collect();

    // 1. Mixed CJK + ASCII recall with neighbor pairing
    let kws = extract_recall_keywords_ex(
        "海风小馆的招牌菜是啥？另外我那把Keychron键盘是什么轴的？",
        6,
        true,
    );
    let rec = store.recall_history(sk, &kws, &excl, 3, 4).unwrap();
    let joined: String = rec
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("Keychron K8"), "missed Keychron: {joined}");
    assert!(joined.contains("蒜蓉生蚝"), "missed 海风小馆: {joined}");
    // Neighbor pairing should pull in assistant reply too
    assert!(
        rec.messages.iter().any(|m| m.role == "assistant"),
        "expected paired assistant turn: {:?}",
        rec.messages
    );

    // 2. Single-char CJK entity recall ("猫")
    let cat_kws = extract_recall_keywords_ex("我之前说我猫叫啥来着？", 6, true);
    let cat_rec = store.recall_history(sk, &cat_kws, &excl, 3, 4).unwrap();
    assert!(
        cat_rec.messages.iter().any(|m| m.content.contains("团子")),
        "expected single-char cat recall, got {:?}",
        cat_rec.messages
    );

    // 3. Archived fact recall
    let arch_rec = store
        .recall_history(sk, &["深圳南山".to_string()], &excl, 3, 4)
        .unwrap();
    assert!(
        arch_rec
            .episodes
            .iter()
            .any(|e| e.fact.contains("深圳南山")),
        "expected archived fact recall, got {:?}",
        arch_rec.episodes
    );

    // 4. Fallback meme exclusion prevents repeating the last meme ID
    let memes = vec![
        MemeItem {
            id: 1,
            filename: "a.gif".into(),
            storage_name: "a.gif".into(),
            mime_type: "image/gif".into(),
            size_bytes: 100,
            sha256: "aaa".into(),
            tags: "大笑, 哈哈".into(),
            enabled: true,
            source_session: String::new(),
            use_count: 0,
            created_at: String::new(),
        },
        MemeItem {
            id: 2,
            filename: "b.gif".into(),
            storage_name: "b.gif".into(),
            mime_type: "image/gif".into(),
            size_bytes: 100,
            sha256: "bbb".into(),
            tags: "大笑, 偷笑".into(),
            enabled: true,
            source_session: String::new(),
            use_count: 0,
            created_at: String::new(),
        },
    ];
    for _ in 0..8 {
        let picked =
            pick_emotion_fallback_meme_excluding("哈哈笑死我了", "好笑", &memes, Some(1)).unwrap();
        assert_eq!(picked.id, 2, "should avoid repeating excluded meme #1");
    }
}

#[tokio::test]
async fn test_end_to_end_qa_decoupling_memory_guards_and_auto_curation() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("e2e_eval.db")).unwrap();

    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let base_url = spawn_mock_llm(captured_bodies.clone(), |body, _idx| {
        let sys = body["messages"][0]["content"].as_str().unwrap_or("");
        if sys.contains("记忆策展器") {
            // Simulate LLM returning overlapping update + add_facts (like baseline MEM-3!)
            json!({
                "model": "mock-gpt",
                "choices": [{
                    "message": {
                        "content": "{\"add_facts\":[\"乳糖不耐受，不喝牛奶\",\"因胃不好彻底戒掉咖啡\",\"胃不好\",\"只喝无糖乌龙茶\"],\"update_facts\":[{\"id\":1,\"fact\":\"已戒咖啡（胃不好）\"}],\"delete_ids\":[],\"add_episodes\":[{\"fact\":\"因胃不好宣布彻底戒咖啡\",\"date\":\"2026-12-19\",\"follow_up\":false}],\"resolve_ids\":[],\"persona_note\":\"\",\"affinity_delta\":2}"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 50, "completion_tokens": 40, "total_tokens": 90}
            })
        } else {
            json!({
                "model": "mock-gpt",
                "choices": [{
                    "message": {
                        "content": "第一段短句\n\n第二段短句"
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 60, "completion_tokens": 20, "total_tokens": 80}
            })
        }
    })
    .await;

    store
        .create_provider(&ProviderInput {
            name: "MockOpenAI".into(),
            protocol: "openai".into(),
            base_url,
            api_key: Some("sk-test".into()),
            clear_api_key: false,
            model: "mock-gpt".into(),
            models: vec!["mock-gpt".into()],
            use_proxy: false,
            extra_headers: Default::default(),
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("medium".into()),
            model_thinking: None,
        })
        .unwrap();

    // Add a meme so meme catalog would be injected on casual turns
    store
        .add_meme(
            b"GIF89a\x01\x00\x01\x00\x00\x00\x00;",
            "image/gif",
            "laugh.gif",
            "大笑",
            true,
            "",
        )
        .unwrap();

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let llm = Arc::new(LLMClient::for_tests(http.clone(), http));
    let chat = ChatService::new(store.clone(), llm, None, "Asia/Shanghai");

    // 1. TechQA turn: temperature lowered, max_tokens raised, QA guidance injected, NO meme catalog!
    let _ = chat
        .reply(
            "c2c:qa",
            "Docker 容器退出码 137 是什么原因？怎么快速排查？",
            vec![],
        )
        .await
        .unwrap();
    {
        let bodies = captured_bodies.lock().unwrap();
        let req = bodies.last().unwrap();
        let sys = req["messages"][0]["content"].as_str().unwrap();
        let temp = req["temperature"].as_f64().unwrap();
        let max_tok = req["max_tokens"].as_i64().unwrap();
        assert!(temp <= 0.45, "TechQA should lower temperature, got {temp}");
        assert!(
            max_tok >= 1536,
            "TechQA should raise max_tokens headroom, got {max_tok}"
        );
        assert!(sys.contains("[严谨问答模式"), "missing QA guidance");
        assert!(
            !sys.contains("[可用表情包库]"),
            "TechQA should suppress meme catalog"
        );
    }

    // 2. Explicit recall miss -> injects RECALL_MISS_GUARD (anti-hallucination!)
    let _ = chat
        .reply(
            "c2c:nomem",
            "我上次跟你说我最喜欢的电影是哪部来着？",
            vec![],
        )
        .await
        .unwrap();
    {
        let bodies = captured_bodies.lock().unwrap();
        let req = bodies.last().unwrap();
        let sys = req["messages"][0]["content"].as_str().unwrap();
        assert!(
            sys.contains("[记忆核查未命中]"),
            "explicit miss must inject anti-hallucination guard"
        );
    }

    // 3. Implicit out-of-window topic recall WITHOUT "上次/记得"
    let sk_imp = "c2c:implicit";
    store
        .append_chat_message(
            sk_imp,
            "user",
            "我表弟在威海开了家海风小馆，招牌是蒜蓉生蚝",
            "",
            "",
            2000,
        )
        .unwrap();
    for i in 0..22 {
        store
            .append_chat_message(sk_imp, "user", &format!("随便聊聊 {i}"), "", "", 2000)
            .unwrap();
    }
    let _ = chat
        .reply(sk_imp, "海风小馆周末还营业吗？", vec![])
        .await
        .unwrap();
    {
        let bodies = captured_bodies.lock().unwrap();
        let req = bodies.last().unwrap();
        let sys = req["messages"][0]["content"].as_str().unwrap();
        assert!(
            sys.contains("蒜蓉生蚝"),
            "implicit recall should inject out-of-window 海风小馆 hit"
        );
        assert!(
            !sys.contains("[记忆核查未命中]"),
            "implicit recall must not set miss guard"
        );
    }

    // 4. Casual blank-line collapse into single-line or clean bubbles + immediate curation + near-dup dedup
    let sk_cur = "c2c:curate";
    store
        .add_user_memory(sk_cur, "喜欢喝冰美式", "fact", "", false, 20)
        .unwrap();
    let rep = chat
        .reply(
            sk_cur,
            "记住我乳糖不耐受不能喝牛奶，而且最近胃不好彻底戒咖啡了，以后只喝无糖乌龙茶。",
            vec![],
        )
        .await
        .unwrap();
    // Blank-line "\n\n" in casual reply should be collapsed cleanly
    assert!(
        !rep.text.contains("\n\n"),
        "unexpected blank line: {}",
        rep.text
    );

    // Give background immediate curation task a moment to complete
    tokio::time::sleep(Duration::from_millis(250)).await;
    let facts: Vec<String> = store
        .list_user_memories(sk_cur, Some("fact"), false, 20)
        .unwrap()
        .into_iter()
        .map(|m| m.fact)
        .collect();
    assert!(
        facts.iter().any(|f| f.contains("已戒咖啡")),
        "expected immediate curation update: {facts:?}"
    );
    assert!(
        facts.iter().any(|f| f.contains("无糖乌龙茶")),
        "expected new oolong fact: {facts:?}"
    );
    // Near-duplicates "因胃不好彻底戒掉咖啡", "胃不好", and duplicate L2 episode must be suppressed!
    let all_mems: Vec<String> = store
        .list_user_memories(sk_cur, None, false, 20)
        .unwrap()
        .into_iter()
        .map(|m| m.fact)
        .collect();
    assert!(
        !all_mems
            .iter()
            .any(|f| f == "胃不好" || f == "因胃不好彻底戒掉咖啡" || f == "因胃不好宣布彻底戒咖啡"),
        "near-duplicate facts/episodes should be suppressed: {all_mems:?}"
    );
}
