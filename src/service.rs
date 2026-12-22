use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use reqwest::Client;
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};
use tracing::{info, warn};

use crate::chat_hook::ChatBackend;
use crate::config::{Config, SourceConfig};
use crate::fetchers::fetch_source;
use crate::formatter::get_zone;
use crate::llm::chat::ChatService;
use crate::llm::LLMClient;
use crate::meme_sources::RemoteMemeClient;
use crate::models::{FetchResult, PollSummary, Product, PushTarget, ResetEvent, TargetType, Tier};
use crate::qq::client::QQBotClient;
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
    poll_lock: AsyncMutex<()>,
    weather_lock: AsyncMutex<()>,
    last_weather_tick: StdMutex<Option<Instant>>,
    last_checkin_tick: StdMutex<Option<Instant>>,
    last_prune_tick: StdMutex<Option<Instant>>,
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
            .with_weather(Arc::clone(&weather)),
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
            poll_lock: AsyncMutex::new(()),
            weather_lock: AsyncMutex::new(()),
            last_weather_tick: StdMutex::new(None),
            last_checkin_tick: StdMutex::new(None),
            last_prune_tick: StdMutex::new(None),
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
            .with_weather(Arc::clone(&weather)),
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
            poll_lock: AsyncMutex::new(()),
            weather_lock: AsyncMutex::new(()),
            last_weather_tick: StdMutex::new(None),
            last_checkin_tick: StdMutex::new(None),
            last_prune_tick: StdMutex::new(None),
            weather_fail_until: StdMutex::new(HashMap::new()),
            weather_push_attempts: StdMutex::new(HashMap::new()),
            checkin_fail_until: StdMutex::new(HashMap::new()),
        }
    }

    pub fn close(&self) {
        self.store.close();
    }

    // -------------------- Source Overrides & Targets --------------------

    pub fn is_source_enabled(&self, src: &SourceConfig) -> bool {
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        overrides.get(&src.name).copied().unwrap_or(src.enabled)
    }

    pub fn get_enabled_sources(&self) -> Vec<SourceConfig> {
        let overrides = self.store.get_source_overrides().unwrap_or_default();
        self.config
            .sources
            .iter()
            .filter(|s| overrides.get(&s.name).copied().unwrap_or(s.enabled))
            .cloned()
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

        if let Some(tid) = event.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(Some((_, other_src))) = self
                .store
                .find_duplicate_by_tweet_id(tid, Some(&event.source_name))
            {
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
        let enabled = self.get_enabled_sources();
        let filter_set: Option<HashSet<&str>> =
            source_names.map(|list| list.iter().map(String::as_str).collect());

        let due_sources: Vec<SourceConfig> = enabled
            .into_iter()
            .filter(|s| {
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
            })
            .collect();

        if !due_sources.is_empty() {
            let sem = Arc::new(Semaphore::new(self.config.app.max_concurrency.max(1)));
            let mut futs = Vec::new();
            for src in due_sources {
                let sem_c = sem.clone();
                let client = self.fetch_client.clone();
                let st = all_states.get(&src.name).cloned();
                let timeout = self.config.app.http_timeout_seconds;
                // Bypass stale ETag/Last-Modified validators after >= 2 consecutive errors so a source self-heals
                let stale_errors = st.as_ref().map(|s| s.consecutive_errors).unwrap_or(0) >= 2;
                let use_cache = !seed_only && !stale_errors;
                futs.push(async move {
                    let _permit = sem_c.acquire_owned().await;
                    let res = fetch_source(&client, &src, st.as_ref(), use_cache, timeout).await;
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
                    let _ = self
                        .store
                        .record_source_error(&src.name, now, err, res.duration_ms);
                    warn!(
                        "Source [{}] failed ({}ms): {err}",
                        src.name, res.duration_ms
                    );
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
        let mut touched_fps: HashSet<String> = HashSet::new();

        for item in due {
            touched_fps.insert(item.fingerprint.clone());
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
        let src = self
            .config
            .sources
            .iter()
            .find(|s| s.name == source_name)?
            .clone();
        let res = fetch_source(
            &self.fetch_client,
            &src,
            None,
            false,
            self.config.app.http_timeout_seconds,
        )
        .await;
        Some((src, res))
    }

    pub async fn preview_live(
        &self,
        source_names: Option<&[String]>,
    ) -> Vec<(SourceConfig, FetchResult)> {
        let targets: Vec<SourceConfig> = if let Some(names) = source_names {
            let set: HashSet<&str> = names.iter().map(String::as_str).collect();
            self.config
                .sources
                .iter()
                .filter(|s| set.contains(s.name.as_str()))
                .cloned()
                .collect()
        } else {
            self.get_enabled_sources()
        };
        let sem = Arc::new(Semaphore::new(self.config.app.max_concurrency.max(1)));
        let mut futs = Vec::new();
        for src in targets {
            let sem_c = sem.clone();
            let client = self.fetch_client.clone();
            let timeout = self.config.app.http_timeout_seconds;
            futs.push(async move {
                let _p = sem_c.acquire_owned().await;
                let res = fetch_source(&client, &src, None, false, timeout).await;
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

            let Some(ttype) = TargetType::from_str_strict(&sub.target_type) else {
                stats.failed += 1;
                continue;
            };
            let target = PushTarget::new(ttype, sub.target_id.clone(), "subscriber");
            match self
                .qq_client
                .send_text(
                    &target,
                    &msg,
                    None,
                    None,
                    if dry_run { Some(true) } else { None },
                )
                .await
            {
                Ok(_) => {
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
            let Some(msg) = self.chat.compose_proactive_checkin(&skey, &ep).await else {
                continue;
            };
            let target = PushTarget::new(ttype, tid.to_string(), "subscriber");
            match self
                .qq_client
                .send_text(
                    &target,
                    &msg,
                    None,
                    None,
                    if dry_run { Some(true) } else { None },
                )
                .await
            {
                Ok(_) => {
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
            let _ = self.poll_once(false, false, dry_run, None).await;
            let _ = self.check_weather_reminders(None, dry_run, false).await;
            let _ = self.check_proactive_checkins(None, dry_run, false).await;
            self.maybe_prune_old_rows().await;

            tokio::select! {
                _ = tokio::time::sleep(tick) => {}
                _ = stop_rx.changed() => {}
            }
        }
    }
}
