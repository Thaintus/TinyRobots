use std::time::Duration;

use chrono::{Datelike, Duration as ChronoDuration, TimeZone, Utc};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION};
use reqwest::Client;
use serde_json::{json, Value};
use url::Url;

use crate::formatter::{format_local_time, get_zone};
use crate::llm::protocols::{extract_error_message, merge_extra_headers, openai_endpoint};
use crate::llm::{validate_base_url, validate_protocol};
use crate::models::{truncate_chars, LLMProvider};

fn to_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

pub fn format_money(amount: Option<f64>, currency: &str) -> String {
    let Some(a) = amount else {
        return "-".to_string();
    };
    let upper = currency.to_ascii_uppercase();
    let sym = if upper == "CNY" || upper == "RMB" {
        "¥".to_string()
    } else if upper == "USD" {
        "$".to_string()
    } else {
        format!("{currency} ")
    };
    if a.abs() > 0.0 && a.abs() < 0.01 {
        format!("{sym}{a:.4}")
    } else {
        format!("{sym}{a:.2}")
    }
}

fn unsup(checked_at: &str, summary: impl Into<String>, detail: impl Into<String>) -> Value {
    json!({
        "ok": true,
        "supported": false,
        "currency": "",
        "used": Value::Null,
        "total": Value::Null,
        "remaining": Value::Null,
        "unlimited": false,
        "summary": summary.into(),
        "detail": detail.into(),
        "checked_at": checked_at,
    })
}

pub async fn fetch_provider_quota(
    client: &Client,
    provider: &LLMProvider,
    tz_name: &str,
    timeout_seconds: f64,
) -> Value {
    let checked_at = format_local_time(Utc::now(), tz_name).replace(" (北京时间)", "");
    let base = match validate_base_url(&provider.base_url) {
        Ok(b) => b,
        Err(e) => return unsup(&checked_at, "Base URL 无效", e.to_string()),
    };
    let Ok(parsed) = Url::parse(&base) else {
        return unsup(&checked_at, "Base URL 无效", "");
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let origin = match parsed.port() {
        Some(port) => format!(
            "{}://{}:{port}",
            parsed.scheme(),
            parsed.host_str().unwrap_or("")
        ),
        None => format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or("")),
    };
    let protocol = match validate_protocol(&provider.protocol) {
        Ok(p) => p,
        Err(e) => return unsup(&checked_at, "协议类型无效", e.to_string()),
    };
    let key = provider.api_key.trim();

    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]") && key.is_empty() {
        return unsup(
            &checked_at,
            "本地模型无云端额度",
            "上方已实时记录本机请求与 Token 消耗。",
        );
    }
    if host == "generativelanguage.googleapis.com" {
        return unsup(
            &checked_at,
            "Gemini 官方 API 不提供余额查询接口",
            "请前往 Google AI Studio 查看配额，本机已实时统计 Token 消耗。",
        );
    }
    if host == "api.anthropic.com" {
        return unsup(
            &checked_at,
            "Anthropic 官方 API 不支持普通 Key 查余额",
            "请前往 console.anthropic.com 查看账单，本机已实时统计 Token 消耗。",
        );
    }
    if key.is_empty() {
        return unsup(
            &checked_at,
            "未配置 API Key，无法查询上游额度",
            "请先填写 API Key 后重试。",
        );
    }

    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if let Ok(auth_v) = HeaderValue::from_str(&format!("Bearer {key}")) {
        headers.insert(AUTHORIZATION, auth_v);
    }
    merge_extra_headers(&mut headers, &provider.extra_headers, false);
    let timeout = Duration::from_secs_f64(timeout_seconds.max(2.0));

    let req_res = run_quota_probe(
        client,
        &origin,
        &base,
        &host,
        &protocol,
        key,
        headers,
        tz_name,
        timeout,
        &checked_at,
    )
    .await;

    match req_res {
        Ok(val) => val,
        Err(QuotaProbeErr::Timeout) => unsup(
            &checked_at,
            "查询上游额度超时",
            format!("超过 {timeout_seconds:.0}s 未响应"),
        ),
        Err(QuotaProbeErr::Other(msg)) => {
            unsup(&checked_at, "查询上游额度失败", truncate_chars(&msg, 180))
        }
    }
}

enum QuotaProbeErr {
    Timeout,
    Other(String),
}

impl From<reqwest::Error> for QuotaProbeErr {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            QuotaProbeErr::Timeout
        } else {
            QuotaProbeErr::Other(e.to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_quota_probe(
    client: &Client,
    origin: &str,
    base: &str,
    host: &str,
    protocol: &str,
    key: &str,
    headers: HeaderMap,
    tz_name: &str,
    timeout: Duration,
    checked_at: &str,
) -> Result<Value, QuotaProbeErr> {
    // 1. Official OpenAI
    if host == "api.openai.com" {
        if !key.starts_with("sk-admin-") {
            return Ok(unsup(
                checked_at,
                "OpenAI 普通项目 Key 无账单查询权限",
                "官方仅允许管理员 Key（sk-admin-…）调用 /v1/organization/costs；请在 platform.openai.com/usage 查看美元账单，上方已实时统计本机 Token 消耗。",
            ));
        }
        let tz = get_zone(tz_name);
        let now_local = Utc::now().with_timezone(&tz);
        let month_naive = now_local
            .date_naive()
            .with_day(1)
            .expect("day 1")
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let month_start_ts = tz
            .from_local_datetime(&month_naive)
            .earliest()
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| Utc::now().timestamp());

        let resp = client
            .get(format!("{origin}/v1/organization/costs"))
            .query(&[
                ("start_time", month_start_ts.to_string()),
                ("limit", "31".to_string()),
            ])
            .headers(headers)
            .timeout(timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        let text = crate::net::text_capped(resp, crate::net::TEXT_CAP).await?;
        if status >= 400 {
            return Ok(unsup(
                checked_at,
                format!("OpenAI 账单查询失败 ({status})"),
                extract_error_message(status, &text),
            ));
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
        let mut used = 0.0;
        if let Some(arr) = data.get("data").and_then(|v| v.as_array()) {
            for bucket in arr {
                if let Some(results) = bucket.get("results").and_then(|v| v.as_array()) {
                    for item in results {
                        if let Some(v) = item.get("amount").and_then(|a| to_f64(a.get("value"))) {
                            used += v;
                        }
                    }
                }
            }
        }
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "USD",
            "used": round4(used),
            "total": Value::Null,
            "remaining": Value::Null,
            "unlimited": false,
            "summary": format!("本月已用 {}", format_money(Some(used), "USD")),
            "detail": "来自 OpenAI Organization Costs API（本月累计）",
            "checked_at": checked_at,
        }));
    }

    // 2. OpenRouter
    if host.ends_with("openrouter.ai") {
        let resp = client
            .get(format!("{origin}/api/v1/credits"))
            .headers(headers.clone())
            .timeout(timeout)
            .send()
            .await?;
        if resp.status().as_u16() == 200 {
            let text = crate::net::text_capped(resp, crate::net::TEXT_CAP).await?;
            if let Ok(data) = serde_json::from_str::<Value>(&text) {
                if let Some(d) = data.get("data").and_then(|v| v.as_object()) {
                    let total = to_f64(d.get("total_credits"));
                    let used = to_f64(d.get("total_usage"));
                    if let (Some(t), Some(u)) = (total, used) {
                        let rem = (t - u).max(0.0);
                        return Ok(json!({
                            "ok": true,
                            "supported": true,
                            "currency": "USD",
                            "used": round4(u),
                            "total": round4(t),
                            "remaining": round4(rem),
                            "unlimited": false,
                            "summary": format!(
                                "已用 {} / {}（余 {}）",
                                format_money(Some(u), "USD"),
                                format_money(Some(t), "USD"),
                                format_money(Some(rem), "USD"),
                            ),
                            "detail": "来自 OpenRouter /api/v1/credits",
                            "checked_at": checked_at,
                        }));
                    }
                }
            }
        }
        let resp2 = client
            .get(format!("{origin}/api/v1/auth/key"))
            .headers(headers)
            .timeout(timeout)
            .send()
            .await?;
        let st2 = resp2.status().as_u16();
        let text2 = crate::net::text_capped(resp2, crate::net::TEXT_CAP).await?;
        if st2 >= 400 {
            return Ok(unsup(
                checked_at,
                format!("OpenRouter 额度查询失败 ({st2})"),
                extract_error_message(st2, &text2),
            ));
        }
        let data2: Value =
            serde_json::from_str(&text2).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
        let d2 = data2.get("data");
        let used = d2.and_then(|o| to_f64(o.get("usage")));
        let limit = d2.and_then(|o| to_f64(o.get("limit")));
        let mut rem = d2.and_then(|o| to_f64(o.get("limit_remaining")));
        if rem.is_none() {
            if let (Some(l), Some(u)) = (limit, used) {
                rem = Some((l - u).max(0.0));
            }
        }
        let summary = if limit.is_some() {
            format!(
                "已用 {} / {}（余 {}）",
                format_money(used, "USD"),
                format_money(limit, "USD"),
                format_money(rem, "USD")
            )
        } else {
            format!("已用 {}（无 Key 限额）", format_money(used, "USD"))
        };
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "USD",
            "used": used.map(round4),
            "total": limit.map(round4),
            "remaining": rem.map(round4),
            "unlimited": limit.is_none(),
            "summary": summary,
            "detail": "来自 OpenRouter /api/v1/auth/key",
            "checked_at": checked_at,
        }));
    }

    // 3. DeepSeek
    if host == "api.deepseek.com" {
        let resp = client
            .get(format!("{origin}/user/balance"))
            .headers(headers)
            .timeout(timeout)
            .send()
            .await?;
        let st = resp.status().as_u16();
        let text = crate::net::text_capped(resp, crate::net::TEXT_CAP).await?;
        if st >= 400 {
            return Ok(unsup(
                checked_at,
                format!("DeepSeek 余额查询失败 ({st})"),
                extract_error_message(st, &text),
            ));
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
        if let Some(infos) = data.get("balance_infos").and_then(|v| v.as_array()) {
            if let Some(first) = infos.first().and_then(|v| v.as_object()) {
                let cur = first
                    .get("currency")
                    .and_then(|v| v.as_str())
                    .unwrap_or("CNY")
                    .to_string();
                let bal = to_f64(first.get("total_balance"));
                let parts: Vec<String> = infos
                    .iter()
                    .filter_map(|x| {
                        let obj = x.as_object()?;
                        let b = to_f64(obj.get("total_balance"))?;
                        let c = obj
                            .get("currency")
                            .and_then(|v| v.as_str())
                            .unwrap_or("CNY");
                        Some(format_money(Some(b), c))
                    })
                    .collect();
                let summary = if parts.is_empty() {
                    "余额信息为空".to_string()
                } else {
                    format!("可用余额 {}", parts.join(" / "))
                };
                return Ok(json!({
                    "ok": true,
                    "supported": true,
                    "currency": cur,
                    "used": Value::Null,
                    "total": Value::Null,
                    "remaining": bal.map(round4),
                    "unlimited": false,
                    "summary": summary,
                    "detail": "来自 DeepSeek /user/balance（接口仅返回剩余余额）",
                    "checked_at": checked_at,
                }));
            }
        }
        return Ok(unsup(checked_at, "DeepSeek 未返回余额明细", ""));
    }

    // 4. Moonshot Kimi
    if host.ends_with("moonshot.cn") {
        let resp = client
            .get(format!("{origin}/v1/users/me/balance"))
            .headers(headers)
            .timeout(timeout)
            .send()
            .await?;
        let st = resp.status().as_u16();
        let text = crate::net::text_capped(resp, crate::net::TEXT_CAP).await?;
        if st >= 400 {
            return Ok(unsup(
                checked_at,
                format!("Moonshot 余额查询失败 ({st})"),
                extract_error_message(st, &text),
            ));
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
        let bal = data
            .get("data")
            .and_then(|d| to_f64(d.get("available_balance")));
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "CNY",
            "used": Value::Null,
            "total": Value::Null,
            "remaining": bal.map(round4),
            "unlimited": false,
            "summary": format!("可用余额 {}", format_money(bal, "CNY")),
            "detail": "来自 Moonshot /v1/users/me/balance",
            "checked_at": checked_at,
        }));
    }

    // 5. SiliconFlow
    if host.ends_with("siliconflow.cn") {
        let resp = client
            .get(format!("{origin}/v1/user/info"))
            .headers(headers)
            .timeout(timeout)
            .send()
            .await?;
        let st = resp.status().as_u16();
        let text = crate::net::text_capped(resp, crate::net::TEXT_CAP).await?;
        if st >= 400 {
            return Ok(unsup(
                checked_at,
                format!("硅基流动余额查询失败 ({st})"),
                extract_error_message(st, &text),
            ));
        }
        let data: Value =
            serde_json::from_str(&text).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
        let total_bal = data
            .get("data")
            .and_then(|d| to_f64(d.get("totalBalance")).or_else(|| to_f64(d.get("balance"))));
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "CNY",
            "used": Value::Null,
            "total": Value::Null,
            "remaining": total_bal.map(round4),
            "unlimited": false,
            "summary": format!("可用余额 {}", format_money(total_bal, "CNY")),
            "detail": "来自 SiliconFlow /v1/user/info",
            "checked_at": checked_at,
        }));
    }

    // 6. Generic OneAPI / NewAPI / VoAPI relay billing endpoints
    if protocol != "openai" && protocol != "openai_responses" {
        return Ok(unsup(
            checked_at,
            "该协议接口暂不支持自动查余额",
            "请在供应商控制台查看，本机已实时统计 Token 消耗。",
        ));
    }

    let sub_url = openai_endpoint(base, "/dashboard/billing/subscription")
        .map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
    let sub_resp = client
        .get(&sub_url)
        .headers(headers.clone())
        .timeout(timeout)
        .send()
        .await?;
    let sub_st = sub_resp.status().as_u16();
    let sub_text = crate::net::text_capped(sub_resp, crate::net::TEXT_CAP).await?;
    if sub_st >= 400 {
        return Ok(unsup(
            checked_at,
            "该接口未开放标准余额查询",
            format!(
                "尝试 /dashboard/billing/subscription 返回 HTTP {sub_st}；请前往供应商后台查看，本机已实时统计 Token 消耗。"
            ),
        ));
    }
    let sub_data: Value =
        serde_json::from_str(&sub_text).map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
    let Some(sub_obj) = sub_data.as_object() else {
        return Ok(unsup(checked_at, "该接口余额响应格式不受支持", ""));
    };
    let hard_limit = to_f64(sub_obj.get("hard_limit_usd"))
        .or_else(|| to_f64(sub_obj.get("system_hard_limit_usd")));
    let unlimited = sub_obj
        .get("unlimited_quota")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || hard_limit.map(|h| h >= 1e7).unwrap_or(false);

    let today = Utc::now().date_naive();
    let start_date = (today - ChronoDuration::days(90))
        .format("%Y-%m-%d")
        .to_string();
    let end_date = (today + ChronoDuration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let usage_url = openai_endpoint(base, "/dashboard/billing/usage")
        .map_err(|e| QuotaProbeErr::Other(e.to_string()))?;
    let usage_resp = client
        .get(&usage_url)
        .query(&[("start_date", start_date), ("end_date", end_date)])
        .headers(headers)
        .timeout(timeout)
        .send()
        .await?;
    let mut used_usd: Option<f64> = None;
    if usage_resp.status().as_u16() == 200 {
        let u_text = crate::net::text_capped(usage_resp, crate::net::TEXT_CAP).await?;
        if let Ok(u_data) = serde_json::from_str::<Value>(&u_text) {
            if let Some(raw_cents) = to_f64(u_data.get("total_usage")) {
                used_usd = Some(raw_cents / 100.0);
            }
        }
    }

    if unlimited {
        let summary = match used_usd {
            Some(u) => format!("已用 {}（无限额度）", format_money(Some(u), "USD")),
            None => "无限额度".to_string(),
        };
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "USD",
            "used": used_usd.map(round4),
            "total": Value::Null,
            "remaining": Value::Null,
            "unlimited": true,
            "summary": summary,
            "detail": "来自中转站 /v1/dashboard/billing 接口",
            "checked_at": checked_at,
        }));
    }

    if let Some(hl) = hard_limit {
        let rem = used_usd.map(|u| (hl - u).max(0.0));
        let summary = if used_usd.is_some() {
            format!(
                "已用 {} / {}（余 {}）",
                format_money(used_usd, "USD"),
                format_money(Some(hl), "USD"),
                format_money(rem, "USD")
            )
        } else {
            format!("总额度 {}", format_money(Some(hl), "USD"))
        };
        return Ok(json!({
            "ok": true,
            "supported": true,
            "currency": "USD",
            "used": used_usd.map(round4),
            "total": round4(hl),
            "remaining": rem.map(round4),
            "unlimited": false,
            "summary": summary,
            "detail": "来自中转站 /v1/dashboard/billing 接口",
            "checked_at": checked_at,
        }));
    }

    Ok(unsup(checked_at, "该接口未返回可识别的额度字段", ""))
}
