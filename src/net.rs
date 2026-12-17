//! Bounded HTTP body reading: never buffer more than `cap` bytes from an upstream.

/// Default cap for JSON/text API responses (LLM, quota, QQ, weather, meme APIs).
pub const TEXT_CAP: usize = 8 * 1024 * 1024;
/// Cap for image generation responses (base64 payloads can be large).
pub const IMAGE_CAP: usize = 40 * 1024 * 1024;

/// Drop-in replacement for `resp.text()` that stops reading after `cap` bytes.
/// An oversized body is truncated, which makes downstream JSON parsing fail cleanly
/// instead of exhausting memory.
pub async fn text_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<String, reqwest::Error> {
    let hint = resp.content_length().unwrap_or(0).min(cap as u64) as usize;
    let mut buf = Vec::with_capacity(hint);
    while let Some(chunk) = resp.chunk().await? {
        let take = cap.saturating_sub(buf.len()).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= cap {
            break;
        }
    }
    Ok(match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// Bounded `resp.json::<T>()`; parse errors (including truncation) map to `None`.
pub async fn json_capped<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    cap: usize,
) -> Option<T> {
    let text = text_capped(resp, cap).await.ok()?;
    serde_json::from_str(&text).ok()
}
