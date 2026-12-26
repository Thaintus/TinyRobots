use std::sync::OnceLock;
use std::time::Duration;

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};
use reqwest::Client;
use serde_json::{json, Value};
use tracing::debug;
use url::Url;

use crate::media::is_disallowed_ip_host;
use crate::models::{collapse_whitespace, strip_speaker_prefix, truncate_chars};
use crate::net::text_capped;

const MAX_HTML_BYTES: usize = 512 * 1024;
const MAX_SEARCH_BYTES: usize = 384 * 1024;
const MAX_REDIRECTS: usize = 4;
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct WebPageSummary {
    pub url: String,
    pub title: String,
    pub excerpt: String,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub title: String,
    pub snippet: String,
    pub url: String,
    pub source: String,
}

/// Extract up to `max_urls` non-image HTTP(S) URLs from a user message.
pub fn extract_non_image_urls(text: &str, max_urls: usize) -> Vec<String> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = URL_RE.get_or_init(|| {
        Regex::new(r#"(?i)https?://[^\s<>"'()（）\[\]【】，。！？、；;]+"#).expect("valid regex")
    });
    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let raw = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        let Ok(parsed) = Url::parse(raw) else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            continue;
        }
        let path_low = parsed.path().to_ascii_lowercase();
        let is_img = [
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".ico", ".mp4", ".mp3",
            ".zip", ".tar", ".gz", ".pdf",
        ]
        .iter()
        .any(|ext| path_low.ends_with(ext));
        if is_img {
            continue;
        }
        let s = parsed.to_string();
        if !out.contains(&s) {
            out.push(s);
            if out.len() >= max_urls {
                break;
            }
        }
    }
    out
}

/// Decide whether a user message explicitly requests live web search or real-time facts,
/// returning a cleaned search query if so.
pub fn extract_web_search_query(user_text: &str) -> Option<String> {
    static EXPLICIT_RE: OnceLock<Regex> = OnceLock::new();
    static REALTIME_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_LEAD_RE: OnceLock<Regex> = OnceLock::new();
    static STRIP_TAIL_RE: OnceLock<Regex> = OnceLock::new();

    let stripped_speaker = strip_speaker_prefix(user_text.trim());
    let clean = stripped_speaker.trim();
    let len = clean.chars().count();
    if !(4..=240).contains(&len) {
        return None;
    }
    // Skip if user already supplied a URL (handled by direct URL reader)
    if !extract_non_image_urls(clean, 1).is_empty() {
        return None;
    }
    let low = clean.to_lowercase();
    // Skip reset monitor queries (handled by live local reset DB)
    if low.contains("codex") && low.contains("重置")
        || low.contains("antigravity") && low.contains("重置")
        || low.contains("反重力") && low.contains("重置")
    {
        return None;
    }

    // Skip past-tense / conversation-memory references (e.g. "昨天搜的那个", "帮我搜一下之前聊过的")
    static PAST_MEMORY_RE: OnceLock<Regex> = OnceLock::new();
    let past_mem_re = PAST_MEMORY_RE.get_or_init(|| {
        Regex::new(
            r"(?:(?:昨天|前天|上次|之前|以前|刚才).{0,6}(?:搜|查)|(?:搜|查)(?:一下|一搜|下)?.{0,6}(?:之前|上次|以前|聊过|说过|提过|记忆|记录))",
        )
        .expect("valid regex")
    });
    if past_mem_re.is_match(clean) {
        return None;
    }

    let explicit_re = EXPLICIT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:帮我(?:联网)?搜(?:一下|一搜|下)?|联网(?:搜|查)(?:一下|下)?|上网(?:搜|查)(?:一下|下)?|搜一下|搜一搜|查一下最新|查查最新|百度一下|谷歌一下|google一下)",
        )
        .expect("valid regex")
    });
    let realtime_re = REALTIME_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:最新(?:稳定|正式)?版本(?:号)?|当前最新(?:版|动态|消息)|今天(?:的)?(?:热搜|新闻|头条|汇率|金价|股价)|(?:2026|2027)年.{0,10}(?:发布|最新|新出|上线))",
        )
        .expect("valid regex")
    });

    if !explicit_re.is_match(clean) && !realtime_re.is_match(clean) {
        return None;
    }

    let lead_re = STRIP_LEAD_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:请|麻烦|能不能|可以)?(?:帮我)?(?:上网|联网)?(?:搜一下|搜一搜|搜搜|搜下|搜|查一下|查查|查下|查|百度一下|谷歌一下|google一下)\s*",
        )
        .expect("valid regex")
    });
    let tail_re = STRIP_TAIL_RE.get_or_init(|| {
        Regex::new(r"[?？!！。，,\s]*(?:是多少|是什么|是啥|有哪些|吗|呢|啊|吧)+[?？!！。\s]*$")
            .expect("valid regex")
    });

    let q1 = lead_re.replace(clean, "");
    let q2 = tail_re.replace(q1.trim(), "");
    let final_q = truncate_chars(&collapse_whitespace(q2.trim()), 80);
    if final_q.chars().count() >= 2 {
        Some(final_q)
    } else {
        Some(truncate_chars(&collapse_whitespace(clean), 80))
    }
}

async fn validate_url_ssrf(url_str: &str, skip_ssrf: bool) -> Result<Url, String> {
    let parsed = Url::parse(url_str).map_err(|_| "无效 URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅支持 http/https 链接".to_string());
    }
    if skip_ssrf {
        return Ok(parsed);
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL 缺少主机名".to_string())?;
    if is_disallowed_ip_host(host).await {
        return Err("拒绝访问本机或非公网地址".to_string());
    }
    Ok(parsed)
}

fn is_noise_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "noscript" | "svg" | "iframe" | "nav" | "footer" | "aside"
    )
}

/// HTML5 raw-text scanner for `<script>` and `<style>` elements (cannot contain nested tags,
/// HTML comments, or `<` comparisons interpreted as markup). Advances past the matching
/// `</script ...>` or `</style ...>` closing tag, or to `bytes.len()` if unclosed.
/// Always returns a valid UTF-8 byte boundary because every delimiter checked is ASCII.
fn skip_raw_text_element(bytes: &[u8], mut i: usize, tag_lower: &[u8]) -> usize {
    let len = bytes.len();
    let tag_len = tag_lower.len();
    while i + 2 + tag_len <= len {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let candidate = &bytes[i + 2..i + 2 + tag_len];
            if candidate.eq_ignore_ascii_case(tag_lower) {
                let after = i + 2 + tag_len;
                let boundary_ok = after == len
                    || matches!(
                        bytes[after],
                        b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'\x0c'
                    );
                if boundary_ok {
                    if let Some(rel_gt) = bytes[after..].iter().position(|&b| b == b'>') {
                        return after + rel_gt + 1;
                    }
                    return len;
                }
            }
        }
        i += 1;
    }
    len
}

fn is_block_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "br"
            | "li"
            | "tr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "section"
            | "article"
            | "blockquote"
            | "pre"
    )
}

/// Single-pass streaming HTML-to-readable-text extractor (O(max_chars) heap, zero full-doc regexes).
pub fn html_to_readable_text(html: &str, max_chars: usize) -> (String, String) {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    let mut raw_title = String::new();
    let mut has_title = false;
    let mut in_title = false;
    let mut skip_tag: Option<(&'static str, usize)> = None;

    let mut excerpt = String::with_capacity(max_chars.min(2048));
    let mut chars_written = 0usize;
    let mut need_newline = false;
    let mut need_space = false;

    let push_decoded_excerpt = |segment: &str,
                                excerpt: &mut String,
                                chars_written: &mut usize,
                                need_newline: &mut bool,
                                need_space: &mut bool| {
        if max_chars == 0 || *chars_written >= max_chars || segment.is_empty() {
            return;
        }
        let decoded = html_escape::decode_html_entities(segment);
        for word in decoded.split_whitespace() {
            if *chars_written >= max_chars {
                break;
            }
            if *chars_written > 0 {
                if *need_newline {
                    excerpt.push('\n');
                    *chars_written += 1;
                } else if *need_space {
                    excerpt.push(' ');
                    *chars_written += 1;
                }
            }
            *need_newline = false;
            *need_space = true;
            for ch in word.chars() {
                if *chars_written >= max_chars {
                    break;
                }
                excerpt.push(ch);
                *chars_written += 1;
            }
        }
    };

    while pos < len {
        if has_title && chars_written >= max_chars {
            break;
        }
        if bytes[pos] == b'<' {
            // HTML comments `<!-- ... -->`
            if bytes[pos..].starts_with(b"<!--") {
                if let Some(rel) = html[pos + 4..].find("-->") {
                    pos = pos + 4 + rel + 3;
                    continue;
                }
                break;
            }
            let Some(rel_end) = bytes[pos + 1..].iter().position(|&b| b == b'>') else {
                break;
            };
            let tag_inner = html[pos + 1..pos + 1 + rel_end].trim();
            pos = pos + 1 + rel_end + 1;

            let is_closing = tag_inner.starts_with('/');
            let self_closing = !is_closing && tag_inner.ends_with('/');
            let name_start = if is_closing {
                tag_inner[1..].trim_start()
            } else {
                tag_inner
            };
            let name_len = name_start
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
                .count();
            if name_len == 0 {
                continue;
            }
            let mut tag_buf = [0u8; 16];
            if name_len > tag_buf.len() {
                continue;
            }
            for (i, b) in name_start.as_bytes()[..name_len].iter().enumerate() {
                tag_buf[i] = b.to_ascii_lowercase();
            }
            let tag = std::str::from_utf8(&tag_buf[..name_len]).unwrap_or("");

            // HTML5 raw-text elements (`<script>`, `<style>`) cannot contain child tags or comments;
            // scan directly to their matching closing tag even when nested inside another skip tag
            // (e.g. `<nav><script>if (a < b) { f('</nav>'); }</script></nav>`).
            if !is_closing && !self_closing && (tag == "script" || tag == "style") {
                pos = skip_raw_text_element(bytes, pos, tag.as_bytes());
                continue;
            }

            if let Some((skip_name, ref mut depth)) = skip_tag {
                if tag == skip_name {
                    if is_closing {
                        if *depth <= 1 {
                            skip_tag = None;
                        } else {
                            *depth -= 1;
                        }
                    } else if !self_closing {
                        *depth += 1;
                    }
                }
                continue;
            }

            if tag == "title" {
                if is_closing {
                    if in_title {
                        in_title = false;
                        has_title = true;
                    }
                } else if !self_closing && !has_title {
                    in_title = true;
                }
                continue;
            }
            if !is_closing && !self_closing && is_noise_html_tag(tag) {
                let static_name = match tag {
                    "noscript" => "noscript",
                    "svg" => "svg",
                    "iframe" => "iframe",
                    "nav" => "nav",
                    "footer" => "footer",
                    _ => "aside",
                };
                skip_tag = Some((static_name, 1));
                continue;
            }
            if is_block_html_tag(tag) {
                if chars_written > 0 {
                    need_newline = true;
                }
            } else if chars_written > 0 {
                need_space = true;
            }
        } else {
            let next_lt = bytes[pos..]
                .iter()
                .position(|&b| b == b'<')
                .map(|rel| pos + rel)
                .unwrap_or(len);
            let seg = &html[pos..next_lt];
            pos = next_lt;

            if skip_tag.is_some() {
                continue;
            }
            if in_title {
                if raw_title.len() < 1024 {
                    raw_title.push_str(seg);
                }
                // Keep parity with legacy extractor: <title> text also appears before body if excerpt isn't full
                push_decoded_excerpt(
                    seg,
                    &mut excerpt,
                    &mut chars_written,
                    &mut need_newline,
                    &mut need_space,
                );
            } else {
                push_decoded_excerpt(
                    seg,
                    &mut excerpt,
                    &mut chars_written,
                    &mut need_newline,
                    &mut need_space,
                );
            }
        }
    }

    let title_decoded = html_escape::decode_html_entities(&raw_title);
    let title = truncate_chars(&collapse_whitespace(&title_decoded), 120);
    (title, excerpt)
}

/// Fetch a public web page safely (SSRF hop-by-hop redirect validation + bounded body).
pub async fn fetch_url_summary(
    no_redir_client: &Client,
    url: &str,
    timeout_secs: f64,
    skip_ssrf: bool,
) -> Result<WebPageSummary, String> {
    let mut cur_url = validate_url_ssrf(url, skip_ssrf).await?;
    let timeout = Duration::from_secs_f64(timeout_secs.clamp(3.0, 15.0));

    for _ in 0..=MAX_REDIRECTS {
        let resp = no_redir_client
            .get(cur_url.as_str())
            .header(USER_AGENT, BROWSER_UA)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5",
            )
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| format!("请求网页失败：{e}"))?;

        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "重定向缺少 Location".to_string())?;
            let next = cur_url
                .join(loc.trim())
                .map_err(|_| "重定向 URL 无效".to_string())?;
            cur_url = validate_url_ssrf(next.as_str(), skip_ssrf).await?;
            continue;
        }
        if status.as_u16() >= 400 {
            return Err(format!("网页返回 HTTP {}", status.as_u16()));
        }
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !ct.is_empty()
            && !ct.contains("text/")
            && !ct.contains("html")
            && !ct.contains("json")
            && !ct.contains("xml")
        {
            return Err(format!("不支持的页面类型：{ct}"));
        }

        let body = text_capped(resp, MAX_HTML_BYTES)
            .await
            .map_err(|e| format!("读取网页失败：{e}"))?;
        let (title, excerpt) = if ct.contains("text/plain") || ct.contains("application/json") {
            (
                String::new(),
                truncate_chars(&collapse_whitespace(&body), 1400),
            )
        } else {
            html_to_readable_text(&body, 1400)
        };
        if title.is_empty() && excerpt.is_empty() {
            return Err("网页正文为空".to_string());
        }
        let sample_chars = title.chars().count() + excerpt.chars().count();
        let bad_chars = title.chars().filter(|&c| c == '\u{FFFD}').count()
            + excerpt.chars().filter(|&c| c == '\u{FFFD}').count();
        if bad_chars >= 8 && sample_chars > 0 && bad_chars * 100 / sample_chars >= 15 {
            return Err("该网页为非 UTF-8 编码，暂无法直读正文".to_string());
        }
        return Ok(WebPageSummary {
            url: cur_url.to_string(),
            title,
            excerpt,
        });
    }
    Err("网页重定向次数过多".to_string())
}

pub fn parse_bing_rss_items(xml_text: &str, limit: usize) -> Vec<SearchHit> {
    let mut reader = Reader::from_str(xml_text);
    reader.config_mut().trim_text(true);
    let mut in_item = false;
    let mut cur_tag = String::new();
    let mut title = String::new();
    let mut desc = String::new();
    let mut link = String::new();
    let mut hits = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "item" {
                    in_item = true;
                    title.clear();
                    desc.clear();
                    link.clear();
                } else if in_item {
                    cur_tag = name;
                }
            }
            Ok(Event::Text(e)) if in_item => {
                let decoded = e.unescape().map(|s| s.into_owned()).unwrap_or_default();
                match cur_tag.as_str() {
                    "title" => title.push_str(&decoded),
                    "description" => desc.push_str(&decoded),
                    "link" => link.push_str(&decoded),
                    _ => {}
                }
            }
            Ok(Event::CData(e)) if in_item => {
                let decoded = String::from_utf8_lossy(e.as_ref()).into_owned();
                match cur_tag.as_str() {
                    "title" => title.push_str(&decoded),
                    "description" => desc.push_str(&decoded),
                    "link" => link.push_str(&decoded),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "item" && in_item {
                    in_item = false;
                    let t = truncate_chars(
                        &collapse_whitespace(&html_escape::decode_html_entities(&title)),
                        120,
                    );
                    let d = truncate_chars(
                        &collapse_whitespace(&html_escape::decode_html_entities(&desc)),
                        260,
                    );
                    let u = link.trim().to_string();
                    if !t.is_empty() && !d.is_empty() {
                        hits.push(SearchHit {
                            title: t,
                            snippet: d,
                            url: u,
                            source: "bing".to_string(),
                        });
                        if hits.len() >= limit {
                            break;
                        }
                    }
                } else if in_item && cur_tag == name {
                    cur_tag.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    hits
}

pub fn parse_ddg_lite_hits(html: &str, limit: usize) -> Vec<SearchHit> {
    static ANCHOR_RE: OnceLock<Regex> = OnceLock::new();
    static HREF_RE: OnceLock<Regex> = OnceLock::new();
    static SNIP_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();

    let anchor_re =
        ANCHOR_RE.get_or_init(|| Regex::new(r#"(?is)<a([^>]+)>(.*?)</a>"#).expect("regex"));
    let href_re =
        HREF_RE.get_or_init(|| Regex::new(r#"(?i)\bhref\s*=\s*['"]([^'"]+)['"]"#).expect("regex"));
    let snip_re = SNIP_RE.get_or_init(|| {
        Regex::new(r#"(?is)<td[^>]+class=['"][^'"]*result-snippet[^'"]*['"][^>]*>(.*?)</td>"#)
            .expect("regex")
    });
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"(?s)<[^>]+>").expect("regex"));

    let links: Vec<(usize, usize, String, String)> = anchor_re
        .captures_iter(html)
        .filter_map(|c| {
            let full = c.get(0)?;
            let attrs = c.get(1).map(|m| m.as_str()).unwrap_or("");
            if !attrs.to_ascii_lowercase().contains("result-link") {
                return None;
            }
            let u = href_re
                .captures(attrs)
                .and_then(|h| h.get(1))
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();
            let raw_t = c.get(2).map(|m| m.as_str()).unwrap_or("");
            let t = truncate_chars(
                &collapse_whitespace(&html_escape::decode_html_entities(
                    &tag_re.replace_all(raw_t, ""),
                )),
                120,
            );
            Some((full.start(), full.end(), u, t))
        })
        .collect();

    let mut hits = Vec::new();
    for (idx, (_start, end, u, t)) in links.iter().enumerate() {
        if t.is_empty() {
            continue;
        }
        let next_start = links
            .get(idx + 1)
            .map(|(s, _, _, _)| *s)
            .unwrap_or(html.len());
        if *end >= next_start {
            continue;
        }
        let slice = &html[*end..next_start];
        let Some(cap) = snip_re.captures(slice) else {
            continue;
        };
        let raw_s = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let s = truncate_chars(
            &collapse_whitespace(&html_escape::decode_html_entities(
                &tag_re.replace_all(raw_s, ""),
            )),
            260,
        );
        if !s.is_empty() {
            hits.push(SearchHit {
                title: t.clone(),
                snippet: s,
                url: u.clone(),
                source: "ddg".to_string(),
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    hits
}

/// Optional GitHub latest release lookup for major open-source ecosystems when the user asks
/// specifically for the latest stable version number (official API, zero CAPTCHA, exact data).
async fn try_github_release_lookup(client: &Client, query: &str) -> Option<SearchHit> {
    let low = query.to_ascii_lowercase();
    if !(low.contains("版本") || low.contains("version") || low.contains("release")) {
        return None;
    }
    const REPOS: &[(&[&str], &str, &str)] = &[
        (&["rust"], "rust-lang/rust", "Rust"),
        (&["tokio"], "tokio-rs/tokio", "Tokio"),
        (&["axum"], "tokio-rs/axum", "Axum"),
        (&["svelte"], "sveltejs/svelte", "Svelte"),
        (&["vite"], "vitejs/vite", "Vite"),
        (&["node.js", "nodejs"], "nodejs/node", "Node.js"),
        (&["golang", "go语言"], "golang/go", "Go"),
        (&["python"], "python/cpython", "Python"),
        (&["ollama"], "ollama/ollama", "Ollama"),
        (&["deepseek"], "deepseek-ai/DeepSeek-V3", "DeepSeek"),
    ];
    let matched = REPOS.iter().find(|(keys, _, _)| {
        keys.iter().any(|k| {
            if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
                low.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_')
                    .any(|w| w == *k)
            } else {
                low.contains(k)
            }
        })
    })?;

    let api_url = format!("https://api.github.com/repos/{}/releases/latest", matched.1);
    let resp = client
        .get(&api_url)
        .header(USER_AGENT, "TinyRobots/0.2")
        .header(ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let body = text_capped(resp, 64 * 1024).await.ok()?;
    let val: Value = serde_json::from_str(&body).ok()?;
    let tag = val
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let pub_at = val
        .get("published_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(10)
        .collect::<String>();
    let html_url = val
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if tag.is_empty() {
        return None;
    }
    Some(SearchHit {
        title: format!("{} 官方 GitHub 最新正式发布：{tag}", matched.2),
        snippet: format!(
            "{}（{}）在 GitHub Releases 的最新正式版 tag 为 {tag}，发布日期 {pub_at}。",
            matched.2, matched.1
        ),
        url: html_url,
        source: "github_release".to_string(),
    })
}

/// Perform on-demand web search using configured Tavily / SearXNG (optional) or zero-config
/// Bing RSS + DuckDuckGo Lite + official GitHub Release fast-path.
pub async fn web_search(client: &Client, query: &str, limit: usize) -> Vec<SearchHit> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let lim = limit.clamp(1, 6);
    let mut results = Vec::new();

    if let Some(gh_hit) = try_github_release_lookup(client, q).await {
        results.push(gh_hit);
    }

    // Optional Tavily API if configured in environment
    if let Ok(key) = std::env::var("TAVILY_API_KEY") {
        let k = key.trim();
        if !k.is_empty() {
            if let Ok(resp) = client
                .post("https://api.tavily.com/search")
                .json(&json!({
                    "api_key": k,
                    "query": q,
                    "max_results": lim,
                    "search_depth": "basic"
                }))
                .timeout(Duration::from_secs(8))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(txt) = text_capped(resp, MAX_SEARCH_BYTES).await {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            if let Some(arr) = val.get("results").and_then(|v| v.as_array()) {
                                for item in arr.iter().take(lim) {
                                    let t =
                                        item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                                    let s =
                                        item.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                    let u = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                                    if !t.is_empty() && !s.is_empty() {
                                        results.push(SearchHit {
                                            title: truncate_chars(&collapse_whitespace(t), 120),
                                            snippet: truncate_chars(&collapse_whitespace(s), 260),
                                            url: u.to_string(),
                                            source: "tavily".to_string(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if results.len() >= lim {
                results.truncate(lim);
                return results;
            }
        }
    }

    // Optional self-hosted SearXNG if configured in environment
    if let Ok(sx) = std::env::var("SEARXNG_URL") {
        let base = sx.trim().trim_end_matches('/');
        if !base.is_empty() {
            let endpoint = format!("{base}/search");
            if let Ok(resp) = client
                .get(&endpoint)
                .query(&[("q", q), ("format", "json")])
                .header(USER_AGENT, BROWSER_UA)
                .timeout(Duration::from_secs(8))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(txt) = text_capped(resp, MAX_SEARCH_BYTES).await {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            if let Some(arr) = val.get("results").and_then(|v| v.as_array()) {
                                for item in arr.iter().take(lim) {
                                    let t =
                                        item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                                    let s =
                                        item.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                    let u = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                                    if !t.is_empty() && !s.is_empty() {
                                        results.push(SearchHit {
                                            title: truncate_chars(&collapse_whitespace(t), 120),
                                            snippet: truncate_chars(&collapse_whitespace(s), 260),
                                            url: u.to_string(),
                                            source: "searxng".to_string(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if results.len() >= lim {
                results.truncate(lim);
                return results;
            }
        }
    }

    // Default zero-config primary: Bing RSS (open XML, zero CAPTCHA, strong Chinese support)
    if results.len() < lim {
        match client
            .get("https://www.bing.com/search")
            .query(&[("format", "rss"), ("q", q)])
            .header(USER_AGENT, BROWSER_UA)
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            Ok(resp) if resp.status() == reqwest::StatusCode::OK => {
                if let Ok(xml) = text_capped(resp, MAX_SEARCH_BYTES).await {
                    let parsed = parse_bing_rss_items(&xml, lim.saturating_sub(results.len()));
                    results.extend(parsed);
                }
            }
            Ok(resp) => debug!("Bing RSS returned HTTP {}", resp.status().as_u16()),
            Err(e) => debug!("Bing RSS request failed: {e}"),
        }
    }

    // Fallback: DuckDuckGo Lite (open HTML, zero CAPTCHA)
    if results.is_empty() {
        match client
            .get("https://lite.duckduckgo.com/lite/")
            .query(&[("q", q)])
            .header(USER_AGENT, BROWSER_UA)
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            Ok(resp) if resp.status() == reqwest::StatusCode::OK => {
                if let Ok(html) = text_capped(resp, MAX_SEARCH_BYTES).await {
                    results.extend(parse_ddg_lite_hits(&html, lim));
                }
            }
            Ok(resp) => debug!("DDG Lite returned HTTP {}", resp.status().as_u16()),
            Err(e) => debug!("DDG Lite request failed: {e}"),
        }
    }

    results.truncate(lim);
    results
}
