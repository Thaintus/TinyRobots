//! Bounded HTTP body reading: never buffer more than `cap` bytes from an upstream.

/// Default cap for JSON/text API responses (LLM, quota, QQ, weather, meme APIs).
pub const TEXT_CAP: usize = 8 * 1024 * 1024;
/// Cap for image generation responses (base64 payloads can be large).
pub const IMAGE_CAP: usize = 40 * 1024 * 1024;
/// Maximum upfront `Vec::with_capacity` hint trusted from an upstream `Content-Length`.
const MAX_PREALLOC_HINT: usize = 64 * 1024;

/// Read at most `cap` bytes from an HTTP response without trusting a large `Content-Length`
/// header to reserve megabytes up front. Returns `(bytes, truncated)`.
pub async fn bytes_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let content_len = resp.content_length();
    let hint = content_len
        .unwrap_or(0)
        .min(cap as u64)
        .min(MAX_PREALLOC_HINT as u64) as usize;
    let mut buf = Vec::with_capacity(hint);
    let mut truncated = false;
    while let Some(chunk) = resp.chunk().await? {
        if chunk.is_empty() {
            continue;
        }
        let rem = cap.saturating_sub(buf.len());
        if chunk.len() > rem {
            buf.extend_from_slice(&chunk[..rem]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
        if buf.len() >= cap {
            if content_len == Some(cap as u64) {
                break;
            }
            if content_len.is_some_and(|cl| cl > cap as u64) {
                truncated = true;
                break;
            }
            // Unknown/chunked length: peek next chunk so exact `cap`-byte bodies report `truncated = false`
        }
    }
    Ok((buf, truncated))
}

/// If a valid UTF-8 stream was cut mid-character at `cap`, trim the trailing 1–3 incomplete
/// bytes so `String::from_utf8` succeeds zero-copy without falling back to lossy cloning.
fn trim_trailing_incomplete_utf8(buf: &mut Vec<u8>) {
    let len = buf.len();
    if len == 0 {
        return;
    }
    let start = len.saturating_sub(3);
    for i in (start..len).rev() {
        let b = buf[i];
        if (b & 0xC0) != 0x80 {
            let expected = if b < 0x80 {
                1
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else if b < 0xF8 {
                4
            } else {
                return;
            };
            if len - i < expected {
                buf.truncate(i);
            }
            return;
        }
    }
}

/// Drop-in replacement for `resp.text()` that stops reading after `cap` bytes.
/// An oversized body is truncated, which makes downstream JSON parsing fail cleanly
/// instead of exhausting memory.
pub async fn text_capped(resp: reqwest::Response, cap: usize) -> Result<String, reqwest::Error> {
    let (mut buf, truncated) = bytes_capped(resp, cap).await?;
    if truncated {
        trim_trailing_incomplete_utf8(&mut buf);
    }
    Ok(match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// Bounded `resp.json::<T>()`; parses directly from raw bytes without an intermediate
/// `String` allocation or lossy UTF-8 re-copy. Parse errors (including truncation) map to `None`.
pub async fn json_capped<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    cap: usize,
) -> Option<T> {
    let (bytes, truncated) = bytes_capped(resp, cap).await.ok()?;
    if truncated {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}
