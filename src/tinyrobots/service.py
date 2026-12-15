from __future__ import annotations

import asyncio
import ctypes
import gc
import logging
import sys
import time as _time
from datetime import datetime, time, timedelta, timezone
from typing import Any

import httpx

from .config import Config, SourceConfig
from .fetchers import create_fetcher
from .formatter import format_event_message, get_zone
from .llm import ChatService, LLMClient
from .meme_sources import RemoteMemeClient
from .models import FetchResult, PollSummary, PushTarget, ResetEvent, confidence_meets, ensure_utc
from .qq.client import QQBotClient
from .store import SourceState, Store
from .weather import WeatherError, WeatherReport, fetch_weather, format_weather_push, summarize_day

logger = logging.getLogger(__name__)

_LIBC_MALLOC_TRIM: Any = None
if sys.platform == "linux":
    try:
        _libc = ctypes.CDLL("libc.so.6")
        _fn = getattr(_libc, "malloc_trim", None)
        if _fn is not None:
            _fn.argtypes = [ctypes.c_size_t]
            _fn.restype = ctypes.c_int
            _LIBC_MALLOC_TRIM = _fn
    except OSError:
        _LIBC_MALLOC_TRIM = None


def _trim_process_memory() -> None:
    """Reclaim unreachable Python objects and ask glibc to return idle heap pages to the OS."""
    gc.collect()
    if _LIBC_MALLOC_TRIM is not None:
        try:
            _LIBC_MALLOC_TRIM(0)
        except Exception:
            pass


def is_in_quiet_hours(now_utc: datetime, window: tuple[time, time] | None, tz_name: str) -> bool:
    if window is None:
        return False
    start, end = window
    if start == end:
        return False
    local_t = ensure_utc(now_utc).astimezone(get_zone(tz_name)).time()
    if start < end:
        return start <= local_t < end
    # Overnight window, e.g. 23:00-07:00
    return local_t >= start or local_t < end


class MonitorService:
    """Orchestrates multi-source polling, baseline seeding, cross-source dedup, and QQ push queue."""

    def __init__(
        self,
        config: Config,
        *,
        store: Store | None = None,
        fetch_client: httpx.AsyncClient | None = None,
        qq_client: QQBotClient | None = None,
        llm_client: LLMClient | None = None,
        remote_memes: RemoteMemeClient | None = None,
    ) -> None:
        self.config = config
        self.store = store or Store(config.app.db_path)
        self._owns_store = store is None

        if fetch_client is not None:
            self.fetch_client = fetch_client
            self._owns_fetch_client = False
        else:
            proxy = config.app.proxy or None
            self.fetch_client = httpx.AsyncClient(
                timeout=config.app.http_timeout_seconds,
                proxy=proxy,
                follow_redirects=True,
                limits=httpx.Limits(max_connections=12, max_keepalive_connections=3, keepalive_expiry=15.0),
            )
            self._owns_fetch_client = True

        self.qq_client = qq_client or QQBotClient(
            config.qq,
            tz_name=config.app.timezone,
        )
        self._owns_qq_client = qq_client is None
        self.llm_client = llm_client or LLMClient(proxy=config.app.proxy)
        self._owns_llm_client = llm_client is None
        # Share the pooled fetch_client with RemoteMemeClient in production to save a duplicate SSLContext/pool
        self.remote_memes = remote_memes or RemoteMemeClient(
            proxy=config.app.proxy,
            client=self.fetch_client if self._owns_fetch_client else None,
        )
        self._owns_remote_memes = remote_memes is None
        self.chat_service = ChatService(
            self.store,
            self.llm_client,
            remote_memes=self.remote_memes,
            tz_name=config.app.timezone,
        )
        self._poll_lock = asyncio.Lock()
        self._last_weather_tick: float = 0.0
        self._last_trim_tick: float = _time.monotonic()
        self._weather_fail_until: dict[str, float] = {}

    async def close(self) -> None:
        await self.chat_service.close()
        if self._owns_remote_memes:
            await self.remote_memes.close()
        if self._owns_llm_client:
            await self.llm_client.close()
        if self._owns_qq_client:
            await self.qq_client.close()
        if self._owns_fetch_client:
            await self.fetch_client.aclose()
        if self._owns_store:
            self.store.close()

    def get_push_targets(self) -> list[PushTarget]:
        """Merge static .env/YAML targets with dynamic SQLite /subscribe targets."""
        merged: dict[tuple[str, str], PushTarget] = {}
        for t in self.config.qq.static_targets():
            merged[t.key] = t
        for t in self.store.list_subscribers():
            merged.setdefault(t.key, t)
        return list(merged.values())

    def get_source(self, source_name: str) -> SourceConfig | None:
        for src in self.config.sources:
            if src.name == source_name:
                return src
        return None

    def is_source_enabled(self, src: SourceConfig, overrides: dict[str, bool] | None = None) -> bool:
        ov = self.store.get_source_overrides() if overrides is None else overrides
        if src.name in ov:
            return ov[src.name]
        return src.enabled

    def get_enabled_sources(self) -> list[SourceConfig]:
        overrides = self.store.get_source_overrides()
        return [src for src in self.config.sources if self.is_source_enabled(src, overrides)]

    def _select_due_sources(
        self,
        now: datetime,
        *,
        force_all: bool,
        source_names: set[str] | None = None,
        states: dict[str, SourceState] | None = None,
    ) -> list[SourceConfig]:
        state_map = states if states is not None else self.store.list_source_states()
        due: list[SourceConfig] = []
        for src in self.get_enabled_sources():
            if source_names and src.name not in source_names:
                continue
            if force_all:
                due.append(src)
                continue
            state = state_map.get(src.name)
            if state is None or state.last_checked_at is None:
                due.append(src)
                continue
            elapsed = (now - state.last_checked_at).total_seconds()
            if elapsed >= src.interval_seconds:
                due.append(src)
        return due

    def _check_suppression(self, event: ResetEvent, now: datetime) -> str | None:
        beh = self.config.behavior

        if not confidence_meets(event.confidence, beh.min_confidence):
            return f"low_confidence:{event.confidence}<{beh.min_confidence}"

        age_hours = (now - event.published_at).total_seconds() / 3600.0
        if age_hours > beh.max_event_age_hours:
            return f"too_old:{age_hours:.1f}h>{beh.max_event_age_hours:.0f}h"

        # Cross-source Tweet ID dedup (allow same source to push state transitions like scheduled->completed)
        if event.tweet_id:
            dup = self.store.find_duplicate_by_tweet_id(event.tweet_id, exclude_source=event.source_name)
            if dup is not None:
                return f"dup_tweet:{dup['source_name']}:{event.tweet_id}"

        # Exact canonical URL dedup across sources
        if event.canonical_url:
            dup_url = self.store.find_duplicate_by_canonical_url(event.canonical_url)
            if dup_url is not None and dup_url["source_name"] != event.source_name:
                return f"dup_url:{dup_url['source_name']}"

        # Community cooldown when an official authoritative alert already fired recently
        if event.tier == "community" and event.product in ("codex", "antigravity", "both"):
            if beh.community_cooldown_hours > 0:
                since = event.published_at - timedelta(hours=beh.community_cooldown_hours)
                recent_off = self.store.has_recent_alert(
                    product=event.product,
                    tier="official",
                    since=since,
                    statuses=("pushed", "queued", "dry_run", "seeded"),
                )
                if recent_off is not None:
                    return f"official_cooldown:{recent_off['source_name']}"

            if beh.community_self_cooldown_hours > 0:
                since_comm = event.published_at - timedelta(hours=beh.community_self_cooldown_hours)
                recent_comm = self.store.has_recent_alert(
                    product=event.product,
                    tier="community",
                    since=since_comm,
                    statuses=("pushed", "queued", "dry_run"),
                )
                if recent_comm is not None:
                    return f"community_cooldown:{recent_comm['source_name']}"

        return None

    async def fetch_source(
        self,
        source: SourceConfig,
        *,
        use_cache: bool = True,
        state: SourceState | None = None,
    ) -> FetchResult:
        fetcher = create_fetcher(source)
        eff_state = (state if state is not None else self.store.get_source_state(source.name)) if use_cache else None
        return await fetcher.fetch(self.fetch_client, eff_state)

    async def poll_once(
        self,
        *,
        force_all: bool = False,
        seed_only: bool = False,
        dry_run: bool = False,
        source_names: set[str] | None = None,
        now: datetime | None = None,
    ) -> PollSummary:
        """Poll due sources concurrently, update SQLite state, and flush due QQ pushes."""
        async with self._poll_lock:
            ts = ensure_utc(now)
            summary = PollSummary()
            state_map = self.store.list_source_states()
            due_sources = self._select_due_sources(ts, force_all=force_all, source_names=source_names, states=state_map)

            if due_sources:
                sem = asyncio.Semaphore(self.config.app.max_concurrency)

                async def _run_one(src: SourceConfig) -> tuple[SourceConfig, FetchResult]:
                    async with sem:
                        res = await self.fetch_source(src, use_cache=not seed_only, state=state_map.get(src.name))
                        return src, res

                pairs = await asyncio.gather(*(_run_one(s) for s in due_sources))
                # Process official tier sources BEFORE community tier so authoritative alerts win cross-source dedup
                pairs.sort(key=lambda item: (0 if item[0].tier == "official" else 1, item[0].name))

                targets = self.get_push_targets()
                for src, res in pairs:
                    summary.sources_checked += 1
                    if res.error:
                        summary.sources_failed += 1
                        logger.warning("Source [%s] failed (%dms): %s", src.name, res.duration_ms, res.error)
                        self.store.record_source_error(src.name, checked_at=ts, error=res.error, duration_ms=res.duration_ms)
                        continue

                    if res.not_modified:
                        summary.sources_not_modified += 1
                        logger.debug("Source [%s] 304 Not Modified (%dms)", src.name, res.duration_ms)
                        self.store.record_source_success(
                            src.name,
                            checked_at=ts,
                            etag=res.etag,
                            last_modified=res.last_modified,
                            duration_ms=res.duration_ms,
                            preserve_validators=True,
                        )
                        continue

                    prev_state = state_map.get(src.name)
                    is_seeding = seed_only or (
                        self.config.behavior.seed_on_first_run and (prev_state is None or not prev_state.initialized)
                    )

                    # Sort oldest -> newest so notifications arrive chronologically
                    ordered_events = sorted(res.events, key=lambda e: e.published_at)
                    new_for_source = 0

                    for ev in ordered_events:
                        if self.store.has_fingerprint(ev.fingerprint):
                            continue
                        new_for_source += 1

                        if is_seeding:
                            self.store.save_event(ev, status="seeded", seen_at=ts)
                            summary.seeded += 1
                            continue

                        reason = self._check_suppression(ev, ts)
                        if reason is not None:
                            self.store.save_event(ev, status="suppressed", seen_at=ts, suppress_reason=reason)
                            summary.suppressed += 1
                            logger.info(
                                "Suppressed [%s] (%s): %s | reason=%s",
                                src.name,
                                ev.product,
                                ev.title[:80],
                                reason,
                            )
                            continue

                        summary.new_events += 1
                        summary.matched_events.append(ev)

                        if targets:
                            self.store.save_event(ev, status="queued", seen_at=ts)
                            for target in targets:
                                if self.store.enqueue_push(ev.fingerprint, target, now=ts):
                                    summary.queued += 1
                        else:
                            # No QQ targets configured yet: record event and log cleanly
                            status_val = "dry_run" if (dry_run or self.config.qq.effective_dry_run) else "pushed"
                            self.store.save_event(ev, status=status_val, seen_at=ts)
                            formatted = format_event_message(
                                ev,
                                tz_name=self.config.app.timezone,
                                url_mode=self.config.qq.url_mode,
                            )
                            logger.info("New reset event (no QQ targets configured yet):\n%s", formatted)

                    self.store.record_source_success(
                        src.name,
                        checked_at=ts,
                        etag=res.etag,
                        last_modified=res.last_modified,
                        mark_initialized=True,
                        new_count=new_for_source,
                        raw_count=res.raw_count,
                        duration_ms=res.duration_ms,
                    )
                    if is_seeding:
                        logger.info(
                            "Seeded source [%s]: raw=%d matched=%d inserted=%d (%dms)",
                            src.name,
                            res.raw_count,
                            len(ordered_events),
                            new_for_source,
                            res.duration_ms,
                        )
                    else:
                        logger.debug(
                            "Checked source [%s]: raw=%d matched=%d new=%d (%dms)",
                            src.name,
                            res.raw_count,
                            len(ordered_events),
                            new_for_source,
                            res.duration_ms,
                        )

            if not seed_only:
                await self.flush_push_queue(summary, dry_run=dry_run, now=ts)

            return summary

    async def flush_push_queue(
        self,
        summary: PollSummary | None = None,
        *,
        dry_run: bool = False,
        now: datetime | None = None,
    ) -> PollSummary:
        ts = ensure_utc(now)
        result = summary or PollSummary()

        quiet_window = self.config.behavior.quiet_window()
        if is_in_quiet_hours(ts, quiet_window, self.config.app.timezone):
            pending = self.store.count_pending_pushes()
            if pending > 0:
                logger.info("Quiet hours (%s) active; deferring %d queued push(es)", self.config.behavior.quiet_hours, pending)
            return result

        due_items = self.store.fetch_due_pushes(now=ts, limit=50)
        if not due_items:
            return result

        effective_dry = dry_run or self.config.qq.effective_dry_run
        touched_fps: set[str] = set()

        for item in due_items:
            touched_fps.add(item.fingerprint)
            try:
                await self.qq_client.send_event(item.target, item.event, dry_run_override=effective_dry)
                self.store.mark_push_sent(item.queue_id, dry_run=effective_dry, now=ts)
                if effective_dry:
                    result.dry_run_sent += 1
                else:
                    result.sent += 1
                    logger.info(
                        "Pushed reset alert [%s] (%s) -> %s:%s",
                        item.event.source_name,
                        item.event.product,
                        item.target.target_type,
                        item.target.target_id,
                    )
            except Exception as exc:
                result.failed_pushes += 1
                final_st = self.store.mark_push_retry(
                    item.queue_id,
                    error=str(exc),
                    attempts_so_far=item.attempts,
                    max_retries=self.config.behavior.max_push_retries,
                    created_at=item.created_at,
                    retry_window_hours=self.config.behavior.retry_window_hours,
                    now=ts,
                )
                logger.error(
                    "Push failed -> %s:%s (status=%s, attempt=%d/%d): %s",
                    item.target.target_type,
                    item.target.target_id,
                    final_st,
                    item.attempts + 1,
                    self.config.behavior.max_push_retries,
                    exc,
                )

        for fp in touched_fps:
            self.store.refresh_event_push_status(fp)

        return result

    async def test_single_source(self, source_name: str) -> tuple[SourceConfig, FetchResult]:
        """Run a read-only live fetch for a single source (works even when disabled)."""
        src = self.get_source(source_name)
        if src is None:
            raise KeyError(f"Unknown source: {source_name}")
        res = await self.fetch_source(src, use_cache=False)
        return src, res

    async def preview_live(self, *, source_names: set[str] | None = None) -> list[tuple[SourceConfig, FetchResult]]:
        """Fetch live sources in parallel without modifying SQLite state."""
        pool = self.config.sources if source_names else self.get_enabled_sources()
        targets = [
            s for s in pool
            if (not source_names or s.name in source_names)
        ]
        sem = asyncio.Semaphore(self.config.app.max_concurrency)

        async def _one(src: SourceConfig) -> tuple[SourceConfig, FetchResult]:
            async with sem:
                return src, await self.fetch_source(src, use_cache=False)

        pairs = await asyncio.gather(*(_one(s) for s in targets))
        pairs.sort(key=lambda item: (0 if item[0].tier == "official" else 1, item[0].name))
        return pairs

    async def check_weather_reminders(
        self,
        *,
        now: datetime | None = None,
        dry_run: bool = False,
        force: bool = False,
    ) -> dict[str, int]:
        """Evaluate enabled weather subscriptions once per day after their notify_time."""
        now_m = _time.monotonic()
        if not force and (now_m - self._last_weather_tick) < 60.0:
            return {"checked": 0, "sent": 0, "skipped": 0, "failed": 0}
        self._last_weather_tick = now_m

        tz_name = self.config.app.timezone
        local_now = ensure_utc(now).astimezone(get_zone(tz_name))
        today_str = local_now.strftime("%Y-%m-%d")
        cur_hhmm = local_now.strftime("%H:%M")
        stats = {"checked": 0, "sent": 0, "skipped": 0, "failed": 0}
        subs = self.store.list_weather_subscriptions(only_enabled=True)
        active_keys = {s.session_key for s in subs}
        for stale_k in [k for k in self._weather_fail_until if k not in active_keys]:
            self._weather_fail_until.pop(stale_k, None)

        tick_reports: dict[tuple[float, float], WeatherReport] = {}
        for sub in subs:
            if not force:
                if sub.last_checked_date >= today_str:
                    continue
                # Avoid blasting missed daytime reminders late at night, while honoring explicit >=22:00 schedules
                if cur_hhmm >= "22:00" and sub.notify_time < "22:00":
                    continue
                if sub.notify_time > cur_hhmm:
                    continue
                if self._weather_fail_until.get(sub.session_key, 0.0) > now_m:
                    continue
            stats["checked"] += 1
            coord_key = (round(sub.latitude, 3), round(sub.longitude, 3))
            cached_rep = tick_reports.get(coord_key)
            if cached_rep is not None:
                report = WeatherReport(
                    location_name=sub.location_name,
                    current_temp=cached_rep.current_temp,
                    apparent_temp=cached_rep.apparent_temp,
                    humidity=cached_rep.humidity,
                    current_label=cached_rep.current_label,
                    current_emoji=cached_rep.current_emoji,
                    today=cached_rep.today,
                    tomorrow=cached_rep.tomorrow,
                )
            else:
                try:
                    report = await fetch_weather(
                        self.fetch_client,
                        sub.latitude,
                        sub.longitude,
                        location_name=sub.location_name,
                        tz_name=tz_name,
                    )
                    tick_reports[coord_key] = report
                except WeatherError as exc:
                    stats["failed"] += 1
                    self._weather_fail_until[sub.session_key] = now_m + 300.0
                    logger.warning("Weather check failed for %s (%s): %s", sub.session_key, sub.location_name, exc)
                    continue

            self._weather_fail_until.pop(sub.session_key, None)
            summary = summarize_day(report.today)
            should_push = (sub.mode == "daily") or report.today.is_rain_or_snow
            if not should_push:
                self.store.mark_weather_checked(sub.session_key, checked_date=today_str, summary=summary)
                stats["skipped"] += 1
                continue

            fallback_msg = format_weather_push(report, mode=sub.mode)
            msg = await self.chat_service.compose_weather_message(
                sub.session_key,
                report,
                scene="push",
                mode=sub.mode,
                notify_time=sub.notify_time,
                enabled=True,
                fallback=fallback_msg,
            )
            target = PushTarget(sub.target_type, sub.target_id, origin="subscriber")
            try:
                await self.qq_client.send_text(target, msg, dry_run_override=dry_run)
                self.store.mark_weather_checked(
                    sub.session_key,
                    checked_date=today_str,
                    notified_date=today_str,
                    summary=summary,
                )
                self.store.append_chat_message(
                    sub.session_key,
                    "assistant",
                    msg,
                    provider_name="天气提醒",
                    model="weather",
                )
                stats["sent"] += 1
                logger.info("Sent weather reminder (%s, %s) -> %s", sub.location_name, sub.mode, sub.session_key)
            except Exception as exc:
                stats["failed"] += 1
                # Mark checked today so QQ proactive quota failures don't retry every minute all day
                self.store.mark_weather_checked(sub.session_key, checked_date=today_str, summary=f"推送失败: {str(exc)[:60]}")
                logger.warning("Weather push failed for %s (%s): %s", sub.session_key, sub.location_name, exc)
        return stats

    async def run_poll_loop(self, stop_event: asyncio.Event, *, dry_run: bool = False) -> None:
        logger.info(
            "Starting reset monitor loop (sources=%d, tick=%ds, qq_mode=%s, dry_run=%s)",
            len(self.get_enabled_sources()),
            self.config.app.tick_seconds,
            self.config.qq.mode,
            dry_run or self.config.qq.effective_dry_run,
        )
        while not stop_event.is_set():
            try:
                self.chat_service.purge_expired_images()
                self.chat_service.schedule_idle_curation()
                await self.poll_once(dry_run=dry_run)
                await self.check_weather_reminders(dry_run=dry_run)
                now_m = _time.monotonic()
                if (now_m - self._last_trim_tick) >= 600.0:
                    self._last_trim_tick = now_m
                    _trim_process_memory()
            except asyncio.CancelledError:
                break
            except Exception:
                logger.exception("Unexpected error during poll tick")
            try:
                await asyncio.wait_for(stop_event.wait(), timeout=self.config.app.tick_seconds)
            except asyncio.TimeoutError:
                pass
