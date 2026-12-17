use tinyrobots::net::{json_capped, text_capped};
use tokio::net::TcpListener;

async fn serve_once(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().route("/", axum::routing::get(move || async move { body }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/")
}

#[tokio::test]
async fn text_capped_truncates_oversized_body() {
    let url = serve_once(vec![b'a'; 100_000]).await;
    let resp = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(&url)
        .send()
        .await
        .unwrap();
    let text = text_capped(resp, 1024).await.unwrap();
    assert_eq!(text.len(), 1024);
}

#[tokio::test]
async fn json_capped_parses_small_and_rejects_truncated() {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = serve_once(r#"{"ok":true,"name":"坤坤"}"#.as_bytes().to_vec()).await;
    let v: serde_json::Value = json_capped(client.get(&url).send().await.unwrap(), 1024)
        .await
        .unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["name"], "坤坤");

    let url = serve_once(br#"{"data":"0123456789012345678901234567890123456789"}"#.to_vec()).await;
    let v: Option<serde_json::Value> =
        json_capped(client.get(&url).send().await.unwrap(), 16).await;
    assert!(v.is_none());
}
