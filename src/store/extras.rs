use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::formatter::get_zone;
use crate::models::{
    collapse_whitespace, iso_utc, now_iso_utc, truncate_chars, BackupInfo, Bookmark, CustomTool,
    ProactiveKind, Reminder, Tier,
};
use crate::reminders::normalize_repeat_rule;
use crate::store::{Store, StoreError, StoreResult};

#[derive(Debug, Clone)]
pub struct CustomSourceInput {
    pub name: String,
    pub label: String,
    pub source_type: String,
    pub tier: Tier,
    pub url: String,
    pub enabled: bool,
    pub interval_seconds: u64,
    pub options: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct CustomToolInput {
    pub name: String,
    pub description: String,
    pub method: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub params_schema: Value,
    pub enabled: bool,
}

fn row_to_reminder(r: &Row<'_>) -> rusqlite::Result<Reminder> {
    Ok(Reminder {
        id: r.get("id")?,
        session_key: r.get("session_key")?,
        target_type: r.get("target_type")?,
        target_id: r.get("target_id")?,
        content: r.get("content")?,
        fire_at: r.get("fire_at")?,
        repeat_rule: r.get("repeat_rule")?,
        notify_time: r.get("notify_time")?,
        reply_msg_id: r.get("reply_msg_id")?,
        reply_msg_expires_at: r.get("reply_msg_expires_at")?,
        status: r.get("status")?,
        created_at: r.get("created_at")?,
        fired_at: r.get("fired_at")?,
    })
}

fn row_to_bookmark(r: &Row<'_>) -> rusqlite::Result<Bookmark> {
    Ok(Bookmark {
        id: r.get("id")?,
        session_key: r.get("session_key")?,
        url: r.get("url")?,
        title: r.get("title")?,
        summary: r.get("summary")?,
        tags: r.get("tags")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

fn row_to_custom_tool(r: &Row<'_>) -> rusqlite::Result<CustomTool> {
    let headers_raw: String = r.get("headers_json")?;
    let schema_raw: String = r.get("params_schema_json")?;
    let headers: HashMap<String, String> = serde_json::from_str(&headers_raw).unwrap_or_default();
    let params_schema: Value =
        serde_json::from_str(&schema_raw).unwrap_or_else(|_| serde_json::json!({}));
    Ok(CustomTool {
        id: r.get("id")?,
        name: r.get("name")?,
        description: r.get("description")?,
        method: r.get("method")?,
        url: r.get("url")?,
        headers,
        params_schema,
        enabled: r.get::<_, i64>("enabled")? != 0,
        updated_at: r.get("updated_at")?,
    })
}

/// Encode an f32 vector into compact little-endian bytes for SQLite BLOB storage.
pub fn encode_embedding_blob(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &x in vec {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decode little-endian f32 bytes from SQLite BLOB storage.
pub fn decode_embedding_blob(blob: &[u8]) -> Vec<f32> {
    let n = blob.len();
    if n == 0 || (n & 3) != 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n / 4);
    for i in (0..n).step_by(4) {
        out.push(f32::from_le_bytes([
            blob[i],
            blob[i + 1],
            blob[i + 2],
            blob[i + 3],
        ]));
    }
    out
}

/// Zero-allocation cosine similarity directly against a little-endian `f32` SQLite BLOB slice.
pub fn cosine_similarity_blob(query_vec: &[f32], blob: &[u8]) -> f32 {
    if query_vec.is_empty() || blob.len() != query_vec.len().saturating_mul(4) {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (i, &x) in query_vec.iter().enumerate() {
        let off = i * 4;
        let xf = x as f64;
        let yf = f32::from_le_bytes([blob[off], blob[off + 1], blob[off + 2], blob[off + 3]]) as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if !denom.is_finite() || denom <= 1e-12 {
        0.0
    } else {
        let sim = (dot / denom) as f32;
        if sim.is_finite() { sim } else { 0.0 }
    }
}

/// Pure-Rust cosine similarity (returns 0.0 on mismatched or zero-norm vectors).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if !denom.is_finite() || denom <= 1e-12 {
        0.0
    } else {
        let sim = (dot / denom) as f32;
        if sim.is_finite() { sim } else { 0.0 }
    }
}

/// Shared 4-hour mood decay helper (treats empty/unparseable timestamps as expired).
pub(crate) fn decay_mood_if_stale(
    mood: String,
    updated_at: String,
    now: DateTime<Utc>,
) -> (String, String) {
    if mood.trim().is_empty() {
        return (String::new(), String::new());
    }
    let Some(updated) = crate::models::parse_iso_utc(Some(&updated_at)) else {
        return (String::new(), String::new());
    };
    if (now - updated).num_hours() >= crate::models::MOOD_DECAY_HOURS {
        (String::new(), String::new())
    } else {
        (mood, updated_at)
    }
}

impl Store {
    // -------------------- Custom Monitor Sources (Item 7c) --------------------

    pub fn list_custom_sources(&self) -> StoreResult<Vec<SourceConfig>> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT * FROM custom_sources ORDER BY updated_at ASC, name ASC")?;
        let rows = stmt
            .query_map([], |r| {
                let tier_s: String = r.get("tier")?;
                let opt_raw: String = r.get("options_json")?;
                let options: Map<String, Value> =
                    serde_json::from_str(&opt_raw).unwrap_or_default();
                Ok(SourceConfig {
                    name: r.get("name")?,
                    label: r.get("label")?,
                    source_type: r.get("source_type")?,
                    tier: Tier::from_str_lossy(&tier_s),
                    enabled: r.get::<_, i64>("enabled")? != 0,
                    interval_seconds: r.get::<_, i64>("interval_seconds")?.clamp(30, 86400) as u64,
                    url: r.get("url")?,
                    options,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_custom_source(&self, input: &CustomSourceInput) -> StoreResult<SourceConfig> {
        let name = input.name.trim();
        let url = input.url.trim();
        let stype = input.source_type.trim().to_ascii_lowercase();
        if name.is_empty()
            || name.len() > 64
            || name.eq_ignore_ascii_case("order")
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(StoreError::Validation(
                "数据源标识仅支持字母、数字、下划线和连字符（1~64字符，且不能为保留词 order）"
                    .to_string(),
            ));
        }
        if !matches!(
            stype.as_str(),
            "rss" | "atom" | "json_api" | "v2ex" | "aihot" | "resetbeacon" | "antigravity_resets"
        ) {
            return Err(StoreError::Validation(format!(
                "不支持的数据源类型：{stype}"
            )));
        }
        if url.is_empty() || (!url.starts_with("http://") && !url.starts_with("https://")) {
            return Err(StoreError::Validation(
                "数据源 URL 必须以 http:// 或 https:// 开头".to_string(),
            ));
        }
        let label = {
            let l = truncate_chars(input.label.trim(), 80);
            if l.is_empty() {
                name.to_string()
            } else {
                l
            }
        };
        let min_int = if stype == "aihot" { 60 } else { 30 };
        let interval = input.interval_seconds.clamp(min_int, 86400);
        let opts_json =
            serde_json::to_string(&input.options).unwrap_or_else(|_| "{}".to_string());
        let now = now_iso_utc();
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO custom_sources (
                name, label, source_type, tier, url, enabled, interval_seconds, options_json, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(name) DO UPDATE SET
                label = excluded.label,
                source_type = excluded.source_type,
                tier = excluded.tier,
                url = excluded.url,
                enabled = excluded.enabled,
                interval_seconds = excluded.interval_seconds,
                options_json = excluded.options_json,
                updated_at = excluded.updated_at
            ",
            params![
                name,
                label,
                stype,
                input.tier.as_str(),
                url,
                if input.enabled { 1 } else { 0 },
                interval as i64,
                opts_json,
                now,
            ],
        )?;
        Ok(SourceConfig {
            name: name.to_string(),
            label,
            source_type: stype,
            tier: input.tier,
            enabled: input.enabled,
            interval_seconds: interval,
            url: url.to_string(),
            options: input.options.clone(),
        })
    }

    pub fn delete_custom_source(&self, name: &str) -> StoreResult<bool> {
        let clean = name.trim();
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let n = tx.execute("DELETE FROM custom_sources WHERE name = ?", params![clean])?;
        if n > 0 {
            let _ = tx.execute(
                "DELETE FROM source_overrides WHERE source_name = ?",
                params![clean],
            );
            let _ = tx.execute(
                "DELETE FROM source_state WHERE source_name = ?",
                params![clean],
            );
            let alert_key = format!("source_alert_last:{clean}");
            let _ = tx.execute("DELETE FROM app_meta WHERE key = ?", params![alert_key]);
            if let Ok(Some(raw_order)) = tx
                .query_row(
                    "SELECT value FROM app_meta WHERE key = 'monitor_sources_order'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            {
                if let Ok(mut list) = serde_json::from_str::<Vec<String>>(&raw_order) {
                    let before = list.len();
                    list.retain(|s| s != clean);
                    if list.len() != before {
                        if list.is_empty() {
                            let _ = tx.execute(
                                "DELETE FROM app_meta WHERE key = 'monitor_sources_order'",
                                [],
                            );
                        } else if let Ok(s) = serde_json::to_string(&list) {
                            let _ = tx.execute(
                                "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('monitor_sources_order', ?)",
                                params![s],
                            );
                        }
                    }
                }
            }
        }
        tx.commit()?;
        Ok(n > 0)
    }

    // -------------------- SQLite Online Hot Backup (Item 7b) --------------------

    pub fn backups_dir(&self) -> PathBuf {
        self.db_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("backups")
    }

    pub fn create_hot_backup(&self, tz_name: &str, keep_max: usize) -> StoreResult<BackupInfo> {
        // Serialize concurrent backup requests without holding the main SQLite write mutex
        let _bguard = self.backup_lock.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.backups_dir();
        fs::create_dir_all(&dir)?;
        let zone = get_zone(tz_name);
        let mut now_utc = Utc::now();
        let (filename, dest) = loop {
            let local_now = now_utc.with_timezone(&zone);
            let stamp = local_now.format("%Y%m%d-%H%M%S").to_string();
            let ms = local_now.timestamp_subsec_millis();
            // Fixed-width millisecond suffix ensures strictly chronological lexical ordering
            let cand_name = format!("tinyrobots-{stamp}-{ms:03}.db");
            let cand_path = dir.join(&cand_name);
            if !cand_path.exists() {
                break (cand_name, cand_path);
            }
            now_utc += chrono::Duration::milliseconds(1);
        };
        // Write VACUUM INTO to a hidden temp path first, then atomically rename so partial/failed files are never exposed
        let tmp_path = dir.join(format!(".tmp-{filename}"));
        if tmp_path.exists() {
            let _ = fs::remove_file(&tmp_path);
        }
        let tmp_str = tmp_path.to_string_lossy().to_string();
        let vac_res = (|| -> StoreResult<()> {
            let snap_conn = rusqlite::Connection::open(&self.db_path)?;
            let _ = snap_conn.busy_timeout(std::time::Duration::from_secs(15));
            let _ = snap_conn.execute_batch("PRAGMA cache_size=-1024; PRAGMA temp_store=FILE;");
            snap_conn.execute("VACUUM INTO ?1", params![tmp_str])?;
            Ok(())
        })();
        if let Err(err) = vac_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        fs::rename(&tmp_path, &dest)?;

        let size_bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        if keep_max > 0 {
            let mut list = self.list_hot_backups()?;
            if list.len() > keep_max {
                for old in list.drain(keep_max..) {
                    if old.filename != filename {
                        let _ = fs::remove_file(dir.join(&old.filename));
                    }
                }
            }
        }
        Ok(BackupInfo {
            filename,
            size_bytes,
            created_at: now_iso_utc(),
        })
    }

    pub fn list_hot_backups(&self) -> StoreResult<Vec<BackupInfo>> {
        let dir = self.backups_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let Ok(ent) = entry else { continue };
            let name = ent.file_name().to_string_lossy().to_string();
            if !is_safe_backup_filename(&name) {
                continue;
            }
            let Ok(meta) = ent.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let created_at = meta
                .modified()
                .ok()
                .map(|st| iso_utc(DateTime::<Utc>::from(st)))
                .unwrap_or_default();
            out.push(BackupInfo {
                filename: name,
                size_bytes: meta.len(),
                created_at,
            });
        }
        out.sort_by(|a, b| b.filename.cmp(&a.filename));
        Ok(out)
    }

    pub fn resolve_backup_path(&self, filename: &str) -> StoreResult<PathBuf> {
        let clean = filename.trim();
        if !is_safe_backup_filename(clean) {
            return Err(StoreError::Validation("无效的备份文件名".to_string()));
        }
        let path = self.backups_dir().join(clean);
        if !path.is_file() {
            return Err(StoreError::Validation("备份文件不存在".to_string()));
        }
        Ok(path)
    }

    // -------------------- Unified Proactive Push Quota Guard (Item 1) --------------------

    pub fn get_proactive_count_today(&self, session_key: &str, today_str: &str) -> i64 {
        let key = format!("proactive_cnt:{today_str}:{}", session_key.trim());
        self.get_meta(&key)
            .ok()
            .flatten()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0)
            .max(0)
    }

    pub fn increment_proactive_count_today(&self, session_key: &str, today_str: &str) -> i64 {
        let key = format!("proactive_cnt:{today_str}:{}", session_key.trim());
        let conn = self.lock_conn();
        let _ = conn.execute(
            "
            INSERT INTO app_meta (key, value) VALUES (?1, '1')
            ON CONFLICT(key) DO UPDATE SET
                value = CAST(COALESCE(CAST(value AS INTEGER), 0) + 1 AS TEXT)
            ",
            params![key],
        );
        conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM app_meta WHERE key = ?1",
            params![key],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(1)
    }

    /// Priority-aware proactive quota guard (`Reset > Reminder > Weather > Checkin`).
    /// `daily_limit == 0` disables capping.
    pub fn allow_proactive_push(
        &self,
        session_key: &str,
        today_str: &str,
        kind: ProactiveKind,
        daily_limit: i64,
    ) -> bool {
        if daily_limit <= 0 || kind == ProactiveKind::Reset {
            return true;
        }
        let used = self.get_proactive_count_today(session_key, today_str);
        match kind {
            ProactiveKind::Reset => true,
            ProactiveKind::Reminder => used < daily_limit,
            // Reserve 1 slot for higher-priority Reset/Reminder when daily_limit >= 3
            ProactiveKind::Weather => {
                if daily_limit >= 3 {
                    used + 1 < daily_limit
                } else {
                    used < daily_limit
                }
            }
            // Lowest priority: reserve 2 slots (Weather + Reminder/Reset) when daily_limit >= 4
            ProactiveKind::Checkin => {
                if daily_limit >= 4 {
                    used + 2 < daily_limit
                } else if daily_limit == 3 {
                    used + 1 < daily_limit
                } else {
                    used < daily_limit
                }
            }
        }
    }

    // -------------------- Reminders & Passive msg_id Reuse (Item 1) --------------------

    pub fn record_session_last_msg(
        &self,
        session_key: &str,
        msg_id: &str,
        at: DateTime<Utc>,
    ) -> StoreResult<()> {
        let skey = session_key.trim();
        let mid = msg_id.trim();
        if skey.is_empty() || mid.is_empty() {
            return Ok(());
        }
        let ts = iso_utc(at);
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, last_msg_id, last_msg_at)
            VALUES (?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                last_msg_id = excluded.last_msg_id,
                last_msg_at = excluded.last_msg_at
            ",
            params![skey, truncate_chars(mid, 128), ts],
        )?;
        Ok(())
    }

    pub fn get_fresh_passive_msg_id(
        &self,
        session_key: &str,
        now: DateTime<Utc>,
        max_age_minutes: i64,
    ) -> Option<(String, DateTime<Utc>)> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return None;
        }
        let conn = self.lock_conn();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT last_msg_id, last_msg_at FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (mid, at_s) = row?;
        if mid.trim().is_empty() {
            return None;
        }
        let at = crate::models::parse_iso_utc(Some(&at_s))?;
        let expires = at + chrono::Duration::minutes(max_age_minutes.max(1));
        if now < expires {
            Some((mid, expires))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_reminder(
        &self,
        session_key: &str,
        target_type: &str,
        target_id: &str,
        content: &str,
        fire_at: DateTime<Utc>,
        repeat_rule: &str,
        notify_time: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<Reminder> {
        let skey = session_key.trim();
        let clean_content = truncate_chars(&collapse_whitespace(content), 160);
        if skey.is_empty() || clean_content.is_empty() {
            return Err(StoreError::Validation("提醒内容不能为空".to_string()));
        }
        let now_utc = now.unwrap_or_else(Utc::now);
        let norm_repeat = normalize_repeat_rule(repeat_rule);
        let clean_nt = truncate_chars(notify_time.trim(), 5);
        if !norm_repeat.is_empty() {
            let valid_nt = clean_nt
                .split_once(':')
                .and_then(|(h, m)| Some((h.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
                .map(|(h, m)| h <= 23 && m <= 59)
                .unwrap_or(false);
            if !valid_nt {
                return Err(StoreError::Validation(
                    "循环提醒必须提供有效的 HH:MM 提醒时间".to_string(),
                ));
            }
        }

        // QQ passive msg_id TTL: 5 min on Guild Channels (use 4 min safety margin), 60 min on C2C/Group (55 min)
        let passive_ttl_mins = if target_type.trim().eq_ignore_ascii_case("channel") {
            4
        } else {
            55
        };
        let (reply_msg_id, reply_msg_expires_at) =
            if let Some((mid, exp)) = self.get_fresh_passive_msg_id(skey, now_utc, passive_ttl_mins)
            {
                if fire_at <= exp {
                    (mid, iso_utc(exp))
                } else {
                    (String::new(), String::new())
                }
            } else {
                (String::new(), String::new())
            };

        let conn = self.lock_conn();
        let active_cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM reminders WHERE session_key = ? AND status = 'pending'",
            params![skey],
            |r| r.get(0),
        )?;
        if active_cnt >= 30 {
            return Err(StoreError::Validation(
                "当前会话待执行提醒已达 30 条上限，请先取消旧提醒".to_string(),
            ));
        }

        let created = iso_utc(now_utc);
        conn.execute(
            "
            INSERT INTO reminders (
                session_key, target_type, target_id, content, fire_at,
                repeat_rule, notify_time, reply_msg_id, reply_msg_expires_at,
                status, created_at, fired_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, '')
            ",
            params![
                skey,
                target_type.trim(),
                target_id.trim(),
                clean_content,
                iso_utc(fire_at),
                norm_repeat,
                clean_nt,
                reply_msg_id,
                reply_msg_expires_at,
                created,
            ],
        )?;
        let id = conn.last_insert_rowid();
        let item = conn.query_row(
            "SELECT * FROM reminders WHERE id = ?",
            params![id],
            row_to_reminder,
        )?;
        Ok(item)
    }

    pub fn list_reminders(
        &self,
        session_key: Option<&str>,
        only_pending: bool,
        limit: usize,
    ) -> StoreResult<Vec<Reminder>> {
        let mut clauses = Vec::new();
        let mut bind: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            clauses.push("session_key = ?".to_string());
            bind.push(rusqlite::types::Value::Text(sk.to_string()));
        }
        if only_pending {
            clauses.push("status = 'pending'".to_string());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        bind.push(rusqlite::types::Value::Integer(limit.clamp(1, 200) as i64));
        let sql = format!(
            "SELECT * FROM reminders {where_sql} ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, fire_at ASC LIMIT ?"
        );
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bind.iter()), row_to_reminder)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn clear_session_last_msg(&self, session_key: &str) {
        let skey = session_key.trim();
        if skey.is_empty() {
            return;
        }
        let conn = self.lock_conn();
        let _ = conn.execute(
            "UPDATE memory_cursor SET last_msg_id = '', last_msg_at = '' WHERE session_key = ?",
            params![skey],
        );
    }

    pub fn fetch_due_reminders(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> StoreResult<Vec<Reminder>> {
        let conn = self.lock_conn();
        let now_s = iso_utc(now);
        let mut stmt = conn.prepare_cached(
            "SELECT * FROM reminders WHERE status = 'pending' AND fire_at <= ?1 AND (next_attempt_at = '' OR next_attempt_at <= ?1) ORDER BY fire_at ASC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![now_s, limit.clamp(1, 50) as i64], row_to_reminder)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record a failed reminder delivery attempt with bounded backoff (5m -> 15m -> fail/advance)
    /// so broken recipients can never starve the due-reminder queue. Returns `true` if exhausted.
    pub fn record_reminder_failure(
        &self,
        reminder_id: i64,
        now: DateTime<Utc>,
        max_attempts: i64,
        next_fire_if_exhausted: Option<DateTime<Utc>>,
    ) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let cur_attempts: i64 = conn
            .query_row(
                "SELECT attempts FROM reminders WHERE id = ?",
                params![reminder_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let next_attempts = cur_attempts + 1;
        if next_attempts >= max_attempts {
            let ts = iso_utc(now);
            if let Some(next_dt) = next_fire_if_exhausted {
                conn.execute(
                    "UPDATE reminders SET fire_at = ?, fired_at = ?, attempts = 0, next_attempt_at = '', reply_msg_id = '', reply_msg_expires_at = '' WHERE id = ?",
                    params![iso_utc(next_dt), ts, reminder_id],
                )?;
            } else {
                conn.execute(
                    "UPDATE reminders SET status = 'failed', fired_at = ?, attempts = ?, next_attempt_at = '' WHERE id = ?",
                    params![ts, next_attempts, reminder_id],
                )?;
            }
            return Ok(true);
        }
        let backoff_mins = if next_attempts == 1 { 5 } else { 15 };
        let retry_at = iso_utc(now + chrono::Duration::minutes(backoff_mins));
        conn.execute(
            "UPDATE reminders SET attempts = ?, next_attempt_at = ?, reply_msg_id = '', reply_msg_expires_at = '' WHERE id = ?",
            params![next_attempts, retry_at, reminder_id],
        )?;
        Ok(false)
    }

    pub fn mark_reminder_fired(
        &self,
        reminder_id: i64,
        next_fire_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> StoreResult<()> {
        let conn = self.lock_conn();
        let ts = iso_utc(now);
        if let Some(next_dt) = next_fire_at {
            conn.execute(
                "UPDATE reminders SET fire_at = ?, fired_at = ?, attempts = 0, next_attempt_at = '', reply_msg_id = '', reply_msg_expires_at = '' WHERE id = ?",
                params![iso_utc(next_dt), ts, reminder_id],
            )?;
        } else {
            conn.execute(
                "UPDATE reminders SET status = 'fired', fired_at = ?, attempts = 0, next_attempt_at = '' WHERE id = ?",
                params![ts, reminder_id],
            )?;
        }
        Ok(())
    }

    pub fn cancel_reminder(&self, reminder_id: i64, session_key: Option<&str>) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = if let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            conn.execute(
                "UPDATE reminders SET status = 'cancelled' WHERE id = ? AND session_key = ? AND status = 'pending'",
                params![reminder_id, sk],
            )?
        } else {
            conn.execute(
                "UPDATE reminders SET status = 'cancelled' WHERE id = ? AND status = 'pending'",
                params![reminder_id],
            )?
        };
        Ok(n > 0)
    }

    pub fn cancel_reminder_by_keyword(
        &self,
        session_key: &str,
        keyword: &str,
    ) -> StoreResult<Option<Reminder>> {
        let kw = keyword.trim();
        let skey = session_key.trim();
        if kw.is_empty() || skey.is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn();
        let found: Option<Reminder> = conn
            .query_row(
                "SELECT * FROM reminders WHERE session_key = ? AND status = 'pending' AND INSTR(LOWER(content), LOWER(?)) > 0 ORDER BY fire_at ASC LIMIT 1",
                params![skey, kw],
                row_to_reminder,
            )
            .optional()?;
        if let Some(ref rem) = found {
            conn.execute(
                "UPDATE reminders SET status = 'cancelled' WHERE id = ?",
                params![rem.id],
            )?;
        }
        Ok(found)
    }

    pub fn delete_reminder(&self, reminder_id: i64) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = conn.execute("DELETE FROM reminders WHERE id = ?", params![reminder_id])?;
        Ok(n > 0)
    }

    // -------------------- Read-Later Bookmarks (Item 6) --------------------

    pub fn upsert_bookmark(
        &self,
        session_key: &str,
        url: &str,
        title: &str,
        summary: &str,
        tags: &str,
    ) -> StoreResult<Bookmark> {
        let skey = session_key.trim();
        let clean_url = truncate_chars(url.trim(), 500);
        if skey.is_empty() || clean_url.is_empty() {
            return Err(StoreError::Validation("收藏链接不能为空".to_string()));
        }
        let clean_title = truncate_chars(&collapse_whitespace(title), 140);
        let clean_summary = truncate_chars(&collapse_whitespace(summary), 600);
        let clean_tags = truncate_chars(&collapse_whitespace(tags), 120);
        let now = now_iso_utc();
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO bookmarks (session_key, url, title, summary, tags, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(session_key, url) DO UPDATE SET
                title = CASE WHEN excluded.title != '' THEN excluded.title ELSE bookmarks.title END,
                summary = CASE WHEN excluded.summary != '' THEN excluded.summary ELSE bookmarks.summary END,
                tags = CASE WHEN excluded.tags != '' THEN excluded.tags ELSE bookmarks.tags END,
                embedding = CASE
                    WHEN (excluded.title != '' AND excluded.title != bookmarks.title)
                      OR (excluded.summary != '' AND excluded.summary != bookmarks.summary)
                      OR (excluded.tags != '' AND excluded.tags != bookmarks.tags)
                    THEN NULL
                    ELSE bookmarks.embedding
                END,
                updated_at = excluded.updated_at
            ",
            params![
                skey,
                clean_url,
                clean_title,
                clean_summary,
                clean_tags,
                now,
                now
            ],
        )?;
        let item = conn.query_row(
            "SELECT id, session_key, url, title, summary, tags, created_at, updated_at FROM bookmarks WHERE session_key = ? AND url = ?",
            params![skey, clean_url],
            row_to_bookmark,
        )?;
        Ok(item)
    }

    pub fn list_bookmarks(
        &self,
        session_key: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<Bookmark>> {
        let conn = self.lock_conn();
        let lim = limit.clamp(1, 200) as i64;
        if let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            let mut stmt = conn.prepare_cached(
                "SELECT id, session_key, url, title, summary, tags, created_at, updated_at FROM bookmarks WHERE session_key = ? ORDER BY updated_at DESC, id DESC LIMIT ?",
            )?;
            let rows = stmt
                .query_map(params![sk, lim], row_to_bookmark)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT id, session_key, url, title, summary, tags, created_at, updated_at FROM bookmarks ORDER BY updated_at DESC, id DESC LIMIT ?",
            )?;
            let rows = stmt
                .query_map(params![lim], row_to_bookmark)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn search_bookmarks(
        &self,
        session_key: Option<&str>,
        query: &str,
        query_vec: Option<&[f32]>,
        limit: usize,
    ) -> StoreResult<Vec<Bookmark>> {
        let skey = session_key.map(str::trim).filter(|s| !s.is_empty());
        let q = query.trim();
        let lim = limit.clamp(1, 50);
        if q.is_empty() && query_vec.is_none() {
            return self.list_bookmarks(skey, lim);
        }

        // Reuse memory keyword extractor so natural-language queries ("我之前发的那篇交叉编译文章") match cleanly
        let mut toks = crate::llm::memory::extract_recall_keywords(q, 6);
        if toks.is_empty() && !q.is_empty() {
            toks = q
                .split(|c: char| c.is_whitespace() || matches!(c, '，' | ',' | '、'))
                .filter(|s| !s.is_empty())
                .take(4)
                .map(|s| s.to_string())
                .collect();
        }

        let mut lexical_rank: HashMap<i64, usize> = HashMap::new();
        let mut by_id: HashMap<i64, Bookmark> = HashMap::new();

        {
            let conn = self.lock_conn();
            let fts_toks: Vec<&String> = toks.iter().filter(|t| t.chars().count() >= 3).collect();
            let mut fts_hit = false;
            if self.fts_enabled && !fts_toks.is_empty() {
                let expr = fts_toks
                    .iter()
                    .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let (sql, bind): (&str, Vec<rusqlite::types::Value>) = if let Some(sk) = skey {
                    (
                        "SELECT b.id, b.session_key, b.url, b.title, b.summary, b.tags, b.created_at, b.updated_at
                         FROM bookmarks_fts f
                         JOIN bookmarks b ON b.id = f.rowid
                         WHERE bookmarks_fts MATCH ? AND b.session_key = ?
                         ORDER BY bm25(bookmarks_fts) ASC, b.updated_at DESC
                         LIMIT ?",
                        vec![
                            rusqlite::types::Value::Text(expr),
                            rusqlite::types::Value::Text(sk.to_string()),
                            rusqlite::types::Value::Integer((lim * 2) as i64),
                        ],
                    )
                } else {
                    (
                        "SELECT b.id, b.session_key, b.url, b.title, b.summary, b.tags, b.created_at, b.updated_at
                         FROM bookmarks_fts f
                         JOIN bookmarks b ON b.id = f.rowid
                         WHERE bookmarks_fts MATCH ?
                         ORDER BY bm25(bookmarks_fts) ASC, b.updated_at DESC
                         LIMIT ?",
                        vec![
                            rusqlite::types::Value::Text(expr),
                            rusqlite::types::Value::Integer((lim * 2) as i64),
                        ],
                    )
                };
                if let Ok(mut stmt) = conn.prepare_cached(sql) {
                    if let Ok(iter) =
                        stmt.query_map(rusqlite::params_from_iter(bind.iter()), row_to_bookmark)
                    {
                        for (idx, item) in iter.flatten().enumerate() {
                            fts_hit = true;
                            lexical_rank.insert(item.id, idx + 1);
                            by_id.insert(item.id, item);
                        }
                    }
                }
            }

            let fallback_toks: Vec<&String> = if !self.fts_enabled || !fts_hit {
                toks.iter().collect()
            } else {
                toks.iter().filter(|t| t.chars().count() < 3).collect()
            };
            if !fallback_toks.is_empty() {
                let ors = vec![
                    "(INSTR(LOWER(title), LOWER(?)) > 0 OR INSTR(LOWER(summary), LOWER(?)) > 0 OR INSTR(LOWER(tags), LOWER(?)) > 0 OR INSTR(LOWER(url), LOWER(?)) > 0)";
                    fallback_toks.len()
                ]
                .join(" OR ");
                let (sql, mut bind) = if let Some(sk) = skey {
                    (
                        format!(
                            "SELECT id, session_key, url, title, summary, tags, created_at, updated_at FROM bookmarks WHERE session_key = ? AND ({ors}) ORDER BY updated_at DESC LIMIT ?"
                        ),
                        vec![rusqlite::types::Value::Text(sk.to_string())],
                    )
                } else {
                    (
                        format!(
                            "SELECT id, session_key, url, title, summary, tags, created_at, updated_at FROM bookmarks WHERE ({ors}) ORDER BY updated_at DESC LIMIT ?"
                        ),
                        Vec::new(),
                    )
                };
                for t in &fallback_toks {
                    for _ in 0..4 {
                        bind.push(rusqlite::types::Value::Text((*t).clone()));
                    }
                }
                bind.push(rusqlite::types::Value::Integer((lim * 2) as i64));
                if let Ok(mut stmt) = conn.prepare(&sql) {
                    if let Ok(iter) =
                        stmt.query_map(rusqlite::params_from_iter(bind.iter()), row_to_bookmark)
                    {
                        let base_rank = lexical_rank.len();
                        for (idx, item) in iter.flatten().enumerate() {
                            if by_id.contains_key(&item.id) {
                                continue;
                            }
                            lexical_rank.insert(item.id, base_rank + idx + 1);
                            by_id.insert(item.id, item);
                        }
                    }
                }
            }

            // Zero-alloc inline BLOB cosine scoring: only materialize Bookmark rows passing threshold (~5 KiB vs 4–7 MiB)
            let mut vec_scored: Vec<(f32, Bookmark)> = Vec::new();
            if let (Some(sk), Some(qvec)) = (skey, query_vec.filter(|v| !v.is_empty())) {
                // ponytail: linear BLOB scan per session; switch to ANN index only if bookmarks exceed ~5,000 per session
                if let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT id, session_key, url, title, summary, tags, created_at, updated_at, embedding FROM bookmarks WHERE session_key = ? AND embedding IS NOT NULL ORDER BY updated_at DESC, id DESC LIMIT 300",
                ) {
                    if let Ok(iter) = stmt.query_map(params![sk], |r| {
                        let sim = r
                            .get_ref("embedding")
                            .ok()
                            .and_then(|v| v.as_blob().ok())
                            .map(|b| cosine_similarity_blob(qvec, b))
                            .unwrap_or(0.0);
                        if sim >= 0.25 {
                            Ok(Some((sim, row_to_bookmark(r)?)))
                        } else {
                            Ok(None)
                        }
                    }) {
                        for item in iter.flatten().flatten() {
                            vec_scored.push(item);
                        }
                    }
                }
            }
            drop(conn);

            if !vec_scored.is_empty() {
                vec_scored.sort_by(|a, b| {
                    b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
                });
                let mut rrf: HashMap<i64, f64> = HashMap::new();
                for (id, rank) in &lexical_rank {
                    *rrf.entry(*id).or_default() += 1.0 / (60.0 + *rank as f64);
                }
                for (idx, (_, bm)) in vec_scored.into_iter().take(lim * 2).enumerate() {
                    *rrf.entry(bm.id).or_default() += 1.0 / (60.0 + (idx + 1) as f64);
                    by_id.entry(bm.id).or_insert(bm);
                }
                let mut fused: Vec<(f64, Bookmark)> = by_id
                    .into_iter()
                    .map(|(id, bm)| (rrf.get(&id).copied().unwrap_or(0.0), bm))
                    .collect();
                fused.sort_by(|a, b| {
                    b.0.partial_cmp(&a.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.1.updated_at.cmp(&a.1.updated_at))
                });
                return Ok(fused.into_iter().take(lim).map(|(_, b)| b).collect());
            }
        }

        let mut ranked: Vec<(usize, Bookmark)> = by_id
            .into_iter()
            .map(|(id, bm)| (lexical_rank.get(&id).copied().unwrap_or(999), bm))
            .collect();
        ranked.sort_by_key(|a| a.0);
        Ok(ranked.into_iter().take(lim).map(|(_, b)| b).collect())
    }

    pub fn set_bookmark_embedding(&self, bookmark_id: i64, embedding: &[f32]) -> StoreResult<()> {
        if embedding.is_empty() {
            return Ok(());
        }
        let blob = encode_embedding_blob(embedding);
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE bookmarks SET embedding = ? WHERE id = ?",
            params![blob, bookmark_id],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(
        &self,
        bookmark_id: i64,
        session_key: Option<&str>,
    ) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = if let Some(sk) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            conn.execute(
                "DELETE FROM bookmarks WHERE id = ? AND session_key = ?",
                params![bookmark_id, sk],
            )?
        } else {
            conn.execute("DELETE FROM bookmarks WHERE id = ?", params![bookmark_id])?
        };
        Ok(n > 0)
    }

    // -------------------- Custom Webhook Tools (Item 2) --------------------

    pub fn list_custom_tools(&self, only_enabled: bool) -> StoreResult<Vec<CustomTool>> {
        let sql = if only_enabled {
            "SELECT * FROM custom_tools WHERE enabled = 1 ORDER BY id ASC"
        } else {
            "SELECT * FROM custom_tools ORDER BY enabled DESC, id ASC"
        };
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let rows = stmt
            .query_map([], row_to_custom_tool)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_custom_tool(&self, input: &CustomToolInput) -> StoreResult<CustomTool> {
        let name = input.name.trim();
        if name.is_empty()
            || name.len() > 48
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            || !name
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
        {
            return Err(StoreError::Validation(
                "工具名称必须以字母开头，仅含字母/数字/下划线/连字符（<=48字符）".to_string(),
            ));
        }
        let reserved = [
            "get_weather",
            "update_weather_policy",
            "manage_reminder",
            "web_search",
            "save_bookmark",
            "search_bookmarks",
        ];
        if reserved.iter().any(|r| r.eq_ignore_ascii_case(name)) {
            return Err(StoreError::Validation(format!(
                "工具名 '{name}' 为系统保留名称，请换一个"
            )));
        }
        let desc = truncate_chars(&collapse_whitespace(&input.description), 240);
        if desc.is_empty() {
            return Err(StoreError::Validation("工具描述不能为空".to_string()));
        }
        let method = match input.method.trim().to_ascii_uppercase().as_str() {
            "POST" => "POST",
            _ => "GET",
        };
        let url = input.url.trim();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(StoreError::Validation(
                "工具 URL 必须以 http:// 或 https:// 开头".to_string(),
            ));
        }
        let headers_json =
            serde_json::to_string(&input.headers).unwrap_or_else(|_| "{}".to_string());
        let schema_json =
            serde_json::to_string(&input.params_schema).unwrap_or_else(|_| "{}".to_string());
        let now = now_iso_utc();
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO custom_tools (name, description, method, url, headers_json, params_schema_json, enabled, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(name) DO UPDATE SET
                description = excluded.description,
                method = excluded.method,
                url = excluded.url,
                headers_json = excluded.headers_json,
                params_schema_json = excluded.params_schema_json,
                enabled = excluded.enabled,
                updated_at = excluded.updated_at
            ",
            params![
                name,
                desc,
                method,
                url,
                headers_json,
                schema_json,
                if input.enabled { 1 } else { 0 },
                now,
            ],
        )?;
        let tool = conn.query_row(
            "SELECT * FROM custom_tools WHERE name = ?",
            params![name],
            row_to_custom_tool,
        )?;
        Ok(tool)
    }

    pub fn delete_custom_tool(&self, tool_id: i64) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = conn.execute("DELETE FROM custom_tools WHERE id = ?", params![tool_id])?;
        Ok(n > 0)
    }

    // -------------------- Memory Embeddings + Hybrid RRF (Item 3) --------------------

    pub fn set_memory_embedding(&self, memory_id: i64, embedding: &[f32]) -> StoreResult<()> {
        if embedding.is_empty() {
            return Ok(());
        }
        let blob = encode_embedding_blob(embedding);
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE user_memories SET embedding = ? WHERE id = ?",
            params![blob, memory_id],
        )?;
        Ok(())
    }

    pub fn list_memories_missing_embedding(
        &self,
        session_key: &str,
        limit: usize,
    ) -> StoreResult<Vec<(i64, String)>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT id, fact FROM user_memories WHERE session_key = ? AND embedding IS NULL ORDER BY updated_at DESC LIMIT ?",
        )?;
        let rows = stmt
            .query_map(params![session_key.trim(), limit.clamp(1, 50) as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn has_session_embeddings(&self, session_key: &str) -> bool {
        let skey = session_key.trim();
        if skey.is_empty() {
            return false;
        }
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM user_memories WHERE session_key = ?1 AND embedding IS NOT NULL) OR EXISTS(SELECT 1 FROM bookmarks WHERE session_key = ?1 AND embedding IS NOT NULL)",
            params![skey],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v != 0)
        .unwrap_or(false)
    }

    /// Pure-Rust zero-alloc cosine similarity search over SQLite BLOB embeddings for a session's memories.
    /// ponytail: linear scan over <= 300 session memories (< 0.2ms, ~5 KiB peak); switch to ANN if per-session memories exceed ~5,000.
    pub fn search_memories_by_embedding(
        &self,
        session_key: &str,
        query_vec: &[f32],
        limit: usize,
    ) -> StoreResult<Vec<(crate::models::UserMemory, f32)>> {
        if query_vec.is_empty() {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(crate::models::UserMemory, f32)> = {
            let conn = self.lock_conn();
            let mut stmt = conn.prepare_cached(
                "
                SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at, embedding
                FROM user_memories
                WHERE session_key = ? AND embedding IS NOT NULL
                ORDER BY updated_at DESC, id DESC
                LIMIT 300
                ",
            )?;
            let mut out = Vec::new();
            for item in stmt.query_map(params![session_key.trim()], |r| {
                let sim = r
                    .get_ref("embedding")
                    .ok()
                    .and_then(|v| v.as_blob().ok())
                    .map(|b| cosine_similarity_blob(query_vec, b))
                    .unwrap_or(0.0);
                if sim < 0.28 {
                    return Ok(None);
                }
                let mem = crate::models::UserMemory {
                    id: r.get("id")?,
                    session_key: r.get("session_key")?,
                    fact: r.get("fact")?,
                    kind: r
                        .get::<_, Option<String>>("kind")?
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "fact".to_string()),
                    event_date: r
                        .get::<_, Option<String>>("event_date")?
                        .unwrap_or_default(),
                    follow_up: r.get::<_, i64>("follow_up")? != 0,
                    archived: r.get::<_, i64>("archived")? != 0,
                    created_at: r.get("created_at")?,
                    updated_at: r.get("updated_at")?,
                };
                Ok(Some((mem, sim)))
            })? {
                if let Some(pair) = item? {
                    out.push(pair);
                }
            }
            out
        };

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
        });
        scored.truncate(limit.clamp(1, 20));
        Ok(scored)
    }

    // -------------------- Short-Term Mood, Shared Slang & Night Reflection (Items 3 & 4) --------------------

    pub fn update_session_mood(
        &self,
        session_key: &str,
        mood: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<()> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(());
        }
        let clean = truncate_chars(mood.trim(), 24);
        let ts = if clean.is_empty() {
            String::new()
        } else {
            iso_utc(now.unwrap_or_else(Utc::now))
        };
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, mood, mood_updated_at)
            VALUES (?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                mood = excluded.mood,
                mood_updated_at = excluded.mood_updated_at
            ",
            params![skey, clean, ts],
        )?;
        Ok(())
    }

    pub fn get_active_session_mood(
        &self,
        session_key: &str,
        now: Option<DateTime<Utc>>,
    ) -> (String, String) {
        let skey = session_key.trim();
        if skey.is_empty() {
            return (String::new(), String::new());
        }
        let conn = self.lock_conn();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT mood, mood_updated_at FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let Some((mood, ts)) = row else {
            return (String::new(), String::new());
        };
        decay_mood_if_stale(mood, ts, now.unwrap_or_else(Utc::now))
    }

    pub fn set_session_slang(&self, session_key: &str, slang: &[String]) -> StoreResult<Vec<String>> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(Vec::new());
        }
        let mut clean = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for item in slang {
            let s = truncate_chars(&collapse_whitespace(item), 36);
            if s.chars().count() < 2 {
                continue;
            }
            if seen.insert(s.to_lowercase()) {
                clean.push(s);
                if clean.len() >= 12 {
                    break;
                }
            }
        }
        let raw_json = serde_json::to_string(&clean).unwrap_or_else(|_| "[]".to_string());
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, slang_json)
            VALUES (?, ?)
            ON CONFLICT(session_key) DO UPDATE SET slang_json = excluded.slang_json
            ",
            params![skey, raw_json],
        )?;
        Ok(clean)
    }

    pub fn get_session_slang(&self, session_key: &str) -> Vec<String> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Vec::new();
        }
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT slang_json FROM memory_cursor WHERE session_key = ?",
            params![skey],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
    }

    pub fn list_sessions_due_for_reflection(
        &self,
        today_local: &str,
        since_utc: DateTime<Utc>,
        limit: usize,
    ) -> StoreResult<Vec<String>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            SELECT m.session_key
            FROM chat_messages m
            LEFT JOIN memory_cursor c ON c.session_key = m.session_key
            WHERE m.role IN ('user', 'assistant')
              AND m.created_at >= ?
              AND COALESCE(c.last_reflected_date, '') < ?
            GROUP BY m.session_key
            HAVING COUNT(*) >= 4
            ORDER BY MAX(m.id) DESC
            LIMIT ?
            ",
        )?;
        let rows = stmt
            .query_map(
                params![iso_utc(since_utc), today_local, limit.clamp(1, 20) as i64],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn mark_session_reflected(&self, session_key: &str, today_local: &str) -> StoreResult<()> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(());
        }
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, last_reflected_date)
            VALUES (?, ?)
            ON CONFLICT(session_key) DO UPDATE SET last_reflected_date = excluded.last_reflected_date
            ",
            params![skey, truncate_chars(today_local, 10)],
        )?;
        Ok(())
    }
}

fn is_safe_backup_filename(name: &str) -> bool {
    name.starts_with("tinyrobots-")
        && name.ends_with(".db")
        && name.len() <= 64
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}
