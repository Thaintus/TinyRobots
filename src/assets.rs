use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "frontend/dist"]
pub struct FrontendAssets;

pub fn get_asset(path: &str) -> Option<(Vec<u8>, String)> {
    let trimmed = path.trim_start_matches('/');
    let key = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    let file = FrontendAssets::get(key)?;
    let mime = mime_guess::from_path(key)
        .first_or_octet_stream()
        .essence_str()
        .to_string();
    Some((file.data.into_owned(), mime))
}
