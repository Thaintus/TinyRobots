use rusqlite::{params, OptionalExtension, Row};

use crate::models::{collapse_whitespace, now_iso_utc, truncate_chars, WeatherSubscription};
use crate::store::{Store, StoreResult};
use crate::weather::{
    normalize_paused_until, normalize_weather_weekdays, DEFAULT_WEATHER_WEEKDAYS,
};

#[derive(Debug, Default, Clone)]
pub struct WeatherSubPatch<'a> {
    pub mode: Option<&'a str>,
    pub notify_time: Option<&'a str>,
    pub weekdays: Option<&'a str>,
    pub paused_until: Option<&'a str>,
    pub enabled: Option<bool>,
    pub location_query: Option<&'a str>,
    pub location_name: Option<&'a str>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

fn row_to_weather_sub(r: &Row<'_>) -> rusqlite::Result<WeatherSubscription> {
    let raw_days = r
        .get::<_, Option<String>>("weekdays")
        .ok()
        .flatten()
        .unwrap_or_default();
    let weekdays = normalize_weather_weekdays(&raw_days)
        .unwrap_or_else(|| DEFAULT_WEATHER_WEEKDAYS.to_string());
    let paused_until = r
        .get::<_, Option<String>>("paused_until")
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(WeatherSubscription {
        session_key: r.get("session_key")?,
        target_type: r.get("target_type")?,
        target_id: r.get("target_id")?,
        location_query: r.get("location_query")?,
        location_name: r.get("location_name")?,
        latitude: r.get("latitude")?,
        longitude: r.get("longitude")?,
        mode: r
            .get::<_, Option<String>>("mode")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rain_snow".to_string()),
        notify_time: r
            .get::<_, Option<String>>("notify_time")?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "07:30".to_string()),
        weekdays,
        paused_until,
        enabled: r.get::<_, i64>("enabled")? != 0,
        last_notified_date: r
            .get::<_, Option<String>>("last_notified_date")?
            .unwrap_or_default(),
        last_checked_date: r
            .get::<_, Option<String>>("last_checked_date")?
            .unwrap_or_default(),
        last_summary: r
            .get::<_, Option<String>>("last_summary")?
            .unwrap_or_default(),
        updated_at: r
            .get::<_, Option<String>>("updated_at")?
            .unwrap_or_default(),
    })
}

impl Store {
    pub fn get_weather_subscription(
        &self,
        session_key: &str,
    ) -> StoreResult<Option<WeatherSubscription>> {
        let conn = self.lock_conn();
        Ok(conn
            .query_row(
                "SELECT * FROM weather_subscriptions WHERE session_key = ?",
                params![session_key.trim()],
                row_to_weather_sub,
            )
            .optional()?)
    }

    pub fn list_weather_subscriptions(
        &self,
        only_enabled: bool,
    ) -> StoreResult<Vec<WeatherSubscription>> {
        let where_sql = if only_enabled {
            "WHERE enabled = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT * FROM weather_subscriptions {where_sql} ORDER BY enabled DESC, updated_at DESC"
        );
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], row_to_weather_sub)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_weather_subscription(
        &self,
        session_key: &str,
        target_type: &str,
        target_id: &str,
        location_query: &str,
        location_name: &str,
        latitude: f64,
        longitude: f64,
        mode: &str,
        notify_time: &str,
        enabled: bool,
    ) -> StoreResult<WeatherSubscription> {
        let skey = session_key.trim();
        let existing = self.get_weather_subscription(skey)?;
        let clean_mode = if mode == "daily" {
            "daily"
        } else {
            "rain_snow"
        };
        let clean_time = truncate_chars(notify_time.trim(), 5);
        let clean_time = if clean_time.is_empty() {
            "07:30".to_string()
        } else {
            clean_time
        };
        let loc_q = truncate_chars(location_query.trim(), 60);
        let loc_n = truncate_chars(location_name.trim(), 80);

        let weekdays = existing
            .as_ref()
            .map(|e| e.weekdays.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_WEATHER_WEEKDAYS.to_string());
        let paused_until = existing
            .as_ref()
            .map(|e| e.paused_until.clone())
            .unwrap_or_default();

        let mut last_checked = existing
            .as_ref()
            .map(|e| e.last_checked_date.clone())
            .unwrap_or_default();
        let last_notified = existing
            .as_ref()
            .map(|e| e.last_notified_date.clone())
            .unwrap_or_default();
        let last_summary = existing
            .as_ref()
            .map(|e| e.last_summary.clone())
            .unwrap_or_default();

        if let Some(ex) = &existing {
            if ex.location_name != loc_n
                || ex.mode != clean_mode
                || ex.notify_time != clean_time
                || (!ex.enabled && enabled)
            {
                last_checked.clear();
            }
        }

        let conn = self.lock_conn();
        conn.execute(
            "
            INSERT INTO weather_subscriptions (
                session_key, target_type, target_id, location_query, location_name,
                latitude, longitude, mode, notify_time, weekdays, paused_until, enabled,
                last_notified_date, last_checked_date, last_summary, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(session_key) DO UPDATE SET
                target_type = excluded.target_type,
                target_id = excluded.target_id,
                location_query = excluded.location_query,
                location_name = excluded.location_name,
                latitude = excluded.latitude,
                longitude = excluded.longitude,
                mode = excluded.mode,
                notify_time = excluded.notify_time,
                weekdays = excluded.weekdays,
                paused_until = excluded.paused_until,
                enabled = excluded.enabled,
                last_checked_date = excluded.last_checked_date,
                updated_at = excluded.updated_at
            ",
            params![
                skey,
                target_type.trim(),
                target_id.trim(),
                loc_q,
                loc_n,
                latitude,
                longitude,
                clean_mode,
                clean_time,
                weekdays,
                paused_until,
                if enabled { 1 } else { 0 },
                last_notified,
                last_checked,
                last_summary,
                now_iso_utc(),
            ],
        )?;
        drop(conn);
        self.get_weather_subscription(skey)?
            .ok_or_else(|| crate::store::StoreError::Validation("天气订阅写入失败".to_string()))
    }

    pub fn patch_weather_subscription(
        &self,
        session_key: &str,
        patch: &WeatherSubPatch<'_>,
    ) -> StoreResult<Option<WeatherSubscription>> {
        let Some(cur) = self.get_weather_subscription(session_key)? else {
            return Ok(None);
        };
        let new_mode = match patch.mode {
            Some("daily") => "daily".to_string(),
            Some(_) => "rain_snow".to_string(),
            None => cur.mode.clone(),
        };
        let new_time = match patch.notify_time {
            Some(t) if !t.trim().is_empty() => truncate_chars(t.trim(), 5),
            _ => cur.notify_time.clone(),
        };
        let new_weekdays = match patch.weekdays {
            Some(w) => normalize_weather_weekdays(w).unwrap_or_else(|| cur.weekdays.clone()),
            None => cur.weekdays.clone(),
        };
        let new_paused = match patch.paused_until {
            Some(p) => normalize_paused_until(p).unwrap_or_else(|| cur.paused_until.clone()),
            None => cur.paused_until.clone(),
        };
        let new_enabled = patch.enabled.unwrap_or(cur.enabled);
        let new_q = patch
            .location_query
            .map(|s| truncate_chars(s.trim(), 60))
            .unwrap_or_else(|| cur.location_query.clone());
        let new_n = patch
            .location_name
            .map(|s| truncate_chars(s.trim(), 80))
            .unwrap_or_else(|| cur.location_name.clone());
        let new_lat = patch.latitude.unwrap_or(cur.latitude);
        let new_lon = patch.longitude.unwrap_or(cur.longitude);
        let mut last_checked = cur.last_checked_date.clone();
        if new_n != cur.location_name
            || new_mode != cur.mode
            || new_time != cur.notify_time
            || new_weekdays != cur.weekdays
            || new_paused != cur.paused_until
            || (!cur.enabled && new_enabled)
        {
            last_checked.clear();
        }
        {
            let conn = self.lock_conn();
            conn.execute(
                "
                UPDATE weather_subscriptions
                SET location_query = ?, location_name = ?, latitude = ?, longitude = ?,
                    mode = ?, notify_time = ?, weekdays = ?, paused_until = ?, enabled = ?,
                    last_checked_date = ?, updated_at = ?
                WHERE session_key = ?
                ",
                params![
                    new_q,
                    new_n,
                    new_lat,
                    new_lon,
                    new_mode,
                    new_time,
                    new_weekdays,
                    new_paused,
                    if new_enabled { 1 } else { 0 },
                    last_checked,
                    now_iso_utc(),
                    cur.session_key,
                ],
            )?;
        }
        self.get_weather_subscription(&cur.session_key)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_weather_subscription(
        &self,
        session_key: &str,
        mode: Option<&str>,
        notify_time: Option<&str>,
        enabled: Option<bool>,
        location_query: Option<&str>,
        location_name: Option<&str>,
        latitude: Option<f64>,
        longitude: Option<f64>,
    ) -> StoreResult<Option<WeatherSubscription>> {
        self.patch_weather_subscription(
            session_key,
            &WeatherSubPatch {
                mode,
                notify_time,
                weekdays: None,
                paused_until: None,
                enabled,
                location_query,
                location_name,
                latitude,
                longitude,
            },
        )
    }

    pub fn mark_weather_checked(
        &self,
        session_key: &str,
        checked_date: &str,
        notified_date: Option<&str>,
        summary: &str,
    ) -> StoreResult<()> {
        let skey = session_key.trim();
        let c_date = truncate_chars(checked_date, 10);
        let summ = truncate_chars(summary, 120);
        let conn = self.lock_conn();
        if let Some(n_date) = notified_date.filter(|s| !s.is_empty()) {
            conn.execute(
                "UPDATE weather_subscriptions SET last_checked_date = ?, last_notified_date = ?, last_summary = ? WHERE session_key = ?",
                params![c_date, truncate_chars(n_date, 10), summ, skey],
            )?;
        } else {
            conn.execute(
                "UPDATE weather_subscriptions SET last_checked_date = ?, last_summary = ? WHERE session_key = ?",
                params![c_date, summ, skey],
            )?;
        }
        Ok(())
    }

    pub fn delete_weather_subscription(&self, session_key: &str) -> StoreResult<bool> {
        let conn = self.lock_conn();
        let n = conn.execute(
            "DELETE FROM weather_subscriptions WHERE session_key = ?",
            params![session_key.trim()],
        )?;
        Ok(n > 0)
    }

    pub fn list_recent_weather_remarks(
        &self,
        session_key: &str,
        limit: usize,
    ) -> StoreResult<Vec<String>> {
        let skey = session_key.trim();
        let lim = limit.clamp(1, 10) as i64;
        let rows = {
            let conn = self.lock_conn();
            let mut stmt = conn.prepare_cached(
                "
                SELECT content FROM chat_messages
                WHERE session_key = ? AND role = 'assistant' AND model = 'weather'
                  AND INSTR(content, '实况：') > 0
                ORDER BY id DESC
                LIMIT ?
                ",
            )?;
            let out = stmt
                .query_map(params![skey, lim], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };
        let mut remarks = Vec::new();
        for txt in rows {
            let trimmed = txt.trim();
            let tail = trimmed
                .rsplit_once("\n\n")
                .map(|(_, t)| t.trim())
                .unwrap_or(trimmed);
            let collapsed = collapse_whitespace(tail);
            if !collapsed.is_empty() {
                remarks.push(truncate_chars(&collapsed, 90));
            }
        }
        Ok(remarks)
    }
}
