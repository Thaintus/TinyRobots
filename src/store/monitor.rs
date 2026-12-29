use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{Map, Value};

use crate::models::{
    iso_utc, now_iso_utc, parse_iso_utc, truncate_chars, Confidence, Product, PushTarget,
    QueuedPush, ResetEvent, SourceState, TargetType, Tier,
};
use crate::store::{Store, StoreResult};

fn row_to_source_state(r: &Row<'_>) -> rusqlite::Result<SourceState> {
    let last_checked_at: Option<String> = r.get("last_checked_at")?;
    let last_success_at: Option<String> = r.get("last_success_at")?;
    Ok(SourceState {
        source_name: r.get("source_name")?,
        initialized: r.get::<_, i64>("initialized")? != 0,
        etag: r.get("etag")?,
        last_modified: r.get("last_modified")?,
        last_checked_at: parse_iso_utc(last_checked_at.as_deref()),
        last_success_at: parse_iso_utc(last_success_at.as_deref()),
        last_error: r.get("last_error")?,
        consecutive_errors: r.get("consecutive_errors")?,
        total_seen: r.get("total_seen")?,
        last_raw_count: r.get("last_raw_count")?,
        last_duration_ms: r.get("last_duration_ms")?,
    })
}

fn row_to_event(r: &Row<'_>) -> rusqlite::Result<ResetEvent> {
    let tier_s: String = r.get("tier")?;
    let prod_s: String = r.get("product")?;
    let conf_s: String = r.get("confidence")?;
    let pub_s: String = r.get("published_at")?;
    let reasons_raw: String = r.get("match_reasons_json")?;
    let extra_raw: String = r.get("extra_json")?;
    let match_reasons: Vec<String> = serde_json::from_str(&reasons_raw).unwrap_or_default();
    let extra: Map<String, Value> = serde_json::from_str(&extra_raw).unwrap_or_default();
    Ok(ResetEvent {
        fingerprint: r.get("fingerprint")?,
        source_name: r.get("source_name")?,
        source_label: r.get("source_label")?,
        tier: Tier::from_str_lossy(&tier_s),
        product: Product::from_str_lossy(&prod_s),
        title: r.get("title")?,
        summary: r.get("summary")?,
        published_at: parse_iso_utc(Some(&pub_s)).unwrap_or_else(Utc::now),
        url: r.get("url")?,
        original_url: r.get("original_url")?,
        canonical_url: r.get("canonical_url")?,
        tweet_id: r.get("tweet_id")?,
        author: r.get("author")?,
        event_kind: r.get("event_kind")?,
        scope: r.get("scope")?,
        confidence: Confidence::from_str_lossy(&conf_s),
        attribution: r.get("attribution")?,
        published_is_fallback: r.get::<_, i64>("published_is_fallback")? != 0,
        match_reasons,
        extra,
    })
}

impl Store {
    // -------------------- Source State --------------------

    pub fn get_source_state(&self, source_name: &str) -> StoreResult<SourceState> {
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT * FROM source_state WHERE source_name = ?",
                params![source_name],
                row_to_source_state,
            )
            .optional()?;
        Ok(row.unwrap_or_else(|| SourceState::empty(source_name)))
    }

    pub fn list_source_states(&self) -> StoreResult<HashMap<String, SourceState>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached("SELECT * FROM source_state")?;
        let mut map = HashMap::new();
        for item in stmt.query_map([], row_to_source_state)? {
            let st = item?;
            map.insert(st.source_name.clone(), st);
        }
        Ok(map)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_source_success(
        &self,
        source_name: &str,
        checked_at: DateTime<Utc>,
        etag: Option<&str>,
        last_modified: Option<&str>,
        raw_count: usize,
        duration_ms: i64,
        new_events: usize,
        mark_initialized: bool,
        preserve_validators: bool,
    ) -> StoreResult<()> {
        let conn = self.lock_conn();
        let ts = iso_utc(checked_at);
        let init_int = if mark_initialized { 1i64 } else { 0i64 };
        let preserve_int = if preserve_validators { 1i64 } else { 0i64 };
        let mut stmt = conn.prepare_cached(
            "
            INSERT INTO source_state (
                source_name, initialized, etag, last_modified, last_checked_at,
                last_success_at, last_error, consecutive_errors, total_seen,
                last_raw_count, last_duration_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, 0, ?6, ?7, ?8)
            ON CONFLICT(source_name) DO UPDATE SET
                initialized = CASE WHEN source_state.initialized != 0 OR excluded.initialized != 0 THEN 1 ELSE 0 END,
                etag = CASE WHEN ?3 IS NOT NULL THEN ?3 WHEN ?9 != 0 THEN source_state.etag ELSE NULL END,
                last_modified = CASE WHEN ?4 IS NOT NULL THEN ?4 WHEN ?9 != 0 THEN source_state.last_modified ELSE NULL END,
                last_checked_at = excluded.last_checked_at,
                last_success_at = excluded.last_success_at,
                last_error = NULL,
                consecutive_errors = 0,
                total_seen = source_state.total_seen + excluded.total_seen,
                last_raw_count = excluded.last_raw_count,
                last_duration_ms = excluded.last_duration_ms
            ",
        )?;
        stmt.execute(params![
            source_name,
            init_int,
            etag,
            last_modified,
            ts,
            new_events as i64,
            raw_count as i64,
            duration_ms,
            preserve_int,
        ])?;
        Ok(())
    }

    pub fn record_source_error(
        &self,
        source_name: &str,
        checked_at: DateTime<Utc>,
        error: &str,
        duration_ms: i64,
    ) -> StoreResult<()> {
        let conn = self.lock_conn();
        let ts = iso_utc(checked_at);
        let err_short = truncate_chars(error, 500);
        let mut stmt = conn.prepare_cached(
            "
            INSERT INTO source_state (
                source_name, initialized, etag, last_modified, last_checked_at,
                last_success_at, last_error, consecutive_errors, total_seen,
                last_raw_count, last_duration_ms
            ) VALUES (?1, 0, NULL, NULL, ?2, NULL, ?3, 1, 0, 0, ?4)
            ON CONFLICT(source_name) DO UPDATE SET
                last_checked_at = excluded.last_checked_at,
                last_error = excluded.last_error,
                consecutive_errors = source_state.consecutive_errors + 1,
                last_duration_ms = excluded.last_duration_ms
            ",
        )?;
        stmt.execute(params![source_name, ts, err_short, duration_ms])?;
        Ok(())
    }

    // -------------------- Source Overrides --------------------

    pub fn get_source_overrides(&self) -> StoreResult<HashMap<String, bool>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached("SELECT source_name, enabled FROM source_overrides")?;
        let mut out = HashMap::new();
        for row in stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })? {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    pub fn set_source_override(&self, source_name: &str, enabled: bool) -> StoreResult<()> {
        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO source_overrides (source_name, enabled, updated_at)
            VALUES (?, ?, ?)
            ON CONFLICT(source_name) DO UPDATE SET
                enabled = excluded.enabled,
                updated_at = excluded.updated_at
            ",
            params![
                source_name.trim(),
                if enabled { 1 } else { 0 },
                now_iso_utc()
            ],
        )?;
        Ok(())
    }

    pub fn clear_source_override(&self, source_name: &str) -> StoreResult<()> {
        let conn = self.lock_conn();
        conn.execute(
            "DELETE FROM source_overrides WHERE source_name = ?",
            params![source_name.trim()],
        )?;
        Ok(())
    }

    // -------------------- Source Display Order --------------------

    pub fn get_source_order(&self) -> StoreResult<Vec<String>> {
        let Some(raw) = self.get_meta("monitor_sources_order")? else {
            return Ok(Vec::new());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        Ok(serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default())
    }

    pub fn set_source_order(&self, order: &[String]) -> StoreResult<()> {
        if order.is_empty() {
            return self.delete_meta("monitor_sources_order");
        }
        let serialized = serde_json::to_string(order).unwrap_or_else(|_| "[]".to_string());
        self.set_meta("monitor_sources_order", &serialized)
    }

    // -------------------- Seen Events & Cross-Source Deduplication --------------------

    pub fn has_fingerprint(&self, fingerprint: &str) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT 1 FROM seen_events WHERE fingerprint = ? LIMIT 1")?;
        let found: Option<i64> = stmt
            .query_row(params![fingerprint], |r| r.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    /// Check a batch of fingerprints under a single lock and cached prepared statement.
    /// Returns the subset that already exist in `seen_events`.
    pub fn filter_existing_fingerprints<'a>(
        &self,
        fingerprints: impl IntoIterator<Item = &'a str>,
    ) -> StoreResult<std::collections::HashSet<String>> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT 1 FROM seen_events WHERE fingerprint = ? LIMIT 1")?;
        let mut existing = std::collections::HashSet::new();
        for fp in fingerprints {
            if stmt
                .query_row(params![fp], |r| r.get::<_, i64>(0))
                .optional()?
                .is_some()
            {
                existing.insert(fp.to_string());
            }
        }
        Ok(existing)
    }

    /// Seed a batch of new events inside a single SQLite transaction (eliminates per-event WAL
    /// auto-commits during first-run seeding), returning `(seeded, suppressed)`.
    pub fn seed_events_batch(
        &self,
        events: &[ResetEvent],
        now: DateTime<Utc>,
    ) -> StoreResult<(usize, usize)> {
        if events.is_empty() {
            return Ok((0, 0));
        }
        let seen_ts = iso_utc(now);
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let mut seeded = 0usize;
        let mut suppressed = 0usize;
        {
            let mut dup_stmt = tx.prepare_cached(
                "
                SELECT source_name FROM seen_events
                WHERE tweet_id = ?
                  AND status IN ('pushed', 'queued', 'dry_run', 'seeded')
                ORDER BY first_seen_at ASC LIMIT 1
                ",
            )?;
            let mut ins_stmt = tx.prepare_cached(
                "
                INSERT OR IGNORE INTO seen_events (
                    fingerprint, source_name, source_label, tier, product,
                    title, summary, url, original_url, canonical_url,
                    tweet_id, author, event_kind, scope, confidence,
                    attribution, published_at, published_is_fallback, first_seen_at,
                    status, suppress_reason, match_reasons_json, extra_json
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ",
            )?;
            for ev in events {
                let dup_other: Option<String> = ev
                    .tweet_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|tid| {
                        dup_stmt
                            .query_row(params![tid], |r| r.get::<_, String>(0))
                            .optional()
                            .ok()
                            .flatten()
                    });
                let (status, reason_owned, is_suppressed) = match dup_other {
                    Some(other) => ("suppressed", Some(format!("seed_dup_tweet:{other}")), true),
                    None => ("seeded", None, false),
                };
                let reasons_json =
                    serde_json::to_string(&ev.match_reasons).unwrap_or_else(|_| "[]".to_string());
                let extra_json =
                    serde_json::to_string(&ev.extra).unwrap_or_else(|_| "{}".to_string());
                let changed = ins_stmt.execute(params![
                    ev.fingerprint,
                    ev.source_name,
                    ev.source_label,
                    ev.tier.as_str(),
                    ev.product.as_str(),
                    ev.title,
                    ev.summary,
                    ev.url,
                    ev.original_url,
                    ev.canonical_url,
                    ev.tweet_id,
                    ev.author,
                    ev.event_kind,
                    ev.scope,
                    ev.confidence.as_str(),
                    ev.attribution,
                    iso_utc(ev.published_at),
                    if ev.published_is_fallback { 1 } else { 0 },
                    seen_ts,
                    status,
                    reason_owned.as_deref(),
                    reasons_json,
                    extra_json,
                ])?;
                if changed > 0 {
                    if is_suppressed {
                        suppressed += 1;
                    } else {
                        seeded += 1;
                    }
                }
            }
        }
        tx.commit()?;
        Ok((seeded, suppressed))
    }

    pub fn find_duplicate_by_tweet_id(
        &self,
        tweet_id: &str,
        exclude_source: Option<&str>,
    ) -> StoreResult<Option<(String, String)>> {
        if tweet_id.trim().is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn();
        let row = if let Some(excl) = exclude_source {
            conn.query_row(
                "
                SELECT fingerprint, source_name FROM seen_events
                WHERE tweet_id = ? AND source_name != ?
                  AND status IN ('pushed', 'queued', 'dry_run', 'seeded')
                ORDER BY first_seen_at ASC LIMIT 1
                ",
                params![tweet_id, excl],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        } else {
            conn.query_row(
                "
                SELECT fingerprint, source_name FROM seen_events
                WHERE tweet_id = ?
                  AND status IN ('pushed', 'queued', 'dry_run', 'seeded')
                ORDER BY first_seen_at ASC LIMIT 1
                ",
                params![tweet_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        };
        Ok(row)
    }

    pub fn find_duplicate_by_canonical_url(
        &self,
        canonical_url: &str,
    ) -> StoreResult<Option<(String, String)>> {
        if canonical_url.trim().is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "
                SELECT fingerprint, source_name FROM seen_events
                WHERE canonical_url = ?
                  AND status IN ('pushed', 'queued', 'dry_run', 'seeded')
                ORDER BY first_seen_at ASC LIMIT 1
                ",
                params![canonical_url],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn has_recent_alert(
        &self,
        product: Product,
        tier: Tier,
        since: DateTime<Utc>,
        include_seeded: bool,
    ) -> StoreResult<Option<String>> {
        let products: Vec<&str> = match product {
            Product::Both => vec!["codex", "antigravity", "both"],
            Product::Codex => vec!["codex", "both"],
            Product::Antigravity => vec!["antigravity", "both"],
            Product::Unknown => vec!["unknown"],
        };
        let p_placeholders = vec!["?"; products.len()].join(",");
        let statuses_sql = if include_seeded {
            "'pushed', 'queued', 'dry_run', 'seeded'"
        } else {
            "'pushed', 'queued', 'dry_run'"
        };
        let sql = format!(
            "
            SELECT source_name FROM seen_events
            WHERE product IN ({p_placeholders})
              AND tier = ?
              AND status IN ({statuses_sql})
              AND published_at >= ?
            ORDER BY published_at DESC LIMIT 1
            "
        );
        let since_iso = iso_utc(since);
        let mut bind_vals: Vec<String> = products.into_iter().map(str::to_string).collect();
        bind_vals.push(tier.as_str().to_string());
        bind_vals.push(since_iso);
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let res = stmt
            .query_row(rusqlite::params_from_iter(bind_vals.iter()), |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        Ok(res)
    }

    pub fn save_event(
        &self,
        event: &ResetEvent,
        status: &str,
        suppress_reason: Option<&str>,
        first_seen_at: Option<DateTime<Utc>>,
    ) -> StoreResult<()> {
        let conn = self.lock_conn();
        let seen_ts = iso_utc(first_seen_at.unwrap_or_else(Utc::now));
        let reasons_json =
            serde_json::to_string(&event.match_reasons).unwrap_or_else(|_| "[]".to_string());
        let extra_json = serde_json::to_string(&event.extra).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "
            INSERT OR IGNORE INTO seen_events (
                fingerprint, source_name, source_label, tier, product,
                title, summary, url, original_url, canonical_url,
                tweet_id, author, event_kind, scope, confidence,
                attribution, published_at, published_is_fallback, first_seen_at,
                status, suppress_reason, match_reasons_json, extra_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ",
            params![
                event.fingerprint,
                event.source_name,
                event.source_label,
                event.tier.as_str(),
                event.product.as_str(),
                event.title,
                event.summary,
                event.url,
                event.original_url,
                event.canonical_url,
                event.tweet_id,
                event.author,
                event.event_kind,
                event.scope,
                event.confidence.as_str(),
                event.attribution,
                iso_utc(event.published_at),
                if event.published_is_fallback { 1 } else { 0 },
                seen_ts,
                status,
                suppress_reason,
                reasons_json,
                extra_json,
            ],
        )?;
        Ok(())
    }

    pub fn update_event_extra(
        &self,
        fingerprint: &str,
        extra: &Map<String, Value>,
    ) -> StoreResult<()> {
        let extra_json = serde_json::to_string(extra).unwrap_or_else(|_| "{}".to_string());
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("UPDATE seen_events SET extra_json = ? WHERE fingerprint = ?")?;
        stmt.execute(params![extra_json, fingerprint])?;
        Ok(())
    }

    pub fn get_latest_events(
        &self,
        product: Option<Product>,
        limit: usize,
        include_suppressed: bool,
    ) -> StoreResult<Vec<ResetEvent>> {
        let lim = limit.clamp(1, 200) as i64;
        let mut clauses: Vec<String> = Vec::new();
        let mut bind: Vec<rusqlite::types::Value> = Vec::new();

        if !include_suppressed {
            clauses.push("status IN ('pushed', 'queued', 'dry_run', 'seeded')".to_string());
        }
        if let Some(p) = product {
            if p != Product::Unknown {
                clauses.push("product IN (?, 'both')".to_string());
                bind.push(rusqlite::types::Value::Text(p.as_str().to_string()));
            }
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let fetch_lim = (lim * 2).min(250);
        bind.push(rusqlite::types::Value::Integer(fetch_lim));
        let sql = format!(
            "SELECT * FROM seen_events {where_sql} ORDER BY published_at DESC, first_seen_at DESC LIMIT ?"
        );
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(&sql)?;
        let raw_items = stmt
            .query_map(rusqlite::params_from_iter(bind.iter()), row_to_event)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen_tweets = std::collections::HashSet::new();
        let mut items = Vec::with_capacity(lim as usize);
        for ev in raw_items {
            if let Some(tid) = ev.tweet_id.as_deref().filter(|s| !s.is_empty()) {
                if !seen_tweets.insert(tid.to_string()) {
                    continue;
                }
            }
            items.push(ev);
            if items.len() >= lim as usize {
                break;
            }
        }
        Ok(items)
    }

    pub fn count_events_by_status(&self) -> StoreResult<HashMap<String, i64>> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT status, COUNT(*) FROM seen_events GROUP BY status")?;
        let mut out = HashMap::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    // -------------------- Subscribers --------------------

    pub fn add_subscriber(
        &self,
        target_type: TargetType,
        target_id: &str,
        label: &str,
    ) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let existed: Option<i64> = conn
            .query_row(
                "SELECT enabled FROM subscribers WHERE target_type = ? AND target_id = ?",
                params![target_type.as_str(), target_id],
                |r| r.get(0),
            )
            .optional()?;
        let now = now_iso_utc();
        conn.execute(
            "
            INSERT INTO subscribers (target_type, target_id, label, created_at, enabled)
            VALUES (?, ?, ?, ?, 1)
            ON CONFLICT(target_type, target_id) DO UPDATE SET
                enabled = 1,
                label = CASE WHEN excluded.label != '' THEN excluded.label ELSE subscribers.label END
            ",
            params![target_type.as_str(), target_id, label, now],
        )?;
        Ok(existed.map(|e| e == 0).unwrap_or(true))
    }

    pub fn remove_subscriber(&self, target_type: TargetType, target_id: &str) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let changed = conn.execute(
            "UPDATE subscribers SET enabled = 0 WHERE target_type = ? AND target_id = ? AND enabled = 1",
            params![target_type.as_str(), target_id],
        )?;
        Ok(changed > 0)
    }

    pub fn list_subscribers(&self) -> StoreResult<Vec<PushTarget>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT target_type, target_id, label FROM subscribers WHERE enabled = 1 ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let tt: String = r.get(0)?;
                let tid: String = r.get(1)?;
                let lbl: String = r.get(2)?;
                Ok((tt, tid, lbl))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::new();
        for (tt, tid, lbl) in rows {
            if let Some(target_type) = TargetType::from_str_strict(&tt) {
                out.push(PushTarget {
                    target_type,
                    target_id: tid,
                    label: lbl,
                    origin: "subscriber".to_string(),
                });
            }
        }
        Ok(out)
    }

    // -------------------- Push Queue & Exponential Backoff --------------------

    /// Atomically persist an event as `queued` and enqueue all target pushes inside one transaction
    /// so a mid-write crash can never leave an orphaned `queued` event without `push_queue` entries.
    pub fn save_event_and_enqueue(
        &self,
        event: &ResetEvent,
        targets: &[PushTarget],
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<usize> {
        let ts = iso_utc(now.unwrap_or_else(Utc::now));
        let reasons_json =
            serde_json::to_string(&event.match_reasons).unwrap_or_else(|_| "[]".to_string());
        let extra_json = serde_json::to_string(&event.extra).unwrap_or_else(|_| "{}".to_string());
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute(
            "
            INSERT OR IGNORE INTO seen_events (
                fingerprint, source_name, source_label, tier, product,
                title, summary, url, original_url, canonical_url,
                tweet_id, author, event_kind, scope, confidence,
                attribution, published_at, published_is_fallback, first_seen_at,
                status, suppress_reason, match_reasons_json, extra_json
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'queued', NULL, ?, ?)
            ",
            params![
                event.fingerprint,
                event.source_name,
                event.source_label,
                event.tier.as_str(),
                event.product.as_str(),
                event.title,
                event.summary,
                event.url,
                event.original_url,
                event.canonical_url,
                event.tweet_id,
                event.author,
                event.event_kind,
                event.scope,
                event.confidence.as_str(),
                event.attribution,
                iso_utc(event.published_at),
                if event.published_is_fallback { 1 } else { 0 },
                ts,
                reasons_json,
                extra_json,
            ],
        )?;
        let mut queued = 0usize;
        {
            let mut pq_stmt = tx.prepare_cached(
                "
                INSERT OR IGNORE INTO push_queue (
                    fingerprint, target_type, target_id, status, attempts, next_attempt_at, created_at
                ) VALUES (?, ?, ?, 'pending', 0, ?, ?)
                ",
            )?;
            for target in targets {
                let changed = pq_stmt.execute(params![
                    event.fingerprint,
                    target.target_type.as_str(),
                    target.target_id,
                    ts,
                    ts,
                ])?;
                if changed > 0 {
                    queued += 1;
                }
            }
        }
        tx.commit()?;
        Ok(queued)
    }

    pub fn enqueue_push(
        &self,
        fingerprint: &str,
        target: &PushTarget,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<bool> {
        let ts = iso_utc(now.unwrap_or_else(Utc::now));
        let conn = self.lock_conn();
        let changed = conn.execute(
            "
            INSERT OR IGNORE INTO push_queue (
                fingerprint, target_type, target_id, status, attempts, next_attempt_at, created_at
            ) VALUES (?, ?, ?, 'pending', 0, ?, ?)
            ",
            params![
                fingerprint,
                target.target_type.as_str(),
                target.target_id,
                ts,
                ts,
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn fetch_due_pushes(
        &self,
        now: Option<DateTime<Utc>>,
        limit: usize,
    ) -> StoreResult<Vec<QueuedPush>> {
        let ts = iso_utc(now.unwrap_or_else(Utc::now));
        let lim = limit.clamp(1, 200) as i64;
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached(
            "
            SELECT
                q.id AS q_id, q.fingerprint AS q_fp, q.target_type AS q_tt,
                q.target_id AS q_tid, q.attempts AS q_att, q.created_at AS q_created,
                e.*
            FROM push_queue q
            JOIN seen_events e ON e.fingerprint = q.fingerprint
            WHERE q.status = 'pending' AND q.next_attempt_at <= ?
            ORDER BY q.created_at ASC, q.id ASC
            LIMIT ?
            ",
        )?;
        let rows = stmt
            .query_map(params![ts, lim], |r| {
                let q_id: i64 = r.get("q_id")?;
                let q_fp: String = r.get("q_fp")?;
                let q_tt: String = r.get("q_tt")?;
                let q_tid: String = r.get("q_tid")?;
                let q_att: i64 = r.get("q_att")?;
                let q_created: String = r.get("q_created")?;
                let ev = row_to_event(r)?;
                Ok((q_id, q_fp, q_tt, q_tid, q_att, q_created, ev))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut out = Vec::new();
        for (q_id, q_fp, q_tt, q_tid, q_att, q_created, ev) in rows {
            if let Some(target_type) = TargetType::from_str_strict(&q_tt) {
                out.push(QueuedPush {
                    queue_id: q_id,
                    fingerprint: q_fp,
                    target: PushTarget::new(target_type, q_tid, "queue"),
                    attempts: q_att,
                    created_at: parse_iso_utc(Some(&q_created)).unwrap_or_else(Utc::now),
                    event: ev,
                });
            }
        }
        Ok(out)
    }

    pub fn mark_push_sent(
        &self,
        queue_id: i64,
        dry_run: bool,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<()> {
        let status = if dry_run { "dry_run" } else { "sent" };
        let ts = iso_utc(now.unwrap_or_else(Utc::now));
        let conn = self.lock_conn();
        conn.execute(
            "
            UPDATE push_queue
            SET status = ?, attempts = attempts + 1, sent_at = ?, last_error = NULL
            WHERE id = ?
            ",
            params![status, ts, queue_id],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_push_retry(
        &self,
        queue_id: i64,
        error: &str,
        attempts_so_far: i64,
        created_at: DateTime<Utc>,
        max_retries: i64,
        retry_window_hours: f64,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<String> {
        let ts = now.unwrap_or_else(Utc::now);
        let next_attempts = attempts_so_far + 1;
        let age_hours = (ts - created_at).num_milliseconds() as f64 / 3_600_000.0;
        let err_short = truncate_chars(error, 500);

        let (status, next_at) = if age_hours > retry_window_hours {
            ("expired", ts)
        } else if next_attempts >= max_retries {
            ("failed", ts)
        } else {
            // Progressive outage-resilient backoff: 30s -> 2m -> 5m -> 15m -> 30m
            const BACKOFF_SECS: [i64; 5] = [30, 120, 300, 900, 1800];
            let idx = (attempts_so_far.max(0) as usize).min(BACKOFF_SECS.len() - 1);
            ("pending", ts + Duration::seconds(BACKOFF_SECS[idx]))
        };

        let conn = self.lock_conn();
        conn.execute(
            "
            UPDATE push_queue
            SET status = ?, attempts = ?, next_attempt_at = ?, last_error = ?
            WHERE id = ?
            ",
            params![status, next_attempts, iso_utc(next_at), err_short, queue_id],
        )?;
        Ok(status.to_string())
    }

    pub fn refresh_event_push_status(&self, fingerprint: &str) -> StoreResult<()> {
        let conn = self.lock_conn();
        let mut stmt =
            conn.prepare_cached("SELECT status FROM push_queue WHERE fingerprint = ?")?;
        let statuses: Vec<String> = stmt
            .query_map(params![fingerprint], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if statuses.is_empty() || statuses.iter().any(|s| s == "pending") {
            return Ok(());
        }
        let final_status = if statuses.iter().any(|s| s == "sent") {
            "pushed"
        } else if statuses.iter().any(|s| s == "dry_run") {
            "dry_run"
        } else {
            "failed"
        };
        conn.execute(
            "UPDATE seen_events SET status = ? WHERE fingerprint = ?",
            params![final_status, fingerprint],
        )?;
        Ok(())
    }

    pub fn count_pending_pushes(&self) -> StoreResult<i64> {
        let conn = self.lock_conn();
        let cnt: i64 = conn.query_row(
            "SELECT COUNT(*) FROM push_queue WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;
        Ok(cnt)
    }
}
