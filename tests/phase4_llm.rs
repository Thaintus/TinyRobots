use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use reqwest::Client;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

use tinyrobots::llm::chat::{
    extract_draw_directive, extract_meme_directive, pick_emotion_fallback_meme,
    split_human_bubbles, ChatService,
};
use tinyrobots::llm::image::RecentImageCache;
use tinyrobots::llm::memory::{
    circadian_hint, clean_note_text, extract_recall_keywords, should_inject_reset_context,
    should_recall_history, trim_old_history_message,
};
use tinyrobots::llm::protocols::{
    anthropic_endpoint, extract_openai_responses_text, extract_openai_text, gemini_root,
    openai_endpoint,
};
use tinyrobots::llm::quirks::{
    adapt_openai_quirks, default_openai_quirks, gemini_thinking_config,
    pick_openai_reasoning_effort,
};
use tinyrobots::llm::{
    provider_presets, validate_base_url, validate_protocol, ChatTurnMessage, LLMClient,
};
use tinyrobots::media::{parse_data_url_image, ImageInput, MAX_IMAGE_BYTES};
use tinyrobots::meme_sources::{MemeSourceEndpoints, RemoteMemeClient};
use tinyrobots::models::{LLMProvider, MemeItem};
use tinyrobots::store::{ProviderInput, Store};
use tinyrobots::weather::{DayForecast, WeatherReport};

// Minimal valid 1x1 PNG bytes
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

async fn spawn_mock_server(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn test_llm_client() -> Arc<LLMClient> {
    let direct = Client::builder().no_proxy().build().unwrap();
    let no_redir = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Arc::new(LLMClient::for_tests(direct, no_redir))
}

fn make_provider(protocol: &str, base_url: &str, model: &str, api_key: &str) -> LLMProvider {
    LLMProvider {
        id: 1,
        name: "TestProv".to_string(),
        protocol: protocol.to_string(),
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        model: model.to_string(),
        models: vec![model.to_string()],
        extra_headers: HashMap::new(),
        use_proxy: false,
        is_active: true,
        created_at: String::new(),
        updated_at: String::new(),
        thinking_enabled: false,
        thinking_effort: "medium".to_string(),
        model_thinking: HashMap::new(),
        last_quota: None,
        fallback_enabled: true,
        priority: 100,
    }
}

#[test]
fn test_protocols_endpoints_presets_and_text_helpers() {
    assert_eq!(provider_presets().len(), 12);
    assert_eq!(validate_protocol("responses").unwrap(), "openai_responses");
    assert_eq!(
        validate_protocol("openai-responses").unwrap(),
        "openai_responses"
    );
    assert!(validate_protocol("unknown_proto").is_err());
    assert!(validate_base_url("ftp://bad").is_err());

    assert_eq!(
        openai_endpoint("https://api.openai.com", "/chat/completions").unwrap(),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        openai_endpoint("https://api.openai.com/v1/chat/completions", "/responses").unwrap(),
        "https://api.openai.com/v1/responses"
    );
    assert_eq!(
        openai_endpoint("https://open.bigmodel.cn/api/paas/v4", "/chat/completions").unwrap(),
        "https://open.bigmodel.cn/api/paas/v4/chat/completions"
    );
    assert_eq!(
        anthropic_endpoint("https://api.anthropic.com", "/messages").unwrap(),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        anthropic_endpoint("https://relay.example.com/v1/messages", "/models").unwrap(),
        "https://relay.example.com/v1/models"
    );
    assert_eq!(
        gemini_root("https://generativelanguage.googleapis.com/v1beta/models").unwrap(),
        "https://generativelanguage.googleapis.com"
    );

    // Gemini thinking configs
    assert_eq!(
        gemini_thinking_config("gemini-2.5-flash", "off"),
        Some(json!({"thinkingBudget": 0}))
    );
    assert_eq!(
        gemini_thinking_config("gemini-3-flash-preview", "high"),
        Some(json!({"thinkingLevel": "high"}))
    );

    // OpenAI finish_reason=length & Responses incomplete errors
    let len_err = extract_openai_text(&json!({
        "choices": [{"message": {"content": ""}, "finish_reason": "length"}]
    }))
    .unwrap_err();
    assert!(len_err.to_string().contains("finish_reason=length"));

    let inc_err = extract_openai_responses_text(&json!({
        "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"},
        "output": []
    }))
    .unwrap_err();
    assert!(inc_err.to_string().contains("max_output_tokens"));

    // Split bubbles & directives
    assert_eq!(
        split_human_bubbles("第一句 || 第二句 || 第三句", true, 2),
        vec!["第一句", "第二句\n第三句"]
    );
    assert_eq!(
        split_human_bubbles("```rust\nlet x = a || b;\n```", true, 2),
        vec!["```rust\nlet x = a || b;\n```"]
    );
    let valid: HashSet<i64> = [18, 27].into_iter().collect();
    let (clean, mid, sq) =
        extract_meme_directive("哈哈笑死 [MEME:99] [MEME:18]", Some(&valid), true);
    assert_eq!(clean, "哈哈笑死");
    assert_eq!(mid, Some(18));
    assert!(sq.is_empty());

    let (clean2, mid2, sq2) =
        extract_meme_directive("真无语 [MEME_SEARCH: 摆烂猫! ]", Some(&valid), true);
    assert_eq!(clean2, "真无语");
    assert_eq!(mid2, None);
    assert_eq!(sq2, "摆烂猫");

    let (dclean, dprompt, dedit) =
        extract_draw_directive("马上改 [DRAW_EDIT: 把背景换成海边日落]", true);
    assert_eq!(dclean, "马上改");
    assert_eq!(dprompt, "把背景换成海边日落");
    assert!(dedit);

    // Recall keywords + CJK 6-char 3-gram fallback + trim + note clean + data URL
    assert!(should_recall_history("上次我跟你说过那家牛肉面叫啥来着？"));
    let kws = extract_recall_keywords("上次我跟你说过重庆老灶火锅店怎么样", 4);
    assert!(kws.iter().any(|k| k.contains("重庆老灶火锅店")));
    assert!(kws.iter().any(|k| k == "重庆老"));
    assert!(kws.iter().any(|k| k == "火锅店"));

    assert!(should_inject_reset_context("Codex 今天重置了吗", &[]));
    assert!(!should_inject_reset_context("午饭吃啥好呢", &[]));
    assert_eq!(clean_note_text(Some("```text\n无变化\n```"), 100), "");
    assert_eq!(
        clean_note_text(Some("  嘴硬心软的技术搭子 "), 100),
        "嘴硬心软的技术搭子"
    );

    let long_s = "汉".repeat(1200);
    let trimmed = trim_old_history_message(&long_s, 900);
    assert!(trimmed.contains("较早长消息已省略 380 字"));

    assert!(!circadian_hint("Asia/Shanghai", None).is_empty());

    let data_url = format!("data:image/png;base64,{}", BASE64.encode(TINY_PNG));
    let parsed_img = parse_data_url_image(&data_url, "tiny.png", MAX_IMAGE_BYTES).unwrap();
    assert_eq!(parsed_img.mime_type, "image/png");
    assert_eq!(parsed_img.size_bytes, TINY_PNG.len());

    // Emotion fallback skips tech replies and matches casual replies
    let catalog = vec![MemeItem {
        id: 7,
        filename: "laugh.gif".into(),
        storage_name: "abc.gif".into(),
        mime_type: "image/gif".into(),
        size_bytes: 100,
        sha256: "abc".into(),
        tags: "大笑, 偷笑".into(),
        enabled: true,
        source_session: String::new(),
        use_count: 0,
        created_at: String::new(),
    }];
    assert!(pick_emotion_fallback_meme("笑死我了这啥操作", "哈哈", &catalog).is_some());
    assert!(pick_emotion_fallback_meme("报错 traceback 笑死", "看代码", &catalog).is_none());

    // glm-5.4 always-thinking unit adaptation
    let mut q = default_openai_quirks("glm-5.4");
    assert_eq!(
        pick_openai_reasoning_effort("off", "glm-5.4", &q).as_deref(),
        Some("none")
    );
    assert!(adapt_openai_quirks(
        "HTTP 400: 该模型始终思考，不支持关闭思考，请使用 low/medium/high",
        &mut q,
        Some("none")
    ));
    assert!(q.always_thinking);
    assert_eq!(
        pick_openai_reasoning_effort("off", "glm-5.4", &q).as_deref(),
        Some("low")
    );
}

#[tokio::test]
async fn test_all_four_protocols_and_thinking_adaptations() {
    let openai_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let resp_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ant_calls = Arc::new(AtomicUsize::new(0));
    let gem_calls = Arc::new(AtomicUsize::new(0));

    let ob = openai_bodies.clone();
    let rb = resp_bodies.clone();
    let ac = ant_calls.clone();
    let gc = gem_calls.clone();

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let ob = ob.clone();
                async move {
                    ob.lock().unwrap().push(body.clone());
                    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
                    if model == "glm-5.4" {
                        // Simulate Zhipu glm-5.4 rejecting reasoning_effort="none" with Chinese cue
                        if body.get("reasoning_effort").and_then(|v| v.as_str()) == Some("none") {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": {"message": "glm-5.4 模型始终思考，不支持关闭思考，请使用 low 或 medium"}
                                })),
                            )
                                .into_response();
                        }
                        if body.get("temperature").is_some() {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": {"message": "temperature is only supported with default value"}
                                })),
                            )
                                .into_response();
                        }
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "model": "glm-5.4",
                                "choices": [{"message": {"content": "北风挺硬，围巾系紧点。"}, "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 20, "completion_tokens": 12, "total_tokens": 32}
                            })),
                        )
                            .into_response();
                    }
                    // Simulate legacy model rejecting max_tokens -> switch to max_completion_tokens
                    if body.get("max_tokens").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "error": {"message": "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead."}
                            })),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "model": model,
                            "choices": [{"message": {"content": "OpenAI OK"}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                        })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let rb = rb.clone();
                async move {
                    rb.lock().unwrap().push(body.clone());
                    if body.get("temperature").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "Unsupported parameter: temperature"}})),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "model": "gpt-5.4",
                            "output": [{
                                "type": "message",
                                "content": [{"type": "output_text", "text": "Responses API OK"}]
                            }],
                            "usage": {
                                "input_tokens": 30,
                                "output_tokens": 15,
                                "output_tokens_details": {"reasoning_tokens": 4},
                                "total_tokens": 45
                            }
                        })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let ac = ac.clone();
                async move {
                    let n = ac.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
                        Some("2023-06-01")
                    );
                    if body.get("thinking").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "thinking is not supported on this model"}})),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "model": "claude-haiku-test",
                            "content": [{"type": "text", "text": format!("Anthropic OK #{n}")}],
                            "usage": {"input_tokens": 12, "output_tokens": 6}
                        })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let gc = gc.clone();
                async move {
                    gc.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                        Some("gem-key")
                    );
                    if body
                        .get("generationConfig")
                        .and_then(|g| g.get("thinkingConfig"))
                        .is_some()
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "thinkingConfig is not supported"}})),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "modelVersion": "gemini-2.5-flash",
                            "candidates": [{
                                "content": {
                                    "parts": [
                                        {"thought": true, "text": "hidden chain of thought"},
                                        {"text": "Gemini Visible Reply"}
                                    ]
                                },
                                "finishReason": "STOP"
                            }],
                            "usageMetadata": {
                                "promptTokenCount": 14,
                                "candidatesTokenCount": 7,
                                "thoughtsTokenCount": 20,
                                "totalTokenCount": 41
                            }
                        })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1beta/models",
            get(|| async {
                Json(json!({
                    "models": [
                        {"name": "models/gemini-2.5-flash", "supportedGenerationMethods": ["generateContent"]},
                        {"name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"]}
                    ]
                }))
            }),
        );

    let base = spawn_mock_server(app).await;
    let client = test_llm_client();

    // 1. OpenAI max_tokens -> max_completion_tokens adaptation
    let p_oai = make_provider("openai", &base, "custom-chat", "sk-test");
    let r1 = client
        .chat(
            &p_oai,
            &[ChatTurnMessage::new("user", "hi")],
            &[],
            "sys",
            0.7,
            256,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r1.text, "OpenAI OK");
    assert_eq!(r1.total_tokens, Some(15));

    // 2. OpenAI glm-5.4 always-thinking adaptation: none -> low + omit temperature, cached on 2nd call
    let p_glm = make_provider("openai", &base, "glm-5.4", "sk-zhipu");
    let r_glm1 = client
        .chat(
            &p_glm,
            &[ChatTurnMessage::new("user", "天气感想")],
            &[],
            "sys",
            0.9,
            512,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r_glm1.text, "北风挺硬，围巾系紧点。");
    assert_eq!(r_glm1.thinking_effort, "low");

    let count_before_second = openai_bodies.lock().unwrap().len();
    let r_glm2 = client
        .chat(
            &p_glm,
            &[ChatTurnMessage::new("user", "再说一句")],
            &[],
            "sys",
            0.9,
            512,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r_glm2.thinking_effort, "low");
    // Cached quirks mean 2nd call succeeded in 1 HTTP request!
    assert_eq!(openai_bodies.lock().unwrap().len(), count_before_second + 1);

    // 3. OpenAI Responses protocol with vision image + temperature retry
    let p_resp = make_provider("openai_responses", &base, "gpt-5.4", "sk-resp");
    let img = ImageInput::from_bytes(TINY_PNG, "image/png", "shot.png");
    let r_resp = client
        .chat(
            &p_resp,
            &[ChatTurnMessage::new("user", "看图")],
            std::slice::from_ref(&img),
            "sys prompt",
            0.7,
            512,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r_resp.text, "Responses API OK");
    assert_eq!(r_resp.reasoning_tokens, Some(4));
    let last_rb = resp_bodies.lock().unwrap().last().unwrap().clone();
    assert_eq!(last_rb["instructions"], "sys prompt");
    assert_eq!(last_rb["input"][0]["content"][1]["type"], "input_image");

    // 4. Anthropic thinking fallback & no_thinking_models caching
    let mut p_ant = make_provider("anthropic", &base, "claude-haiku-test", "ant-key");
    p_ant.thinking_enabled = true;
    p_ant.thinking_effort = "medium".to_string();
    let r_ant1 = client
        .chat(
            &p_ant,
            &[ChatTurnMessage::new("user", "hello")],
            std::slice::from_ref(&img),
            "sys",
            0.7,
            256,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r_ant1.thinking_effort, "off");
    assert_eq!(ant_calls.load(Ordering::SeqCst), 2);
    // 2nd call hits no_thinking_models cache -> only 1 HTTP call
    let _ = client
        .chat(
            &p_ant,
            &[ChatTurnMessage::new("user", "hello again")],
            &[],
            "sys",
            0.7,
            256,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(ant_calls.load(Ordering::SeqCst), 3);

    // 5. Gemini thinking fallback, thought-part filtering, and list_models
    let p_gem = make_provider("gemini", &base, "gemini-2.5-flash", "gem-key");
    let r_gem = client
        .chat(
            &p_gem,
            &[ChatTurnMessage::new("user", "hi")],
            &[img],
            "sys",
            0.7,
            256,
            10.0,
        )
        .await
        .unwrap();
    assert_eq!(r_gem.text, "Gemini Visible Reply");
    assert_eq!(r_gem.reasoning_tokens, Some(20));
    assert_eq!(gem_calls.load(Ordering::SeqCst), 2);

    let models = client.list_models(&p_gem, 10.0).await.unwrap();
    assert_eq!(models, vec!["gemini-2.5-flash"]);
}

#[tokio::test]
async fn test_quota_probes_and_image_gen_edit() {
    let edit_fields: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ef = edit_fields.clone();
    let b64_png = BASE64.encode(TINY_PNG);
    let b64_c1 = b64_png.clone();
    let b64_c2 = b64_png.clone();

    let app = Router::new()
        .route(
            "/v1/dashboard/billing/subscription",
            get(|| async { Json(json!({"hard_limit_usd": 50.0, "unlimited_quota": false})) }),
        )
        .route(
            "/v1/dashboard/billing/usage",
            get(|| async { Json(json!({"total_usage": 1250.0})) }), // 1250 cents = $12.50
        )
        .route(
            "/v1/images/generations",
            post(move |Json(body): Json<Value>| {
                let b64 = b64_c1.clone();
                async move {
                    if body.get("output_format").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "Unknown parameter: output_format"}})),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [{"b64_json": b64}],
                            "usage": {"input_tokens": 100, "output_tokens": 200, "total_tokens": 300}
                        })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1/images/edits",
            post(move |raw: Bytes| {
                let ef = ef.clone();
                let b64 = b64_c2.clone();
                async move {
                    let body_s = String::from_utf8_lossy(&raw);
                    let mut names = Vec::new();
                    for part in body_s.split("name=\"").skip(1) {
                        if let Some((n, _)) = part.split_once('"') {
                            names.push(n.to_string());
                        }
                    }
                    ef.lock().unwrap().extend(names.clone());
                    if names.iter().any(|n| n == "output_format") {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "unsupported output_format"}})),
                        )
                            .into_response();
                    }
                    if names.iter().any(|n| n == "image[]") {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {"message": "unknown parameter: image[]"}})),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [{"b64_json": b64}],
                            "usage": {"total_tokens": 250}
                        })),
                    )
                        .into_response()
                }
            }),
        );

    let base = spawn_mock_server(app).await;
    let client = test_llm_client();

    // 1. Localhost / Gemini / Anthropic / OpenAI non-admin guidance
    let q_local = client
        .fetch_quota(
            &make_provider("openai", "http://127.0.0.1:11434/v1", "qwen", ""),
            "Asia/Shanghai",
            5.0,
        )
        .await;
    assert_eq!(q_local["supported"], false);
    assert!(q_local["summary"].as_str().unwrap().contains("本地模型"));

    let q_oai = client
        .fetch_quota(
            &make_provider(
                "openai",
                "https://api.openai.com/v1",
                "gpt-4o",
                "sk-proj-123",
            ),
            "Asia/Shanghai",
            5.0,
        )
        .await;
    assert_eq!(q_oai["supported"], false);
    assert!(q_oai["summary"].as_str().unwrap().contains("普通项目 Key"));

    // 2. Generic relay OneAPI/NewAPI billing probe
    let p_relay = make_provider("openai", &base, "gpt-4.1-mini", "sk-relay");
    let q_relay = client.fetch_quota(&p_relay, "Asia/Shanghai", 5.0).await;
    assert_eq!(q_relay["supported"], true);
    assert_eq!(q_relay["used"], 12.5);
    assert_eq!(q_relay["total"], 50.0);
    assert_eq!(q_relay["remaining"], 37.5);

    // 3. Image generation with output_format 400 fallback
    let gen = client
        .generate_image(
            &p_relay,
            "一只橘猫",
            "gpt-image-2.6-flare",
            &[],
            "1024x1024",
            15.0,
        )
        .await
        .unwrap();
    assert_eq!(gen.mime_type, "image/png");
    assert_eq!(gen.total_tokens, Some(300));

    // 4. Image edit multipart with output_format + image[]->image fallback
    let src = ImageInput::from_bytes(TINY_PNG, "image/png", "orig.png");
    let edited = client
        .generate_image(
            &p_relay,
            "戴上墨镜",
            "gpt-image-2.6-flare",
            &[src],
            "1024x1024",
            15.0,
        )
        .await
        .unwrap();
    assert_eq!(edited.mime_type, "image/png");
    assert!(edit_fields.lock().unwrap().iter().any(|n| n == "image"));

    // 5. RecentImageCache 4 MiB eviction
    let mut cache = RecentImageCache::new();
    let big = ImageInput {
        mime_type: "image/png".into(),
        data_b64: "A".repeat(2_500_000),
        filename: "a.png".into(),
        size_bytes: 1_800_000,
    };
    cache.remember("s1", vec![big.clone()]);
    assert_eq!(cache.get("s1").len(), 1);
    cache.remember("s2", vec![big]);
    // Adding 2.5MB to 2.5MB exceeds 4MB -> s1 evicted
    assert!(cache.get("s1").is_empty());
    assert_eq!(cache.get("s2").len(), 1);
}

#[tokio::test]
async fn test_chat_service_full_memory_affinity_compaction_memes_and_weather() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("chat.db")).unwrap();

    let captured_sys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_user: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mode_flag = Arc::new(Mutex::new("chat_split".to_string()));
    let cs = captured_sys.clone();
    let cu = captured_user.clone();
    let mf = mode_flag.clone();
    let b64_png = BASE64.encode(TINY_PNG);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let cs = cs.clone();
                let cu = cu.clone();
                let mf = mf.clone();
                async move {
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let sys = msgs
                        .first()
                        .and_then(|m| m.get("content"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let last_u = msgs
                        .last()
                        .and_then(|m| m.get("content"))
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .unwrap_or_default();
                    cs.lock().unwrap().push(sys);
                    cu.lock().unwrap().push(last_u);

                    let m = mf.lock().unwrap().clone();
                    let reply_text = match m.as_str() {
                        "chat_split" => "少熬夜了啊 || 明天还要搬砖呢 [MEME:1]".to_string(),
                        "chat_plain" => "行吧行吧我记住啦".to_string(),
                        "chat_emotion" => "笑死我了这啥操作".to_string(),
                        "chat_draw" => "这就给你画 [DRAW: 赛博朋克猫猫]".to_string(),
                        "curate" => json!({
                            "add_facts": ["爱吃牛肉面", "写Rust后端"],
                            "update_facts": [],
                            "delete_ids": [],
                            "add_episodes": [{"fact": "周五要发版上线", "date": "2026-12-18", "follow_up": true}],
                            "resolve_ids": [],
                            "persona_note": "TA平时跟我互怼挺有意思，写代码靠谱，说话可以稍微放开点调侃。",
                            "affinity_delta": 100
                        })
                        .to_string(),
                        "compact" => "刚才跟TA吐槽完周一早起，TA说周五项目要发版，我答应帮TA盯着点别忘吃饭。".to_string(),
                        "weather" => "风刮脸上像小刀子，围巾手套记得揣兜里别偷懒。 [MEME:1] **注意**".to_string(),
                        "tag" => "大笑，摸鱼、猫猫，大笑".to_string(),
                        _ => "好的".to_string(),
                    };
                    Json(json!({
                        "model": "gpt-4.1-mini",
                        "choices": [{"message": {"content": reply_text}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 20, "total_tokens": 70}
                    }))
                }
            }),
        )
        .route(
            "/v1/images/generations",
            post(move || {
                let b64 = b64_png.clone();
                async move {
                    Json(json!({
                        "data": [{"b64_json": b64}],
                        "usage": {"total_tokens": 120}
                    }))
                }
            }),
        );

    let base = spawn_mock_server(app).await;
    let prov = store
        .create_provider(&ProviderInput {
            name: "MockOpenAI".into(),
            protocol: "openai".into(),
            base_url: base.clone(),
            api_key: Some("sk-mock".into()),
            clear_api_key: false,
            model: "gpt-4.1-mini".into(),
            models: vec!["gpt-4.1-mini".into()],
            extra_headers: HashMap::new(),
            use_proxy: false,
            set_active: Some(true),
            thinking_enabled: Some(false),
            thinking_effort: Some("medium".into()),
            model_thinking: None,
        })
        .unwrap();
    assert!(prov.is_active);

    // Add a meme (#1) with laugh tags
    let (meme1, created) = store
        .add_meme(
            TINY_PNG,
            "image/png",
            "laugh.png",
            "大笑, 偷笑",
            true,
            "c2c:u1",
        )
        .unwrap();
    assert!(created && meme1.id == 1);

    let http = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let rm = Arc::new(RemoteMemeClient::with_endpoints(
        http,
        MemeSourceEndpoints {
            memecub_url: format!("{base}/memecub"),
            bqb_contents_url: format!("{base}/bqb"),
            skip_ssrf_for_test: true,
        },
    ));
    let chat = ChatService::new(store.clone(), test_llm_client(), Some(rm), "Asia/Shanghai");
    let skey = "c2c:user_phase4";

    // Turn 1: triggers cooldown-ready single-bubble first (default turns_since_split = 1 < 2),
    // Wait: turns_since_split starts at SPLIT_COOLDOWN_TURNS-1 = 1, so turn 1 is single-bubble;
    // Turn 2 has turns_since_split = 2 -> allows split!
    *mode_flag.lock().unwrap() = "chat_plain".into();
    let t1 = chat
        .reply(skey, "昨晚我又去吃重庆老灶火锅店了", vec![])
        .await
        .unwrap();
    assert_eq!(t1.bubbles.len(), 1);

    // Turn 2: split bubbles + [MEME:1] directive
    *mode_flag.lock().unwrap() = "chat_split".into();
    let t2 = chat.reply(skey, "还在加班写代码", vec![]).await.unwrap();
    assert_eq!(t2.bubbles, vec!["少熬夜了啊", "明天还要搬砖呢"]);
    assert_eq!(t2.meme_id, Some(1));

    // Curate session memories -> L1 facts, L2 episode, persona_note, damped affinity (+8 max!)
    *mode_flag.lock().unwrap() = "curate".into();
    let cur_res = chat
        .curate_session_memories(skey, None, true, 1, true, false)
        .await
        .unwrap();
    assert_eq!(cur_res["skipped"], false);
    assert_eq!(cur_res["added_facts"], 2);
    assert_eq!(cur_res["added_episodes"], 1);
    assert_eq!(cur_res["persona_updated"], true);
    assert_eq!(cur_res["affinity_delta"], 8); // Clamped from 100 to +8 damping!
    assert_eq!(cur_res["affinity"], 28);

    // Verify next chat injects L1/L2/persona/affinity in Prompt Prefix Cache order AND L3 recall!
    // Add 10 filler messages so turn 1 ("重庆老灶火锅店") scrolls outside history_turns window
    let mut cfg = store.get_chat_settings().unwrap();
    cfg.history_turns = 2; // window = 4 messages
    cfg.meme_cooldown_turns = 0;
    store.save_chat_settings(&cfg).unwrap();
    for i in 0..8 {
        let _ = store.append_chat_message(skey, "user", &format!("日常闲聊 {i}"), "", "", 2000);
        let _ = store.append_chat_message(
            skey,
            "assistant",
            &format!("回复 {i}"),
            "MockOpenAI",
            "gpt-4.1-mini",
            2000,
        );
    }

    // Compact overflow into rolling summary
    *mode_flag.lock().unwrap() = "compact".into();
    let cmp_res = chat.compact_session_summary(skey, 4, true).await.unwrap();
    assert_eq!(cmp_res["skipped"], false);
    assert!(cmp_res["summary"].as_str().unwrap().contains("周一早起"));

    // Ask recall cue question so L3 FTS5 finds turn 1 ("重庆老灶火锅店")!
    *mode_flag.lock().unwrap() = "chat_plain".into();
    let _ = chat
        .reply(skey, "还记得上次我说过那家重庆老灶火锅店吗？", vec![])
        .await
        .unwrap();
    let last_sys = captured_sys.lock().unwrap().last().unwrap().clone();
    assert!(last_sys.contains("[核心熟人画像"));
    assert!(last_sys.contains("爱吃牛肉面"));
    assert!(last_sys.contains("[近期发生的事"));
    assert!(last_sys.contains("周五要发版上线"));
    assert!(last_sys.contains("[刚才聊到哪了"));
    assert!(last_sys.contains("周一早起"));
    assert!(last_sys.contains("[按需检索到的过往聊天片段"));
    assert!(last_sys.contains("重庆老灶火锅店"));
    // Prefix ordering check: static rules before persona/L1 before rolling summary before current time
    let idx_rules = last_sys.find("[真人 QQ 聊天风格]").unwrap();
    let idx_persona = last_sys.find("[你对这段关系的私房印象").unwrap();
    let idx_l1 = last_sys.find("[核心熟人画像").unwrap();
    let idx_recall = last_sys.find("[按需检索到的过往聊天片段").unwrap();
    let idx_time = last_sys.find("[当前时间：").unwrap();
    assert!(
        idx_rules < idx_persona
            && idx_persona < idx_l1
            && idx_l1 < idx_recall
            && idx_recall < idx_time
    );

    // Natural chat [DRAW:...] directive generates image & caches it for follow-up edit
    *mode_flag.lock().unwrap() = "chat_draw".into();
    let draw_rep = chat
        .reply(skey, "帮我画一只赛博朋克猫猫", vec![])
        .await
        .unwrap();
    assert_eq!(draw_rep.text, "这就给你画");
    assert_eq!(draw_rep.meme_bytes.as_deref(), Some(TINY_PNG));
    assert_eq!(chat.get_recent_images(skey).len(), 1);

    // Emotion fallback meme after >= meme_cd + 3 text-only turns
    for _ in 0..3 {
        *mode_flag.lock().unwrap() = "chat_plain".into();
        let _ = chat.reply(skey, "嗯嗯", vec![]).await.unwrap();
    }
    *mode_flag.lock().unwrap() = "chat_emotion".into();
    let emo_rep = chat.reply(skey, "哈哈哈", vec![]).await.unwrap();
    assert_eq!(emo_rep.meme_id, Some(1));

    // Weather compose injects previous remarks & strips [MEME]/bold markdown
    store
        .append_chat_message(
            skey,
            "assistant",
            "☁️ 烟台莱山区\n实况：阴 1°C\n\n昨日旧感想别重复",
            "天气提醒",
            "weather",
            2000,
        )
        .unwrap();
    *mode_flag.lock().unwrap() = "weather".into();
    let rep_w = WeatherReport {
        location_name: "山东省·莱山区".into(),
        current_temp: -1.5,
        apparent_temp: -6.2,
        humidity: 66,
        current_label: "晴".into(),
        current_emoji: "☀️".into(),
        today: DayForecast {
            date: "2026-12-17".into(),
            weather_code: 0,
            label: "晴".into(),
            emoji: "☀️".into(),
            temp_max: 2.0,
            temp_min: -4.0,
            precip_prob: 5,
            precip_mm: 0.0,
            wind_max: 22.0,
        },
        tomorrow: None,
    };
    let w_msg = chat
        .compose_weather_message(skey, &rep_w, "push", "daily", "07:00", true, "FALLBACK")
        .await;
    assert!(w_msg.contains("山东省·莱山区"));
    assert!(w_msg.contains("风刮脸上像小刀子"));
    assert!(!w_msg.contains("[MEME"));
    assert!(!w_msg.contains("**"));
    let last_u_prompt = captured_user.lock().unwrap().last().unwrap().clone();
    assert!(last_u_prompt.contains("昨日旧感想别重复"));

    // Meme auto-tagging
    *mode_flag.lock().unwrap() = "tag".into();
    let tags = chat
        .tag_meme_image(
            &ImageInput::from_bytes(TINY_PNG, "image/png", "m.png"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(tags, "大笑, 摸鱼, 猫猫");

    // Daily user limit breaker
    let mut cfg2 = store.get_chat_settings().unwrap();
    cfg2.daily_user_limit = 1;
    store.save_chat_settings(&cfg2).unwrap();
    let err = chat.reply(skey, "超限测试", vec![]).await.unwrap_err();
    assert_eq!(err.to_string(), "DAILY_USER_LIMIT");
}
