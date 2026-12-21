use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use lru::LruCache;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use rand::seq::SliceRandom;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, LOCATION, USER_AGENT};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::media::{detect_image_mime_magic, is_disallowed_ip_host};
use crate::models::{
    collapse_whitespace, normalize_meme_tags, truncate_chars, MEME_MAX_FILE_BYTES,
};

pub const MEMECUB_SEARCH_URL: &str = "https://memecub.com/api/v1/search";
pub const BQB_CONTENTS_URL: &str = "https://api.github.com/repos/zhaoolee/ChineseBQB/contents";

const SUPPORTED_IMG_EXTS: &[&str] = &[".gif", ".jpg", ".jpeg", ".png", ".webp"];
const SUPPORTED_IMG_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
const QQ_PREFERRED_EXTS: &[&str] = &[".gif", ".jpg", ".jpeg", ".png"];

const ALLOWED_EXACT_HOSTS: &[&str] = &[
    "memecub.com",
    "www.memecub.com",
    "gpic.code-nav.cn",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "media.githubusercontent.com",
    "cdn.jsdelivr.net",
    "fastly.jsdelivr.net",
];
const ALLOWED_HOST_SUFFIXES: &[&str] = &[".memecub.com", ".code-nav.cn", ".githubusercontent.com"];
const BQB_SKIP_DIRS: &[&str] = &[
    ".github", ".git", "assets", "content", "docs", "layouts", "public", "scripts", "site",
    "static", "themes",
];

const MEMECUB_CACHE_TTL: Duration = Duration::from_secs(600);
const MEMECUB_429_COOLDOWN: Duration = Duration::from_secs(1800);
const BQB_CATS_TTL: Duration = Duration::from_secs(21_600);
const BQB_ITEMS_TTL: Duration = Duration::from_secs(7200);
const APPROVED_URL_TTL: Duration = Duration::from_secs(7200);

#[derive(Debug, Error)]
#[error("{message}")]
pub struct RemoteMemeError {
    pub message: String,
    pub status_code: u16,
}

impl RemoteMemeError {
    pub fn new(message: impl Into<String>, status_code: u16) -> Self {
        Self {
            message: message.into(),
            status_code,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteMemeItem {
    pub url: String,
    pub title: String,
    pub filename: String,
    pub tags: String,
    pub source: String,
    pub kind: String,
    pub size_bytes: i64,
}

impl RemoteMemeItem {
    pub fn to_public_value(&self) -> Value {
        let encoded = utf8_percent_encode(&self.url, NON_ALPHANUMERIC).to_string();
        json!({
            "url": self.url,
            "preview_url": format!("/api/memes/remote/preview?url={encoded}"),
            "title": self.title,
            "filename": self.filename,
            "tags": self.tags,
            "source": self.source,
            "kind": self.kind,
            "size_bytes": self.size_bytes,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BqbCategory {
    pub name: String,
    pub label: String,
    pub tag_name: String,
}

#[derive(Debug, Clone)]
pub struct MemeSourceEndpoints {
    pub memecub_url: String,
    pub bqb_contents_url: String,
    pub skip_ssrf_for_test: bool,
}

impl Default for MemeSourceEndpoints {
    fn default() -> Self {
        Self {
            memecub_url: MEMECUB_SEARCH_URL.to_string(),
            bqb_contents_url: BQB_CONTENTS_URL.to_string(),
            skip_ssrf_for_test: false,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GhContentEntry {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<i64>,
    #[serde(default)]
    download_url: Option<String>,
}

type MemeCubCacheKey = (String, String, usize, String);
type MemeCubCacheVal = (Instant, Arc<Vec<RemoteMemeItem>>);
type BqbCatsCacheVal = (Instant, Arc<Vec<BqbCategory>>);
type BqbItemsCacheVal = (Instant, Arc<Vec<RemoteMemeItem>>);

pub struct RemoteMemeClient {
    http: Client,
    endpoints: MemeSourceEndpoints,
    memecub_cache: Mutex<LruCache<MemeCubCacheKey, MemeCubCacheVal>>,
    memecub_cooldown: Mutex<HashMap<String, Instant>>,
    bqb_cats_cache: Mutex<Option<BqbCatsCacheVal>>,
    bqb_items_cache: Mutex<LruCache<String, BqbItemsCacheVal>>,
    approved_urls: Mutex<LruCache<String, Instant>>,
}

impl RemoteMemeClient {
    pub fn new(http: Client) -> Self {
        Self::with_endpoints(http, MemeSourceEndpoints::default())
    }

    pub fn with_endpoints(http: Client, endpoints: MemeSourceEndpoints) -> Self {
        Self {
            http,
            endpoints,
            memecub_cache: Mutex::new(LruCache::new(NonZeroUsize::new(32).unwrap())),
            memecub_cooldown: Mutex::new(HashMap::new()),
            bqb_cats_cache: Mutex::new(None),
            bqb_items_cache: Mutex::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
            approved_urls: Mutex::new(LruCache::new(NonZeroUsize::new(500).unwrap())),
        }
    }

    fn key_bucket(api_key: &str) -> String {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            "anon".to_string()
        } else {
            let h = hex::encode(Sha256::digest(trimmed.as_bytes()));
            h[..12].to_string()
        }
    }

    pub fn get_memecub_cooldown_seconds(&self, api_key: &str) -> u64 {
        let bucket = Self::key_bucket(api_key);
        let mut map = self
            .memecub_cooldown
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(until) = map.get(&bucket) {
            if *until > now {
                return until.duration_since(now).as_secs().max(1);
            }
            map.remove(&bucket);
        }
        0
    }

    fn approve_urls<'a>(&self, urls: impl IntoIterator<Item = &'a str>) {
        let mut cache = self.approved_urls.lock().unwrap_or_else(|e| e.into_inner());
        let exp = Instant::now() + APPROVED_URL_TTL;
        for url in urls {
            cache.put(url.to_string(), exp);
        }
    }

    fn is_approved_url(&self, raw_url: &str) -> bool {
        let Ok(parsed) = Url::parse(raw_url) else {
            return false;
        };
        if !self.endpoints.skip_ssrf_for_test && parsed.scheme() != "https" {
            return false;
        }
        let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
            return false;
        };
        if ALLOWED_EXACT_HOSTS.contains(&host.as_str())
            || ALLOWED_HOST_SUFFIXES.iter().any(|s| host.ends_with(s))
        {
            return true;
        }
        let mut cache = self.approved_urls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(exp) = cache.get(raw_url) {
            if *exp > Instant::now() {
                return true;
            }
            cache.pop(raw_url);
        }
        false
    }

    pub async fn search_memecub(
        &self,
        query: &str,
        api_key: &str,
        limit: usize,
        min_size: usize,
        kind: &str,
        timeout_secs: f64,
    ) -> Result<Vec<RemoteMemeItem>, RemoteMemeError> {
        let clean_q = truncate_chars(&collapse_whitespace(query), 60);
        if clean_q.is_empty() {
            return Err(RemoteMemeError::new("请输入表情包搜索关键词", 400));
        }
        let lim = limit.clamp(1, 36);
        let clean_kind = match kind.trim().to_ascii_lowercase().as_str() {
            "gif" | "meme" | "emoji" | "sticker" => kind.trim().to_ascii_lowercase(),
            _ => String::new(),
        };
        let bucket = Self::key_bucket(api_key);
        let ckey = (
            clean_q.to_lowercase(),
            bucket.clone(),
            lim,
            clean_kind.clone(),
        );

        {
            let mut cache = self.memecub_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((exp, items)) = cache.get(&ckey) {
                if *exp > Instant::now() {
                    let shared = Arc::clone(items);
                    drop(cache);
                    self.approve_urls(shared.iter().map(|it| it.url.as_str()));
                    return Ok((*shared).clone());
                }
                cache.pop(&ckey);
            }
        }

        let cd = self.get_memecub_cooldown_seconds(api_key);
        if cd > 0 {
            return Err(RemoteMemeError::new(
                format!("MemeCub 触发频率限制，冷却中（约 {cd} 秒后恢复）"),
                429,
            ));
        }

        let lim_s = lim.to_string();
        let min_s = min_size.to_string();
        let mut params = vec![
            ("q", clean_q.as_str()),
            ("limit", lim_s.as_str()),
            ("min_size", min_s.as_str()),
        ];
        if !clean_kind.is_empty() {
            params.push(("kind", clean_kind.as_str()));
        }

        let mut req = self
            .http
            .get(&self.endpoints.memecub_url)
            .query(&params)
            .header(USER_AGENT, "TinyRobots/0.2")
            .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)));
        if !api_key.trim().is_empty() {
            req = req.header(AUTHORIZATION, format!("Bearer {}", api_key.trim()));
        }

        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                RemoteMemeError::new("连接 MemeCub 超时", 504)
            } else {
                RemoteMemeError::new(format!("连接 MemeCub 失败：{e}"), 502)
            }
        })?;

        let status = resp.status().as_u16();
        if status == 429 {
            let mut map = self
                .memecub_cooldown
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(bucket, Instant::now() + MEMECUB_429_COOLDOWN);
            return Err(RemoteMemeError::new(
                "MemeCub 触发 429 频率限制，已自动冷却 30 分钟",
                429,
            ));
        }
        if status == 401 {
            return Err(RemoteMemeError::new("MemeCub API Key 无效或已过期", 401));
        }
        if status >= 400 {
            return Err(RemoteMemeError::new(
                format!("MemeCub 返回异常（HTTP {status}）"),
                502,
            ));
        }

        let payload: Value = crate::net::json_capped(resp, 512 * 1024)
            .await
            .ok_or_else(|| RemoteMemeError::new("MemeCub 返回了无效 JSON", 502))?;
        let arr = payload
            .get("data")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut seen = HashSet::new();
        let mut items = Vec::with_capacity(arr.len().min(lim));
        for raw in arr {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            let url = obj
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let scheme_ok = url.starts_with("https://")
                || (self.endpoints.skip_ssrf_for_test && url.starts_with("http://"));
            if !scheme_ok || !seen.insert(url.clone()) {
                continue;
            }
            let title = obj
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let it_kind = obj
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("meme")
                .trim()
                .to_ascii_lowercase();
            let tags = extract_memecub_tags(&title, &clean_q);
            let filename = safe_filename_from_url(&url, "image/png");
            items.push(RemoteMemeItem {
                url,
                title,
                filename,
                tags,
                source: "memecub".to_string(),
                kind: it_kind,
                size_bytes: obj.get("size").and_then(|v| v.as_i64()).unwrap_or(0),
            });
        }
        self.approve_urls(items.iter().map(|it| it.url.as_str()));

        let shared = Arc::new(items);
        {
            let mut cache = self.memecub_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.put(
                ckey,
                (Instant::now() + MEMECUB_CACHE_TTL, Arc::clone(&shared)),
            );
        }
        Ok(Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone()))
    }

    pub async fn fetch_online_meme_for_chat(
        &self,
        query: &str,
        api_key: &str,
    ) -> Option<(Vec<u8>, String, String, String)> {
        if self.get_memecub_cooldown_seconds(api_key) > 0 {
            return None;
        }
        let items = self
            .search_memecub(query, api_key, 8, 120, "", 8.0)
            .await
            .ok()?;
        if items.is_empty() {
            return None;
        }

        let mut preferred: Vec<RemoteMemeItem> = Vec::new();
        let mut rest: Vec<RemoteMemeItem> = Vec::new();
        for it in items {
            let low = it.url.to_ascii_lowercase();
            if QQ_PREFERRED_EXTS.iter().any(|e| low.ends_with(e))
                || matches!(it.kind.as_str(), "gif" | "meme")
            {
                preferred.push(it);
            } else {
                rest.push(it);
            }
        }
        preferred.extend(rest);
        preferred.truncate(5);
        let shuffle_n = preferred.len().min(4);
        preferred[..shuffle_n].shuffle(&mut rand::rng());

        for cand in preferred.into_iter().take(2) {
            if let Ok((raw, mime, fname)) = self
                .download_remote_image(&cand.url, &cand.filename, MEME_MAX_FILE_BYTES, 8.0)
                .await
            {
                return Some((raw, mime, fname, cand.tags));
            }
        }
        None
    }

    pub async fn list_bqb_categories(
        &self,
        refresh: bool,
    ) -> Result<Vec<BqbCategory>, RemoteMemeError> {
        let stale_copy = {
            let guard = self
                .bqb_cats_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((exp, cats)) = guard.as_ref() {
                if !refresh && *exp > Instant::now() {
                    return Ok((**cats).clone());
                }
                Some(Arc::clone(cats))
            } else {
                None
            }
        };

        let resp = self
            .http
            .get(&self.endpoints.bqb_contents_url)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "TinyRobots/0.2")
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    RemoteMemeError::new("拉取 ChineseBQB 分类超时", 504)
                } else {
                    RemoteMemeError::new(format!("拉取 ChineseBQB 分类失败：{e}"), 502)
                }
            })?;

        let status = resp.status().as_u16();
        if status == 403 || status == 429 {
            let txt = crate::net::text_capped(resp, 4 * 1024)
                .await
                .unwrap_or_default()
                .to_ascii_lowercase();
            if status == 429 || txt.contains("rate limit") {
                if let Some(stale) = stale_copy {
                    let mut guard = self
                        .bqb_cats_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *guard = Some((
                        Instant::now() + Duration::from_secs(600),
                        Arc::clone(&stale),
                    ));
                    return Ok((*stale).clone());
                }
                return Err(RemoteMemeError::new(
                    "GitHub API 触发频率限制，请稍后重试",
                    429,
                ));
            }
            return Err(RemoteMemeError::new("GitHub 返回 403 拒绝访问", 403));
        }
        if status >= 400 {
            return Err(RemoteMemeError::new(
                format!("ChineseBQB 接口异常（HTTP {status}）"),
                502,
            ));
        }

        let arr: Vec<GhContentEntry> = crate::net::json_capped(resp, 2 * 1024 * 1024)
            .await
            .ok_or_else(|| RemoteMemeError::new("ChineseBQB 返回无效 JSON", 502))?;

        static NUM_RE: OnceLock<Regex> = OnceLock::new();
        let num_re = NUM_RE.get_or_init(|| Regex::new(r"^(\d{2,4})([A-Za-z0-9-]*)_(.+)$").unwrap());

        let mut numbered: Vec<(u32, BqbCategory)> = Vec::new();
        let mut others: Vec<BqbCategory> = Vec::new();

        for entry in arr {
            if entry.kind.as_deref() != Some("dir") {
                continue;
            }
            let name = entry.name.as_deref().unwrap_or("").trim();
            if name.is_empty()
                || name.starts_with('.')
                || name.contains('/')
                || name.contains('\\')
                || name.contains("..")
                || BQB_SKIP_DIRS.contains(&name.to_ascii_lowercase().as_str())
            {
                continue;
            }
            if let Some(caps) = num_re.captures(name) {
                let code: u32 = caps[1].parse().unwrap_or(9999);
                let tail = caps[3].trim();
                let label = clean_bqb_label(tail);
                let tag_name = truncate_chars(&label, 24);
                numbered.push((
                    code,
                    BqbCategory {
                        name: name.to_string(),
                        label: if label.is_empty() {
                            name.to_string()
                        } else {
                            label
                        },
                        tag_name,
                    },
                ));
            } else if name.to_ascii_lowercase().contains("bqb") {
                let label = clean_bqb_label(name);
                let tag_name = truncate_chars(&label, 24);
                others.push(BqbCategory {
                    name: name.to_string(),
                    label: if label.is_empty() {
                        name.to_string()
                    } else {
                        label
                    },
                    tag_name,
                });
            }
        }
        numbered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        others.sort_by(|a, b| a.name.cmp(&b.name));
        let mut cats: Vec<BqbCategory> = numbered.into_iter().map(|(_, c)| c).collect();
        cats.extend(others);

        let shared = Arc::new(cats);
        {
            let mut guard = self
                .bqb_cats_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some((Instant::now() + BQB_CATS_TTL, Arc::clone(&shared)));
        }
        Ok(Arc::try_unwrap(shared).unwrap_or_else(|a| (*a).clone()))
    }

    pub async fn list_bqb_items(
        &self,
        category_dir: &str,
        query: &str,
        limit: usize,
        offset: usize,
        shuffle: bool,
        refresh: bool,
    ) -> Result<(Vec<RemoteMemeItem>, usize), RemoteMemeError> {
        let cat = category_dir.trim();
        if cat.is_empty()
            || cat.contains('/')
            || cat.contains('\\')
            || cat.contains("..")
            || cat.chars().any(|c| (c as u32) < 32)
        {
            return Err(RemoteMemeError::new("非法的表情包分类目录名", 400));
        }

        let stale_items = {
            let mut cache = self
                .bqb_items_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((exp, items)) = cache.get(cat) {
                if !refresh && *exp > Instant::now() {
                    Some((true, Arc::clone(items)))
                } else {
                    Some((false, Arc::clone(items)))
                }
            } else {
                None
            }
        };

        let all_items: Arc<Vec<RemoteMemeItem>> = if let Some((true, fresh)) = stale_items {
            fresh
        } else {
            let enc_cat = utf8_percent_encode(cat, NON_ALPHANUMERIC).to_string();
            let url = format!(
                "{}/{enc_cat}",
                self.endpoints.bqb_contents_url.trim_end_matches('/')
            );
            let resp = self
                .http
                .get(&url)
                .header(ACCEPT, "application/vnd.github+json")
                .header(USER_AGENT, "TinyRobots/0.2")
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        RemoteMemeError::new("拉取 ChineseBQB 列表超时", 504)
                    } else {
                        RemoteMemeError::new(format!("拉取 ChineseBQB 列表失败：{e}"), 502)
                    }
                })?;

            let status = resp.status().as_u16();
            if status == 404 {
                return Err(RemoteMemeError::new("该表情包分类不存在", 404));
            }
            if status == 403 || status == 429 {
                let txt = crate::net::text_capped(resp, 4 * 1024)
                    .await
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if status == 429 || txt.contains("rate limit") {
                    if let Some((_, stale)) = stale_items {
                        let mut cache = self
                            .bqb_items_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        cache.put(
                            cat.to_string(),
                            (
                                Instant::now() + Duration::from_secs(600),
                                Arc::clone(&stale),
                            ),
                        );
                        stale
                    } else {
                        return Err(RemoteMemeError::new(
                            "GitHub API 触发频率限制，请稍后重试",
                            429,
                        ));
                    }
                } else {
                    return Err(RemoteMemeError::new("GitHub 返回 403 拒绝访问", 403));
                }
            } else if status >= 400 {
                return Err(RemoteMemeError::new(
                    format!("ChineseBQB 返回异常（HTTP {status}）"),
                    502,
                ));
            } else {
                // Large 1,000-file CJK categories repeat percent-encoded paths 5× in GitHub API JSON (~2.6 MiB);
                // keep the full 8 MiB cap and deserialize directly into a 4-field struct to avoid ~12 MiB Value DOM.
                let arr: Vec<GhContentEntry> = crate::net::json_capped(resp, crate::net::TEXT_CAP)
                    .await
                    .ok_or_else(|| RemoteMemeError::new("ChineseBQB 返回无效 JSON", 502))?;
                let cat_tag = clean_bqb_label(cat);
                let mut parsed = Vec::with_capacity(arr.len());
                for entry in arr {
                    if entry.kind.as_deref() != Some("file") {
                        continue;
                    }
                    let fname = entry.name.as_deref().unwrap_or("").trim();
                    let low = fname.to_ascii_lowercase();
                    if !SUPPORTED_IMG_EXTS.iter().any(|ext| low.ends_with(ext)) {
                        continue;
                    }
                    let size = entry.size.unwrap_or(0);
                    if size > MEME_MAX_FILE_BYTES as i64 {
                        continue;
                    }
                    let dl_url = entry
                        .download_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!(
                                "https://raw.githubusercontent.com/zhaoolee/ChineseBQB/master/{}/{}",
                                utf8_percent_encode(cat, NON_ALPHANUMERIC),
                                utf8_percent_encode(fname, NON_ALPHANUMERIC)
                            )
                        });
                    let tags = extract_bqb_tags(fname, &cat_tag);
                    parsed.push(RemoteMemeItem {
                        url: dl_url,
                        title: fname.to_string(),
                        filename: fname.to_string(),
                        tags,
                        source: "chinesebqb".to_string(),
                        kind: if low.ends_with(".gif") { "gif" } else { "meme" }.to_string(),
                        size_bytes: size,
                    });
                }
                let shared = Arc::new(parsed);
                let mut cache = self
                    .bqb_items_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.put(
                    cat.to_string(),
                    (Instant::now() + BQB_ITEMS_TTL, Arc::clone(&shared)),
                );
                shared
            }
        };

        // Filter & paginate by index so only the final <= 48 items are cloned instead of all ~1,000
        let q_low = query.trim().to_lowercase();
        let mut indices: Vec<usize> = if q_low.is_empty() {
            (0..all_items.len()).collect()
        } else {
            all_items
                .iter()
                .enumerate()
                .filter(|(_, it)| {
                    it.tags.to_lowercase().contains(&q_low)
                        || it.filename.to_lowercase().contains(&q_low)
                        || it.title.to_lowercase().contains(&q_low)
                })
                .map(|(i, _)| i)
                .collect()
        };
        let total = indices.len();
        let lim = limit.clamp(1, 48);
        let page: Vec<RemoteMemeItem> = if shuffle {
            indices.shuffle(&mut rand::rng());
            indices
                .into_iter()
                .take(lim)
                .map(|i| all_items[i].clone())
                .collect()
        } else {
            indices
                .into_iter()
                .skip(offset)
                .take(lim)
                .map(|i| all_items[i].clone())
                .collect()
        };
        self.approve_urls(page.iter().map(|it| it.url.as_str()));
        Ok((page, total))
    }

    pub async fn download_remote_image(
        &self,
        raw_url: &str,
        filename: &str,
        max_bytes: usize,
        timeout_secs: f64,
    ) -> Result<(Vec<u8>, String, String), RemoteMemeError> {
        let initial = raw_url.trim();
        if !self.is_approved_url(initial) {
            return Err(RemoteMemeError::new("该图片域名不在允许列表中", 403));
        }

        let mut cur_url =
            Url::parse(initial).map_err(|_| RemoteMemeError::new("图片链接格式无效", 400))?;
        let mut final_resp = None;

        for hop in 0..4 {
            if !self.endpoints.skip_ssrf_for_test && cur_url.scheme() != "https" {
                return Err(RemoteMemeError::new("仅允许 HTTPS 远程图片链接", 403));
            }
            let host = cur_url.host_str().unwrap_or("");
            if !self.endpoints.skip_ssrf_for_test && is_disallowed_ip_host(host).await {
                return Err(RemoteMemeError::new("禁止访问内网或本地地址", 403));
            }

            let resp = self
                .http
                .get(cur_url.clone())
                .header(USER_AGENT, "TinyRobots/0.2")
                .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)))
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        RemoteMemeError::new("下载远程图片超时", 504)
                    } else {
                        RemoteMemeError::new(format!("下载远程图片失败：{e}"), 502)
                    }
                })?;

            if resp.status().is_redirection() {
                if hop >= 3 {
                    return Err(RemoteMemeError::new("远程图片重定向次数过多", 502));
                }
                let loc = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .unwrap_or("");
                if loc.is_empty() {
                    return Err(RemoteMemeError::new("远程图片重定向缺少目标地址", 502));
                }
                cur_url = cur_url
                    .join(loc)
                    .map_err(|_| RemoteMemeError::new("远程图片重定向地址无效", 502))?;
                continue;
            }
            if resp.status().as_u16() >= 400 {
                return Err(RemoteMemeError::new(
                    format!("远程图片返回 HTTP {}", resp.status().as_u16()),
                    502,
                ));
            }
            final_resp = Some(resp);
            break;
        }

        let resp = final_resp.ok_or_else(|| RemoteMemeError::new("下载远程图片失败", 502))?;
        if let Some(cl) = resp.content_length() {
            if cl as usize > max_bytes {
                return Err(RemoteMemeError::new(
                    format!("图片体积超过 {}MB 限制", max_bytes / (1024 * 1024)),
                    400,
                ));
            }
        }
        let hint = resp
            .content_length()
            .unwrap_or(0)
            .min(max_bytes as u64)
            .min(256 * 1024) as usize;
        let mut buf = Vec::with_capacity(hint);
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| RemoteMemeError::new(e.to_string(), 502))?;
            if buf.len() + chunk.len() > max_bytes {
                return Err(RemoteMemeError::new(
                    format!("图片体积超过 {}MB 限制", max_bytes / (1024 * 1024)),
                    400,
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        if buf.is_empty() {
            return Err(RemoteMemeError::new("远程图片内容为空", 502));
        }

        let mime = detect_image_mime_magic(&buf)
            .filter(|m| SUPPORTED_IMG_MIMES.contains(m))
            .ok_or_else(|| RemoteMemeError::new("仅支持 PNG / JPG / GIF / WEBP 表情包", 400))?;

        let final_name = safe_filename_from_url(
            if !filename.trim().is_empty() {
                filename
            } else {
                cur_url.as_str()
            },
            mime,
        );
        Ok((buf, mime.to_string(), final_name))
    }
}

fn clean_bqb_label(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if let Some((_, tail)) = s.split_once('_') {
        if !tail.trim().is_empty() {
            s = tail.trim().to_string();
        }
    }
    let stripped: String = s
        .chars()
        .filter(|c| !matches!(*c as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F))
        .collect();
    let trimmed = stripped.trim();
    let no_bqb = trimmed
        .strip_suffix("BQB")
        .or_else(|| trimmed.strip_suffix("bqb"))
        .unwrap_or(trimmed);
    no_bqb
        .trim_matches(|c: char| c == '_' || c == '-' || c == ' ')
        .to_string()
}

pub fn extract_memecub_tags(title: &str, query: &str) -> String {
    static SEP_RE: OnceLock<Regex> = OnceLock::new();
    let sep = SEP_RE.get_or_init(|| Regex::new(r"[\[\]【】()（）|/_]+").unwrap());
    let mut parts: Vec<String> = Vec::new();
    for piece in sep.split(title) {
        let t = piece
            .trim()
            .trim_matches(|c: char| " \"'“”‘’#.,，。!！?？:：-".contains(c));
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    for tok in query.split_whitespace() {
        let t = tok.trim();
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    normalize_meme_tags(&parts.join(", "))
}

pub fn extract_bqb_tags(filename: &str, category_tag: &str) -> String {
    static SPLIT_RE: OnceLock<Regex> = OnceLock::new();
    static LEAD_NUM_RE: OnceLock<Regex> = OnceLock::new();
    static TRAIL_NUM_RE: OnceLock<Regex> = OnceLock::new();
    let stem = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(filename);
    let cleaned: String = stem
        .chars()
        .filter(|c| !matches!(*c as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F))
        .collect();
    let split = SPLIT_RE.get_or_init(|| Regex::new(r"[-_—|]+").unwrap());
    let lead_num = LEAD_NUM_RE.get_or_init(|| Regex::new(r"^\d{2,}").unwrap());
    let trail_num = TRAIL_NUM_RE.get_or_init(|| Regex::new(r"\d{4,}$").unwrap());
    let mut out = Vec::new();
    for part in split.split(&cleaned) {
        let p = lead_num.replace(part.trim(), "");
        let p = trail_num.replace(&p, "");
        let p = p.trim();
        if p.is_empty()
            || p.chars().all(|c| c.is_ascii_hexdigit()) && p.len() >= 6
            || p.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        out.push(p.to_string());
    }
    if !category_tag.trim().is_empty() {
        out.push(category_tag.trim().to_string());
    }
    normalize_meme_tags(&out.join(", "))
}

fn safe_filename_from_url(raw: &str, mime: &str) -> String {
    let ext = match mime {
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".png",
    };
    let tail = Url::parse(raw)
        .ok()
        .and_then(|u| u.path_segments()?.next_back().map(str::to_string))
        .unwrap_or_else(|| raw.rsplit(['/', '\\']).next().unwrap_or("meme").to_string());
    let sanitized: String = tail
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut base = truncate_chars(sanitized.trim(), 110);
    if base.is_empty() {
        base = "meme".to_string();
    }
    let low = base.to_ascii_lowercase();
    if !SUPPORTED_IMG_EXTS.iter().any(|e| low.ends_with(e)) {
        base.push_str(ext);
    }
    truncate_chars(&base, 120)
}
