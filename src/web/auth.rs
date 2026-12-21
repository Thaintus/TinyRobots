use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::header::COOKIE;
use axum::http::HeaderMap;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use lru::LruCache;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const SESSION_COOKIE_NAME: &str = "rm_session";

type HmacSha256 = Hmac<Sha256>;

pub fn derive_signing_key(admin_password: &str, install_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(install_secret.as_bytes());
    hasher.update(b":");
    hasher.update(admin_password.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn create_session_token_with_key(
    signing_key: &[u8; 32],
    ttl_seconds: u64,
    now_secs: Option<i64>,
) -> String {
    let ts = now_secs.unwrap_or_else(unix_now_secs);
    let exp = ts + ttl_seconds.max(60) as i64;
    let payload = format!("v1.{exp}");
    let mut mac = HmacSha256::new_from_slice(signing_key).expect("HMAC accepts any key size");
    mac.update(payload.as_bytes());
    let sig = mac.finalize().into_bytes();
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig);
    format!("v1.{exp}.{sig_b64}")
}

pub fn create_session_token(
    admin_password: &str,
    install_secret: &str,
    ttl_seconds: u64,
    now_secs: Option<i64>,
) -> String {
    let key = derive_signing_key(admin_password, install_secret);
    create_session_token_with_key(&key, ttl_seconds, now_secs)
}

pub fn verify_session_token_with_key(
    token: Option<&str>,
    signing_key: &[u8; 32],
    now_secs: Option<i64>,
) -> bool {
    let Some(tok) = token else {
        return false;
    };
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((ver, rest)) = trimmed.split_once('.') else {
        return false;
    };
    if ver != "v1" {
        return false;
    }
    let Some((exp_str, sig_part)) = rest.split_once('.') else {
        return false;
    };
    if sig_part.contains('.') || sig_part.is_empty() {
        return false;
    }
    let Ok(exp) = exp_str.parse::<i64>() else {
        return false;
    };
    let ts = now_secs.unwrap_or_else(unix_now_secs);
    if exp < ts {
        return false;
    }
    let payload_slice = &trimmed[..ver.len() + 1 + exp_str.len()];
    let mut mac = HmacSha256::new_from_slice(signing_key).expect("HMAC accepts any key size");
    mac.update(payload_slice.as_bytes());
    let expected_sig = mac.finalize().into_bytes();
    let expected_b64 = URL_SAFE_NO_PAD.encode(expected_sig);
    constant_time_str_eq(&expected_b64, sig_part)
}

pub fn verify_session_token(
    token: Option<&str>,
    admin_password: &str,
    install_secret: &str,
    now_secs: Option<i64>,
) -> bool {
    if admin_password.is_empty() {
        return false;
    }
    let key = derive_signing_key(admin_password, install_secret);
    verify_session_token_with_key(token, &key, now_secs)
}

pub fn check_password(expected: &str, provided: &str) -> bool {
    if expected.is_empty() || provided.is_empty() {
        return false;
    }
    constant_time_str_eq(expected, provided)
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    bool::from(ab.ct_eq(bb))
}

pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.trim() == name {
                    let trimmed = v.trim().trim_matches('"');
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }
    None
}

pub struct LoginRateLimiter {
    max_failures: usize,
    window: Duration,
    failures: LruCache<String, VecDeque<Instant>>,
}

impl LoginRateLimiter {
    pub fn new(max_failures: usize, window_seconds: u64, max_ips: usize) -> Self {
        Self {
            max_failures: max_failures.max(1),
            window: Duration::from_secs(window_seconds.max(1)),
            failures: LruCache::new(NonZeroUsize::new(max_ips.max(64)).expect("non-zero")),
        }
    }

    fn prune(&mut self, ip: &str, now: Instant) {
        let empty = if let Some(bucket) = self.failures.get_mut(ip) {
            while let Some(&front) = bucket.front() {
                if now.duration_since(front) >= self.window {
                    bucket.pop_front();
                } else {
                    break;
                }
            }
            bucket.is_empty()
        } else {
            false
        };
        if empty {
            self.failures.pop(ip);
        }
    }

    pub fn retry_after_seconds(&mut self, ip: &str) -> u64 {
        let now = Instant::now();
        self.prune(ip, now);
        let Some(bucket) = self.failures.get(ip) else {
            return 0;
        };
        if bucket.len() < self.max_failures {
            return 0;
        }
        let oldest = bucket[0];
        let elapsed = now.duration_since(oldest);
        self.window.saturating_sub(elapsed).as_secs().max(1)
    }

    pub fn record_failure(&mut self, ip: &str) {
        let now = Instant::now();
        self.prune(ip, now);
        if let Some(bucket) = self.failures.get_mut(ip) {
            bucket.push_back(now);
        } else {
            let mut q = VecDeque::new();
            q.push_back(now);
            self.failures.put(ip.to_string(), q);
        }
    }

    pub fn reset(&mut self, ip: &str) {
        self.failures.pop(ip);
    }
}
