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

pub fn get_asset(path: &str) -> Option<(Cow<'static, [u8]>, &'static str)> {
    let key = normalize_key(path);
    let file = FrontendAssets::get(key)?;
    let mime = mime_guess::from_path(key)
        .first_raw()
        .unwrap_or("application/octet-stream");
    Some((file.data, mime))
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
