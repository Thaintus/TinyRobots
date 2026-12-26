use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::StreamExt;
use regex::Regex;
use reqwest::Client;
use thiserror::Error;
use url::Url;

pub const MAX_IMAGES_PER_MESSAGE: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
pub const GIF_FIRST_FRAME_SCAN_CAP: usize = 4 * 1024 * 1024; // 4 MiB

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("{0}")]
    Invalid(String),
    #[error("图片地址不安全或不受支持")]
    BlockedHost,
    #[error("下载图片超时，请稍后再试")]
    Timeout,
    #[error("下载图片失败：{0}")]
    Network(String),
}

#[derive(Debug, Clone)]
pub struct ImageInput {
    pub mime_type: String,
    pub data_b64: String,
    pub filename: String,
    pub size_bytes: usize,
}

impl ImageInput {
    pub fn from_bytes(
        raw: &[u8],
        mime_type: impl Into<String>,
        filename: impl Into<String>,
    ) -> Self {
        Self {
            mime_type: mime_type.into(),
            data_b64: BASE64.encode(raw),
            filename: filename.into(),
            size_bytes: raw.len(),
        }
    }

    pub fn decode_bytes(&self) -> Result<Vec<u8>, MediaError> {
        BASE64
            .decode(self.data_b64.as_bytes())
            .map_err(|_| MediaError::Invalid("图片 Base64 数据损坏".to_string()))
    }
}

pub fn normalize_attachment_url(raw_url: &str) -> String {
    let url = raw_url.trim();
    if url.is_empty() {
        return String::new();
    }
    if url.starts_with("//") {
        return format!("https:{url}");
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return format!("https://{url}");
    }
    url.to_string()
}

pub fn looks_like_image_attachment(content_type: &str, filename: &str, url: &str) -> bool {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ct.starts_with("image/") {
        return true;
    }
    if !ct.is_empty() && ct != "application/octet-stream" {
        return false;
    }
    let fn_low = filename.to_ascii_lowercase();
    let url_path = Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| url.to_ascii_lowercase());
    let exts = [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp"];
    if exts
        .iter()
        .any(|ext| fn_low.ends_with(ext) || url_path.ends_with(ext))
    {
        return true;
    }
    let u_low = url.to_ascii_lowercase();
    u_low.contains("qpic.cn/")
        || u_low.contains("qchatpic")
        || u_low.contains("multimedia.nt.qq.com.cn/")
}

pub fn detect_image_mime_magic(raw: &[u8]) -> Option<&'static str> {
    if raw.len() >= 8 && raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if raw.len() >= 3 && raw[0] == 0xFF && raw[1] == 0xD8 && raw[2] == 0xFF {
        return Some("image/jpeg");
    }
    if raw.len() >= 6 && (raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if raw.len() >= 12 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if raw.len() >= 2 && raw.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

pub fn detect_image_mime(raw: &[u8], declared_mime: &str, filename: &str) -> Option<&'static str> {
    if let Some(magic) = detect_image_mime_magic(raw) {
        return Some(magic);
    }

    let norm_ct = declared_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match norm_ct.as_str() {
        "image/png" | "image/x-png" => return Some("image/png"),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => return Some("image/jpeg"),
        "image/gif" => return Some("image/gif"),
        "image/webp" => return Some("image/webp"),
        "image/bmp" => return Some("image/bmp"),
        _ => {}
    }

    let path_low = Url::parse(filename)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| filename.to_ascii_lowercase());
    if path_low.ends_with(".png") {
        Some("image/png")
    } else if path_low.ends_with(".jpg") || path_low.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if path_low.ends_with(".gif") {
        Some("image/gif")
    } else if path_low.ends_with(".webp") {
        Some("image/webp")
    } else if path_low.ends_with(".bmp") {
        Some("image/bmp")
    } else {
        None
    }
}

pub fn is_ip_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_ipv4_global(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_ipv4_global(mapped);
            }
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
            {
                return false;
            }
            // Reject documentation (2001:db8::/32), Teredo (2001::/32), 6to4 (2002::/16), and IPv4-compatible ::/96
            let segs = v6.segments();
            if (segs[0] == 0x2001 && (segs[1] == 0x0db8 || segs[1] == 0x0000)) || segs[0] == 0x2002 {
                return false;
            }
            // Only global unicast 2000::/3
            (segs[0] & 0xe000) == 0x2000
        }
    }
}

fn is_ipv4_global(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    // Loopback, private, link-local, unspecified, broadcast, multicast
    if v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
    {
        return false;
    }
    // CGNAT 100.64.0.0/10
    if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
        return false;
    }
    // 0.0.0.0/8 ("this network")
    if o[0] == 0 {
        return false;
    }
    // Benchmarking 198.18.0.0/15
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false;
    }
    // IETF protocol assignments 192.0.0.0/24
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return false;
    }
    // Reserved 240.0.0.0/4
    if o[0] >= 240 {
        return false;
    }
    true
}

/// Returns true if the host is localhost/internal, a disallowed literal IP, fails DNS resolution
/// (fail-closed against proxy DNS bypass), or resolves to any non-global IP.
pub async fn is_disallowed_ip_host(hostname: &str) -> bool {
    let host = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host == "localhost.localdomain"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return true;
    }
    // Strip IPv6 brackets if present
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return !is_ip_global(ip);
    }
    // Fail-closed DNS lookup: unresolvable or empty DNS blocks fetch (prevents proxy-only internal host bypass)
    let lookup_host = unbracketed.to_string();
    let disallowed = match tokio::net::lookup_host((lookup_host.as_str(), 443)).await {
        Ok(addrs) => {
            let mut saw_any = false;
            let mut bad = false;
            for sa in addrs {
                saw_any = true;
                if !is_ip_global(sa.ip()) {
                    bad = true;
                    break;
                }
            }
            !saw_any || bad
        }
        Err(_) => true,
    };
    disallowed
}

/// Extract a valid standalone 1-frame GIF from an oversized animated GIF prefix.
pub fn extract_gif_first_frame(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 14 || (!data.starts_with(b"GIF87a") && !data.starts_with(b"GIF89a")) {
        return None;
    }
    let packed = data[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_size = 3 * (1usize << ((packed & 0x07) + 1));
        pos += gct_size;
    }
    let skip_subblocks = |mut i: usize| -> Option<usize> {
        loop {
            if i >= data.len() {
                return None;
            }
            let sz = data[i] as usize;
            i += 1;
            if sz == 0 {
                return Some(i);
            }
            i += sz;
            if i > data.len() {
                return None;
            }
        }
    };

    while pos < data.len() {
        let b = data[pos];
        if b == 0x3B {
            return Some(data[..=pos].to_vec());
        }
        if b == 0x21 {
            // Extension block
            if pos + 2 >= data.len() {
                return None;
            }
            pos += 2;
            pos = skip_subblocks(pos)?;
        } else if b == 0x2C {
            // Image descriptor (first frame!)
            if pos + 10 >= data.len() {
                return None;
            }
            let img_packed = data[pos + 9];
            pos += 10;
            if (img_packed & 0x80) != 0 {
                let lct_size = 3 * (1usize << ((img_packed & 0x07) + 1));
                pos += lct_size;
            }
            if pos >= data.len() {
                return None;
            }
            pos += 1; // LZW minimum code size
            let end_pos = skip_subblocks(pos)?;
            let mut out = Vec::with_capacity(end_pos + 1);
            out.extend_from_slice(&data[..end_pos]);
            out.push(0x3B);
            return Some(out);
        } else {
            return None;
        }
    }
    None
}

/// Download a remote image safely with manual hop-by-hop redirect SSRF validation,
/// streaming size cap, MIME magic detection, and optional oversized-GIF frame-1 extraction.
#[allow(clippy::too_many_arguments)]
pub async fn download_image_as_input(
    client: &Client,
    raw_url: &str,
    declared_mime: &str,
    filename: &str,
    max_bytes: usize,
    timeout_secs: f64,
    allow_gif_first_frame: bool,
    skip_ssrf_for_test: bool,
) -> Result<ImageInput, MediaError> {
    let norm = normalize_attachment_url(raw_url);
    let mut cur_url =
        Url::parse(&norm).map_err(|_| MediaError::Invalid("图片链接格式无效".to_string()))?;

    let mut final_resp = None;
    for hop in 0..6 {
        if !matches!(cur_url.scheme(), "http" | "https") {
            return Err(MediaError::BlockedHost);
        }
        let host = cur_url.host_str().unwrap_or("");
        if !skip_ssrf_for_test && is_disallowed_ip_host(host).await {
            return Err(MediaError::BlockedHost);
        }

        let resp = client
            .get(cur_url.clone())
            .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    MediaError::Timeout
                } else {
                    MediaError::Network(e.to_string())
                }
            })?;

        if resp.status().is_redirection() {
            if hop >= 5 {
                return Err(MediaError::Invalid("图片链接重定向次数过多".to_string()));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if loc.is_empty() {
                return Err(MediaError::Invalid("图片重定向缺少目标地址".to_string()));
            }
            cur_url = cur_url
                .join(loc)
                .map_err(|_| MediaError::Invalid("图片重定向地址无效".to_string()))?;
            continue;
        }

        if resp.status().as_u16() >= 400 {
            return Err(MediaError::Network(format!(
                "HTTP {}",
                resp.status().as_u16()
            )));
        }
        final_resp = Some(resp);
        break;
    }

    let resp = final_resp.ok_or_else(|| MediaError::Invalid("图片下载未获得响应".to_string()))?;
    let resp_mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cl_len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok());

    let looks_gif = resp_mime.to_ascii_lowercase().contains("gif")
        || declared_mime.to_ascii_lowercase().contains("gif")
        || filename.to_ascii_lowercase().ends_with(".gif")
        || cur_url.path().to_ascii_lowercase().ends_with(".gif");

    let mut gif_only_first_frame = false;
    let stream_cap = if let Some(cl) = cl_len {
        if cl > max_bytes {
            if allow_gif_first_frame && looks_gif {
                gif_only_first_frame = true;
                max_bytes.min(GIF_FIRST_FRAME_SCAN_CAP)
            } else {
                return Err(MediaError::Invalid(format!(
                    "图片过大（超过 {}MB 限制）",
                    max_bytes / (1024 * 1024)
                )));
            }
        } else {
            max_bytes
        }
    } else {
        max_bytes
    };

    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    let mut exceeded = false;
    let mut extracted = false;
    let mut next_gif_scan_at: usize = 64;
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            if e.is_timeout() {
                MediaError::Timeout
            } else {
                MediaError::Network(e.to_string())
            }
        })?;
        if buf.len() + chunk.len() > stream_cap {
            if allow_gif_first_frame
                && (gif_only_first_frame
                    || buf.starts_with(b"GIF87a")
                    || buf.starts_with(b"GIF89a")
                    || (buf.is_empty()
                        && (chunk.starts_with(b"GIF87a") || chunk.starts_with(b"GIF89a"))))
            {
                let remain = stream_cap.saturating_sub(buf.len());
                buf.extend_from_slice(&chunk[..remain.min(chunk.len())]);
                exceeded = true;
                break;
            }
            return Err(MediaError::Invalid(format!(
                "图片过大（超过 {}MB 限制）",
                max_bytes / (1024 * 1024)
            )));
        }
        buf.extend_from_slice(&chunk);
        if gif_only_first_frame && buf.len() >= next_gif_scan_at {
            if let Some(frame1) = extract_gif_first_frame(&buf) {
                buf = frame1;
                exceeded = false;
                extracted = true;
                break;
            }
            // Throttle rescanning to 64 KiB intervals to prevent O(N^2) work over small network chunks
            next_gif_scan_at = buf.len() + 64 * 1024;
        }
    }

    if !extracted && (gif_only_first_frame || exceeded) {
        if let Some(frame1) = extract_gif_first_frame(&buf) {
            buf = frame1;
        } else {
            return Err(MediaError::Invalid(format!(
                "GIF 动图过大且首帧超过限制（超过 {}MB）",
                max_bytes / (1024 * 1024)
            )));
        }
    }

    if buf.is_empty() {
        return Err(MediaError::Invalid("图片内容为空".to_string()));
    }

    let mime = detect_image_mime_magic(&buf)
        .ok_or_else(|| MediaError::Invalid("未能识别图片格式（文件头校验未通过）".to_string()))?;

    let final_name = if !filename.trim().is_empty() {
        filename.trim().to_string()
    } else {
        cur_url
            .path_segments()
            .and_then(|mut segs| segs.next_back())
            .filter(|s| !s.is_empty())
            .unwrap_or("image")
            .to_string()
    };

    Ok(ImageInput::from_bytes(&buf, mime, final_name))
}

fn decode_data_url_inner<'a>(
    data_url: &'a str,
    max_bytes: usize,
) -> Result<(Vec<u8>, &'static str, std::borrow::Cow<'a, str>), MediaError> {
    let raw_str = data_url.trim();
    let Some((header, b64_part)) = raw_str.split_once(',') else {
        return Err(MediaError::Invalid(
            "图片数据格式无效，需要 data:image/...;base64,...".to_string(),
        ));
    };
    if !header.starts_with("data:") {
        return Err(MediaError::Invalid(
            "图片数据格式无效，需要 data:image/...;base64,...".to_string(),
        ));
    }
    if !header.to_ascii_lowercase().contains(";base64") {
        return Err(MediaError::Invalid(
            "仅支持 base64 编码的图片数据".to_string(),
        ));
    }
    let max_b64_len = (max_bytes / 3 + 2) * 4;
    let has_ws = b64_part.bytes().any(|b| b.is_ascii_whitespace());
    let clean_b64: std::borrow::Cow<'a, str> = if !has_ws {
        if b64_part.len() > max_b64_len {
            return Err(MediaError::Invalid(format!(
                "单张图片不能超过 {}MB",
                max_bytes / (1024 * 1024)
            )));
        }
        std::borrow::Cow::Borrowed(b64_part)
    } else {
        // Count non-whitespace length first so oversized inputs reject without allocating
        let non_ws_len = b64_part
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .count();
        if non_ws_len > max_b64_len {
            return Err(MediaError::Invalid(format!(
                "单张图片不能超过 {}MB",
                max_bytes / (1024 * 1024)
            )));
        }
        let mut s = String::with_capacity(non_ws_len);
        for part in b64_part.split_whitespace() {
            s.push_str(part);
        }
        std::borrow::Cow::Owned(s)
    };
    let raw = BASE64
        .decode(clean_b64.as_bytes())
        .map_err(|_| MediaError::Invalid("图片 base64 解码失败".to_string()))?;
    if raw.is_empty() {
        return Err(MediaError::Invalid("图片内容为空".to_string()));
    }
    if raw.len() > max_bytes {
        return Err(MediaError::Invalid(format!(
            "单张图片不能超过 {}MB",
            max_bytes / (1024 * 1024)
        )));
    }
    let mime = detect_image_mime_magic(&raw).ok_or_else(|| {
        MediaError::Invalid("不支持的图片格式（支持 PNG / JPG / GIF / WEBP）".to_string())
    })?;
    Ok((raw, mime, clean_b64))
}

/// Single-pass decode for callers that need raw image bytes (e.g. `upload_memes`) without
/// allocating an unused base64 copy or decoding twice.
pub fn parse_data_url_bytes(
    data_url: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, &'static str), MediaError> {
    let (raw, mime, _) = decode_data_url_inner(data_url, max_bytes)?;
    Ok((raw, mime))
}

pub fn parse_data_url_image(
    data_url: &str,
    filename: &str,
    max_bytes: usize,
) -> Result<ImageInput, MediaError> {
    let (raw, mime, clean_b64) = decode_data_url_inner(data_url, max_bytes)?;
    Ok(ImageInput {
        mime_type: mime.to_string(),
        data_b64: clean_b64.into_owned(),
        filename: filename.to_string(),
        size_bytes: raw.len(),
    })
}

#[derive(Debug, Clone)]
pub struct AudioInput {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub filename: String,
}

pub fn looks_like_audio_attachment(content_type: &str, filename: &str, url: &str) -> bool {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ct.starts_with("audio/") || ct == "voice" {
        return true;
    }
    let fn_low = filename.to_ascii_lowercase();
    let url_path = Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|| url.to_ascii_lowercase());
    let exts = [
        ".mp3", ".wav", ".ogg", ".oga", ".opus", ".m4a", ".webm", ".amr", ".silk", ".slk", ".flac",
    ];
    exts.iter()
        .any(|ext| fn_low.ends_with(ext) || url_path.ends_with(ext))
}

pub fn is_silk_bytes(raw: &[u8]) -> bool {
    raw.starts_with(b"\x02#!SILK_V3") || raw.starts_with(b"#!SILK_V3")
}

/// Download a remote audio attachment safely with hop-by-hop redirect SSRF validation and bounded size.
pub async fn download_audio_as_input(
    client: &Client,
    raw_url: &str,
    declared_mime: &str,
    filename: &str,
    max_bytes: usize,
    timeout_secs: f64,
    skip_ssrf_for_test: bool,
) -> Result<AudioInput, MediaError> {
    let norm = normalize_attachment_url(raw_url);
    let mut cur_url =
        Url::parse(&norm).map_err(|_| MediaError::Invalid("语音链接格式无效".to_string()))?;

    let mut final_resp = None;
    for hop in 0..6 {
        if !matches!(cur_url.scheme(), "http" | "https") {
            return Err(MediaError::BlockedHost);
        }
        let host = cur_url.host_str().unwrap_or("");
        if !skip_ssrf_for_test && is_disallowed_ip_host(host).await {
            return Err(MediaError::BlockedHost);
        }
        let resp = client
            .get(cur_url.clone())
            .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    MediaError::Timeout
                } else {
                    MediaError::Network(e.to_string())
                }
            })?;
        if resp.status().is_redirection() {
            if hop >= 5 {
                return Err(MediaError::Invalid("语音链接重定向次数过多".to_string()));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if loc.is_empty() {
                return Err(MediaError::Invalid("语音重定向缺少目标地址".to_string()));
            }
            cur_url = cur_url
                .join(loc)
                .map_err(|_| MediaError::Invalid("语音重定向地址无效".to_string()))?;
            continue;
        }
        if resp.status().as_u16() >= 400 {
            return Err(MediaError::Network(format!(
                "HTTP {}",
                resp.status().as_u16()
            )));
        }
        final_resp = Some(resp);
        break;
    }

    let resp = final_resp.ok_or_else(|| MediaError::Invalid("语音下载未获得响应".to_string()))?;
    let resp_mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let (buf, truncated) = crate::net::bytes_capped(resp, max_bytes)
        .await
        .map_err(|e| MediaError::Network(e.to_string()))?;
    if truncated {
        return Err(MediaError::Invalid(format!(
            "语音文件过大（超过 {}MB 限制）",
            max_bytes / (1024 * 1024)
        )));
    }
    if buf.is_empty() {
        return Err(MediaError::Invalid("语音内容为空".to_string()));
    }
    let (magic_mime, magic_ext) = detect_audio_magic(&buf);
    let clean_decl = declared_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let usable_decl = if clean_decl.starts_with("audio/") && clean_decl != "audio/octet-stream" {
        Some(clean_decl.as_str())
    } else {
        None
    };
    let clean_resp = resp_mime.to_ascii_lowercase();
    let usable_resp = if clean_resp.starts_with("audio/") {
        Some(clean_resp.as_str())
    } else {
        None
    };
    let mime_type = magic_mime
        .or(usable_resp)
        .or(usable_decl)
        .unwrap_or("audio/mpeg")
        .to_string();
    let default_ext = magic_ext.unwrap_or(match mime_type.as_str() {
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/flac" => "flac",
        "audio/mp4" | "audio/x-m4a" | "audio/aac" => "m4a",
        "audio/amr" => "amr",
        "audio/silk" => "silk",
        _ => "mp3",
    });

    let raw_name = if !filename.trim().is_empty() {
        filename.trim().to_string()
    } else {
        cur_url
            .path_segments()
            .and_then(|mut segs| segs.next_back())
            .filter(|s| !s.is_empty())
            .unwrap_or("voice")
            .to_string()
    };
    let low_name = raw_name.to_ascii_lowercase();
    let has_audio_ext = [
        ".mp3", ".wav", ".ogg", ".opus", ".m4a", ".mp4", ".webm", ".flac", ".amr", ".silk", ".slk",
    ]
    .iter()
    .any(|ext| low_name.ends_with(ext));
    let final_name = if has_audio_ext {
        raw_name
    } else {
        format!("{raw_name}.{default_ext}")
    };
    Ok(AudioInput {
        bytes: buf,
        mime_type,
        filename: final_name,
    })
}

fn detect_audio_magic(bytes: &[u8]) -> (Option<&'static str>, Option<&'static str>) {
    if is_silk_bytes(bytes) {
        return (Some("audio/silk"), Some("silk"));
    }
    if bytes.starts_with(b"OggS") {
        return (Some("audio/ogg"), Some("ogg"));
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return (Some("audio/wav"), Some("wav"));
    }
    if bytes.starts_with(b"fLaC") {
        return (Some("audio/flac"), Some("flac"));
    }
    if bytes.starts_with(b"#!AMR") {
        return (Some("audio/amr"), Some("amr"));
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return (Some("audio/mp4"), Some("m4a"));
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return (Some("audio/mpeg"), Some("mp3"));
    }
    (None, None)
}

pub fn should_recall_recent_image(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:图里|图中|图片里|图片中|这张图|那张图|这张|那张|上一张|上图|刚才那张|刚发的图|照片里|截图里|表情包|上面写|写了啥|写的是什么|写的什么|提取文字|识别文字|\bocr\b|翻译一下|帮我翻译|逐字翻译|详细描述|描述一下|仔细看|第[一二三四五六七八九十\d]+[行条列个项张]|再看下|再看看|原图|左下|右下|左上|右上|改图|修图|p图|p成|改成|换成|换个背景|换背景|加个|加上|去掉|删掉|移除|重画|画成|涂成|戴上|穿上)",
        )
        .unwrap()
    });
    re.is_match(text)
}

#[allow(dead_code)]
fn _assert_v6_helper(_: Ipv6Addr) {}
