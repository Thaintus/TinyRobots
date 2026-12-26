use std::borrow::Cow;

use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "frontend/dist"]
pub struct FrontendAssets;

fn normalize_key(path: &str) -> &str {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    }
}

fn content_type_for_path(key: &str) -> &'static str {
    let ext = key.rsplit('.').next().unwrap_or("");
    if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        "text/html; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") {
        "text/javascript; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("css") {
        "text/css; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("json") {
        "application/json; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if ext.eq_ignore_ascii_case("woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

pub fn get_asset(path: &str) -> Option<(Cow<'static, [u8]>, &'static str)> {
    let key = normalize_key(path);
    let file = FrontendAssets::get(key)?;
    Some((file.data, content_type_for_path(key)))
}

/// Build a weak ETag directly from `rust-embed`'s compile-time SHA-256 hash without
/// copying or hashing the embedded bytes at runtime.
pub fn get_asset_etag(path: &str) -> Option<String> {
    let key = normalize_key(path);
    let file = FrontendAssets::get(key)?;
    let hash = file.metadata.sha256_hash();
    let hex_prefix = hex::encode(&hash[..6]);
    Some(format!("W/\"{:x}-{}\"", file.data.len(), hex_prefix))
}
