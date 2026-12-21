use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Row};
use sha2::{Digest, Sha256};

use crate::models::{
    normalize_meme_tags, now_iso_utc, truncate_chars, MemeItem, MemeStats, MEME_MAX_COUNT,
    MEME_MAX_FILE_BYTES, MEME_MAX_TOTAL_BYTES,
};
use crate::store::{Store, StoreError, StoreResult};

fn meme_mime_to_ext(raw_mime: &str) -> Option<(&'static str, &'static str)> {
    let base = raw_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some(("image/png", ".png")),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(("image/jpeg", ".jpg")),
        "image/gif" => Some(("image/gif", ".gif")),
        "image/webp" => Some(("image/webp", ".webp")),
        _ => None,
    }
}

fn row_to_meme(r: &Row<'_>) -> rusqlite::Result<MemeItem> {
    Ok(MemeItem {
        id: r.get("id")?,
        filename: r.get("filename")?,
        storage_name: r.get("storage_name")?,
        mime_type: r.get("mime_type")?,
        size_bytes: r.get("size_bytes")?,
        sha256: r.get("sha256")?,
        tags: r.get::<_, Option<String>>("tags")?.unwrap_or_default(),
        enabled: r.get::<_, i64>("enabled")? != 0,
        source_session: r
            .get::<_, Option<String>>("source_session")?
            .unwrap_or_default(),
        use_count: r.get::<_, Option<i64>>("use_count")?.unwrap_or(0),
        created_at: r
            .get::<_, Option<String>>("created_at")?
            .unwrap_or_default(),
    })
}

impl Store {
    pub fn get_meme_path(&self, meme: &MemeItem) -> StoreResult<PathBuf> {
        let name = meme.storage_name.trim();
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || Path::new(name).components().count() != 1
        {
            return Err(StoreError::Validation(
                "Invalid meme storage path".to_string(),
            ));
        }
        Ok(self.memes_dir.join(name))
    }

    pub fn get_meme_stats(&self) -> StoreResult<MemeStats> {
        let conn = self.lock_conn();
        let (total_count, enabled_count, total_bytes): (i64, i64, i64) = conn.query_row(
            "
            SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN enabled = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(size_bytes), 0)
            FROM memes
            ",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(MemeStats {
            total_count,
            enabled_count,
            total_bytes,
            max_bytes: MEME_MAX_TOTAL_BYTES,
            max_count: MEME_MAX_COUNT,
        })
    }

    pub fn add_meme(
        &self,
        raw_bytes: &[u8],
        mime_type: &str,
        filename: &str,
        tags: &str,
        enabled: bool,
        source_session: &str,
    ) -> StoreResult<(MemeItem, bool)> {
        if raw_bytes.is_empty() {
            return Err(StoreError::Validation("图片内容为空".to_string()));
        }
        if raw_bytes.len() > MEME_MAX_FILE_BYTES {
            return Err(StoreError::Validation(format!(
                "单张表情包不能超过 {}MB",
                MEME_MAX_FILE_BYTES / (1024 * 1024)
            )));
        }
        let detected_mime = crate::media::detect_image_mime_magic(raw_bytes);
        let Some((mime, ext)) = detected_mime.and_then(meme_mime_to_ext).filter(|(m, _)| {
            mime_type.trim().is_empty() || meme_mime_to_ext(mime_type).is_some() || !m.is_empty()
        }) else {
            return Err(StoreError::Validation(
                "仅支持 PNG / JPG / GIF / WEBP 格式表情包".to_string(),
            ));
        };

        let digest = hex::encode(Sha256::digest(raw_bytes));
        let clean_tags = normalize_meme_tags(tags);

        // Dedup by SHA-256
        let existing: Option<MemeItem> = {
            let conn = self.lock_conn();
            conn.query_row(
                "SELECT * FROM memes WHERE sha256 = ?",
                params![digest],
                row_to_meme,
            )
            .optional()?
        };
        if let Some(mut item) = existing {
            if !clean_tags.is_empty() {
                let merged = normalize_meme_tags(&format!("{}, {}", item.tags, clean_tags));
                if merged != item.tags {
                    let conn = self.lock_conn();
                    conn.execute(
                        "UPDATE memes SET tags = ? WHERE id = ?",
                        params![merged, item.id],
                    )?;
                    item.tags = merged;
                }
            }
            let p = self.get_meme_path(&item)?;
            if !p.exists() {
                fs::create_dir_all(&self.memes_dir)?;
                fs::write(&p, raw_bytes)?;
            }
            return Ok((item, false));
        }

        let stats = self.get_meme_stats()?;
        if (stats.total_count as usize) >= MEME_MAX_COUNT {
            return Err(StoreError::Validation(format!(
                "表情包库已达数量上限（{MEME_MAX_COUNT} 张），请先删除不需要的图"
            )));
        }
        if (stats.total_bytes as u64) + (raw_bytes.len() as u64) > MEME_MAX_TOTAL_BYTES {
            return Err(StoreError::Validation(format!(
                "表情包库已达容量上限（{}MB），请先清理旧图",
                MEME_MAX_TOTAL_BYTES / (1024 * 1024)
            )));
        }

        let storage_name = format!("{}{ext}", &digest[..24]);
        let base_name = Path::new(if filename.trim().is_empty() {
            "meme"
        } else {
            filename.trim()
        })
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("meme");
        let safe_name = truncate_chars(base_name, 120);
        let safe_name = if safe_name.is_empty() {
            format!("meme{ext}")
        } else {
            safe_name
        };

        fs::create_dir_all(&self.memes_dir)?;
        let dest = self.memes_dir.join(&storage_name);
        let tmp_name = format!(
            ".{storage_name}.{}.{}.tmp",
            std::process::id(),
            rand::random::<u32>()
        );
        let tmp_path = self.memes_dir.join(&tmp_name);
        fs::write(&tmp_path, raw_bytes)?;

        let insert_res = {
            let conn = self.lock_conn();
            let res = conn.execute(
                "
                INSERT INTO memes (
                    filename, storage_name, mime_type, size_bytes, sha256,
                    tags, enabled, source_session, use_count, created_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?)
                ",
                params![
                    safe_name,
                    storage_name,
                    mime,
                    raw_bytes.len() as i64,
                    digest,
                    clean_tags,
                    if enabled { 1 } else { 0 },
                    truncate_chars(source_session.trim(), 120),
                    now_iso_utc(),
                ],
            );
            res.map(|_| conn.last_insert_rowid())
        };
        let new_id = match insert_res {
            Ok(id) => {
                if !dest.exists() {
                    if fs::rename(&tmp_path, &dest).is_err() {
                        let _ = fs::write(&dest, raw_bytes);
                        let _ = fs::remove_file(&tmp_path);
                    }
                } else {
                    let _ = fs::remove_file(&tmp_path);
                }
                id
            }
            Err(rusqlite::Error::SqliteFailure(ref f, _))
                if f.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                let _ = fs::remove_file(&tmp_path);
                let dup: Option<MemeItem> = {
                    let conn = self.lock_conn();
                    conn.query_row(
                        "SELECT * FROM memes WHERE sha256 = ?",
                        params![digest],
                        row_to_meme,
                    )
                    .optional()?
                };
                if let Some(mut item) = dup {
                    if !clean_tags.is_empty() {
                        let merged = normalize_meme_tags(&format!("{}, {}", item.tags, clean_tags));
                        if merged != item.tags {
                            let conn = self.lock_conn();
                            conn.execute(
                                "UPDATE memes SET tags = ? WHERE id = ?",
                                params![merged, item.id],
                            )?;
                            item.tags = merged;
                        }
                    }
                    let p = self.get_meme_path(&item)?;
                    if !p.exists() {
                        fs::write(&p, raw_bytes)?;
                    }
                    return Ok((item, false));
                }
                return Err(StoreError::Conflict("表情包写入冲突".to_string()));
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(StoreError::Sqlite(e));
            }
        };
        let created = self
            .get_meme(new_id)?
            .ok_or_else(|| StoreError::Validation("表情包写入后读取失败".to_string()))?;
        Ok((created, true))
    }

    pub fn list_memes(&self, only_enabled: bool, limit: usize) -> StoreResult<Vec<MemeItem>> {
        let where_sql = if only_enabled {
            "WHERE enabled = 1"
        } else {
            ""
        };
        let sql = format!("SELECT * FROM memes {where_sql} ORDER BY id DESC LIMIT ?");
        let conn = self.lock_conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![limit.clamp(1, 500) as i64], row_to_meme)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn search_local_memes(
        &self,
        query: &str,
        only_enabled: bool,
        exclude_ids: &HashSet<i64>,
        limit: usize,
    ) -> StoreResult<Vec<MemeItem>> {
        let raw = query.trim();
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let replaced = raw.replace(['，', ',', '、'], " ");
        let tokens: Vec<String> = replaced
            .split_whitespace()
            .take(4)
            .map(|s| s.to_string())
            .collect();
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let mut clauses: Vec<String> = Vec::new();
        let mut bind: Vec<rusqlite::types::Value> = Vec::new();
        if only_enabled {
            clauses.push("enabled = 1".to_string());
        }
        let mut tok_ors = Vec::new();
        for tok in &tokens {
            tok_ors
                .push("(INSTR(LOWER(tags), LOWER(?)) > 0 OR INSTR(LOWER(filename), LOWER(?)) > 0)");
            bind.push(rusqlite::types::Value::Text(tok.clone()));
            bind.push(rusqlite::types::Value::Text(tok.clone()));
        }
        clauses.push(format!("({})", tok_ors.join(" OR ")));
        if !exclude_ids.is_empty() {
            let mut ids: Vec<i64> = exclude_ids.iter().copied().collect();
            ids.sort_unstable();
            let ph = vec!["?"; ids.len()].join(",");
            clauses.push(format!("id NOT IN ({ph})"));
            for id in ids {
                bind.push(rusqlite::types::Value::Integer(id));
            }
        }
        let target_limit = limit.clamp(1, 50);
        let fetch_limit = (target_limit * 3).min(150) as i64;
        bind.push(rusqlite::types::Value::Integer(fetch_limit));
        let sql = format!(
            "SELECT * FROM memes WHERE {} ORDER BY use_count ASC, id DESC LIMIT ?",
            clauses.join(" AND ")
        );
        let rows = {
            let conn = self.lock_conn();
            let mut stmt = conn.prepare(&sql)?;
            let out = stmt
                .query_map(rusqlite::params_from_iter(bind.iter()), row_to_meme)?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };
        let toks_low: Vec<String> = tokens.iter().map(|t| t.to_lowercase()).collect();
        let mut scored: Vec<(usize, MemeItem)> = rows
            .into_iter()
            .map(|item| {
                let tags_low = item.tags.to_lowercase();
                let fn_low = item.filename.to_lowercase();
                let hits = toks_low
                    .iter()
                    .filter(|t| tags_low.contains(t.as_str()) || fn_low.contains(t.as_str()))
                    .count();
                (hits, item)
            })
            .collect();
        scored.sort_by(|(ah, a), (bh, b)| {
            bh.cmp(ah)
                .then_with(|| a.use_count.cmp(&b.use_count))
                .then_with(|| b.id.cmp(&a.id))
        });
        let rows: Vec<MemeItem> = scored
            .into_iter()
            .take(target_limit)
            .map(|(_, item)| item)
            .collect();
        Ok(rows)
    }

    pub fn get_meme(&self, meme_id: i64) -> StoreResult<Option<MemeItem>> {
        let conn = self.lock_conn();
        let mut stmt = conn.prepare_cached("SELECT * FROM memes WHERE id = ?")?;
        Ok(stmt.query_row(params![meme_id], row_to_meme).optional()?)
    }

    pub fn update_meme(
        &self,
        meme_id: i64,
        tags: Option<&str>,
        enabled: Option<bool>,
    ) -> StoreResult<Option<MemeItem>> {
        let Some(existing) = self.get_meme(meme_id)? else {
            return Ok(None);
        };
        let new_tags = match tags {
            Some(t) => normalize_meme_tags(t),
            None => existing.tags,
        };
        let new_enabled = enabled.unwrap_or(existing.enabled);
        {
            let conn = self.lock_conn();
            conn.execute(
                "UPDATE memes SET tags = ?, enabled = ? WHERE id = ?",
                params![new_tags, if new_enabled { 1 } else { 0 }, meme_id],
            )?;
        }
        self.get_meme(meme_id)
    }

    pub fn increment_meme_use(&self, meme_id: i64) -> StoreResult<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE memes SET use_count = use_count + 1 WHERE id = ?",
            params![meme_id],
        )?;
        Ok(())
    }

    pub fn delete_meme(&self, meme_id: i64) -> StoreResult<bool> {
        let Some(existing) = self.get_meme(meme_id)? else {
            return Ok(false);
        };
        {
            let conn = self.lock_conn();
            conn.execute("DELETE FROM memes WHERE id = ?", params![meme_id])?;
        }
        if let Ok(path) = self.get_meme_path(&existing) {
            let _ = fs::remove_file(path);
        }
        Ok(true)
    }
}
