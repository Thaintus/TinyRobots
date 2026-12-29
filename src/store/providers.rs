use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::Value;

use crate::formatter::get_zone;
use crate::models::{
    iso_utc, normalize_model_thinking, normalize_thinking_effort, now_iso_utc, truncate_chars,
    ChatSettings, LLMProvider, ModelUsageEntry, ProviderUsageSummary, TodayUsageStats,
    DEFAULT_IMAGE_MODEL, DEFAULT_STT_MODEL, DEFAULT_SYSTEM_PROMPT, DEFAULT_TTS_MODEL,
    DEFAULT_TTS_VOICE,
};
use crate::store::{Store, StoreError, StoreResult};

fn normalize_models_list(model: &str, models: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let m_clean = model.trim();
    if !m_clean.is_empty() {
        out.push(m_clean.to_string());
    }
    for item in models {
        let s = item.trim();
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    }
    out
}

fn row_to_provider(r: &Row<'_>) -> rusqlite::Result<LLMProvider> {
    let models_raw: String = r.get("models_json")?;
    let headers_raw: String = r.get("extra_headers_json")?;
    let mt_raw: String = r.get("model_thinking_json")?;
    let quota_raw: String = r.get("last_quota_json")?;

    let models: Vec<String> = serde_json::from_str(&models_raw).unwrap_or_default();
    let extra_headers: HashMap<String, String> =
        serde_json::from_str(&headers_raw).unwrap_or_default();
    let mt_parsed: HashMap<String, String> = serde_json::from_str(&mt_raw).unwrap_or_default();
    let last_quota: Option<Value> = if quota_raw.trim().is_empty() {
        None
    } else {
        serde_json::from_str(&quota_raw).ok()
    };

    let model: String = r.get("model")?;
    let eff_raw: String = r.get("thinking_effort")?;
    Ok(LLMProvider {
        id: r.get("id")?,
        name: r.get("name")?,
        protocol: r.get("protocol")?,
        base_url: r.get("base_url")?,
        api_key: r.get("api_key")?,
        models: normalize_models_list(&model, &models),
        model,
        extra_headers,
        use_proxy: r.get::<_, i64>("use_proxy")? != 0,
        is_active: r.get::<_, i64>("is_active")? != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        thinking_enabled: r.get::<_, i64>("thinking_enabled")? != 0,
        thinking_effort: normalize_thinking_effort(Some(&eff_raw), "medium"),
        model_thinking: normalize_model_thinking(&mt_parsed),
        last_quota,
        fallback_enabled: r.get::<_, i64>("fallback_enabled").unwrap_or(1) != 0,
        priority: r.get::<_, i64>("priority").unwrap_or(100),
    })
}

#[derive(Debug, Clone)]
pub struct ProviderInput {
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub clear_api_key: bool,
    pub model: String,
    pub models: Vec<String>,
    pub extra_headers: HashMap<String, String>,
    pub use_proxy: bool,
    pub set_active: Option<bool>,
    pub thinking_enabled: Option<bool>,
    pub thinking_effort: Option<String>,
    pub model_thinking: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone)]
pub struct UsageRecord {
    pub provider_id: Option<i64>,
    pub provider_name: String,
    pub model: String,
    pub source: String,
    pub thinking_effort: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub reasoning_tokens: i64,
    pub total_tokens: i64,
    pub latency_ms: i64,
}

impl Store {
    // -------------------- LLM Providers --------------------

    pub fn list_providers(&self) -> StoreResult<Vec<LLMProvider>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM llm_providers ORDER BY is_active DESC, priority ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_provider)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_failover_providers(&self, exclude_id: i64) -> StoreResult<Vec<LLMProvider>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM llm_providers WHERE id != ? AND fallback_enabled != 0 ORDER BY priority ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![exclude_id], row_to_provider)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|p| {
                !p.base_url.trim().is_empty()
                    && !p.model.trim().is_empty()
                    && (!p.api_key.trim().is_empty()
                        || p.base_url.contains("127.0.0.1")
                        || p.base_url.contains("localhost"))
            })
            .collect())
    }

    pub fn update_provider_failover(
        &self,
        provider_id: i64,
        fallback_enabled: Option<bool>,
        priority: Option<i64>,
    ) -> StoreResult<Option<LLMProvider>> {
        let Some(existing) = self.get_provider(provider_id)? else {
            return Ok(None);
        };
        let new_fb = fallback_enabled.unwrap_or(existing.fallback_enabled);
        let new_prio = priority.unwrap_or(existing.priority).clamp(1, 999);
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE llm_providers SET fallback_enabled = ?, priority = ?, updated_at = ? WHERE id = ?",
            params![if new_fb { 1 } else { 0 }, new_prio, now_iso_utc(), provider_id],
        )?;
        Ok(conn
            .query_row(
                "SELECT * FROM llm_providers WHERE id = ?",
                params![provider_id],
                row_to_provider,
            )
            .optional()?)
    }

    pub fn get_provider(&self, provider_id: i64) -> StoreResult<Option<LLMProvider>> {
        let conn = self.lock_conn();
        Ok(conn
            .query_row(
                "SELECT * FROM llm_providers WHERE id = ?",
                params![provider_id],
                row_to_provider,
            )
            .optional()?)
    }

    pub fn get_active_provider(&self) -> StoreResult<Option<LLMProvider>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM llm_providers WHERE is_active = 1 ORDER BY id ASC LIMIT 1",
        )?;
        Ok(stmt.query_row([], row_to_provider).optional()?)
    }

    pub fn create_provider(&self, input: &ProviderInput) -> StoreResult<LLMProvider> {
        let name = input.name.trim();
        let model = input.model.trim();
        if name.is_empty() || model.is_empty() {
            return Err(StoreError::Validation(
                "供应商名称和模型不能为空".to_string(),
            ));
        }
        let now = now_iso_utc();
        let models = normalize_models_list(model, &input.models);
        let models_json = serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_string());
        let headers_json =
            serde_json::to_string(&input.extra_headers).unwrap_or_else(|_| "{}".to_string());
        let thinking_enabled = input.thinking_enabled.unwrap_or(false);
        let thinking_effort = normalize_thinking_effort(input.thinking_effort.as_deref(), "medium");
        let mt = input
            .model_thinking
            .as_ref()
            .map(normalize_model_thinking)
            .unwrap_or_default();
        let mt_json = serde_json::to_string(&mt).unwrap_or_else(|_| "{}".to_string());
        let api_key = input.api_key.as_deref().unwrap_or("").trim();

        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let existing_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM llm_providers", [], |r| r.get(0))?;
        let activate = input.set_active.unwrap_or(existing_count == 0);
        if activate {
            tx.execute("UPDATE llm_providers SET is_active = 0", [])?;
        }
        let insert_res = tx.execute(
            "
            INSERT INTO llm_providers (
                name, protocol, base_url, api_key, model, models_json,
                extra_headers_json, use_proxy, is_active, created_at, updated_at,
                thinking_enabled, thinking_effort, model_thinking_json, last_quota_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '')
            ",
            params![
                name,
                input.protocol.trim(),
                input.base_url.trim().trim_end_matches('/'),
                api_key,
                model,
                models_json,
                headers_json,
                if input.use_proxy { 1 } else { 0 },
                if activate { 1 } else { 0 },
                now,
                now,
                if thinking_enabled { 1 } else { 0 },
                thinking_effort,
                mt_json,
            ],
        );
        if let Err(e) = insert_res {
            if matches!(
                e,
                rusqlite::Error::SqliteFailure(ref f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation
            ) {
                return Err(StoreError::Conflict(format!("已存在同名供应商：{name}")));
            }
            return Err(StoreError::Sqlite(e));
        }
        let new_id = tx.last_insert_rowid();
        tx.commit()?;
        let created = conn.query_row(
            "SELECT * FROM llm_providers WHERE id = ?",
            params![new_id],
            row_to_provider,
        )?;
        Ok(created)
    }

    pub fn update_provider(
        &self,
        provider_id: i64,
        input: &ProviderInput,
    ) -> StoreResult<Option<LLMProvider>> {
        let Some(existing) = self.get_provider(provider_id)? else {
            return Ok(None);
        };
        let name = input.name.trim();
        let model = input.model.trim();
        let final_key = if input.clear_api_key {
            String::new()
        } else if let Some(k) = &input.api_key {
            if !k.trim().is_empty() {
                k.trim().to_string()
            } else {
                existing.api_key.clone()
            }
        } else {
            existing.api_key.clone()
        };
        let models = normalize_models_list(model, &input.models);
        let models_json = serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_string());
        let headers_json =
            serde_json::to_string(&input.extra_headers).unwrap_or_else(|_| "{}".to_string());
        let t_en = input.thinking_enabled.unwrap_or(existing.thinking_enabled);
        let t_eff = input
            .thinking_effort
            .as_deref()
            .map(|s| normalize_thinking_effort(Some(s), "medium"))
            .unwrap_or_else(|| existing.thinking_effort.clone());
        let mt = input
            .model_thinking
            .as_ref()
            .map(normalize_model_thinking)
            .unwrap_or_else(|| existing.model_thinking.clone());
        let mt_json = serde_json::to_string(&mt).unwrap_or_else(|_| "{}".to_string());
        let now = now_iso_utc();

        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let is_active = if let Some(active) = input.set_active {
            if active {
                tx.execute("UPDATE llm_providers SET is_active = 0", [])?;
            }
            active
        } else {
            existing.is_active
        };
        let upd_res = tx.execute(
            "
            UPDATE llm_providers SET
                name = ?, protocol = ?, base_url = ?, api_key = ?, model = ?,
                models_json = ?, extra_headers_json = ?, use_proxy = ?, is_active = ?,
                updated_at = ?, thinking_enabled = ?, thinking_effort = ?, model_thinking_json = ?
            WHERE id = ?
            ",
            params![
                name,
                input.protocol.trim(),
                input.base_url.trim().trim_end_matches('/'),
                final_key,
                model,
                models_json,
                headers_json,
                if input.use_proxy { 1 } else { 0 },
                if is_active { 1 } else { 0 },
                now,
                if t_en { 1 } else { 0 },
                t_eff,
                mt_json,
                provider_id,
            ],
        );
        if let Err(e) = upd_res {
            if matches!(
                e,
                rusqlite::Error::SqliteFailure(ref f, _)
                    if f.code == rusqlite::ErrorCode::ConstraintViolation
            ) {
                return Err(StoreError::Conflict(format!("已存在同名供应商：{name}")));
            }
            return Err(StoreError::Sqlite(e));
        }
        tx.commit()?;
        let updated = conn
            .query_row(
                "SELECT * FROM llm_providers WHERE id = ?",
                params![provider_id],
                row_to_provider,
            )
            .optional()?;
        Ok(updated)
    }

    pub fn update_provider_thinking(
        &self,
        provider_id: i64,
        thinking_enabled: Option<bool>,
        thinking_effort: Option<&str>,
        model_thinking: Option<&HashMap<String, String>>,
        single_model: Option<(&str, &str)>,
    ) -> StoreResult<Option<LLMProvider>> {
        let Some(existing) = self.get_provider(provider_id)? else {
            return Ok(None);
        };
        let new_en = thinking_enabled.unwrap_or(existing.thinking_enabled);
        let new_eff = thinking_effort
            .map(|e| normalize_thinking_effort(Some(e), "medium"))
            .unwrap_or(existing.thinking_effort);
        let mut mt = match model_thinking {
            Some(m) => normalize_model_thinking(m),
            None => existing.model_thinking,
        };
        if let Some((model_name, effort_val)) = single_model {
            let m_clean = model_name.trim();
            if !m_clean.is_empty() {
                let ev = effort_val.trim().to_ascii_lowercase();
                // Remove any case-insensitive prior override for this model
                mt.retain(|k, _| !k.eq_ignore_ascii_case(m_clean));
                if ev != "inherit" && !ev.is_empty() {
                    mt.insert(m_clean.to_string(), ev);
                }
            }
        }
        let mt_clean = normalize_model_thinking(&mt);
        let mt_json = serde_json::to_string(&mt_clean).unwrap_or_else(|_| "{}".to_string());
        let conn = self.lock_conn();
        conn.execute(
            "
            UPDATE llm_providers
            SET thinking_enabled = ?, thinking_effort = ?, model_thinking_json = ?, updated_at = ?
            WHERE id = ?
            ",
            params![
                if new_en { 1 } else { 0 },
                new_eff,
                mt_json,
                now_iso_utc(),
                provider_id,
            ],
        )?;
        Ok(conn
            .query_row(
                "SELECT * FROM llm_providers WHERE id = ?",
                params![provider_id],
                row_to_provider,
            )
            .optional()?)
    }

    pub fn update_provider_quota(&self, provider_id: i64, quota: &Value) -> StoreResult<()> {
        let q_json = serde_json::to_string(quota).unwrap_or_default();
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE llm_providers SET last_quota_json = ?, updated_at = ? WHERE id = ?",
            params![q_json, now_iso_utc(), provider_id],
        )?;
        Ok(())
    }

    pub fn set_active_provider(
        &self,
        provider_id: i64,
        model: Option<&str>,
    ) -> StoreResult<Option<LLMProvider>> {
        let Some(existing) = self.get_provider(provider_id)? else {
            return Ok(None);
        };
        let now = now_iso_utc();
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE llm_providers SET is_active = 0", [])?;
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            let mut models = existing.models;
            if !models.iter().any(|x| x == m) {
                models.insert(0, m.to_string());
            }
            let models_json = serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_string());
            tx.execute(
                "UPDATE llm_providers SET is_active = 1, model = ?, models_json = ?, updated_at = ? WHERE id = ?",
                params![m, models_json, now, provider_id],
            )?;
        } else {
            tx.execute(
                "UPDATE llm_providers SET is_active = 1, updated_at = ? WHERE id = ?",
                params![now, provider_id],
            )?;
        }
        tx.commit()?;
        Ok(conn
            .query_row(
                "SELECT * FROM llm_providers WHERE id = ?",
                params![provider_id],
                row_to_provider,
            )
            .optional()?)
    }

    pub fn delete_provider(&self, provider_id: i64) -> StoreResult<bool> {
        let Some(existing) = self.get_provider(provider_id)? else {
            return Ok(false);
        };
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM llm_providers WHERE id = ?",
            params![provider_id],
        )?;
        tx.execute(
            "DELETE FROM llm_usage_logs WHERE provider_id = ?",
            params![provider_id],
        )?;
        tx.execute(
            "UPDATE chat_settings SET memory_provider_id = NULL WHERE memory_provider_id = ?",
            params![provider_id],
        )?;
        tx.execute(
            "UPDATE chat_settings SET embedding_provider_id = NULL WHERE embedding_provider_id = ?",
            params![provider_id],
        )?;
        if existing.is_active {
            let next_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM llm_providers ORDER BY id ASC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(nid) = next_id {
                tx.execute(
                    "UPDATE llm_providers SET is_active = 1 WHERE id = ?",
                    params![nid],
                )?;
            }
        }
        tx.commit()?;
        self.invalidate_chat_settings_cache();
        drop(conn);
        Ok(true)
    }

    // -------------------- LLM Usage Logs --------------------

    pub fn record_llm_usage(&self, rec: &UsageRecord) -> StoreResult<()> {
        let p = rec.prompt_tokens.max(0);
        let c = rec.completion_tokens.max(0);
        let r = rec.reasoning_tokens.max(0);
        let t = if rec.total_tokens > 0 {
            rec.total_tokens
        } else {
            p + c
        };
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            INSERT INTO llm_usage_logs (
                provider_id, provider_name, model, source, thinking_effort,
                prompt_tokens, completion_tokens, reasoning_tokens, total_tokens,
                latency_ms, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
        )?;
        stmt.execute(params![
            rec.provider_id,
            truncate_chars(&rec.provider_name, 80),
            truncate_chars(&rec.model, 180),
            truncate_chars(&rec.source, 32),
            truncate_chars(&rec.thinking_effort, 20),
            p,
            c,
            r,
            t,
            rec.latency_ms.max(0),
            now_iso_utc(),
        ])?;
        Ok(())
    }

    pub fn get_provider_usage_summary(
        &self,
        tz_name: &str,
        provider_id: Option<i64>,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<HashMap<i64, ProviderUsageSummary>> {
        let tz = get_zone(tz_name);
        let local_now = now.unwrap_or_else(Utc::now).with_timezone(&tz);
        let today_naive = local_now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let month_naive = local_now
            .date_naive()
            .with_day(1)
            .expect("first of month")
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let today_start_utc = iso_utc(
            tz.from_local_datetime(&today_naive)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(Utc::now),
        );
        let month_start_utc = iso_utc(
            tz.from_local_datetime(&month_naive)
                .earliest()
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(Utc::now),
        );

        let (sql, bind): (&'static str, Vec<rusqlite::types::Value>) = match provider_id {
            Some(pid) => (
                "
                SELECT
                    provider_id,
                    model,
                    COUNT(*) AS calls,
                    SUM(prompt_tokens) AS p_tok,
                    SUM(completion_tokens) AS c_tok,
                    SUM(reasoning_tokens) AS r_tok,
                    SUM(total_tokens) AS t_tok,
                    SUM(CASE WHEN created_at >= ?1 THEN 1 ELSE 0 END) AS today_calls,
                    SUM(CASE WHEN created_at >= ?1 THEN prompt_tokens ELSE 0 END) AS today_p,
                    SUM(CASE WHEN created_at >= ?1 THEN completion_tokens ELSE 0 END) AS today_c,
                    SUM(CASE WHEN created_at >= ?1 THEN reasoning_tokens ELSE 0 END) AS today_r,
                    SUM(CASE WHEN created_at >= ?1 THEN total_tokens ELSE 0 END) AS today_t,
                    SUM(CASE WHEN created_at >= ?2 THEN 1 ELSE 0 END) AS month_calls,
                    SUM(CASE WHEN created_at >= ?2 THEN prompt_tokens ELSE 0 END) AS month_p,
                    SUM(CASE WHEN created_at >= ?2 THEN completion_tokens ELSE 0 END) AS month_c,
                    SUM(CASE WHEN created_at >= ?2 THEN reasoning_tokens ELSE 0 END) AS month_r,
                    SUM(CASE WHEN created_at >= ?2 THEN total_tokens ELSE 0 END) AS month_t,
                    MAX(created_at) AS last_used_at
                FROM llm_usage_logs
                WHERE provider_id = ?3
                GROUP BY provider_id, model
                ORDER BY t_tok DESC, calls DESC
                ",
                vec![
                    rusqlite::types::Value::Text(today_start_utc),
                    rusqlite::types::Value::Text(month_start_utc),
                    rusqlite::types::Value::Integer(pid),
                ],
            ),
            None => (
                "
                SELECT
                    provider_id,
                    model,
                    COUNT(*) AS calls,
                    SUM(prompt_tokens) AS p_tok,
                    SUM(completion_tokens) AS c_tok,
                    SUM(reasoning_tokens) AS r_tok,
                    SUM(total_tokens) AS t_tok,
                    SUM(CASE WHEN created_at >= ?1 THEN 1 ELSE 0 END) AS today_calls,
                    SUM(CASE WHEN created_at >= ?1 THEN prompt_tokens ELSE 0 END) AS today_p,
                    SUM(CASE WHEN created_at >= ?1 THEN completion_tokens ELSE 0 END) AS today_c,
                    SUM(CASE WHEN created_at >= ?1 THEN reasoning_tokens ELSE 0 END) AS today_r,
                    SUM(CASE WHEN created_at >= ?1 THEN total_tokens ELSE 0 END) AS today_t,
                    SUM(CASE WHEN created_at >= ?2 THEN 1 ELSE 0 END) AS month_calls,
                    SUM(CASE WHEN created_at >= ?2 THEN prompt_tokens ELSE 0 END) AS month_p,
                    SUM(CASE WHEN created_at >= ?2 THEN completion_tokens ELSE 0 END) AS month_c,
                    SUM(CASE WHEN created_at >= ?2 THEN reasoning_tokens ELSE 0 END) AS month_r,
                    SUM(CASE WHEN created_at >= ?2 THEN total_tokens ELSE 0 END) AS month_t,
                    MAX(created_at) AS last_used_at
                FROM llm_usage_logs
                WHERE provider_id IS NOT NULL
                GROUP BY provider_id, model
                ORDER BY t_tok DESC, calls DESC
                ",
                vec![
                    rusqlite::types::Value::Text(today_start_utc),
                    rusqlite::types::Value::Text(month_start_utc),
                ],
            ),
        };

        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let mut summary: HashMap<i64, ProviderUsageSummary> = HashMap::new();
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2).unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                r.get::<_, Option<i64>>(13)?.unwrap_or(0),
                r.get::<_, Option<i64>>(14)?.unwrap_or(0),
                r.get::<_, Option<i64>>(15)?.unwrap_or(0),
                r.get::<_, Option<i64>>(16)?.unwrap_or(0),
                r.get::<_, Option<String>>(17)?.unwrap_or_default(),
            ))
        })?;
        for row in rows {
            let (
                pid,
                model,
                calls,
                p_tok,
                c_tok,
                r_tok,
                t_tok,
                td_calls,
                td_p,
                td_c,
                td_r,
                td_t,
                m_calls,
                m_p,
                m_c,
                m_r,
                m_t,
                last_used,
            ) = row?;
            let entry = summary.entry(pid).or_default();
            entry.total.calls += calls;
            entry.total.prompt_tokens += p_tok;
            entry.total.completion_tokens += c_tok;
            entry.total.reasoning_tokens += r_tok;
            entry.total.total_tokens += t_tok;

            entry.today.calls += td_calls;
            entry.today.prompt_tokens += td_p;
            entry.today.completion_tokens += td_c;
            entry.today.reasoning_tokens += td_r;
            entry.today.total_tokens += td_t;

            entry.month.calls += m_calls;
            entry.month.prompt_tokens += m_p;
            entry.month.completion_tokens += m_c;
            entry.month.reasoning_tokens += m_r;
            entry.month.total_tokens += m_t;

            if last_used > entry.last_used_at {
                entry.last_used_at = last_used;
            }
            entry.by_model.push(ModelUsageEntry {
                model,
                calls,
                prompt_tokens: p_tok,
                completion_tokens: c_tok,
                reasoning_tokens: r_tok,
                total_tokens: t_tok,
            });
        }
        Ok(summary)
    }

    pub fn clear_provider_usage(&self, provider_id: Option<i64>) -> StoreResult<usize> {
        let conn = self.lock_conn();
        let n = if let Some(pid) = provider_id {
            conn.execute(
                "DELETE FROM llm_usage_logs WHERE provider_id = ?",
                params![pid],
            )?
        } else {
            conn.execute("DELETE FROM llm_usage_logs", [])?
        };
        Ok(n)
    }

    pub fn get_today_total_tokens(
        &self,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<i64> {
        let (start_utc, _, _) = Self::local_day_bounds(tz_name, now);
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT COALESCE(SUM(total_tokens), 0) FROM llm_usage_logs WHERE created_at >= ?",
        )?;
        let toks: i64 = stmt.query_row(params![start_utc], |r| r.get(0))?;
        Ok(toks)
    }

    pub fn get_today_usage_stats(
        &self,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<TodayUsageStats> {
        let (start_utc, today_str, _) = Self::local_day_bounds(tz_name, now);
        let conn = self.lock_conn();
        let (reqs, toks): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0) FROM llm_usage_logs WHERE created_at >= ?",
            params![start_utc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (turns, sess): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COUNT(DISTINCT session_key) FROM chat_messages WHERE role = 'user' AND created_at >= ?",
            params![start_utc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(TodayUsageStats {
            date: today_str,
            requests: reqs,
            tokens: toks,
            user_turns: turns,
            active_sessions: sess,
        })
    }

    // -------------------- Chat Settings (singleton id=1) --------------------

    /// Read-through cached singleton `ChatSettings` (`Arc` clone = 0 SQLite locks, 0 heap allocs).
    /// Invalidated automatically by `save_chat_settings` and `delete_provider`.
    pub fn get_chat_settings_arc(&self) -> StoreResult<Arc<ChatSettings>> {
        if let Some(cached) = self.cached_chat_settings() {
            return Ok(cached);
        }
        let conn = self.lock_conn();
        if let Some(cached) = self.cached_chat_settings() {
            return Ok(cached);
        }
        let mut stmt = conn.prepare_cached("SELECT * FROM chat_settings WHERE id = 1")?;
        let row = stmt
            .query_row([], |r| {
                let img_model: String = r.get("image_model").unwrap_or_default();
                let img_clean = img_model.trim();
                let debounce: f64 = r.get("debounce_seconds").unwrap_or(2.0);
                Ok(ChatSettings {
                    enabled: r.get::<_, i64>("enabled")? != 0,
                    system_prompt: r.get("system_prompt")?,
                    temperature: r.get("temperature")?,
                    max_tokens: r.get("max_tokens")?,
                    history_turns: r.get("history_turns")?,
                    timeout_seconds: r.get("timeout_seconds")?,
                    inject_reset_context: r.get::<_, i64>("inject_reset_context")? != 0,
                    human_mode: r.get::<_, i64>("human_mode").unwrap_or(1) != 0,
                    split_bubbles: r.get::<_, i64>("split_bubbles").unwrap_or(1) != 0,
                    memory_enabled: r.get::<_, i64>("memory_enabled").unwrap_or(1) != 0,
                    meme_enabled: r.get::<_, i64>("meme_enabled").unwrap_or(1) != 0,
                    meme_cooldown_turns: r
                        .get::<_, i64>("meme_cooldown_turns")
                        .unwrap_or(2)
                        .clamp(0, 20),
                    meme_online_search: r.get::<_, i64>("meme_online_search").unwrap_or(1) != 0,
                    meme_auto_save_online: r.get::<_, i64>("meme_auto_save_online").unwrap_or(1)
                        != 0,
                    memecub_api_key: r.get("memecub_api_key").unwrap_or_default(),
                    memory_provider_id: r.get("memory_provider_id").unwrap_or(None),
                    memory_model: r.get("memory_model").unwrap_or_default(),
                    memory_batch_messages: r
                        .get::<_, i64>("memory_batch_messages")
                        .unwrap_or(10)
                        .clamp(4, 50),
                    memory_idle_minutes: r
                        .get::<_, i64>("memory_idle_minutes")
                        .unwrap_or(10)
                        .clamp(1, 180),
                    memory_recall_enabled: r.get::<_, i64>("memory_recall_enabled").unwrap_or(1)
                        != 0,
                    memory_familiarity_enabled: r
                        .get::<_, i64>("memory_familiarity_enabled")
                        .unwrap_or(1)
                        != 0,
                    debounce_seconds: (debounce.clamp(0.0, 8.0) * 10.0).round() / 10.0,
                    daily_state_enabled: r.get::<_, i64>("daily_state_enabled").unwrap_or(1) != 0,
                    daily_user_limit: r
                        .get::<_, i64>("daily_user_limit")
                        .unwrap_or(80)
                        .clamp(0, 2000),
                    daily_token_limit: r
                        .get::<_, i64>("daily_token_limit")
                        .unwrap_or(0)
                        .clamp(0, 50_000_000),
                    image_gen_enabled: r.get::<_, i64>("image_gen_enabled").unwrap_or(1) != 0,
                    image_model: if img_clean.is_empty() {
                        DEFAULT_IMAGE_MODEL.to_string()
                    } else {
                        img_clean.to_string()
                    },
                    daily_image_limit: r
                        .get::<_, i64>("daily_image_limit")
                        .unwrap_or(10)
                        .clamp(0, 200),
                    failover_enabled: r.get::<_, i64>("failover_enabled").unwrap_or(1) != 0,
                    tool_calling_enabled: r.get::<_, i64>("tool_calling_enabled").unwrap_or(1) != 0,
                    typing_delay_enabled: r.get::<_, i64>("typing_delay_enabled").unwrap_or(1) != 0,
                    proactive_daily_limit: r
                        .get::<_, i64>("proactive_daily_limit")
                        .unwrap_or(4)
                        .clamp(0, 50),
                    embedding_provider_id: r.get("embedding_provider_id").unwrap_or(None),
                    embedding_model: r.get("embedding_model").unwrap_or_default(),
                    night_reflection_enabled: r
                        .get::<_, i64>("night_reflection_enabled")
                        .unwrap_or(1)
                        != 0,
                    voice_stt_enabled: r.get::<_, i64>("voice_stt_enabled").unwrap_or(0) != 0,
                    stt_model: {
                        let m: String = r.get("stt_model").unwrap_or_default();
                        if m.trim().is_empty() {
                            DEFAULT_STT_MODEL.to_string()
                        } else {
                            m.trim().to_string()
                        }
                    },
                    voice_tts_enabled: r.get::<_, i64>("voice_tts_enabled").unwrap_or(0) != 0,
                    tts_model: {
                        let m: String = r.get("tts_model").unwrap_or_default();
                        if m.trim().is_empty() {
                            DEFAULT_TTS_MODEL.to_string()
                        } else {
                            m.trim().to_string()
                        }
                    },
                    tts_voice: {
                        let v: String = r.get("tts_voice").unwrap_or_default();
                        if v.trim().is_empty() {
                            DEFAULT_TTS_VOICE.to_string()
                        } else {
                            v.trim().to_string()
                        }
                    },
                    updated_at: r.get("updated_at")?,
                })
            })
            .optional()?;
        drop(stmt);
        let arc = self.set_chat_settings_cache(row.unwrap_or_default());
        drop(conn);
        Ok(arc)
    }

    pub fn get_chat_settings(&self) -> StoreResult<ChatSettings> {
        Ok((*self.get_chat_settings_arc()?).clone())
    }

    pub fn save_chat_settings(&self, s: &ChatSettings) -> StoreResult<ChatSettings> {
        let now = now_iso_utc();
        let prompt = {
            let trimmed = s.system_prompt.trim();
            if trimmed.is_empty() {
                DEFAULT_SYSTEM_PROMPT.to_string()
            } else {
                truncate_chars(trimmed, 4000)
            }
        };
        let img_model = {
            let trimmed = s.image_model.trim();
            if trimmed.is_empty() {
                DEFAULT_IMAGE_MODEL.to_string()
            } else {
                truncate_chars(trimmed, 120)
            }
        };
        let mem_pid = s.memory_provider_id.filter(|&id| id > 0);
        let emb_pid = s.embedding_provider_id.filter(|&id| id > 0);
        let temperature = if s.temperature.is_finite() {
            s.temperature.clamp(0.0, 2.0)
        } else {
            0.8
        };
        let timeout_seconds = if s.timeout_seconds.is_finite() {
            s.timeout_seconds.clamp(5.0, 180.0)
        } else {
            60.0
        };
        let debounce = if s.debounce_seconds.is_finite() {
            (s.debounce_seconds.clamp(0.0, 8.0) * 10.0).round() / 10.0
        } else {
            2.0
        };
        let stt_model = {
            let t = s.stt_model.trim();
            if t.is_empty() {
                DEFAULT_STT_MODEL.to_string()
            } else {
                truncate_chars(t, 120)
            }
        };
        let tts_model = {
            let t = s.tts_model.trim();
            if t.is_empty() {
                DEFAULT_TTS_MODEL.to_string()
            } else {
                truncate_chars(t, 120)
            }
        };
        let tts_voice = {
            let t = s.tts_voice.trim();
            if t.is_empty() {
                DEFAULT_TTS_VOICE.to_string()
            } else {
                truncate_chars(t, 64)
            }
        };
        let normalized = ChatSettings {
            enabled: s.enabled,
            system_prompt: prompt,
            temperature,
            max_tokens: s.max_tokens.clamp(64, 16384),
            history_turns: s.history_turns.clamp(0, 30),
            timeout_seconds,
            inject_reset_context: s.inject_reset_context,
            human_mode: s.human_mode,
            split_bubbles: s.split_bubbles,
            memory_enabled: s.memory_enabled,
            meme_enabled: s.meme_enabled,
            meme_cooldown_turns: s.meme_cooldown_turns.clamp(0, 20),
            meme_online_search: s.meme_online_search,
            meme_auto_save_online: s.meme_auto_save_online,
            memecub_api_key: truncate_chars(s.memecub_api_key.trim(), 256),
            memory_provider_id: mem_pid,
            memory_model: truncate_chars(s.memory_model.trim(), 180),
            memory_batch_messages: s.memory_batch_messages.clamp(4, 50),
            memory_idle_minutes: s.memory_idle_minutes.clamp(1, 180),
            memory_recall_enabled: s.memory_recall_enabled,
            memory_familiarity_enabled: s.memory_familiarity_enabled,
            debounce_seconds: debounce,
            daily_state_enabled: s.daily_state_enabled,
            daily_user_limit: s.daily_user_limit.clamp(0, 2000),
            daily_token_limit: s.daily_token_limit.clamp(0, 50_000_000),
            image_gen_enabled: s.image_gen_enabled,
            image_model: img_model,
            daily_image_limit: s.daily_image_limit.clamp(0, 200),
            failover_enabled: s.failover_enabled,
            tool_calling_enabled: s.tool_calling_enabled,
            typing_delay_enabled: s.typing_delay_enabled,
            proactive_daily_limit: s.proactive_daily_limit.clamp(0, 50),
            embedding_provider_id: emb_pid,
            embedding_model: truncate_chars(s.embedding_model.trim(), 180),
            night_reflection_enabled: s.night_reflection_enabled,
            voice_stt_enabled: s.voice_stt_enabled,
            stt_model,
            voice_tts_enabled: s.voice_tts_enabled,
            tts_model,
            tts_voice,
            updated_at: now,
        };

        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            INSERT INTO chat_settings (
                id, enabled, system_prompt, temperature, max_tokens, history_turns,
                timeout_seconds, inject_reset_context, human_mode, split_bubbles,
                memory_enabled, meme_enabled, meme_cooldown_turns, meme_online_search,
                meme_auto_save_online, memecub_api_key, memory_provider_id, memory_model,
                memory_batch_messages, memory_idle_minutes, memory_recall_enabled,
                memory_familiarity_enabled, debounce_seconds, daily_state_enabled,
                daily_user_limit, daily_token_limit, image_gen_enabled, image_model,
                daily_image_limit, failover_enabled, tool_calling_enabled, typing_delay_enabled,
                proactive_daily_limit, embedding_provider_id, embedding_model,
                night_reflection_enabled, voice_stt_enabled, stt_model,
                voice_tts_enabled, tts_model, tts_voice, updated_at
            ) VALUES (
                1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
            )
            ON CONFLICT(id) DO UPDATE SET
                enabled = excluded.enabled,
                system_prompt = excluded.system_prompt,
                temperature = excluded.temperature,
                max_tokens = excluded.max_tokens,
                history_turns = excluded.history_turns,
                timeout_seconds = excluded.timeout_seconds,
                inject_reset_context = excluded.inject_reset_context,
                human_mode = excluded.human_mode,
                split_bubbles = excluded.split_bubbles,
                memory_enabled = excluded.memory_enabled,
                meme_enabled = excluded.meme_enabled,
                meme_cooldown_turns = excluded.meme_cooldown_turns,
                meme_online_search = excluded.meme_online_search,
                meme_auto_save_online = excluded.meme_auto_save_online,
                memecub_api_key = excluded.memecub_api_key,
                memory_provider_id = excluded.memory_provider_id,
                memory_model = excluded.memory_model,
                memory_batch_messages = excluded.memory_batch_messages,
                memory_idle_minutes = excluded.memory_idle_minutes,
                memory_recall_enabled = excluded.memory_recall_enabled,
                memory_familiarity_enabled = excluded.memory_familiarity_enabled,
                debounce_seconds = excluded.debounce_seconds,
                daily_state_enabled = excluded.daily_state_enabled,
                daily_user_limit = excluded.daily_user_limit,
                daily_token_limit = excluded.daily_token_limit,
                image_gen_enabled = excluded.image_gen_enabled,
                image_model = excluded.image_model,
                daily_image_limit = excluded.daily_image_limit,
                failover_enabled = excluded.failover_enabled,
                tool_calling_enabled = excluded.tool_calling_enabled,
                typing_delay_enabled = excluded.typing_delay_enabled,
                proactive_daily_limit = excluded.proactive_daily_limit,
                embedding_provider_id = excluded.embedding_provider_id,
                embedding_model = excluded.embedding_model,
                night_reflection_enabled = excluded.night_reflection_enabled,
                voice_stt_enabled = excluded.voice_stt_enabled,
                stt_model = excluded.stt_model,
                voice_tts_enabled = excluded.voice_tts_enabled,
                tts_model = excluded.tts_model,
                tts_voice = excluded.tts_voice,
                updated_at = excluded.updated_at
            ",
        )?;
        stmt.execute(params![
            if normalized.enabled { 1 } else { 0 },
            normalized.system_prompt,
            normalized.temperature,
            normalized.max_tokens,
            normalized.history_turns,
            normalized.timeout_seconds,
            if normalized.inject_reset_context { 1 } else { 0 },
            if normalized.human_mode { 1 } else { 0 },
            if normalized.split_bubbles { 1 } else { 0 },
            if normalized.memory_enabled { 1 } else { 0 },
            if normalized.meme_enabled { 1 } else { 0 },
            normalized.meme_cooldown_turns,
            if normalized.meme_online_search { 1 } else { 0 },
            if normalized.meme_auto_save_online { 1 } else { 0 },
            normalized.memecub_api_key,
            normalized.memory_provider_id,
            normalized.memory_model,
            normalized.memory_batch_messages,
            normalized.memory_idle_minutes,
            if normalized.memory_recall_enabled { 1 } else { 0 },
            if normalized.memory_familiarity_enabled { 1 } else { 0 },
            normalized.debounce_seconds,
            if normalized.daily_state_enabled { 1 } else { 0 },
            normalized.daily_user_limit,
            normalized.daily_token_limit,
            if normalized.image_gen_enabled { 1 } else { 0 },
            normalized.image_model,
            normalized.daily_image_limit,
            if normalized.failover_enabled { 1 } else { 0 },
            if normalized.tool_calling_enabled { 1 } else { 0 },
            if normalized.typing_delay_enabled { 1 } else { 0 },
            normalized.proactive_daily_limit,
            normalized.embedding_provider_id,
            normalized.embedding_model,
            if normalized.night_reflection_enabled { 1 } else { 0 },
            if normalized.voice_stt_enabled { 1 } else { 0 },
            normalized.stt_model,
            if normalized.voice_tts_enabled { 1 } else { 0 },
            normalized.tts_model,
            normalized.tts_voice,
            normalized.updated_at,
        ])?;
        drop(stmt);
        let arc = self.set_chat_settings_cache(normalized);
        drop(conn);
        Ok((*arc).clone())
    }

    pub fn update_meme_remote_config(
        &self,
        meme_online_search: Option<bool>,
        meme_auto_save_online: Option<bool>,
        memecub_api_key: Option<&str>,
        clear_memecub_api_key: bool,
    ) -> StoreResult<ChatSettings> {
        let mut cur = self.get_chat_settings()?;
        if let Some(v) = meme_online_search {
            cur.meme_online_search = v;
        }
        if let Some(v) = meme_auto_save_online {
            cur.meme_auto_save_online = v;
        }
        if clear_memecub_api_key {
            cur.memecub_api_key.clear();
        } else if let Some(k) = memecub_api_key {
            let trimmed = k.trim();
            if !trimmed.is_empty() {
                cur.memecub_api_key = truncate_chars(trimmed, 256);
            }
        }
        self.save_chat_settings(&cur)
    }
}
