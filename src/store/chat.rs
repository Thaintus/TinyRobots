use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, OptionalExtension, Row};

use crate::formatter::get_zone;
use crate::models::{
    affinity_tier, clamp_affinity, collapse_whitespace, iso_utc, now_iso_utc, truncate_chars,
    ChatMessage, ChatSessionSummary, RecallResult, RecalledMessage, SessionFamiliarity,
    SessionNotes, UserMemory, DEFAULT_AFFINITY,
};
use crate::store::{Store, StoreError, StoreResult};

fn row_to_chat_message(r: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    Ok(ChatMessage {
        id: r.get("id")?,
        session_key: r.get("session_key")?,
        role: r.get("role")?,
        content: r.get("content")?,
        provider_name: r
            .get::<_, Option<String>>("provider_name")?
            .unwrap_or_default(),
        model: r.get::<_, Option<String>>("model")?.unwrap_or_default(),
        created_at: r.get("created_at")?,
    })
}

fn row_to_memory(r: &Row<'_>) -> rusqlite::Result<UserMemory> {
    Ok(UserMemory {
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
    })
}

fn norm_memory_kind(raw: Option<&str>) -> &'static str {
    if raw.unwrap_or("").trim().eq_ignore_ascii_case("episode") {
        "episode"
    } else {
        "fact"
    }
}

impl Store {
    // -------------------- Chat Messages & Sessions --------------------

    pub fn count_session_today_turns(
        &self,
        session_key: &str,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<i64> {
        let (start_utc, today_str, _) = Self::local_day_bounds(tz_name, now);
        let skey = session_key.trim();
        let conn = self.lock_conn();
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE session_key = ? AND role = 'user' AND created_at >= ?",
            params![skey, start_utc],
            |r| r.get(0),
        )?;
        let persisted: i64 = conn
            .query_row(
                "SELECT daily_quota_date, daily_user_turns FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .filter(|(d, _)| d == &today_str)
            .map(|(_, n)| n)
            .unwrap_or(0);
        Ok(cnt.max(persisted))
    }

    pub fn count_session_today_images(
        &self,
        session_key: &str,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<i64> {
        let (start_utc, today_str, _) = Self::local_day_bounds(tz_name, now);
        let skey = session_key.trim();
        let conn = self.lock_conn();
        let cnt: i64 = conn.query_row(
            "
            SELECT COUNT(*) FROM chat_messages
            WHERE session_key = ? AND role = 'assistant' AND created_at >= ?
              AND (INSTR(content, '[生成图片') > 0 OR INSTR(content, '[改图') > 0)
            ",
            params![skey, start_utc],
            |r| r.get(0),
        )?;
        let persisted: i64 = conn
            .query_row(
                "SELECT daily_quota_date, daily_image_count FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
            .filter(|(d, _)| d == &today_str)
            .map(|(_, n)| n)
            .unwrap_or(0);
        Ok(cnt.max(persisted))
    }

    pub fn append_chat_message(
        &self,
        session_key: &str,
        role: &str,
        content: &str,
        provider_name: &str,
        model: &str,
        keep_max: usize,
    ) -> StoreResult<i64> {
        let now = now_iso_utc();
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        {
            let mut ins = tx.prepare_cached(
                "
                INSERT INTO chat_messages (session_key, role, content, provider_name, model, created_at)
                VALUES (?, ?, ?, ?, ?, ?)
                ",
            )?;
            ins.execute(params![
                session_key,
                role,
                content,
                provider_name,
                model,
                now
            ])?;
        }
        let inserted_id = tx.last_insert_rowid();
        if keep_max > 0 {
            let cutoff: Option<i64> = {
                let mut q = tx.prepare_cached(
                    "
                    SELECT id FROM chat_messages
                    WHERE session_key = ?
                    ORDER BY id DESC
                    LIMIT 1 OFFSET ?
                    ",
                )?;
                q.query_row(params![session_key, keep_max as i64], |r| r.get(0))
                    .optional()?
            };
            if let Some(cid) = cutoff {
                let mut del = tx.prepare_cached(
                    "DELETE FROM chat_messages WHERE session_key = ? AND id <= ?",
                )?;
                del.execute(params![session_key, cid])?;
            }
        }
        tx.commit()?;
        Ok(inserted_id)
    }

    pub fn get_chat_history(
        &self,
        session_key: &str,
        limit_messages: usize,
    ) -> StoreResult<Vec<ChatMessage>> {
        if limit_messages == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            SELECT * FROM (
                SELECT * FROM chat_messages
                WHERE session_key = ?
                ORDER BY id DESC
                LIMIT ?
            ) sub
            ORDER BY id ASC
            ",
        )?;
        let rows = stmt
            .query_map(
                params![session_key, limit_messages as i64],
                row_to_chat_message,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fetch recent chat history for LLM context while capping repetitive automated push
    /// messages (`weather`, `checkin`, `reset`) to at most `max_auto_pushes` so days of
    /// daily weather cards never evict real user-assistant conversation turns from context.
    pub fn get_chat_history_for_context(
        &self,
        session_key: &str,
        limit_messages: usize,
        max_auto_pushes: usize,
    ) -> StoreResult<Vec<ChatMessage>> {
        if limit_messages == 0 {
            return Ok(Vec::new());
        }
        let fetch_limit = limit_messages
            .saturating_mul(3)
            .min(120.max(limit_messages));
        let raw_desc: Vec<ChatMessage> = {
            let conn = self.lock_conn();
            let mut stmt = conn.prepare_cached(
                "
                SELECT * FROM chat_messages
                WHERE session_key = ?
                ORDER BY id DESC
                LIMIT ?
                ",
            )?;
            let rows = stmt
                .query_map(
                    params![session_key, fetch_limit as i64],
                    row_to_chat_message,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let mut kept = Vec::with_capacity(limit_messages.min(raw_desc.len()));
        let mut auto_pushes = 0usize;
        for msg in raw_desc {
            let is_auto_push = msg.role == "assistant"
                && matches!(msg.model.as_str(), "weather" | "checkin" | "reset");
            if is_auto_push {
                if auto_pushes >= max_auto_pushes {
                    continue;
                }
                auto_pushes += 1;
            }
            kept.push(msg);
            if kept.len() >= limit_messages {
                break;
            }
        }
        kept.reverse();
        Ok(kept)
    }

    pub fn query_chat_messages(
        &self,
        session_key: Option<&str>,
        keyword: Option<&str>,
        role: Option<&str>,
        before_id: Option<i64>,
        limit: usize,
    ) -> StoreResult<(Vec<ChatMessage>, bool, i64)> {
        let clamped_limit = limit.clamp(1, 500) as i64;
        let kw_clean = keyword.map(str::trim).filter(|s| !s.is_empty());
        let use_fts = self.fts_enabled && kw_clean.map(|k| k.chars().count() >= 3).unwrap_or(false);

        let run_query = |with_fts: bool| -> StoreResult<(Vec<ChatMessage>, bool, i64)> {
            let mut clauses: Vec<String> = Vec::new();
            let mut bind: Vec<rusqlite::types::Value> = Vec::new();
            let from_sql = if with_fts {
                "chat_messages m JOIN chat_messages_fts f ON f.rowid = m.id"
            } else {
                "chat_messages m"
            };

            if let Some(sk) = session_key.filter(|s| !s.is_empty()) {
                clauses.push("m.session_key = ?".to_string());
                bind.push(rusqlite::types::Value::Text(sk.to_string()));
            }
            if let Some(r) = role.filter(|r| *r == "user" || *r == "assistant") {
                clauses.push("m.role = ?".to_string());
                bind.push(rusqlite::types::Value::Text(r.to_string()));
            }
            if let Some(kw) = kw_clean {
                if with_fts {
                    let fts_expr = format!("\"{}\"", kw.replace('"', "\"\""));
                    clauses.push("chat_messages_fts MATCH ?".to_string());
                    bind.push(rusqlite::types::Value::Text(fts_expr));
                } else {
                    clauses.push("INSTR(LOWER(m.content), LOWER(?)) > 0".to_string());
                    bind.push(rusqlite::types::Value::Text(kw.to_string()));
                }
            }

            let base_where = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };

            let conn = self.lock_conn();
            let count_sql = format!("SELECT COUNT(*) FROM {from_sql} {base_where}");
            let total: i64 =
                conn.query_row(&count_sql, rusqlite::params_from_iter(bind.iter()), |r| {
                    r.get(0)
                })?;

            if let Some(bid) = before_id {
                clauses.push("m.id < ?".to_string());
                bind.push(rusqlite::types::Value::Integer(bid));
            }
            let page_where = if clauses.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", clauses.join(" AND "))
            };
            bind.push(rusqlite::types::Value::Integer(clamped_limit + 1));

            let page_sql = format!(
                "SELECT m.id, m.session_key, m.role, m.content, m.provider_name, m.model, m.created_at FROM {from_sql} {page_where} ORDER BY m.id DESC LIMIT ?"
            );
            let mut stmt = conn.prepare(&page_sql)?;
            let mut rows = stmt
                .query_map(rusqlite::params_from_iter(bind.iter()), row_to_chat_message)?
                .collect::<Result<Vec<_>, _>>()?;

            let has_more = rows.len() > clamped_limit as usize;
            if has_more {
                rows.truncate(clamped_limit as usize);
            }
            rows.reverse();
            Ok((rows, has_more, total))
        };

        if use_fts {
            if let Ok(res) = run_query(true) {
                return Ok(res);
            }
        }
        run_query(false)
    }

    pub fn get_session_labels(&self) -> StoreResult<HashMap<String, String>> {
        let conn = self.lock_conn();
        let mut labels = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT target_type, target_id, label FROM subscribers WHERE label != ''",
            )?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })? {
                let (tt, tid, lbl) = row?;
                let val = lbl.trim();
                if !val.is_empty() {
                    labels.insert(format!("{tt}:{tid}"), val.to_string());
                }
            }
        }
        {
            let mut stmt = conn
                .prepare_cached("SELECT session_key, label FROM session_labels WHERE label != ''")?;
            for row in
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            {
                let (sk, lbl) = row?;
                let val = lbl.trim();
                if !val.is_empty() {
                    labels.insert(sk, val.to_string());
                }
            }
        }
        Ok(labels)
    }

    pub fn get_session_label(&self, session_key: &str) -> StoreResult<Option<String>> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT label FROM session_labels WHERE session_key = ?")?;
        let lbl: Option<String> = stmt.query_row(params![skey], |r| r.get(0)).optional()?;
        if let Some(val) = lbl.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return Ok(Some(val));
        }
        if let Some((tt, tid)) = skey.split_once(':') {
            let mut sub_stmt = conn.prepare_cached(
                "SELECT label FROM subscribers WHERE target_type = ? AND target_id = ? AND label != ''",
            )?;
            let sub_lbl: Option<String> = sub_stmt
                .query_row(params![tt, tid], |r| r.get(0))
                .optional()?;
            return Ok(sub_lbl
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()));
        }
        Ok(None)
    }

    pub fn set_session_label(&self, session_key: &str, label: &str) -> StoreResult<String> {
        let skey = session_key.trim();
        let clean = truncate_chars(&collapse_whitespace(label), 60);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        if !clean.is_empty() {
            tx.execute(
                "
                INSERT INTO session_labels (session_key, label, updated_at)
                VALUES (?, ?, ?)
                ON CONFLICT(session_key) DO UPDATE SET
                    label = excluded.label,
                    updated_at = excluded.updated_at
                ",
                params![skey, clean, now_iso_utc()],
            )?;
        } else {
            tx.execute(
                "DELETE FROM session_labels WHERE session_key = ?",
                params![skey],
            )?;
        }
        if let Some((ttype, tid)) = skey.split_once(':') {
            if matches!(ttype, "c2c" | "group" | "channel") && !tid.is_empty() {
                tx.execute(
                    "UPDATE subscribers SET label = ? WHERE target_type = ? AND target_id = ?",
                    params![clean, ttype, tid],
                )?;
            }
        }
        tx.commit()?;
        Ok(clean)
    }

    pub fn list_chat_sessions(&self) -> StoreResult<Vec<ChatSessionSummary>> {
        let labels = self.get_session_labels()?;
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            SELECT
                agg.session_key,
                agg.message_count,
                agg.user_count,
                agg.assistant_count,
                agg.first_message_at,
                agg.last_message_at,
                lm.content AS last_content,
                lm.role AS last_role
            FROM (
                SELECT
                    session_key,
                    COUNT(*) AS message_count,
                    SUM(CASE WHEN role = 'user' THEN 1 ELSE 0 END) AS user_count,
                    SUM(CASE WHEN role = 'assistant' THEN 1 ELSE 0 END) AS assistant_count,
                    MIN(created_at) AS first_message_at,
                    MAX(created_at) AS last_message_at,
                    MAX(id) AS last_id
                FROM chat_messages
                GROUP BY session_key
            ) agg
            JOIN chat_messages lm ON lm.id = agg.last_id
            ORDER BY agg.last_message_at DESC, agg.last_id DESC
            ",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let skey: String = r.get(0)?;
                let msg_cnt: i64 = r.get(1)?;
                let u_cnt: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
                let a_cnt: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
                let first_at: String = r.get::<_, Option<String>>(4)?.unwrap_or_default();
                let last_at: String = r.get::<_, Option<String>>(5)?.unwrap_or_default();
                let last_content: String = r.get::<_, Option<String>>(6)?.unwrap_or_default();
                let last_role: String = r.get::<_, Option<String>>(7)?.unwrap_or_default();
                let collapsed = collapse_whitespace(&last_content);
                let preview = if collapsed.chars().count() > 80 {
                    format!("{}…", truncate_chars(&collapsed, 80))
                } else {
                    collapsed
                };
                Ok(ChatSessionSummary {
                    label: labels.get(&skey).cloned().unwrap_or_default(),
                    session_key: skey,
                    message_count: msg_cnt,
                    user_count: u_cnt,
                    assistant_count: a_cnt,
                    first_message_at: first_at,
                    last_message_at: last_at,
                    last_role,
                    last_preview: preview,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn clear_chat_history(&self, session_key: Option<&str>) -> StoreResult<usize> {
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;

        // Snapshot historical turn/day counts into memory_cursor so /clear preserves familiarity
        let snaps: Vec<(String, i64, i64)> = if let Some(skey) = session_key {
            let mut st = tx.prepare(
                "
                SELECT session_key, COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt
                FROM chat_messages
                WHERE session_key = ? AND role = 'user'
                GROUP BY session_key
                ",
            )?;
            let rows: Vec<_> = st
                .query_map(params![skey], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            rows
        } else {
            let mut st = tx.prepare(
                "
                SELECT session_key, COUNT(*) AS u_cnt, COUNT(DISTINCT substr(created_at, 1, 10)) AS d_cnt
                FROM chat_messages
                WHERE role = 'user'
                GROUP BY session_key
                ",
            )?;
            let rows: Vec<_> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            rows
        };
        for (sk, u_cnt, d_cnt) in snaps {
            if u_cnt <= 0 && d_cnt <= 0 {
                continue;
            }
            tx.execute(
                "
                INSERT INTO memory_cursor (session_key, active_days, total_user_turns)
                VALUES (?, ?, ?)
                ON CONFLICT(session_key) DO UPDATE SET
                    active_days = MAX(memory_cursor.active_days, excluded.active_days),
                    total_user_turns = MAX(memory_cursor.total_user_turns, excluded.total_user_turns)
                ",
                params![sk, d_cnt, u_cnt],
            )?;
        }

        let deleted = if let Some(skey) = session_key {
            let n = tx.execute(
                "DELETE FROM chat_messages WHERE session_key = ?",
                params![skey],
            )?;
            tx.execute(
                "UPDATE memory_cursor SET last_message_id = 0, rolling_summary = '', summary_through_id = 0 WHERE session_key = ?",
                params![skey],
            )?;
            n
        } else {
            let n = tx.execute("DELETE FROM chat_messages", [])?;
            tx.execute(
                "UPDATE memory_cursor SET last_message_id = 0, rolling_summary = '', summary_through_id = 0",
                [],
            )?;
            n
        };
        tx.commit()?;
        Ok(deleted)
    }

    pub fn has_chat_message(&self, session_key: &str, message_id: i64) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM chat_messages WHERE id = ? AND session_key = ? LIMIT 1",
                params![message_id, session_key.trim()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    // -------------------- User Long-Term Memories (L1 / L2 / L3) --------------------

    pub fn list_user_memories(
        &self,
        session_key: &str,
        kind: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> StoreResult<Vec<UserMemory>> {
        let skey = session_key.trim();
        let lim = limit.clamp(1, 200) as i64;
        let sql = match (kind.is_some(), include_archived) {
            (true, true) => "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE session_key = ? AND kind = ? ORDER BY archived ASC, follow_up DESC, updated_at DESC, id DESC LIMIT ?",
            (true, false) => "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE session_key = ? AND kind = ? AND archived = 0 ORDER BY archived ASC, follow_up DESC, updated_at DESC, id DESC LIMIT ?",
            (false, true) => "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE session_key = ? ORDER BY archived ASC, follow_up DESC, updated_at DESC, id DESC LIMIT ?",
            (false, false) => "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE session_key = ? AND archived = 0 ORDER BY archived ASC, follow_up DESC, updated_at DESC, id DESC LIMIT ?",
        };
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let rows = if let Some(k) = kind {
            stmt.query_map(params![skey, norm_memory_kind(Some(k)), lim], row_to_memory)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map(params![skey, lim], row_to_memory)?
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(rows)
    }

    pub fn count_user_memories_by_session(&self) -> StoreResult<HashMap<String, i64>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT session_key, COUNT(*) FROM user_memories WHERE archived = 0 GROUP BY session_key",
        )?;
        let mut out = HashMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_user_memory(
        &self,
        session_key: &str,
        fact: &str,
        kind: &str,
        event_date: &str,
        follow_up: bool,
        max_per_session: usize,
    ) -> StoreResult<Option<UserMemory>> {
        let skey = session_key.trim();
        let norm_kind = norm_memory_kind(Some(kind));
        let max_len = if norm_kind == "episode" { 80 } else { 60 };
        let collapsed = collapse_whitespace(fact);
        let cleaned_trim = collapsed
            .trim_matches(|c: char| matches!(c, ' ' | '-' | '•' | '·' | '。' | '；' | ';'));
        let clean = truncate_chars(cleaned_trim, max_len);
        if skey.is_empty() || clean.chars().count() < 2 {
            return Ok(None);
        }
        let ev_date = if norm_kind == "episode" {
            truncate_chars(event_date.trim(), 10)
        } else {
            String::new()
        };
        let fu_int = if norm_kind == "episode" && follow_up {
            1
        } else {
            0
        };
        let now = now_iso_utc();

        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "
            INSERT INTO user_memories (
                session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, 0, ?, ?)
            ON CONFLICT(session_key, fact) DO UPDATE SET
                kind = excluded.kind,
                event_date = CASE WHEN excluded.event_date != '' THEN excluded.event_date ELSE user_memories.event_date END,
                follow_up = excluded.follow_up,
                archived = 0,
                updated_at = excluded.updated_at
            ",
            params![skey, clean, norm_kind, ev_date, fu_int, now, now],
        )?;

        if max_per_session > 0 {
            if norm_kind == "fact" {
                tx.execute(
                    "
                    DELETE FROM user_memories
                    WHERE session_key = ? AND kind = 'fact' AND archived = 0 AND id NOT IN (
                        SELECT id FROM user_memories
                        WHERE session_key = ? AND kind = 'fact' AND archived = 0
                        ORDER BY updated_at DESC, id DESC
                        LIMIT ?
                    )
                    ",
                    params![skey, skey, max_per_session as i64],
                )?;
            } else {
                tx.execute(
                    "
                    UPDATE user_memories
                    SET archived = 1, follow_up = 0
                    WHERE session_key = ? AND kind = 'episode' AND archived = 0 AND id NOT IN (
                        SELECT id FROM user_memories
                        WHERE session_key = ? AND kind = 'episode' AND archived = 0
                        ORDER BY follow_up DESC, event_date DESC, updated_at DESC, id DESC
                        LIMIT ?
                    )
                    ",
                    params![skey, skey, max_per_session as i64],
                )?;
            }
        }
        let item = tx
            .query_row(
                "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE session_key = ? AND fact = ?",
                params![skey, clean],
                row_to_memory,
            )
            .optional()?;
        tx.commit()?;
        Ok(item)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_user_memory(
        &self,
        memory_id: i64,
        session_key: Option<&str>,
        fact: Option<&str>,
        kind: Option<&str>,
        event_date: Option<&str>,
        follow_up: Option<bool>,
        archived: Option<bool>,
    ) -> StoreResult<Option<UserMemory>> {
        let mut conn = self.lock_conn();
        let existing: Option<UserMemory> = if let Some(sk) = session_key {
            conn.query_row(
                "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE id = ? AND session_key = ?",
                params![memory_id, sk.trim()],
                row_to_memory,
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE id = ?",
                params![memory_id],
                row_to_memory,
            )
            .optional()?
        };
        let Some(cur) = existing else {
            return Ok(None);
        };
        let new_kind = match kind {
            Some(k) => norm_memory_kind(Some(k)).to_string(),
            None => cur.kind.clone(),
        };
        let new_fact = if let Some(f) = fact {
            let max_len = if new_kind == "episode" { 80 } else { 60 };
            let collapsed = collapse_whitespace(f);
            let trimmed = collapsed
                .trim_matches(|c: char| matches!(c, ' ' | '-' | '•' | '·' | '。' | '；' | ';'));
            let c = truncate_chars(trimmed, max_len);
            if c.chars().count() < 2 {
                return Err(StoreError::Validation("记忆内容至少 2 个字".to_string()));
            }
            c
        } else {
            cur.fact.clone()
        };
        let new_date = if new_kind == "episode" {
            match event_date {
                Some(d) => truncate_chars(d.trim(), 10),
                None => cur.event_date.clone(),
            }
        } else {
            String::new()
        };
        let new_arch = archived.unwrap_or(cur.archived);
        let new_fu = if new_kind == "episode" && !new_arch {
            follow_up.unwrap_or(cur.follow_up)
        } else {
            false
        };
        let now = now_iso_utc();

        let fact_changed = new_fact != cur.fact;
        let upd = conn.execute(
            "
            UPDATE user_memories
            SET fact = ?, kind = ?, event_date = ?, follow_up = ?, archived = ?,
                embedding = CASE WHEN ? != 0 THEN NULL ELSE embedding END,
                updated_at = ?
            WHERE id = ?
            ",
            params![
                new_fact,
                new_kind,
                new_date,
                if new_fu { 1 } else { 0 },
                if new_arch { 1 } else { 0 },
                if fact_changed { 1 } else { 0 },
                now,
                memory_id,
            ],
        );

        let final_id = match upd {
            Ok(_) => memory_id,
            Err(rusqlite::Error::SqliteFailure(ref f, _))
                if f.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                let dup_id: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM user_memories WHERE session_key = ? AND fact = ? AND id != ?",
                        params![cur.session_key, new_fact, memory_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(did) = dup_id {
                    let tx = conn.transaction()?;
                    tx.execute("DELETE FROM user_memories WHERE id = ?", params![memory_id])?;
                    tx.execute(
                        "UPDATE user_memories SET updated_at = ?, archived = ? WHERE id = ?",
                        params![now, if new_arch { 1 } else { 0 }, did],
                    )?;
                    tx.commit()?;
                    did
                } else {
                    return Err(StoreError::Conflict("重复记忆条目".to_string()));
                }
            }
            Err(e) => return Err(StoreError::Sqlite(e)),
        };

        Ok(conn
            .query_row(
                "SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at FROM user_memories WHERE id = ?",
                params![final_id],
                row_to_memory,
            )
            .optional()?)
    }

    pub fn archive_stale_episodes(
        &self,
        session_key: &str,
        now: Option<DateTime<Utc>>,
        tz_name: &str,
    ) -> StoreResult<usize> {
        let local_today = now
            .unwrap_or_else(Utc::now)
            .with_timezone(&get_zone(tz_name))
            .date_naive();
        let cut_normal = (local_today - Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();
        let cut_fu = (local_today - Duration::days(45))
            .format("%Y-%m-%d")
            .to_string();
        let conn = self.lock_conn();
        let n = conn.execute(
            "
            UPDATE user_memories
            SET archived = 1, follow_up = 0
            WHERE session_key = ? AND kind = 'episode' AND archived = 0
              AND event_date != ''
              AND ((follow_up = 0 AND event_date < ?) OR (follow_up = 1 AND event_date < ?))
            ",
            params![session_key.trim(), cut_normal, cut_fu],
        )?;
        Ok(n)
    }

    pub fn delete_user_memory(
        &self,
        memory_id: i64,
        session_key: Option<&str>,
    ) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = if let Some(sk) = session_key {
            conn.execute(
                "DELETE FROM user_memories WHERE id = ? AND session_key = ?",
                params![memory_id, sk.trim()],
            )?
        } else {
            conn.execute("DELETE FROM user_memories WHERE id = ?", params![memory_id])?
        };
        Ok(n > 0)
    }

    pub fn clear_user_memories(&self, session_key: &str) -> StoreResult<usize> {
        let conn = self.lock_conn();
        let n = conn.execute(
            "DELETE FROM user_memories WHERE session_key = ?",
            params![session_key.trim()],
        )?;
        Ok(n)
    }

    pub fn export_user_memories_markdown(
        &self,
        session_key: &str,
        label: &str,
        tz_name: &str,
    ) -> StoreResult<String> {
        let skey = session_key.trim();
        let all_m = self.list_user_memories(skey, None, true, 150)?;
        let fam = self.get_session_familiarity(skey, tz_name, None)?;
        let title = if !label.is_empty() {
            format!("{label} ({skey})")
        } else {
            skey.to_string()
        };
        let mut lines = vec![
            format!("# 熟人记忆 · {title}"),
            format!(
                "> 关系熟度：{}（互动 {} 天 · {} 轮） · 好感度：{}（{}）",
                fam.label, fam.active_days, fam.total_user_turns, fam.affinity, fam.affinity_label
            ),
            String::new(),
        ];
        if !fam.persona_note.is_empty() {
            lines.push("## 相处印象与人格笔记".to_string());
            lines.push(fam.persona_note);
            lines.push(String::new());
        }
        if !fam.rolling_summary.is_empty() {
            lines.push("## 当前对话前情摘要".to_string());
            lines.push(fam.rolling_summary);
            lines.push(String::new());
        }
        let facts: Vec<&UserMemory> = all_m
            .iter()
            .filter(|m| m.kind == "fact" && !m.archived)
            .collect();
        let episodes: Vec<&UserMemory> = all_m
            .iter()
            .filter(|m| m.kind == "episode" && !m.archived)
            .collect();
        let archived: Vec<&UserMemory> = all_m.iter().filter(|m| m.archived).collect();

        lines.push("## 核心画像（L1）".to_string());
        if facts.is_empty() {
            lines.push("- （暂无）".to_string());
        } else {
            for m in facts {
                lines.push(format!("- {}", m.fact));
            }
        }
        lines.push(String::new());
        lines.push("## 近期日记（L2）".to_string());
        if episodes.is_empty() {
            lines.push("- （暂无）".to_string());
        } else {
            for m in episodes {
                let d_part = if !m.event_date.is_empty() {
                    format!("[{}] ", m.event_date)
                } else {
                    String::new()
                };
                let fu_part = if m.follow_up { "（待跟进）" } else { "" };
                lines.push(format!("- {d_part}{}{fu_part}", m.fact));
            }
        }
        if !archived.is_empty() {
            lines.push(String::new());
            lines.push("## 已归档回忆（L3 可召回）".to_string());
            for m in archived {
                let d_part = if !m.event_date.is_empty() {
                    format!("[{}] ", m.event_date)
                } else {
                    String::new()
                };
                lines.push(format!("- {d_part}{}", m.fact));
            }
        }
        Ok(format!("{}\n", lines.join("\n")))
    }

    // -------------------- Curation Cursor, Familiarity, Rolling Summary & L3 FTS5 Recall --------------------

    pub fn record_session_turn(&self, session_key: &str, local_date: &str) -> StoreResult<()> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(());
        }
        let d_str = truncate_chars(local_date.trim(), 10);
        let conn = self.lock_conn();
        let row: Option<(i64, String, i64, String, i64, i64)> = conn
            .query_row(
                "
                SELECT active_days, last_active_date, total_user_turns,
                       daily_quota_date, daily_user_turns, daily_image_count
                FROM memory_cursor
                WHERE session_key = ?
                ",
                params![skey],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;

        if let Some((mut days, prev_d, prev_turns, prev_qdate, prev_dturns, prev_dimgs)) = row {
            if !d_str.is_empty() && d_str != prev_d {
                days += 1;
            }
            let mut turns = prev_turns + 1;
            if prev_turns == 0 {
                let (u_cnt, d_cnt): (i64, i64) = conn.query_row(
                    "SELECT COUNT(*), COUNT(DISTINCT substr(created_at, 1, 10)) FROM chat_messages WHERE session_key = ? AND role = 'user'",
                    params![skey],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                days = days.max(d_cnt);
                turns = turns.max(u_cnt);
            }
            let next_d = if !d_str.is_empty() {
                d_str.clone()
            } else {
                prev_d
            };
            let (next_qdate, next_dturns, next_dimgs) = if d_str.is_empty() {
                (prev_qdate, prev_dturns, prev_dimgs)
            } else if prev_qdate == d_str {
                (d_str, prev_dturns + 1, prev_dimgs)
            } else {
                (d_str, 1, 0)
            };
            conn.execute(
                "
                UPDATE memory_cursor
                SET active_days = ?, last_active_date = ?, total_user_turns = ?,
                    daily_quota_date = ?, daily_user_turns = ?, daily_image_count = ?
                WHERE session_key = ?
                ",
                params![
                    days,
                    next_d,
                    turns,
                    next_qdate,
                    next_dturns,
                    next_dimgs,
                    skey
                ],
            )?;
        } else {
            let (u_cnt, d_cnt): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COUNT(DISTINCT substr(created_at, 1, 10)) FROM chat_messages WHERE session_key = ? AND role = 'user'",
                params![skey],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let init_days = d_cnt.max(if d_str.is_empty() { 0 } else { 1 });
            let init_turns = u_cnt.max(1);
            let init_dturns = if d_str.is_empty() { 0 } else { 1 };
            conn.execute(
                "
                INSERT INTO memory_cursor (
                    session_key, last_message_id, last_curated_at,
                    active_days, last_active_date, total_user_turns,
                    daily_quota_date, daily_user_turns, daily_image_count
                ) VALUES (?, 0, '', ?, ?, ?, ?, ?, 0)
                ",
                params![skey, init_days, d_str, init_turns, d_str, init_dturns],
            )?;
        }
        Ok(())
    }

    pub fn record_session_image(&self, session_key: &str, local_date: &str) -> StoreResult<()> {
        let skey = session_key.trim();
        let d_str = truncate_chars(local_date.trim(), 10);
        if skey.is_empty() || d_str.is_empty() {
            return Ok(());
        }
        let conn = self.lock_conn();
        let row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT daily_quota_date, daily_user_turns, daily_image_count FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((prev_d, prev_turns, prev_imgs)) = row {
            let (next_turns, next_imgs) = if prev_d == d_str {
                (prev_turns, prev_imgs + 1)
            } else {
                (0, 1)
            };
            conn.execute(
                "UPDATE memory_cursor SET daily_quota_date = ?, daily_user_turns = ?, daily_image_count = ? WHERE session_key = ?",
                params![d_str, next_turns, next_imgs, skey],
            )?;
        } else {
            conn.execute(
                "
                INSERT INTO memory_cursor (session_key, daily_quota_date, daily_user_turns, daily_image_count)
                VALUES (?, ?, 0, 1)
                ",
                params![skey, d_str],
            )?;
        }
        Ok(())
    }

    pub fn get_session_notes(&self, session_key: &str) -> StoreResult<SessionNotes> {
        let skey = session_key.trim();
        let (def_tier, def_lbl) = affinity_tier(DEFAULT_AFFINITY);
        let empty = SessionNotes {
            rolling_summary: String::new(),
            summary_through_id: 0,
            persona_note: String::new(),
            affinity: DEFAULT_AFFINITY,
            affinity_tier: def_tier.to_string(),
            affinity_label: def_lbl.to_string(),
            mood: String::new(),
            mood_updated_at: String::new(),
            slang: Vec::new(),
        };
        if skey.is_empty() {
            return Ok(empty);
        }
        type NotesTuple = (String, i64, String, Option<i32>, String, String, String);
        let conn = self.lock_conn();
        let row: Option<NotesTuple> = conn
            .query_row(
                "SELECT rolling_summary, summary_through_id, persona_note, affinity, mood, mood_updated_at, slang_json FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    ))
                },
            )
            .optional()?;
        let Some((
            rolling_summary,
            summary_through_id,
            persona_note,
            raw_aff,
            raw_mood,
            raw_mood_at,
            slang_raw,
        )) = row
        else {
            return Ok(empty);
        };
        let aff = clamp_affinity(raw_aff.unwrap_or(DEFAULT_AFFINITY));
        let (a_tier, a_lbl) = affinity_tier(aff);
        let (mood, mood_updated_at) =
            crate::store::extras::decay_mood_if_stale(raw_mood, raw_mood_at, Utc::now());
        let slang: Vec<String> = serde_json::from_str(&slang_raw).unwrap_or_default();
        Ok(SessionNotes {
            rolling_summary,
            summary_through_id,
            persona_note,
            affinity: aff,
            affinity_tier: a_tier.to_string(),
            affinity_label: a_lbl.to_string(),
            mood,
            mood_updated_at,
            slang,
        })
    }

    pub fn update_session_notes(
        &self,
        session_key: &str,
        rolling_summary: Option<&str>,
        persona_note: Option<&str>,
        summary_through_id: Option<i64>,
        reset_summary_cursor: bool,
        affinity: Option<i32>,
    ) -> StoreResult<SessionNotes> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return self.get_session_notes("");
        }
        let cur = self.get_session_notes(skey)?;
        let new_sum = match rolling_summary {
            Some(s) => truncate_chars(&collapse_whitespace(s), 360),
            None => cur.rolling_summary,
        };
        let new_persona = match persona_note {
            Some(p) => truncate_chars(&collapse_whitespace(p), 200),
            None => cur.persona_note,
        };
        let mut new_tid = if reset_summary_cursor {
            0
        } else {
            cur.summary_through_id
        };
        if let Some(tid) = summary_through_id {
            new_tid = new_tid.max(tid.max(0));
        }
        let new_aff = affinity.map(clamp_affinity).unwrap_or(cur.affinity);
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, rolling_summary, summary_through_id, persona_note, affinity)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                rolling_summary = excluded.rolling_summary,
                summary_through_id = excluded.summary_through_id,
                persona_note = excluded.persona_note,
                affinity = excluded.affinity
            ",
            params![skey, new_sum, new_tid, new_persona, new_aff],
        )?;
        let (a_tier, a_lbl) = affinity_tier(new_aff);
        Ok(SessionNotes {
            rolling_summary: new_sum,
            summary_through_id: new_tid,
            persona_note: new_persona,
            affinity: new_aff,
            affinity_tier: a_tier.to_string(),
            affinity_label: a_lbl.to_string(),
            mood: cur.mood,
            mood_updated_at: cur.mood_updated_at,
            slang: cur.slang,
        })
    }

    fn window_cutoff_id_conn(
        conn: &rusqlite::Connection,
        session_key: &str,
        window_messages: usize,
    ) -> StoreResult<Option<i64>> {
        if window_messages == 0 {
            let mut stmt =
                conn.prepare_cached("SELECT MAX(id) FROM chat_messages WHERE session_key = ?")?;
            let mx: Option<i64> = stmt.query_row(params![session_key], |r| r.get(0))?;
            return Ok(mx.map(|v| v + 1));
        }
        let mut stmt = conn.prepare_cached(
            "SELECT id FROM chat_messages WHERE session_key = ? ORDER BY id DESC LIMIT 1 OFFSET ?",
        )?;
        let id: Option<i64> = stmt
            .query_row(params![session_key, (window_messages - 1) as i64], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(id)
    }

    pub fn count_overflow_messages(
        &self,
        session_key: &str,
        window_messages: usize,
    ) -> StoreResult<i64> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(0);
        }
        let conn = self.lock_conn();
        let Some(cutoff) = Self::window_cutoff_id_conn(&conn, skey, window_messages)? else {
            return Ok(0);
        };
        let through_id: i64 = {
            let mut stmt = conn.prepare_cached(
                "SELECT summary_through_id FROM memory_cursor WHERE session_key = ?",
            )?;
            stmt.query_row(params![skey], |r| r.get(0))
                .optional()?
                .unwrap_or(0)
        };
        let mut cnt_stmt = conn.prepare_cached(
            "SELECT COUNT(*) FROM chat_messages WHERE session_key = ? AND id > ? AND id < ?",
        )?;
        let cnt: i64 = cnt_stmt.query_row(params![skey, through_id, cutoff], |r| r.get(0))?;
        Ok(cnt)
    }

    pub fn get_overflow_messages_for_summary(
        &self,
        session_key: &str,
        window_messages: usize,
        limit: usize,
    ) -> StoreResult<(Vec<ChatMessage>, i64)> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let conn = self.lock_conn();
        let Some(cutoff) = Self::window_cutoff_id_conn(&conn, skey, window_messages)? else {
            return Ok((Vec::new(), 0));
        };
        let through_id: i64 = {
            let mut stmt = conn.prepare_cached(
                "SELECT summary_through_id FROM memory_cursor WHERE session_key = ?",
            )?;
            stmt.query_row(params![skey], |r| r.get(0))
                .optional()?
                .unwrap_or(0)
        };
        let total: i64 = {
            let mut cnt_stmt = conn.prepare_cached(
                "SELECT COUNT(*) FROM chat_messages WHERE session_key = ? AND id > ? AND id < ?",
            )?;
            cnt_stmt.query_row(params![skey, through_id, cutoff], |r| r.get(0))?
        };
        if total <= 0 {
            return Ok((Vec::new(), 0));
        }
        let lim = limit.clamp(1, 80) as i64;
        let mut stmt = conn.prepare_cached(
            "
            SELECT * FROM (
                SELECT id, session_key, role, content, provider_name, model, created_at
                FROM chat_messages
                WHERE session_key = ? AND id > ? AND id < ?
                ORDER BY id DESC
                LIMIT ?
            ) sub
            ORDER BY id ASC
            ",
        )?;
        let msgs = stmt
            .query_map(params![skey, through_id, cutoff, lim], row_to_chat_message)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((msgs, total))
    }

    pub fn get_session_familiarity(
        &self,
        session_key: &str,
        _tz_name: &str,
        window_messages: Option<usize>,
    ) -> StoreResult<SessionFamiliarity> {
        #[derive(Default)]
        struct CursorRow {
            active_days: i64,
            total_user_turns: i64,
            last_message_id: i64,
            last_curated_at: String,
            rolling_summary: String,
            summary_through_id: i64,
            persona_note: String,
            affinity: Option<i32>,
            mood: String,
            mood_updated_at: String,
            slang_json: String,
        }

        let skey = session_key.trim();
        let conn = self.lock_conn();
        let cur = conn
            .query_row(
                "
                SELECT active_days, total_user_turns, last_message_id, last_curated_at,
                       rolling_summary, summary_through_id, persona_note, affinity,
                       mood, mood_updated_at, slang_json
                FROM memory_cursor
                WHERE session_key = ?
                ",
                params![skey],
                |r| {
                    Ok(CursorRow {
                        active_days: r.get(0)?,
                        total_user_turns: r.get(1)?,
                        last_message_id: r.get(2)?,
                        last_curated_at: r.get(3)?,
                        rolling_summary: r.get(4)?,
                        summary_through_id: r.get(5)?,
                        persona_note: r.get(6)?,
                        affinity: r.get(7)?,
                        mood: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        mood_updated_at: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                        slang_json: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                    })
                },
            )
            .optional()?
            .unwrap_or_default();

        let aff = clamp_affinity(cur.affinity.unwrap_or(DEFAULT_AFFINITY));
        let (aff_tier, aff_label) = affinity_tier(aff);

        let (days, turns) = if cur.total_user_turns > 0 && cur.active_days > 0 {
            (cur.active_days, cur.total_user_turns)
        } else {
            let (u_cnt, d_cnt): (i64, i64) = conn.query_row(
                "
                SELECT COUNT(*), COUNT(DISTINCT substr(created_at, 1, 10))
                FROM chat_messages
                WHERE session_key = ? AND role = 'user'
                ",
                params![skey],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            (cur.active_days.max(d_cnt), cur.total_user_turns.max(u_cnt))
        };

        let (level, label) = if days >= 10 || turns >= 60 {
            ("close", "老铁")
        } else if days >= 3 || turns >= 15 {
            ("familiar", "混熟了")
        } else {
            ("new", "刚认识")
        };

        let uncurated_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE session_key = ? AND id > ?",
            params![skey, cur.last_message_id],
            |r| r.get(0),
        )?;

        let overflow_count = if let Some(win) = window_messages {
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM chat_messages WHERE session_key = ? AND id > ?",
                params![skey, cur.summary_through_id],
                |r| r.get(0),
            )?;
            Some((cnt - (win as i64)).max(0))
        } else {
            None
        };

        let (mood, mood_updated_at) =
            crate::store::extras::decay_mood_if_stale(cur.mood, cur.mood_updated_at, Utc::now());
        let slang: Vec<String> = serde_json::from_str(&cur.slang_json).unwrap_or_default();

        Ok(SessionFamiliarity {
            level: level.to_string(),
            label: label.to_string(),
            active_days: days,
            total_user_turns: turns,
            last_message_id: cur.last_message_id,
            last_curated_at: cur.last_curated_at,
            uncurated_count,
            rolling_summary: cur.rolling_summary,
            summary_through_id: cur.summary_through_id,
            persona_note: cur.persona_note,
            affinity: aff,
            affinity_tier: aff_tier.to_string(),
            affinity_label: aff_label.to_string(),
            mood,
            mood_updated_at,
            slang,
            overflow_count,
        })
    }

    pub fn get_uncurated_messages(
        &self,
        session_key: &str,
        limit: usize,
    ) -> StoreResult<Vec<ChatMessage>> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock_conn();
        let last_mid: i64 = conn
            .query_row(
                "SELECT last_message_id FROM memory_cursor WHERE session_key = ?",
                params![skey],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let lim = limit.clamp(1, 100) as i64;
        let mut stmt = conn.prepare_cached(
            "
            SELECT id, session_key, role, content, provider_name, model, created_at
            FROM chat_messages
            WHERE session_key = ? AND id > ?
            ORDER BY id ASC
            LIMIT ?
            ",
        )?;
        let rows = stmt
            .query_map(params![skey, last_mid, lim], row_to_chat_message)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn advance_memory_cursor(
        &self,
        session_key: &str,
        last_message_id: i64,
    ) -> StoreResult<()> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(());
        }
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, last_message_id, last_curated_at)
            VALUES (?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                last_message_id = CASE
                    WHEN excluded.last_message_id > memory_cursor.last_message_id
                    THEN excluded.last_message_id
                    ELSE memory_cursor.last_message_id
                END,
                last_curated_at = excluded.last_curated_at
            ",
            params![skey, last_message_id.max(0), now_iso_utc()],
        )?;
        Ok(())
    }

    pub fn list_sessions_due_for_curation(
        &self,
        min_messages: usize,
        idle_minutes: i64,
        now: Option<DateTime<Utc>>,
        limit: usize,
    ) -> StoreResult<Vec<String>> {
        let cutoff = iso_utc(now.unwrap_or_else(Utc::now) - Duration::minutes(idle_minutes.max(1)));
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            WITH RECURSIVE sk(k) AS (
                SELECT MIN(session_key) FROM chat_messages
                UNION ALL
                SELECT (SELECT MIN(session_key) FROM chat_messages WHERE session_key > k)
                FROM sk WHERE k IS NOT NULL
            ),
            per_session AS (
                SELECT sk.k AS session_key,
                       (SELECT COUNT(*) FROM chat_messages m
                        WHERE m.session_key = sk.k AND m.id > COALESCE(c.last_message_id, 0)) AS cnt,
                       (SELECT MAX(m.created_at) FROM chat_messages m
                        WHERE m.session_key = sk.k AND m.id > COALESCE(c.last_message_id, 0)) AS last_ts
                FROM sk
                LEFT JOIN memory_cursor c ON c.session_key = sk.k
                WHERE sk.k IS NOT NULL
            )
            SELECT session_key
            FROM per_session
            WHERE cnt >= ? AND last_ts IS NOT NULL AND last_ts <= ?
            ORDER BY last_ts ASC
            LIMIT ?
            ",
        )?;
        let rows = stmt
            .query_map(
                params![
                    min_messages.max(2) as i64,
                    cutoff,
                    limit.clamp(1, 10) as i64
                ],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_sessions_missing_persona(
        &self,
        min_messages: usize,
        limit: usize,
    ) -> StoreResult<Vec<String>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            WITH RECURSIVE sk(k) AS (
                SELECT MIN(session_key) FROM chat_messages
                UNION ALL
                SELECT (SELECT MIN(session_key) FROM chat_messages WHERE session_key > k)
                FROM sk WHERE k IS NOT NULL
            ),
            per_session AS (
                SELECT sk.k AS session_key,
                       (SELECT COUNT(*) FROM chat_messages m WHERE m.session_key = sk.k) AS cnt,
                       (SELECT MAX(m.created_at) FROM chat_messages m WHERE m.session_key = sk.k) AS last_ts
                FROM sk
                LEFT JOIN memory_cursor c ON c.session_key = sk.k
                WHERE sk.k IS NOT NULL AND COALESCE(c.persona_note, '') = ''
            )
            SELECT session_key
            FROM per_session
            WHERE cnt >= ? AND last_ts IS NOT NULL
            ORDER BY last_ts DESC
            LIMIT ?
            ",
        )?;
        let rows = stmt
            .query_map(
                params![min_messages.max(2) as i64, limit.clamp(1, 10) as i64],
                |r| r.get::<_, String>(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn recall_history(
        &self,
        session_key: &str,
        keywords: &[String],
        exclude_message_ids: &HashSet<i64>,
        limit_episodes: usize,
        limit_messages: usize,
    ) -> StoreResult<RecallResult> {
        let skey = session_key.trim();
        let toks: Vec<String> = keywords
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .take(6)
            .collect();
        if skey.is_empty() || toks.is_empty() {
            return Ok(RecallResult::default());
        }

        let toks_low: Vec<String> = toks.iter().map(|t| t.to_lowercase()).collect();
        let conn = self.lock_conn();

        // 1. Memories matching any keyword (include archived facts & episodes so long-term recalls never miss)
        let ep_ors = vec!["INSTR(LOWER(fact), LOWER(?)) > 0"; toks.len()].join(" OR ");
        let ep_sql = format!(
            "
            SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at
            FROM user_memories
            WHERE session_key = ? AND ({ep_ors})
            ORDER BY archived ASC, event_date DESC, updated_at DESC
            LIMIT ?
            "
        );
        let ep_fetch = (limit_episodes.max(1) * 3).min(24) as i64;
        let mut ep_bind: Vec<rusqlite::types::Value> = Vec::with_capacity(toks.len() + 2);
        ep_bind.push(rusqlite::types::Value::Text(skey.to_string()));
        for t in &toks {
            ep_bind.push(rusqlite::types::Value::Text(t.clone()));
        }
        ep_bind.push(rusqlite::types::Value::Integer(ep_fetch));
        let mut ep_stmt = conn.prepare(&ep_sql)?;
        let ep_raw: Vec<UserMemory> = ep_stmt
            .query_map(rusqlite::params_from_iter(ep_bind.iter()), row_to_memory)?
            .collect::<Result<Vec<_>, _>>()?;
        drop(ep_stmt);

        // 2. Older chat_messages via FTS5 trigram BM25 (len >= 3) + INSTR fallback (len 1..=2 or FTS error)
        let lim_m = limit_messages.max(1);
        let mut candidates: Vec<(RecalledMessage, f64)> = Vec::new();
        let mut seen_ids: HashSet<i64> = HashSet::new();

        let fts_toks: Vec<&String> = toks.iter().filter(|t| t.chars().count() >= 3).collect();
        let mut fts_failed = false;
        let cand_fetch = ((lim_m * 5) + exclude_message_ids.len() + 8).min(80) as i64;
        if self.fts_enabled && !fts_toks.is_empty() {
            let match_expr = fts_toks
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");
            let fts_res = conn.prepare_cached(
                "
                SELECT m.id, m.role, m.content, m.created_at, bm25(chat_messages_fts) AS rank
                FROM chat_messages_fts f
                JOIN chat_messages m ON m.id = f.rowid
                WHERE chat_messages_fts MATCH ? AND m.session_key = ?
                ORDER BY rank ASC, m.id DESC
                LIMIT ?
                ",
            );
            match fts_res {
                Ok(mut stmt) => match stmt.query_map(params![match_expr, skey, cand_fetch], |r| {
                    Ok((
                        RecalledMessage {
                            id: r.get(0)?,
                            role: r.get(1)?,
                            content: r.get(2)?,
                            created_at: r.get(3)?,
                        },
                        r.get::<_, f64>(4).unwrap_or(0.0),
                    ))
                }) {
                    Ok(iter) => {
                        for item in iter {
                            match item {
                                Ok((msg, bm25_rank)) => {
                                    if exclude_message_ids.contains(&msg.id)
                                        || !seen_ids.insert(msg.id)
                                    {
                                        continue;
                                    }
                                    // SQLite bm25() is negative (more negative = stronger match)
                                    let bm25_bonus = (-bm25_rank).clamp(0.0, 20.0) * 0.25;
                                    candidates.push((msg, bm25_bonus));
                                }
                                Err(_) => {
                                    fts_failed = true;
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => fts_failed = true,
                },
                Err(_) => fts_failed = true,
            }
        }

        let short_toks: Vec<&String> = if !self.fts_enabled || fts_failed {
            toks.iter().collect()
        } else {
            toks.iter().filter(|t| t.chars().count() < 3).collect()
        };

        if !short_toks.is_empty() {
            let m_ors = vec!["INSTR(LOWER(content), LOWER(?)) > 0"; short_toks.len()].join(" OR ");
            let m_sql = format!(
                "
                SELECT id, role, content, created_at
                FROM chat_messages
                WHERE session_key = ? AND ({m_ors})
                ORDER BY id DESC
                LIMIT ?
                "
            );
            let mut m_bind: Vec<rusqlite::types::Value> = Vec::with_capacity(short_toks.len() + 2);
            m_bind.push(rusqlite::types::Value::Text(skey.to_string()));
            for t in &short_toks {
                m_bind.push(rusqlite::types::Value::Text((*t).clone()));
            }
            m_bind.push(rusqlite::types::Value::Integer(cand_fetch));
            let mut stmt2 = conn.prepare(&m_sql)?;
            for item in stmt2.query_map(rusqlite::params_from_iter(m_bind.iter()), |r| {
                Ok(RecalledMessage {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    content: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })? {
                let msg = item?;
                if exclude_message_ids.contains(&msg.id) || !seen_ids.insert(msg.id) {
                    continue;
                }
                candidates.push((msg, 0.5));
            }
        }
        // Release the global SQLite mutex before CPU-side lowercase scoring and sorting.
        drop(conn);

        // Rank episodes using precomputed O(N) keyword hit counts instead of O(N log N) lowercasing
        let mut ep_scored: Vec<(usize, UserMemory)> = ep_raw
            .into_iter()
            .map(|ep| {
                let low = ep.fact.to_lowercase();
                let hits = toks_low.iter().filter(|t| low.contains(t.as_str())).count();
                (hits, ep)
            })
            .collect();
        ep_scored.sort_by(|(ah, a), (bh, b)| {
            bh.cmp(ah)
                .then_with(|| a.archived.cmp(&b.archived))
                .then_with(|| b.event_date.cmp(&a.event_date))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        let ep_candidates: Vec<UserMemory> = ep_scored
            .into_iter()
            .take(limit_episodes.max(1))
            .map(|(_, ep)| ep)
            .collect();

        // Hybrid score: distinct keyword coverage + BM25 + recency - weather/filler noise penalty
        let max_id = candidates
            .iter()
            .map(|(m, _)| m.id)
            .max()
            .unwrap_or(1)
            .max(1) as f64;
        let mut scored: Vec<(RecalledMessage, f64)> = candidates
            .into_iter()
            .map(|(msg, bm25_bonus)| {
                let c_low = msg.content.to_lowercase();
                let mut kw_score = 0.0;
                for t in &toks_low {
                    if c_low.contains(t.as_str()) {
                        // Longer specific tokens carry stronger signal than 1-2 char tokens
                        let weight = match t.chars().count() {
                            0..=1 => 1.2,
                            2 => 2.2,
                            _ => 3.5,
                        };
                        kw_score += weight;
                    }
                }
                let recency = (msg.id as f64 / max_id) * 0.8;
                let char_len = msg.content.chars().count();
                let noise_penalty =
                    if msg.content.contains("实况：") && msg.content.contains("今天：") {
                        4.0
                    } else if char_len <= 4 {
                        1.5
                    } else {
                        0.0
                    };
                // Prefer user-originated factual statements slightly over assistant chatter on ties
                let role_bonus = if msg.role == "user" { 0.35 } else { 0.0 };
                let total = kw_score + bm25_bonus + recency + role_bonus - noise_penalty;
                (msg, total)
            })
            .filter(|(_, score)| *score > 0.0)
            .collect();

        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.0.id.cmp(&a.0.id))
        });

        // Select top matches and optionally pair immediate conversational neighbors for complete context
        let mut picked_ids: HashSet<i64> = HashSet::new();
        let mut msgs_out: Vec<RecalledMessage> = Vec::new();
        let anchor_budget = if lim_m >= 4 { lim_m - 1 } else { lim_m };
        for (msg, _) in scored.into_iter().take(anchor_budget) {
            if picked_ids.insert(msg.id) {
                msgs_out.push(msg);
            }
        }

        // Pair the top anchor's adjacent reply/question if room remains
        if msgs_out.len() < lim_m && !msgs_out.is_empty() {
            let anchors: Vec<(i64, String)> = msgs_out
                .iter()
                .take(2)
                .map(|m| (m.id, m.role.clone()))
                .collect();
            let conn = self.lock_conn();
            for (aid, arole) in anchors {
                if msgs_out.len() >= lim_m {
                    break;
                }
                let neighbor_sql = if arole == "user" {
                    "SELECT id, role, content, created_at FROM chat_messages WHERE session_key = ? AND id > ? AND role = 'assistant' ORDER BY id ASC LIMIT 1"
                } else {
                    "SELECT id, role, content, created_at FROM chat_messages WHERE session_key = ? AND id < ? AND role = 'user' ORDER BY id DESC LIMIT 1"
                };
                if let Ok(mut stmt) = conn.prepare_cached(neighbor_sql) {
                    if let Ok(Some(nb)) = stmt
                        .query_row(params![skey, aid], |r| {
                            Ok(RecalledMessage {
                                id: r.get(0)?,
                                role: r.get(1)?,
                                content: r.get(2)?,
                                created_at: r.get(3)?,
                            })
                        })
                        .optional()
                    {
                        if (nb.id - aid).abs() <= 2
                            && !exclude_message_ids.contains(&nb.id)
                            && picked_ids.insert(nb.id)
                        {
                            msgs_out.push(nb);
                        }
                    }
                }
            }
        }

        msgs_out.sort_by_key(|m| m.id);
        Ok(RecallResult {
            episodes: ep_candidates,
            messages: msgs_out,
        })
    }

    // -------------------- Opt-In Proactive Follow-Up Check-Ins --------------------

    pub fn get_checkin_flags(&self, session_key: &str) -> StoreResult<(bool, String)> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok((false, String::new()));
        }
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT checkin_enabled, last_checkin_at FROM memory_cursor WHERE session_key = ?",
        )?;
        let row: Option<(i64, String)> = stmt
            .query_row(params![skey], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row
            .map(|(en, ts)| (en != 0, ts))
            .unwrap_or((false, String::new())))
    }

    pub fn get_checkin_status(&self, session_key: &str) -> StoreResult<(bool, String, usize)> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok((false, String::new(), 0));
        }
        let conn = self.lock_conn();
        let row: Option<(i64, String)> = {
            let mut stmt = conn.prepare_cached(
                "SELECT checkin_enabled, last_checkin_at FROM memory_cursor WHERE session_key = ?",
            )?;
            stmt.query_row(params![skey], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
        };
        let (enabled, last_at) = row
            .map(|(en, ts)| (en != 0, ts))
            .unwrap_or((false, String::new()));
        let mut cnt_stmt = conn.prepare_cached(
            "SELECT COUNT(*) FROM user_memories WHERE session_key = ? AND kind = 'episode' AND archived = 0 AND follow_up = 1",
        )?;
        let pending_followups: i64 = cnt_stmt.query_row(params![skey], |r| r.get(0))?;
        Ok((enabled, last_at, pending_followups.max(0) as usize))
    }

    pub fn set_checkin_enabled(&self, session_key: &str, enabled: bool) -> StoreResult<bool> {
        let skey = session_key.trim();
        if skey.is_empty() {
            return Ok(false);
        }
        let conn = self.lock_conn();
        let val = if enabled { 1 } else { 0 };
        conn.execute(
            "
            INSERT INTO memory_cursor (session_key, checkin_enabled)
            VALUES (?, ?)
            ON CONFLICT(session_key) DO UPDATE SET checkin_enabled = excluded.checkin_enabled
            ",
            params![skey, val],
        )?;
        Ok(enabled)
    }

    pub fn list_due_proactive_checkins(
        &self,
        tz_name: &str,
        min_idle_hours: i64,
        min_cooldown_hours: i64,
        now: Option<DateTime<Utc>>,
        limit: usize,
    ) -> StoreResult<Vec<(String, UserMemory)>> {
        let now_utc = now.unwrap_or_else(Utc::now);
        let local_today = now_utc.with_timezone(&get_zone(tz_name)).date_naive();
        let today_str = local_today.format("%Y-%m-%d").to_string();
        let earliest_ep_date = (local_today - Duration::days(7))
            .format("%Y-%m-%d")
            .to_string();
        let idle_cutoff = iso_utc(now_utc - Duration::hours(min_idle_hours.max(1)));
        let cd_cutoff = iso_utc(now_utc - Duration::hours(min_cooldown_hours.max(1)));

        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            SELECT c.session_key
            FROM memory_cursor c
            WHERE c.checkin_enabled = 1
              AND (c.last_checkin_at = '' OR c.last_checkin_at <= ?)
              AND COALESCE((SELECT m.created_at FROM chat_messages m WHERE m.session_key = c.session_key ORDER BY m.id DESC LIMIT 1), '') <= ?
              AND EXISTS (
                  SELECT 1 FROM user_memories u
                  WHERE u.session_key = c.session_key
                    AND u.kind = 'episode'
                    AND u.archived = 0
                    AND u.follow_up = 1
                    AND u.event_date != ''
                    AND u.event_date <= ?
                    AND u.event_date >= ?
              )
            ORDER BY c.last_checkin_at ASC
            LIMIT ?
            ",
        )?;
        let skeys: Vec<String> = stmt
            .query_map(
                params![
                    cd_cutoff,
                    idle_cutoff,
                    today_str,
                    earliest_ep_date,
                    (limit.clamp(1, 20) * 10).max(50) as i64
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;

        let mut out = Vec::new();
        for skey in skeys {
            let mut ep_stmt = conn.prepare_cached(
                "
                SELECT id, session_key, fact, kind, event_date, follow_up, archived, created_at, updated_at
                FROM user_memories
                WHERE session_key = ?
                  AND kind = 'episode'
                  AND archived = 0
                  AND follow_up = 1
                  AND event_date != ''
                  AND event_date <= ?
                  AND event_date >= ?
                ORDER BY event_date DESC, id DESC
                ",
            )?;
            let candidates: Vec<UserMemory> = ep_stmt
                .query_map(params![skey, today_str, earliest_ep_date], row_to_memory)?
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(item) = candidates
                .into_iter()
                .find(|m| !crate::models::is_bot_operational_episode(&m.fact))
            {
                out.push((skey, item));
                if out.len() >= limit.max(1) {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn mark_checkin_sent(
        &self,
        session_key: &str,
        episode_id: i64,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<()> {
        let skey = session_key.trim();
        let ts = iso_utc(now.unwrap_or_else(Utc::now));
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "
            INSERT INTO memory_cursor (session_key, checkin_enabled, last_checkin_at)
            VALUES (?, 1, ?)
            ON CONFLICT(session_key) DO UPDATE SET last_checkin_at = excluded.last_checkin_at
            ",
            params![skey, ts],
        )?;
        tx.execute(
            "UPDATE user_memories SET follow_up = 0, updated_at = ? WHERE id = ? AND session_key = ?",
            params![ts, episode_id, skey],
        )?;
        tx.commit()?;
        Ok(())
    }
}
