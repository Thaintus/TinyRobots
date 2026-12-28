use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use reqwest::Client;
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};
use tracing::{info, warn};

use crate::chat_hook::{ChatBackend, ResetEventTranslation};
use crate::config::{Config, SourceConfig};
use crate::formatter::{
    clean_event_body_text, get_zone, needs_zh_translation, strip_all_domains_for_qq,
};
use crate::llm::chat::ChatService;
use crate::llm::LLMClient;
use crate::meme_sources::RemoteMemeClient;
use crate::models::{
    FetchResult, PollSummary, ProactiveKind, Product, PushTarget, ResetEvent, TargetType, Tier,
};
use crate::qq::client::QQBotClient;
use crate::reminders::{compute_next_fire_at, format_reminder_push};
use crate::store::Store;
use crate::weather::{
    format_weather_push, summarize_day, weather_weekdays_contains, WeatherClient, WeatherReport,
};

#[derive(Debug, Default, Clone)]
pub struct WeatherTickStats {
    pub checked: usize,
    pub sent: usize,
    pub skipped: usize,
    pub failed: usize,
}

pub struct MonitorService {
    pub config: Config,
    pub store: Store,
    pub fetch_client: Client,
    pub no_redir_client: Client,
    pub direct_no_redir_client: Client,
    pub qq_client: Arc<QQBotClient>,
    pub weather: Arc<WeatherClient>,
    pub remote_memes: Arc<RemoteMemeClient>,
    pub llm: Arc<LLMClient>,
    pub chat_service: Arc<ChatService>,
    pub chat: Arc<dyn ChatBackend>,
    pub skip_ssrf_for_test: bool,
    poll_lock: AsyncMutex<()>,
    weather_lock: AsyncMutex<()>,
    reminder_lock: AsyncMutex<()>,
    last_weather_tick: StdMutex<Option<Instant>>,
    last_checkin_tick: StdMutex<Option<Instant>>,
    last_prune_tick: StdMutex<Option<Instant>>,
    last_backup_tick: StdMutex<Option<Instant>>,
    last_reflect_tick: StdMutex<Option<Instant>>,
    weather_fail_until: StdMutex<HashMap<String, Instant>>,
    weather_push_attempts: StdMutex<HashMap<String, (String, u8)>>,
    checkin_fail_until: StdMutex<HashMap<String, Instant>>,
}

impl MonitorService {
    pub fn build_http_client(timeout_secs: f64, proxy: &str, follow_redirects: bool) -> Client {
        let mut builder = Client::builder()
            .timeout(Duration::from_secs_f64(timeout_secs.max(3.0)))
            .pool_max_idle_per_host(3)
            .pool_idle_timeout(Duration::from_secs(15));
        if !follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        if !proxy.trim().is_empty() {
            if let Ok(p) = reqwest::Proxy::all(proxy.trim()) {
                builder = builder.proxy(p);
            }
        } else {
            builder = builder.no_proxy();
        }
        builder.build().expect("build reqwest client")
    }

    pub fn new(config: Config) -> Result<Self, crate::store::StoreError> {
        let store = Store::open(&config.app.db_path)?;
        let direct_client = Self::build_http_client(config.app.http_timeout_seconds, "", true);
        let direct_no_redir_client =
            Self::build_http_client(config.app.http_timeout_seconds, "", false);
        let has_proxy = !config.app.proxy.trim().is_empty();
        let (fetch_client, no_redir_client, proxied_opt, proxied_no_redir_opt) = if has_proxy {
            let pf =
                Self::build_http_client(config.app.http_timeout_seconds, &config.app.proxy, true);
            let pn =
                Self::build_http_client(config.app.http_timeout_seconds, &config.app.proxy, false);
            (pf.clone(), pn.clone(), Some(pf), Some(pn))
        } else {
            (
                direct_client.clone(),
                direct_no_redir_client.clone(),
                None,
                None,
            )
        };
        let qq_client = Arc::new(QQBotClient::with_client(
            config.qq.clone(),
            config.app.timezone.clone(),
            direct_client.clone(),
            None,
        ));
        let weather = Arc::new(WeatherClient::new(fetch_client.clone()));
        let remote_memes = Arc::new(RemoteMemeClient::new(no_redir_client.clone()));
        let llm = Arc::new(LLMClient::with_clients(
            &config.app.proxy,
            direct_client,
            direct_no_redir_client.clone(),
            proxied_opt,
            proxied_no_redir_opt,
        ));
        let chat_service = Arc::new(
            ChatService::with_http_clients(
                store.clone(),
                Arc::clone(&llm),
                Some(Arc::clone(&remote_memes)),
                fetch_client.clone(),
                no_redir_client.clone(),
                config.app.timezone.clone(),
            )
            .with_weather(Arc::clone(&weather))
            .with_monitor_sources(config.sources.clone()),
        );
        let chat: Arc<dyn ChatBackend> = chat_service.clone();
        Ok(Self {
            config,
            store,
            fetch_client,
            no_redir_client,
            direct_no_redir_client,
            qq_client,
            weather,
            remote_memes,
            llm,
            chat_service,
            chat,
            skip_ssrf_for_test: false,
            poll_lock: AsyncMutex::new(()),
            weather_lock: AsyncMutex::new(()),
            reminder_lock: AsyncMutex::new(()),
            last_weather_tick: StdMutex::new(None),
            last_checkin_tick: StdMutex::new(None),
            last_prune_tick: StdMutex::new(None),
            last_backup_tick: StdMutex::new(None),
            last_reflect_tick: StdMutex::new(None),
            weather_fail_until: StdMutex::new(HashMap::new()),
            weather_push_attempts: StdMutex::new(HashMap::new()),
            checkin_fail_until: StdMutex::new(HashMap::new()),
        })
    }

    pub fn with_components(
        config: Config,
        store: Store,
        fetch_client: Client,
        qq_client: Arc<QQBotClient>,
        weather: Arc<WeatherClient>,
        remote_memes: Arc<RemoteMemeClient>,
        chat: Arc<dyn ChatBackend>,
    ) -> Self {
        let direct_no_redir_client =
            Self::build_http_client(config.app.http_timeout_seconds, "", false);
        let no_redir_client = if config.app.proxy.trim().is_empty() {
            direct_no_redir_client.clone()
        } else {
            Self::build_http_client(config.app.http_timeout_seconds, &config.app.proxy, false)
        };
        let llm = Arc::new(LLMClient::with_clients(
            &config.app.proxy,
            fetch_client.clone(),
            direct_no_redir_client.clone(),
            None,
            None,
        ));
        let chat_service = Arc::new(
            ChatService::with_http_clients(
                store.clone(),
                Arc::clone(&llm),
                Some(Arc::clone(&remote_memes)),
                fetch_client.clone(),
                no_redir_client.clone(),
                config.app.timezone.clone(),
            )
            .with_weather(Arc::clone(&weather))
            .with_monitor_sources(config.sources.clone()),
        );
        Self {
            config,
            store,
            fetch_client,
            no_redir_client,
            direct_no_redir_client,
            qq_client,
            weather,
            remote_memes,
            llm,
            chat_service,
            chat,
            skip_ssrf_for_test: false,
            poll_lock: AsyncMutex::new(()),
            weather_lock: AsyncMutex::new(()),
            reminder_lock: AsyncMutex::new(()),
            last_weather_tick: StdMutex::new(None),
            last_checkin_tick: StdMutex::new(None),
            last_prune_tick: StdMutex::new(None),
            last_backup_tick: StdMutex::new(None),
            last_reflect_tick: StdMutex::new(None),
            weather_fail_until: StdMutex::new(HashMap::new()),
            weather_push_attempts: StdMutex::new(HashMap::new()),
            checkin_fail_until: StdMutex::new(HashMap::new()),
        }
    }

    pub fn with_skip_ssrf_for_test(mut self, skip: bool) -> Self {
        self.skip_ssrf_for_test = skip;
        self
    }

    pub fn close(&self) {
        self.store.close();
    }

    // -------------------- Source Overrides, Custom Sources & Targets --------------------

    /// Unified list of configured + SQLite custom sources (`(source, is_custom)`).
    pub fn all_sources(&self) -> Vec<(SourceConfig, bool)> {
        let mut out: Vec<(SourceConfig, bool)> = self
            .config
            .sources
            .iter()
            .cloned()
            .map(|s| (s, false))
            .collect();
        let builtin_names: HashSet<String> = out.iter().map(|(s, _)| s.name.clone()).collect();
        if let Ok(customs) = self.store.list_custom_sources() {
            for c in customs {
                if !builtin_names.contains(&c.name) {
                    out.push((c, true));
                }
            }
        }
        out
    }

    pub fn find_source(&self, name: &str) -> Option<(SourceConfig, bool)> {
        self.all_sources()
            .into_iter()
            .find(|(s, _)| s.name == name)
    }

    pub fn is_source_enabled(&self, src: &SourceConfig) -> bool {
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        overrides.get(&src.name).copied().unwrap_or(src.enabled)
    }

    pub fn get_enabled_sources(&self) -> Vec<SourceConfig> {
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        self.all_sources()
            .into_iter()
            .map(|(s, _)| s)
            .filter(|s| overrides.get(&s.name).copied().unwrap_or(s.enabled))
            .collect()
    }

    pub fn get_push_targets(&self) -> Vec<PushTarget> {
        let mut seen: HashSet<(TargetType, String)> = HashSet::new();
        let mut out = Vec::new();
        for t in self.config.qq.static_targets() {
            if seen.insert(t.key()) {
                out.push(t);
            }
        }
        if let Ok(subs) = self.store.list_subscribers() {
            for t in subs {
                if seen.insert(t.key()) {
                    out.push(t);
                }
            }
        }
        out
    }

    // -------------------- Quiet Hours --------------------

    pub fn is_in_quiet_hours(&self, now: Option<DateTime<Utc>>) -> bool {
        let Ok(Some((start, end))) = self.config.behavior.quiet_window() else {
            return false;
        };
        if start == end {
            return false;
        }
        let tz = get_zone(&self.config.app.timezone);
        let local_t = now.unwrap_or_else(Utc::now).with_timezone(&tz).time();
        if start < end {
            local_t >= start && local_t < end
        } else {
            local_t >= start || local_t < end
        }
    }

    // -------------------- Polling & Cross-Source Deduplication --------------------

    fn check_suppression(&self, event: &ResetEvent, now: DateTime<Utc>) -> Option<String> {
        let beh = &self.config.behavior;
        if !event.confidence.meets(beh.min_confidence) {
            return Some(format!(
                "low_confidence:{}<{}",
                event.confidence.as_str(),
                beh.min_confidence.as_str()
            ));
        }

        let age_hours = (now - event.published_at).num_milliseconds() as f64 / 3_600_000.0;
        if age_hours > beh.max_event_age_hours {
            return Some(format!(
                "too_old:{age_hours:.1}h>{:.0}h",
                beh.max_event_age_hours
            ));
        }

        // Global tweet_id deduplication (including same source) so upstream ID/status rewrites
        // or synthetic `completion:` backfill records reusing an already-pushed tweet never re-alert.
        if let Some(tid) = event.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(Some((_, other_src))) = self.store.find_duplicate_by_tweet_id(tid, None) {
                return Some(format!("dup_tweet:{other_src}:{tid}"));
            }
        }

        if !event.canonical_url.is_empty() {
            if let Ok(Some((_, other_src))) = self
                .store
                .find_duplicate_by_canonical_url(&event.canonical_url)
            {
                if other_src != event.source_name {
                    return Some(format!("dup_url:{other_src}"));
                }
            }
        }

        if event.tier == Tier::Community
            && matches!(
                event.product,
                Product::Codex | Product::Antigravity | Product::Both
            )
        {
            if beh.community_cooldown_hours > 0.0 {
                let since = event.published_at
                    - ChronoDuration::seconds((beh.community_cooldown_hours * 3600.0) as i64);
                if let Ok(Some(src)) =
                    self.store
                        .has_recent_alert(event.product, Tier::Official, since, true)
                {
                    return Some(format!("official_cooldown:{src}"));
                }
            }
            if beh.community_self_cooldown_hours > 0.0 {
                let since = event.published_at
                    - ChronoDuration::seconds((beh.community_self_cooldown_hours * 3600.0) as i64);
                if let Ok(Some(src)) =
                    self.store
                        .has_recent_alert(event.product, Tier::Community, since, false)
                {
                    return Some(format!("community_cooldown:{src}"));
                }
            }
        }

        None
    }

    pub async fn poll_once(
        &self,
        force_all: bool,
        seed_only: bool,
        dry_run: bool,
        source_names: Option<&[String]>,
    ) -> PollSummary {
        let _guard = self.poll_lock.lock().await;
        let now = Utc::now();
        let mut summary = PollSummary::default();

        let all_states = self.store.list_source_states().unwrap_or_default();
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        let filter_set: Option<HashSet<&str>> =
            source_names.map(|list| list.iter().map(String::as_str).collect());

        let is_due = |s: &SourceConfig| -> bool {
            if !overrides.get(&s.name).copied().unwrap_or(s.enabled) {
                return false;
            }
            if let Some(ref set) = filter_set {
                if !set.contains(s.name.as_str()) {
                    return false;
                }
            }
            if force_all {
                return true;
            }
            match all_states.get(&s.name).and_then(|st| st.last_checked_at) {
                None => true,
                Some(last) => (now - last).num_seconds() >= (s.interval_seconds as i64),
            }
        };

        // Evaluate due status against borrowed configs first so 0-due ticks clone nothing
        let mut due_sources: Vec<(SourceConfig, bool)> = Vec::new();
        for s in &self.config.sources {
            if is_due(s) {
                due_sources.push((s.clone(), false));
            }
        }
        if let Ok(customs) = self.store.list_custom_sources() {
            for c in customs {
                if !self.config.sources.iter().any(|b| b.name == c.name) && is_due(&c) {
                    due_sources.push((c, true));
                }
            }
        }

        if !due_sources.is_empty() {
            let sem = Arc::new(Semaphore::new(self.config.app.max_concurrency.max(1)));
            let mut futs = Vec::new();
            for (src, is_custom) in due_sources {
                let sem_c = sem.clone();
                let enforce_ssrf = is_custom && !self.skip_ssrf_for_test;
                let client = if enforce_ssrf {
                    self.no_redir_client.clone()
                } else {
                    self.fetch_client.clone()
                };
                let st = all_states.get(&src.name).cloned();
                let timeout = self.config.app.http_timeout_seconds;
                // Bypass stale ETag/Last-Modified validators after >= 2 consecutive errors so a source self-heals
                let stale_errors = st.as_ref().map(|s| s.consecutive_errors).unwrap_or(0) >= 2;
                let use_cache = !seed_only && !stale_errors;
                futs.push(async move {
                    let _permit = sem_c.acquire_owned().await;
                    let res = crate::fetchers::fetch_source_guarded(
                        &client,
                        &src,
                        st.as_ref(),
                        use_cache,
                        timeout,
                        enforce_ssrf,
                    )
                    .await;
                    (src, st, res)
                });
            }
            let mut results = futures_util::future::join_all(futs).await;
            // Official sources ALWAYS run first so they win cross-source dedup
            results.sort_by(|a, b| {
                let ta = if a.0.tier == Tier::Official { 0 } else { 1 };
                let tb = if b.0.tier == Tier::Official { 0 } else { 1 };
                ta.cmp(&tb).then_with(|| a.0.name.cmp(&b.0.name))
            });

            let targets = self.get_push_targets();
            let effective_dry = dry_run || self.config.qq.effective_dry_run();

            for (src, prev_state, mut res) in results {
                summary.sources_checked += 1;
                if let Some(err) = &res.error {
                    summary.sources_failed += 1;
                    let new_consecutive = prev_state
                        .as_ref()
                        .map(|s| s.consecutive_errors)
                        .unwrap_or(0)
                        + 1;
                    let _ = self
                        .store
                        .record_source_error(&src.name, now, err, res.duration_ms);
                    warn!(
                        "Source [{}] failed ({}ms, streak={new_consecutive}): {err}",
                        src.name, res.duration_ms
                    );
                    if !seed_only {
                        self.maybe_alert_source_failure(
                            &src,
                            new_consecutive,
                            err,
                            now,
                            effective_dry,
                        )
                        .await;
                    }
                    continue;
                }
                if res.not_modified {
                    summary.sources_not_modified += 1;
                    let _ = self.store.record_source_success(
                        &src.name,
                        now,
                        res.etag.as_deref(),
                        res.last_modified.as_deref(),
                        0,
                        res.duration_ms,
                        0,
                        false,
                        true,
                    );
                    continue;
                }

                let is_seeding = seed_only
                    || (self.config.behavior.seed_on_first_run
                        && !prev_state.as_ref().map(|s| s.initialized).unwrap_or(false));

                res.events.sort_by_key(|e| e.published_at);
                let existing_fps = if res.events.is_empty() {
                    HashSet::new()
                } else {
                    self.store
                        .filter_existing_fingerprints(
                            res.events.iter().map(|e| e.fingerprint.as_str()),
                        )
                        .unwrap_or_default()
                };
                let mut seen_in_batch: HashSet<String> = HashSet::new();
                let unseen: Vec<ResetEvent> = res
                    .events
                    .into_iter()
                    .filter(|ev| {
                        !existing_fps.contains(&ev.fingerprint)
                            && seen_in_batch.insert(ev.fingerprint.clone())
                    })
                    .collect();
                let new_for_source = unseen.len();

                if is_seeding {
                    if !unseen.is_empty() {
                        let store_bg = self.store.clone();
                        let (seeded_n, supp_n) = tokio::task::spawn_blocking(move || {
                            store_bg.seed_events_batch(&unseen, now)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or((0, 0));
                        summary.seeded += seeded_n;
                        summary.suppressed += supp_n;
                    }
                } else {
                    for ev in unseen {
                        if let Some(reason) = self.check_suppression(&ev, now) {
                            let _ =
                                self.store
                                    .save_event(&ev, "suppressed", Some(&reason), Some(now));
                            summary.suppressed += 1;
                            continue;
                        }

                        summary.new_events += 1;
                        summary.matched_events.push(ev.clone());

                        if !targets.is_empty() {
                            summary.queued += self
                                .store
                                .save_event_and_enqueue(&ev, &targets, Some(now))
                                .unwrap_or(0);
                        } else {
                            let direct_status = if effective_dry { "dry_run" } else { "pushed" };
                            let _ = self.store.save_event(&ev, direct_status, None, Some(now));
                        }
                    }
                }

                let _ = self.store.record_source_success(
                    &src.name,
                    now,
                    res.etag.as_deref(),
                    res.last_modified.as_deref(),
                    res.raw_count,
                    res.duration_ms,
                    new_for_source,
                    true,
                    false,
                );
            }
        }

        if !seed_only {
            self.flush_push_queue(&mut summary, dry_run, now).await;
        }
        summary
    }

    async fn ensure_event_translated(&self, event: &mut ResetEvent) {
        let url_mode = &self.config.qq.url_mode;
        let clean_title = clean_event_body_text(&event.title, url_mode);
        let clean_summary = clean_event_body_text(&event.summary, url_mode);

        let has_title_zh = event
            .extra
            .get("title_zh")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let has_summary_zh = event
            .extra
            .get("summary_zh")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

        let need_title =
            !has_title_zh && !clean_title.is_empty() && needs_zh_translation(&clean_title);
        let need_summary = !has_summary_zh
            && !clean_summary.is_empty()
            && clean_summary != clean_title
            && needs_zh_translation(&clean_summary);
        if !need_title && !need_summary {
            return;
        }

        let Some(tr) = self
            .chat
            .translate_reset_event(
                need_title.then_some(clean_title.as_str()),
                need_summary.then_some(clean_summary.as_str()),
                Some(event.published_at),
            )
            .await
        else {
            return;
        };

        let mut changed = false;
        if let Some(t) = tr.title_zh {
            event
                .extra
                .insert("title_zh".to_string(), serde_json::Value::String(t));
            changed = true;
        }
        if let Some(s) = tr.summary_zh {
            event
                .extra
                .insert("summary_zh".to_string(), serde_json::Value::String(s));
            changed = true;
        }
        if let Some(r_iso) = tr.reset_at_utc {
            let has_non_empty = |k: &str| {
                event
                    .extra
                    .get(k)
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            };
            if !has_non_empty("target_at") && !has_non_empty("reset_at") {
                event
                    .extra
                    .insert("reset_at".to_string(), serde_json::Value::String(r_iso));
                if let Some(q) = tr.reset_qualifier {
                    event
                        .extra
                        .insert("reset_qualifier".to_string(), serde_json::Value::String(q));
                }
                changed = true;
            }
        }
        if changed {
            let _ = self
                .store
                .update_event_extra(&event.fingerprint, &event.extra);
        }
    }

    pub async fn flush_push_queue(
        &self,
        summary: &mut PollSummary,
        dry_run: bool,
        now: DateTime<Utc>,
    ) {
        if self.is_in_quiet_hours(Some(now)) {
            return;
        }
        let due = self
            .store
            .fetch_due_pushes(Some(now), 50)
            .unwrap_or_default();
        if due.is_empty() {
            return;
        }
        let effective_dry = dry_run || self.config.qq.effective_dry_run();
        let today_str = now
            .with_timezone(&get_zone(&self.config.app.timezone))
            .format("%Y-%m-%d")
            .to_string();
        let mut touched_fps: HashSet<String> = HashSet::new();
        let mut translated_batch: HashMap<String, ResetEventTranslation> = HashMap::new();

        for mut item in due {
            touched_fps.insert(item.fingerprint.clone());
            if let Some(cached) = translated_batch.get(&item.fingerprint) {
                if let Some(t) = &cached.title_zh {
                    item.event.extra.insert(
                        "title_zh".to_string(),
                        serde_json::Value::String(t.clone()),
                    );
                }
                if let Some(s) = &cached.summary_zh {
                    item.event.extra.insert(
                        "summary_zh".to_string(),
                        serde_json::Value::String(s.clone()),
                    );
                }
                if let Some(r_iso) = &cached.reset_at_utc {
                    let has_non_empty = |k: &str| {
                        item.event
                            .extra
                            .get(k)
                            .and_then(|v| v.as_str())
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                    };
                    if !has_non_empty("target_at") && !has_non_empty("reset_at") {
                        item.event.extra.insert(
                            "reset_at".to_string(),
                            serde_json::Value::String(r_iso.clone()),
                        );
                        if let Some(q) = &cached.reset_qualifier {
                            item.event.extra.insert(
                                "reset_qualifier".to_string(),
                                serde_json::Value::String(q.clone()),
                            );
                        }
                    }
                }
            } else {
                self.ensure_event_translated(&mut item.event).await;
                let get_non_empty = |k: &str| {
                    item.event
                        .extra
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                translated_batch.insert(
                    item.fingerprint.clone(),
                    ResetEventTranslation {
                        title_zh: get_non_empty("title_zh"),
                        summary_zh: get_non_empty("summary_zh"),
                        reset_at_utc: get_non_empty("reset_at"),
                        reset_qualifier: get_non_empty("reset_qualifier"),
                    },
                );
            }
            match self
                .qq_client
                .send_event(
                    &item.target,
                    &item.event,
                    if dry_run { Some(true) } else { None },
                )
                .await
            {
                Ok(_) => {
                    let _ = self
                        .store
                        .mark_push_sent(item.queue_id, effective_dry, Some(now));
                    if !effective_dry {
                        self.store
                            .increment_proactive_count_today(&item.target.session_key(), &today_str);
                    }
                    if effective_dry {
                        summary.dry_run_sent += 1;
                    } else {
                        summary.sent += 1;
                    }
                }
                Err(err) => {
                    summary.failed_pushes += 1;
                    let _ = self.store.mark_push_retry(
                        item.queue_id,
                        &err.to_string(),
                        item.attempts,
                        item.created_at,
                        self.config.behavior.max_push_retries,
                        self.config.behavior.retry_window_hours,
                        Some(now),
                    );
                    warn!(
                        "Push failed for {} -> {}: {err}",
                        item.fingerprint,
                        item.target.session_key()
                    );
                }
            }
        }

        for fp in touched_fps {
            let _ = self.store.refresh_event_push_status(&fp);
        }
    }

    // -------------------- Single-Source Probe & Live Preview --------------------

    pub async fn test_single_source(
        &self,
        source_name: &str,
    ) -> Option<(SourceConfig, FetchResult)> {
        let (src, is_custom) = self.find_source(source_name)?;
        let enforce_ssrf = is_custom && !self.skip_ssrf_for_test;
        let client = if enforce_ssrf {
            &self.no_redir_client
        } else {
            &self.fetch_client
        };
        let res = crate::fetchers::fetch_source_guarded(
            client,
            &src,
            None,
            false,
            self.config.app.http_timeout_seconds,
            enforce_ssrf,
        )
        .await;
        Some((src, res))
    }

    pub async fn preview_live(
        &self,
        source_names: Option<&[String]>,
    ) -> Vec<(SourceConfig, FetchResult)> {
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        let targets: Vec<(SourceConfig, bool)> = if let Some(names) = source_names {
            let set: HashSet<&str> = names.iter().map(String::as_str).collect();
            self.all_sources()
                .into_iter()
                .filter(|(s, _)| set.contains(s.name.as_str()))
                .collect()
        } else {
            self.all_sources()
                .into_iter()
                .filter(|(s, _)| overrides.get(&s.name).copied().unwrap_or(s.enabled))
                .collect()
        };
        let sem = Arc::new(Semaphore::new(self.config.app.max_concurrency.max(1)));
        let mut futs = Vec::new();
        for (src, is_custom) in targets {
            let sem_c = sem.clone();
            let enforce_ssrf = is_custom && !self.skip_ssrf_for_test;
            let client = if enforce_ssrf {
                self.no_redir_client.clone()
            } else {
                self.fetch_client.clone()
            };
            let timeout = self.config.app.http_timeout_seconds;
            futs.push(async move {
                let _p = sem_c.acquire_owned().await;
                let res = crate::fetchers::fetch_source_guarded(
                    &client,
                    &src,
                    None,
                    false,
                    timeout,
                    enforce_ssrf,
                )
                .await;
                (src, res)
            });
        }
        let mut out = futures_util::future::join_all(futs).await;
        out.sort_by(|a, b| {
            let ta = if a.0.tier == Tier::Official { 0 } else { 1 };
            let tb = if b.0.tier == Tier::Official { 0 } else { 1 };
            ta.cmp(&tb).then_with(|| a.0.name.cmp(&b.0.name))
        });
        out
    }

    // -------------------- Scheduled Weather Reminders --------------------

    pub async fn check_weather_reminders(
        &self,
        now: Option<DateTime<Utc>>,
        dry_run: bool,
        force: bool,
    ) -> WeatherTickStats {
        let _wguard = self.weather_lock.lock().await;
        let now_inst = Instant::now();
        {
            let mut last = self
                .last_weather_tick
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !force {
                if let Some(prev) = *last {
                    if now_inst.duration_since(prev) < Duration::from_secs(60) {
                        return WeatherTickStats::default();
                    }
                }
            }
            *last = Some(now_inst);
        }

        let tz_name = &self.config.app.timezone;
        let local_now = now
            .unwrap_or_else(Utc::now)
            .with_timezone(&get_zone(tz_name));
        let today_str = local_now.format("%Y-%m-%d").to_string();
        let cur_hhmm = local_now.format("%H:%M").to_string();
        let mut stats = WeatherTickStats::default();

        let subs = self
            .store
            .list_weather_subscriptions(true)
            .unwrap_or_default();
        let active_keys: HashSet<&str> = subs.iter().map(|s| s.session_key.as_str()).collect();
        {
            let mut fails = self
                .weather_fail_until
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            fails.retain(|k, _| active_keys.contains(k.as_str()));
            let mut att = self
                .weather_push_attempts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            att.retain(|k, (d, _)| active_keys.contains(k.as_str()) && d == &today_str);
        }

        let daily_cap = self
            .store
            .get_chat_settings()
            .map(|s| s.proactive_daily_limit)
            .unwrap_or(4);
        let mut tick_reports: HashMap<(i64, i64), WeatherReport> = HashMap::new();
        for sub in subs {
            if sub.target_type == "web" {
                continue;
            }
            if !force {
                if !sub.paused_until.is_empty() && today_str.as_str() <= sub.paused_until.as_str() {
                    stats.skipped += 1;
                    continue;
                }
                if !weather_weekdays_contains(&sub.weekdays, local_now.weekday()) {
                    stats.skipped += 1;
                    continue;
                }
                if sub.last_checked_date >= today_str {
                    continue;
                }
                // Avoid late-night blasts of missed daytime reminders while honoring explicit >=22:00 schedules
                if cur_hhmm.as_str() >= "22:00" && sub.notify_time.as_str() < "22:00" {
                    continue;
                }
                if sub.notify_time > cur_hhmm {
                    continue;
                }
                let in_backoff = {
                    let fails = self
                        .weather_fail_until
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    fails
                        .get(&sub.session_key)
                        .map(|&t| t > now_inst)
                        .unwrap_or(false)
                };
                if in_backoff {
                    continue;
                }
            }

            stats.checked += 1;
            let coord_key = (
                (sub.latitude * 1000.0).round() as i64,
                (sub.longitude * 1000.0).round() as i64,
            );
            let report = if let Some(cached) = tick_reports.get(&coord_key) {
                let mut cloned = cached.clone();
                cloned.location_name = sub.location_name.clone();
                cloned
            } else {
                match self
                    .weather
                    .fetch_weather(sub.latitude, sub.longitude, &sub.location_name, tz_name)
                    .await
                {
                    Ok(rep) => {
                        tick_reports.insert(coord_key, rep.clone());
                        rep
                    }
                    Err(err) => {
                        stats.failed += 1;
                        let mut fails = self
                            .weather_fail_until
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        fails.insert(sub.session_key.clone(), now_inst + Duration::from_secs(300));
                        warn!(
                            "Weather check failed for {} ({}): {err}",
                            sub.session_key, sub.location_name
                        );
                        continue;
                    }
                }
            };

            {
                let mut fails = self
                    .weather_fail_until
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                fails.remove(&sub.session_key);
            }

            let summary = summarize_day(&report.today);
            let should_push = sub.mode == "daily" || report.today.is_rain_or_snow();
            if !should_push {
                let _ =
                    self.store
                        .mark_weather_checked(&sub.session_key, &today_str, None, &summary);
                stats.skipped += 1;
                continue;
            }

            let Some(ttype) = TargetType::from_str_strict(&sub.target_type) else {
                stats.failed += 1;
                continue;
            };
            if !force
                && !self.store.allow_proactive_push(
                    &sub.session_key,
                    &today_str,
                    ProactiveKind::Weather,
                    daily_cap,
                )
            {
                let _ = self.store.mark_weather_checked(
                    &sub.session_key,
                    &today_str,
                    None,
                    "今日主动推送配额已满（优先保留给重置与提醒）",
                );
                stats.skipped += 1;
                continue;
            }

            let fallback_msg = format_weather_push(&report, &sub.mode);
            let msg = self
                .chat
                .compose_weather_message(
                    &sub.session_key,
                    &report,
                    "push",
                    &sub.mode,
                    &sub.notify_time,
                    true,
                    &fallback_msg,
                )
                .await;

            let target = PushTarget::new(ttype, sub.target_id.clone(), "subscriber");
            match self
                .qq_client
                .send_text_with_url_fallback(
                    &target,
                    &msg,
                    None,
                    None,
                    if dry_run { Some(true) } else { None },
                )
                .await
            {
                Ok(_) => {
                    if !(dry_run || self.config.qq.effective_dry_run()) {
                        self.store
                            .increment_proactive_count_today(&sub.session_key, &today_str);
                    }
                    {
                        let mut att = self
                            .weather_push_attempts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        att.remove(&sub.session_key);
                    }
                    let _ = self.store.mark_weather_checked(
                        &sub.session_key,
                        &today_str,
                        Some(&today_str),
                        &summary,
                    );
                    let _ = self.store.append_chat_message(
                        &sub.session_key,
                        "assistant",
                        &msg,
                        "天气提醒",
                        "weather",
                        2000,
                    );
                    stats.sent += 1;
                    info!(
                        "Sent weather reminder ({}, {}) -> {}",
                        sub.location_name, sub.mode, sub.session_key
                    );
                }
                Err(err) => {
                    stats.failed += 1;
                    let fail_summary = format!(
                        "推送失败: {}",
                        crate::models::truncate_chars(&err.to_string(), 60)
                    );
                    let attempts = {
                        let mut att = self
                            .weather_push_attempts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let entry = att
                            .entry(sub.session_key.clone())
                            .or_insert_with(|| (today_str.clone(), 0));
                        if entry.0 != today_str {
                            *entry = (today_str.clone(), 0);
                        }
                        entry.1 = entry.1.saturating_add(1);
                        entry.1
                    };
                    if attempts >= 3 {
                        let _ = self.store.mark_weather_checked(
                            &sub.session_key,
                            &today_str,
                            None,
                            &fail_summary,
                        );
                    } else {
                        let backoff = if attempts == 1 { 300 } else { 900 };
                        let mut fails = self
                            .weather_fail_until
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        fails.insert(
                            sub.session_key.clone(),
                            Instant::now() + Duration::from_secs(backoff),
                        );
                    }
                    warn!(
                        "Weather push failed for {} ({}, attempt {attempts}/3): {err}",
                        sub.session_key, sub.location_name
                    );
                }
            }
        }

        stats
    }

    // -------------------- Opt-In Proactive Follow-Up Check-Ins --------------------

    pub async fn check_proactive_checkins(
        &self,
        now: Option<DateTime<Utc>>,
        dry_run: bool,
        force: bool,
    ) -> usize {
        let now_inst = Instant::now();
        {
            let mut last = self
                .last_checkin_tick
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !force {
                if let Some(prev) = *last {
                    if now_inst.duration_since(prev) < Duration::from_secs(900) {
                        return 0;
                    }
                }
            }
            *last = Some(now_inst);
        }

        let now_utc = now.unwrap_or_else(Utc::now);
        let tz_name = &self.config.app.timezone;
        if !force {
            if self.is_in_quiet_hours(Some(now_utc)) {
                return 0;
            }
            let local_hhmm = now_utc
                .with_timezone(&get_zone(tz_name))
                .format("%H:%M")
                .to_string();
            // Only send gentle daytime check-ins (10:00..=21:30)
            if local_hhmm.as_str() < "10:00" || local_hhmm.as_str() > "21:30" {
                return 0;
            }
        }

        let due = self
            .store
            .list_due_proactive_checkins(tz_name, 6, 36, Some(now_utc), 2)
            .unwrap_or_default();
        if due.is_empty() {
            return 0;
        }
        let today_str = now_utc
            .with_timezone(&get_zone(tz_name))
            .format("%Y-%m-%d")
            .to_string();
        let daily_cap = self
            .store
            .get_chat_settings()
            .map(|s| s.proactive_daily_limit)
            .unwrap_or(4);
        let mut sent = 0usize;
        for (skey, ep) in due {
            if !force {
                let in_backoff = {
                    let mut fails = self
                        .checkin_fail_until
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    fails.retain(|_, until| *until > now_inst);
                    fails.get(&skey).map(|&u| u > now_inst).unwrap_or(false)
                };
                if in_backoff {
                    continue;
                }
            }
            let Some((tt_raw, tid)) = skey.split_once(':') else {
                continue;
            };
            let Some(ttype) = TargetType::from_str_strict(tt_raw) else {
                continue;
            };
            if !force
                && !self.store.allow_proactive_push(
                    &skey,
                    &today_str,
                    ProactiveKind::Checkin,
                    daily_cap,
                )
            {
                continue;
            }
            let Some(msg) = self.chat.compose_proactive_checkin(&skey, &ep).await else {
                continue;
            };
            let target = PushTarget::new(ttype, tid.to_string(), "subscriber");
            match self
                .qq_client
                .send_text_with_url_fallback(
                    &target,
                    &msg,
                    None,
                    None,
                    if dry_run { Some(true) } else { None },
                )
                .await
            {
                Ok(_) => {
                    if !(dry_run || self.config.qq.effective_dry_run()) {
                        self.store.increment_proactive_count_today(&skey, &today_str);
                    }
                    {
                        let mut fails = self
                            .checkin_fail_until
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        fails.remove(&skey);
                    }
                    let _ = self.store.mark_checkin_sent(&skey, ep.id, Some(now_utc));
                    let _ = self.store.append_chat_message(
                        &skey,
                        "assistant",
                        &msg,
                        "主动惦记",
                        "checkin",
                        2000,
                    );
                    sent += 1;
                    info!(
                        "Sent proactive follow-up check-in for {skey} (ep #{})",
                        ep.id
                    );
                }
                Err(err) => {
                    {
                        let mut fails = self
                            .checkin_fail_until
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        fails.insert(skey.clone(), Instant::now() + Duration::from_secs(6 * 3600));
                    }
                    warn!("Proactive check-in push failed for {skey} (backing off 6h): {err}");
                }
            }
        }
        sent
    }

    async fn maybe_prune_old_rows(&self) {
        let now_inst = Instant::now();
        {
            let mut last = self
                .last_prune_tick
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last {
                if now_inst.duration_since(prev) < Duration::from_secs(86_400) {
                    return;
                }
            }
            *last = Some(now_inst);
        }
        let store_bg = self.store.clone();
        if let Ok(Ok((pq, seen, usage))) =
            tokio::task::spawn_blocking(move || store_bg.prune_old_operational_rows(None)).await
        {
            if pq > 0 || seen > 0 || usage > 0 {
                info!(
                    "Pruned stale operational rows: push_queue={pq}, seen_events={seen}, llm_usage_logs={usage}"
                );
            }
        }
    }

    // -------------------- Consecutive Source Failure Ops Alert (Item 7c) --------------------

    async fn maybe_alert_source_failure(
        &self,
        src: &SourceConfig,
        consecutive_errors: i64,
        err: &str,
        now: DateTime<Utc>,
        dry_run: bool,
    ) {
        let is_schema_err = err.starts_with("Schema anomaly");
        let opt_notify = crate::fetchers::opt_bool(src, "notify_on_error", false);
        let should_watch = src.tier == Tier::Official || opt_notify;
        if !should_watch || (consecutive_errors < 3 && !is_schema_err) {
            return;
        }
        if self.is_in_quiet_hours(Some(now)) {
            return;
        }
        let meta_key = format!("source_alert_last:{}", src.name);
        if let Ok(Some(prev_s)) = self.store.get_meta(&meta_key) {
            if let Some(prev_dt) = crate::models::parse_iso_utc(Some(&prev_s)) {
                if (now - prev_dt).num_hours() < 12 {
                    return;
                }
            }
        }
        // Prefer configured owner/static targets for ops failure alerts so internal error snippets don't leak to every subscriber group
        let static_t = self.config.qq.static_targets();
        let targets = if !static_t.is_empty() {
            static_t
        } else {
            self.get_push_targets()
        };
        if targets.is_empty() {
            return;
        }
        let safe_err = strip_all_domains_for_qq(&crate::models::truncate_chars(err, 140));
        let msg = format!(
            "【监控源故障告警】{}（{}）已连续失败 {} 次\n原因：{}\n建议到 Web 控制台监控概览检查或单源测试。",
            src.label, src.name, consecutive_errors, safe_err
        );
        let mut any_sent = false;
        let dry_override = if dry_run { Some(true) } else { None };
        for t in targets {
            if self
                .qq_client
                .send_text_with_url_fallback(&t, &msg, None, None, dry_override)
                .await
                .is_ok()
            {
                any_sent = true;
            }
        }
        if any_sent && !dry_run {
            let _ = self.store.set_meta(&meta_key, &crate::models::iso_utc(now));
            warn!(
                "Sent source failure alert for [{}] (streak={consecutive_errors})",
                src.name
            );
        }
    }

    // -------------------- Scheduled Reminders with Passive msg_id Reuse (Item 1) --------------------

    pub async fn check_due_reminders(&self, now: Option<DateTime<Utc>>, dry_run: bool) -> usize {
        let _rguard = self.reminder_lock.lock().await;
        let now_utc = now.unwrap_or_else(Utc::now);
        let due = self.store.fetch_due_reminders(now_utc, 20).unwrap_or_default();
        if due.is_empty() {
            return 0;
        }
        let tz_name = &self.config.app.timezone;
        let today_str = now_utc
            .with_timezone(&get_zone(tz_name))
            .format("%Y-%m-%d")
            .to_string();
        let daily_cap = self
            .store
            .get_chat_settings()
            .map(|s| s.proactive_daily_limit)
            .unwrap_or(4);
        let effective_dry = dry_run || self.config.qq.effective_dry_run();
        let dry_override = if dry_run { Some(true) } else { None };
        let mut fired = 0usize;

        for rem in due {
            let next_fire = if !rem.repeat_rule.is_empty() {
                compute_next_fire_at(&rem.repeat_rule, &rem.notify_time, now_utc, tz_name)
            } else {
                None
            };
            // Drop/advance reminders that are >2h overdue (e.g., prolonged downtime) so they don't spam stale alerts or starve the queue
            if let Some(fire_dt) = crate::models::parse_iso_utc(Some(&rem.fire_at)) {
                if (now_utc - fire_dt).num_minutes() > 120 {
                    let _ = self.store.record_reminder_failure(rem.id, now_utc, 1, next_fire);
                    warn!(
                        "Reminder #{} expired (>2h overdue, fire_at={})",
                        rem.id, rem.fire_at
                    );
                    continue;
                }
            }
            let msg = format_reminder_push(&rem.content, &rem.repeat_rule);
            if rem.target_type == "web" {
                let _ = self.store.mark_reminder_fired(rem.id, next_fire, now_utc);
                let _ = self.store.append_chat_message(
                    &rem.session_key,
                    "assistant",
                    &msg,
                    "定时提醒",
                    "reminder",
                    2000,
                );
                fired += 1;
                continue;
            }
            let Some(ttype) = TargetType::from_str_strict(&rem.target_type) else {
                let _ = self.store.mark_reminder_fired(rem.id, None, now_utc);
                continue;
            };
            let target = PushTarget::new(ttype, rem.target_id.clone(), "subscriber");
            let passive_ttl_mins = if ttype == TargetType::Channel { 4 } else { 55 };

            // Prefer passive msg_id reply within QQ's reply window (zero proactive quota burn!)
            let passive_mid: Option<String> = {
                let stored_valid = !rem.reply_msg_id.is_empty()
                    && crate::models::parse_iso_utc(Some(&rem.reply_msg_expires_at))
                        .map(|exp| now_utc < exp)
                        .unwrap_or(false);
                if stored_valid {
                    Some(rem.reply_msg_id.clone())
                } else {
                    self.store
                        .get_fresh_passive_msg_id(&rem.session_key, now_utc, passive_ttl_mins)
                        .map(|(m, _)| m)
                }
            };

            let mut delivered = false;
            let mut used_proactive = false;
            let mut url_rejected = false;

            if let Some(ref mid) = passive_mid {
                // Bump msg_seq above 100 for persisted reminders to avoid restart msg_seq=1 collision
                self.qq_client
                    .ensure_min_msg_seq(mid, 100 + ((rem.id.unsigned_abs() % 8000) as u32));
                match self
                    .qq_client
                    .send_text_with_url_fallback(&target, &msg, Some(mid.as_str()), None, dry_override)
                    .await
                {
                    Ok(_) => delivered = true,
                    Err(err) if err.looks_like_url_rejection() => {
                        // Passive msg_id is still valid and send_text_with_url_fallback already
                        // applied the configured fallback_without_url policy; do not bypass it
                        // or burn proactive quota.
                        url_rejected = true;
                        warn!(
                            "Reminder #{} passive send rejected by QQ URL policy for {}: {err}",
                            rem.id, rem.session_key
                        );
                    }
                    Err(_) => {
                        // Passive msg_id likely expired or reached reply cap; clear cached ID so next reminder won't waste a call
                        self.store.clear_session_last_msg(&rem.session_key);
                    }
                }
            }

            if !delivered && !url_rejected {
                if !self.store.allow_proactive_push(
                    &rem.session_key,
                    &today_str,
                    ProactiveKind::Reminder,
                    daily_cap,
                ) {
                    warn!(
                        "Reminder #{} skipped proactive send for {} (daily cap={daily_cap})",
                        rem.id, rem.session_key
                    );
                    let _ = self.store.mark_reminder_fired(rem.id, next_fire, now_utc);
                    continue;
                }
                match self
                    .qq_client
                    .send_text_with_url_fallback(&target, &msg, None, None, dry_override)
                    .await
                {
                    Ok(_) => {
                        delivered = true;
                        used_proactive = true;
                    }
                    Err(err) => {
                        warn!("Reminder #{} send failed for {}: {err}", rem.id, rem.session_key);
                    }
                }
            }

            if delivered {
                if used_proactive && !effective_dry {
                    self.store
                        .increment_proactive_count_today(&rem.session_key, &today_str);
                }
                let _ = self.store.mark_reminder_fired(rem.id, next_fire, now_utc);
                let _ = self.store.append_chat_message(
                    &rem.session_key,
                    "assistant",
                    &msg,
                    "定时提醒",
                    "reminder",
                    2000,
                );
                fired += 1;
                info!(
                    "Fired reminder #{} -> {} (passive={})",
                    rem.id, rem.session_key, !used_proactive
                );
            } else {
                // Bounded retry backoff (5m -> 15m -> max 3 attempts) prevents head-of-line queue starvation
                let exhausted = self
                    .store
                    .record_reminder_failure(rem.id, now_utc, 3, next_fire)
                    .unwrap_or(false);
                if exhausted {
                    warn!(
                        "Reminder #{} exhausted 3 delivery attempts for {} (marked failed/advanced)",
                        rem.id, rem.session_key
                    );
                }
            }
        }
        fired
    }

    // -------------------- Sleep-Time Night Reflection Scheduler (Item 3) --------------------

    async fn maybe_run_night_reflection(&self) {
        let now_inst = Instant::now();
        {
            let mut last = self
                .last_reflect_tick
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last {
                if now_inst.duration_since(prev) < Duration::from_secs(1800) {
                    return;
                }
            }
            *last = Some(now_inst);
        }
        let settings = self.store.get_chat_settings().unwrap_or_default();
        if !settings.memory_enabled || !settings.night_reflection_enabled {
            return;
        }
        let tz = get_zone(&self.config.app.timezone);
        let now_utc = Utc::now();
        let local_now = now_utc.with_timezone(&tz);
        let hhmm = local_now.format("%H:%M").to_string();
        // Low-peak Sleep-Time Compute window: 02:30 - 04:30 local time
        if hhmm.as_str() < "02:30" || hhmm.as_str() > "04:30" {
            return;
        }
        if settings.daily_token_limit > 0
            && self
                .store
                .get_today_total_tokens(&self.config.app.timezone, Some(now_utc))
                .unwrap_or(0)
                >= settings.daily_token_limit
        {
            return;
        }
        let today_str = local_now.format("%Y-%m-%d").to_string();
        let since = now_utc - ChronoDuration::hours(24);
        let due = self
            .store
            .list_sessions_due_for_reflection(&today_str, since, 3)
            .unwrap_or_default();
        for skey in due {
            let _ = self.chat_service.run_night_reflection(&skey, false).await;
        }
    }

    // -------------------- Daily Scheduled SQLite Hot Backup (Item 7b) --------------------

    async fn maybe_hot_backup_db(&self) {
        let now_inst = Instant::now();
        {
            let mut last = self
                .last_backup_tick
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last {
                if now_inst.duration_since(prev) < Duration::from_secs(1800) {
                    return;
                }
            }
            *last = Some(now_inst);
        }
        let tz_name = self.config.app.timezone.clone();
        let local_now = Utc::now().with_timezone(&get_zone(&tz_name));
        let cur_hhmm = local_now.format("%H:%M").to_string();
        if cur_hhmm.as_str() < "03:00" {
            return;
        }
        let today_str = local_now.format("%Y-%m-%d").to_string();
        if self.store.get_meta("last_auto_backup_date").ok().flatten().as_deref()
            == Some(today_str.as_str())
        {
            return;
        }
        let store_bg = self.store.clone();
        let tz_bg = tz_name.clone();
        match tokio::task::spawn_blocking(move || store_bg.create_hot_backup(&tz_bg, 7)).await {
            Ok(Ok(info_b)) => {
                let _ = self.store.set_meta("last_auto_backup_date", &today_str);
                info!(
                    "Created scheduled SQLite hot backup {} ({} bytes)",
                    info_b.filename, info_b.size_bytes
                );
            }
            Ok(Err(e)) => warn!("Scheduled SQLite hot backup failed: {e}"),
            Err(e) => warn!("Scheduled SQLite hot backup join error: {e}"),
        }
    }

    // -------------------- Background Poll Loop --------------------

    pub async fn run_poll_loop(&self, mut stop_rx: watch::Receiver<bool>, dry_run: bool) {
        info!(
            "Starting reset monitor loop (sources={}, tick={}s, qq_mode={}, dry_run={})",
            self.get_enabled_sources().len(),
            self.config.app.tick_seconds,
            self.config.qq.mode,
            dry_run || self.config.qq.effective_dry_run()
        );
        let tick = Duration::from_secs(self.config.app.tick_seconds);
        while !*stop_rx.borrow() {
            self.chat.purge_expired_images();
            let _ = self.chat.schedule_idle_curation();
            let _ = self.check_due_reminders(None, dry_run).await;
            let _ = self.poll_once(false, false, dry_run, None).await;
            let _ = self.check_weather_reminders(None, dry_run, false).await;
            let _ = self.check_proactive_checkins(None, dry_run, false).await;
            self.maybe_run_night_reflection().await;
            self.maybe_hot_backup_db().await;
            self.maybe_prune_old_rows().await;

            tokio::select! {
                _ = tokio::time::sleep(tick) => {}
                _ = stop_rx.changed() => {}
            }
        }
    }
}
