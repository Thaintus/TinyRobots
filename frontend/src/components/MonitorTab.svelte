<script lang="ts">
  import CustomSelect from './ui/CustomSelect.svelte';
  import Modal from './ui/Modal.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    deleteWeatherSub,
    testMonitorSource,
    testWeatherSub,
    toggleMonitorSource,
    triggerMonitorCheck,
    triggerTestPush,
    updateWeatherSub,
  } from '../lib/api';
  import { safeExternalUrl, shortId } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { MonitorOverview, SourceTestResult, WeatherSubItem } from '../lib/types';

  let {
    overview,
    onrefresh,
  }: {
    overview: MonitorOverview;
    onrefresh: () => Promise<void> | void;
  } = $props();

  let checking = $state(false);
  let pushing = $state(false);
  let testingSourceName = $state<string | null>(null);
  let sourceBusy = $state<Record<string, boolean>>({});
  let sourceTestModal = $state<SourceTestResult | null>(null);

  // Weather edit & preview state
  const WEEKDAY_ITEMS = [
    { day: 1, label: '一' },
    { day: 2, label: '二' },
    { day: 3, label: '三' },
    { day: 4, label: '四' },
    { day: 5, label: '五' },
    { day: 6, label: '六' },
    { day: 7, label: '日' },
  ];
  let editingWeather = $state<WeatherSubItem | null>(null);
  let wLocation = $state('');
  let wMode = $state<'daily' | 'rain_snow'>('daily');
  let wTime = $state('07:30');
  let wDays = $state<number[]>([1, 2, 3, 4, 5, 6, 7]);
  let wPausedUntil = $state('');
  let wEnabled = $state(true);
  let wSaving = $state(false);
  let wTestingKey = $state<string | null>(null);
  let weatherPreviewModal = $state<{ title: string; message: string; isRainSnow: boolean } | null>(null);

  function parseWeekdaysList(raw?: string): number[] {
    const parsed = (raw || '')
      .split(',')
      .map((s) => Number(s.trim()))
      .filter((n) => Number.isInteger(n) && n >= 1 && n <= 7);
    const uniq = Array.from(new Set(parsed)).sort((a, b) => a - b);
    return uniq.length > 0 ? uniq : [1, 2, 3, 4, 5, 6, 7];
  }

  function toggleWeekday(day: number) {
    if (wDays.includes(day)) {
      if (wDays.length <= 1) {
        toast.info('至少保留 1 天；如需彻底关闭请关闭下方开关');
        return;
      }
      wDays = wDays.filter((d) => d !== day);
    } else {
      wDays = [...wDays, day].sort((a, b) => a - b);
    }
  }

  const eventCountEntries = $derived(
    Object.entries(overview.event_counts || {}).filter(([, v]) => v > 0)
  );

  async function handleCheckNow() {
    checking = true;
    try {
      const res = await triggerMonitorCheck();
      const summary = `检查完成：源 ${res.sources_checked}（304: ${res.sources_not_modified}，失败: ${res.sources_failed}），新事件 ${res.new_events}，发送 ${res.sent}`;
      if (res.sources_failed > 0) {
        toast.info(summary);
      } else {
        toast.success(summary);
      }
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '检查失败');
    } finally {
      checking = false;
    }
  }

  async function handleTestPush() {
    pushing = true;
    try {
      const res = await triggerTestPush();
      const okCnt = res.results.filter((r) => r.ok).length;
      const total = res.results.length;
      if (total === 0) {
        toast.info('当前没有可推送的 QQ 目标');
      } else if (okCnt === total) {
        toast.success(`测试推送完成：${okCnt}/${total} 成功`);
      } else if (okCnt === 0) {
        const firstErr = res.results.find((r) => r.error)?.error || '全部推送失败';
        toast.error(`测试推送失败（0/${total}）：${firstErr}`);
      } else {
        toast.info(`测试推送部分成功：${okCnt}/${total}`);
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '推送测试失败');
    } finally {
      pushing = false;
    }
  }

  async function handleToggleSource(name: string, enabled: boolean) {
    if (sourceBusy[name]) return;
    sourceBusy = { ...sourceBusy, [name]: true };
    try {
      await toggleMonitorSource(name, enabled);
      toast.success(`${name} 已${enabled ? '启用' : '禁用'}`);
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '切换失败');
    } finally {
      const next = { ...sourceBusy };
      delete next[name];
      sourceBusy = next;
    }
  }

  async function handleTestSource(name: string) {
    testingSourceName = name;
    try {
      sourceTestModal = await testMonitorSource(name);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '单源探测失败');
    } finally {
      testingSourceName = null;
    }
  }

  function openWeatherEdit(w: WeatherSubItem) {
    editingWeather = w;
    wLocation = w.location_query || w.location_name;
    wMode = w.mode;
    wTime = w.notify_time;
    wDays = parseWeekdaysList(w.weekdays);
    wPausedUntil = w.paused_active ? w.paused_until : '';
    wEnabled = w.enabled;
  }

  async function handleSaveWeather() {
    if (!editingWeather) return;
    wSaving = true;
    try {
      const origLoc = (editingWeather.location_query || editingWeather.location_name).trim();
      const trimmedLoc = wLocation.trim();
      await updateWeatherSub({
        session_key: editingWeather.session_key,
        location_query: trimmedLoc && trimmedLoc !== origLoc ? trimmedLoc : undefined,
        mode: wMode,
        notify_time: wTime.trim(),
        weekdays: wDays.join(','),
        paused_until: wPausedUntil.trim(),
        enabled: wEnabled,
      });
      toast.success('天气订阅已更新');
      editingWeather = null;
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新天气订阅失败');
    } finally {
      wSaving = false;
    }
  }

  async function handleTestWeather(w: WeatherSubItem, send: boolean) {
    wTestingKey = `${w.session_key}:${send ? 'send' : 'preview'}`;
    try {
      const res = await testWeatherSub(w.session_key, send);
      if (send) {
        toast.success(`已向 ${w.label || shortId(w.target_id)} 推送测试天气`);
      } else {
        weatherPreviewModal = {
          title: `天气预报预览 · ${w.location_name}`,
          message: res.message,
          isRainSnow: res.is_rain_or_snow,
        };
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '天气测试失败');
    } finally {
      wTestingKey = null;
    }
  }

  async function handleDeleteWeather(w: WeatherSubItem) {
    if (!confirm(`确定删除 ${w.label || shortId(w.target_id)} 的天气订阅吗？`)) return;
    try {
      await deleteWeatherSub(w.session_key);
      toast.success('已删除天气订阅');
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败');
    }
  }
</script>

<div class="space-y-5">
  <!-- Control & Targets Bar -->
  <section class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 p-4">
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div class="space-y-1">
        <div class="flex flex-wrap items-center gap-2">
          <h2 class="text-sm font-semibold text-slate-100">监控运行状态与推送目标</h2>
          <span class="rounded-full border border-emerald-500/30 bg-emerald-500/15 px-2 py-0.5 text-[11px] text-emerald-300">
            模式：{overview.qq_mode}
          </span>
          {#if overview.qq_dry_run}
            <span class="rounded-full border border-amber-500/40 bg-amber-500/15 px-2 py-0.5 text-[11px] text-amber-300">
              Dry-Run（不真实发 QQ）
            </span>
          {/if}
          <span class="text-xs text-slate-400">待重试队列：{overview.pending_pushes}</span>
          {#each eventCountEntries as [st, cnt] (st)}
            <span class="rounded bg-slate-800/80 px-1.5 py-0.5 text-[10px] text-slate-400">
              {st}: {cnt}
            </span>
          {/each}
        </div>
        <div class="flex flex-wrap gap-1.5 pt-1">
          {#if overview.targets.length === 0}
            <span class="text-xs text-slate-500">暂无 QQ 订阅目标（在 QQ 发 /subscribe 自动登记）</span>
          {:else}
            {#each overview.targets as t (`${t.target_type}:${t.target_id}`)}
              <span class="rounded-lg border border-slate-700/80 bg-[#09101f] px-2.5 py-0.5 text-[11px] text-slate-300">
                {t.target_type} · {t.label || shortId(t.target_id)} ({t.origin})
              </span>
            {/each}
          {/if}
        </div>
      </div>

      <div class="flex flex-wrap items-center gap-2">
        <button
          type="button"
          disabled={checking}
          onclick={handleCheckNow}
          class="rounded-lg bg-emerald-500 px-3.5 py-1.5 text-xs font-semibold text-slate-950 hover:bg-emerald-400 disabled:opacity-50"
        >
          {checking ? '检查中…' : '立即全量检查'}
        </button>
        <button
          type="button"
          disabled={pushing}
          onclick={handleTestPush}
          class="rounded-lg border border-slate-700 bg-slate-800/80 px-3.5 py-1.5 text-xs text-slate-200 hover:bg-slate-700 disabled:opacity-50"
        >
          {pushing ? '发送中…' : '发送测试通知'}
        </button>
      </div>
    </div>
  </section>

  <!-- Weather Subscriptions -->
  <section class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 p-4">
    <div class="mb-3 flex items-center justify-between">
      <div>
        <h2 class="text-sm font-semibold text-slate-100">
          区级天气定时提醒 ({overview.weather_subscriptions.length})
        </h2>
        <p class="text-xs text-slate-400">QQ 发送 /weather 地区 或在聊天中直接口语调整（如“周末别发天气了”“改成8点发”），也可在此管理</p>
      </div>
    </div>
    {#if overview.weather_subscriptions.length === 0}
      <p class="py-4 text-center text-xs text-slate-500">暂无天气订阅记录</p>
    {:else}
      <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
        {#each overview.weather_subscriptions as w (w.session_key)}
          <div class="rounded-xl border border-slate-800 bg-[#09101f] p-3 text-xs">
            <div class="flex items-start justify-between gap-2">
              <div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="font-semibold text-slate-100">{w.location_name}</span>
                  <span class="rounded border border-sky-500/30 bg-sky-500/10 px-1.5 py-0.5 text-[10px] text-sky-300">
                    {w.mode === 'daily' ? '定时播报' : '仅雨雪'} · {w.weekdays_label || '每天'} {w.notify_time}
                  </span>
                  {#if w.paused_active && w.paused_until}
                    <span class="rounded border border-amber-500/35 bg-amber-500/15 px-1.5 py-0.5 text-[10px] text-amber-300">
                      暂停至 {w.paused_until}
                    </span>
                  {/if}
                  {#if !w.enabled}
                    <span class="rounded bg-slate-800 px-1.5 py-0.5 text-[10px] text-slate-400">已停用</span>
                  {/if}
                </div>
                <div class="mt-1 text-[11px] text-slate-400">
                  对象：{w.label || shortId(w.target_id)} · 上次推送：{w.last_notified_date || '无'}
                </div>
                {#if w.last_summary}
                  <div class="mt-1 text-[11px] text-slate-300">{w.last_summary}</div>
                {/if}
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  disabled={wTestingKey !== null}
                  onclick={() => handleTestWeather(w, false)}
                  class="rounded border border-sky-500/40 bg-sky-500/10 px-2 py-1 text-[11px] text-sky-300 hover:bg-sky-500/20 disabled:opacity-50"
                >
                  {wTestingKey === `${w.session_key}:preview` ? '加载中…' : '预览'}
                </button>
                <button
                  type="button"
                  disabled={wTestingKey !== null}
                  onclick={() => handleTestWeather(w, true)}
                  class="rounded border border-emerald-500/40 bg-emerald-500/10 px-2 py-1 text-[11px] text-emerald-300 hover:bg-emerald-500/20 disabled:opacity-50"
                >
                  {wTestingKey === `${w.session_key}:send` ? '发送中…' : '测试推送'}
                </button>
                <button
                  type="button"
                  onclick={() => openWeatherEdit(w)}
                  class="rounded border border-slate-700 bg-slate-800 px-2 py-1 text-[11px] text-slate-200 hover:bg-slate-700"
                >
                  编辑
                </button>
                <button
                  type="button"
                  onclick={() => handleDeleteWeather(w)}
                  class="rounded border border-rose-500/30 bg-rose-500/10 px-2 py-1 text-[11px] text-rose-300"
                >
                  删
                </button>
              </div>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Monitoring Sources -->
  <section class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 p-4">
    <div class="mb-3">
      <h2 class="text-sm font-semibold text-slate-100">监控数据源 ({overview.sources.length})</h2>
      <p class="text-xs text-slate-400">支持运行时动态启停（写入 SQLite 持久化覆盖）与只读单源实时探测</p>
    </div>

    <div class="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
      {#each overview.sources as s (s.name)}
        <div
          class="flex flex-col justify-between rounded-xl border p-3 text-xs {s.enabled
            ? 'border-slate-800 bg-[#09101f]'
            : 'border-slate-800/60 bg-[#09101f]/50 opacity-70'}"
        >
          <div>
            <div class="flex items-start justify-between gap-2">
              <div class="min-w-0">
                <div class="flex items-center gap-1.5">
                  <span class="truncate font-semibold text-slate-100">{s.label}</span>
                  <span
                    class="shrink-0 rounded px-1.5 py-0.5 text-[10px] {s.tier === 'official'
                      ? 'bg-emerald-500/15 text-emerald-300'
                      : 'bg-sky-500/15 text-sky-300'}"
                  >
                    {s.tier === 'official' ? '权威' : '社区'}
                  </span>
                </div>
                <div class="mt-0.5 font-mono text-[10px] text-slate-500">
                  {s.name} · {s.type} · 每 {s.interval_seconds}s
                </div>
              </div>
              <Switch
                checked={s.enabled}
                disabled={Boolean(sourceBusy[s.name])}
                label={`切换数据源 ${s.name}`}
                onchange={(v) => handleToggleSource(s.name, v)}
              />
            </div>

            <div class="mt-2 space-y-0.5 text-[11px] text-slate-400">
              <div>最近检查：{s.last_checked_at || '尚未检查'}</div>
              <div>
                抓取 {s.last_raw_count} 条 · 累计命中 {s.total_seen} · {s.last_duration_ms}ms
              </div>
              {#if s.last_error}
                <div class="mt-1 rounded-md border border-rose-500/25 bg-rose-950/30 px-2 py-1 text-rose-300 break-words">
                  {#if s.last_error.includes('Schema')}
                    <span class="mr-1 rounded bg-amber-500/20 px-1 py-0.5 text-[10px] font-semibold text-amber-300">Schema 异常</span>
                  {/if}
                  异常({s.consecutive_errors}): {s.last_error}
                </div>
              {/if}
            </div>
          </div>

          <div class="mt-2.5 flex items-center justify-between border-t border-slate-800/80 pt-2">
            <span class="truncate text-[10px] text-slate-500">{s.overridden ? '已手动覆盖' : '默认配置'}</span>
            <button
              type="button"
              disabled={testingSourceName === s.name}
              onclick={() => handleTestSource(s.name)}
              class="rounded border border-slate-700 bg-slate-800/80 px-2.5 py-0.5 text-[11px] text-sky-300 hover:bg-slate-700 disabled:opacity-50"
            >
              {testingSourceName === s.name ? '探测中…' : '单源测试'}
            </button>
          </div>
        </div>
      {/each}
    </div>
  </section>

  <!-- Latest Reset Events -->
  <section class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 p-4">
    <h2 class="mb-3 text-sm font-semibold text-slate-100">
      近期重置事件记录 ({overview.latest_events.length})
    </h2>
    {#if overview.latest_events.length === 0}
      <p class="py-6 text-center text-xs text-slate-500">暂无记录到的重置公告</p>
    {:else}
      <div class="space-y-2">
        {#each overview.latest_events as ev (ev.fingerprint)}
          {@const extUrl = safeExternalUrl(ev.url)}
          <div class="rounded-xl border border-slate-800 bg-[#09101f] p-3 text-xs">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="rounded bg-emerald-500/15 px-1.5 py-0.5 font-medium text-emerald-300">
                  {ev.product_label}
                </span>
                <span class="rounded bg-slate-800 px-1.5 py-0.5 text-slate-300">
                  {ev.tier === 'official' ? '权威' : '社区'} · {ev.kind_label}
                </span>
                {#if ev.scope}
                  <span class="text-slate-400">范围：{ev.scope}</span>
                {/if}
                {#if ev.author}
                  <span class="font-mono text-[11px] text-slate-400">{ev.author}</span>
                {/if}
              </div>
              <div class="flex items-center gap-2 text-[11px] text-slate-500">
                <span>{ev.published_at} · {ev.source_label}</span>
                {#if extUrl}
                  <a
                    href={extUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="text-sky-400 hover:text-sky-300 hover:underline"
                  >
                    原帖 ↗
                  </a>
                {/if}
              </div>
            </div>
            <p class="mt-1.5 font-medium text-slate-100">{ev.title}</p>
            {#if ev.summary}
              <p class="mt-1 line-clamp-2 text-[11px] text-slate-400">{ev.summary}</p>
            {/if}
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>

<!-- Single Source Probe Modal -->
<Modal
  open={sourceTestModal !== null}
  title={sourceTestModal ? `数据源探测 · ${sourceTestModal.label}` : ''}
  maxWidth="max-w-xl"
  onclose={() => (sourceTestModal = null)}
>
  {#if sourceTestModal}
    <div class="space-y-3 text-xs">
      <div class="flex flex-wrap items-center gap-2">
        <span
          class="rounded-full px-2.5 py-0.5 font-medium {sourceTestModal.ok
            ? 'bg-emerald-500/15 text-emerald-300'
            : 'bg-rose-500/15 text-rose-300'}"
        >
          {sourceTestModal.ok ? '探测正常' : '探测失败'}
        </span>
        <span class="text-slate-400">耗时 {sourceTestModal.duration_ms}ms</span>
        <span class="text-slate-400">原始 {sourceTestModal.raw_count} 条 · 命中 {sourceTestModal.matched_count} 条</span>
      </div>
      {#if sourceTestModal.error}
        <div class="rounded-lg border border-rose-500/30 bg-rose-950/40 p-2.5 text-rose-200">
          {sourceTestModal.error}
        </div>
      {/if}
      {#if sourceTestModal.samples.length > 0}
        <div class="space-y-2">
          <div class="text-slate-400">最新命中样例：</div>
          {#each sourceTestModal.samples as sm, i (i)}
            <div class="rounded-lg border border-slate-800 bg-[#09101f] p-2.5">
              <div class="text-[11px] text-emerald-300">
                [{sm.product_label} · {sm.kind_label} · {sm.confidence}] {sm.published_at}
              </div>
              <div class="mt-1 text-slate-100">{sm.title}</div>
            </div>
          {/each}
        </div>
      {:else if sourceTestModal.ok}
        <p class="text-slate-400">当前无命中重置关键词的条目（源本身连接正常）。</p>
      {/if}
    </div>
  {/if}
</Modal>

<!-- Weather Preview Modal -->
<Modal
  open={weatherPreviewModal !== null}
  title={weatherPreviewModal ? weatherPreviewModal.title : ''}
  maxWidth="max-w-lg"
  onclose={() => (weatherPreviewModal = null)}
>
  {#if weatherPreviewModal}
    <div class="space-y-3 text-xs">
      <div class="flex items-center gap-2">
        <span
          class="rounded-full px-2.5 py-0.5 font-medium {weatherPreviewModal.isRainSnow
            ? 'bg-sky-500/15 text-sky-300'
            : 'bg-emerald-500/15 text-emerald-300'}"
        >
          {weatherPreviewModal.isRainSnow ? '有雨雪（会触发仅雨雪模式）' : '无雨雪'}
        </span>
      </div>
      <div class="whitespace-pre-wrap rounded-xl border border-slate-800 bg-[#09101f] p-3.5 text-sm leading-relaxed text-slate-100">
        {weatherPreviewModal.message}
      </div>
    </div>
  {/if}
</Modal>

<!-- Weather Subscription Edit Modal -->
<Modal
  open={editingWeather !== null}
  title={editingWeather ? `编辑天气订阅 · ${editingWeather.location_name}` : ''}
  maxWidth="max-w-md"
  onclose={() => (editingWeather = null)}
>
  <div class="space-y-3.5 text-xs">
    <div>
      <label for="w-loc" class="mb-1 block text-slate-300">城市 / 区县名称</label>
      <input
        id="w-loc"
        type="text"
        bind:value={wLocation}
        placeholder="例如 烟台莱山区 / 杭州余杭区"
        class="w-full rounded-lg border border-slate-700 bg-[#09101f] px-3 py-2 text-sm text-slate-100"
      />
    </div>
    <div class="grid grid-cols-2 gap-3">
      <div>
        <span class="mb-1 block text-slate-300">提醒模式</span>
        <CustomSelect
          options={[
            { value: 'daily', label: '每天提醒' },
            { value: 'rain_snow', label: '仅雨雪提醒' },
          ]}
          value={wMode}
          onchange={(v) => (wMode = v as 'daily' | 'rain_snow')}
        />
      </div>
      <div>
        <label for="w-time" class="mb-1 block text-slate-300">推送时间 (HH:MM)</label>
        <input
          id="w-time"
          type="text"
          bind:value={wTime}
          placeholder="07:30"
          class="w-full rounded-lg border border-slate-700 bg-[#09101f] px-3 py-2 font-mono text-sm text-slate-100"
        />
      </div>
    </div>
    <div>
      <div class="mb-1.5 flex items-center justify-between">
        <span class="text-slate-300">推送星期</span>
        <div class="flex items-center gap-1.5 text-[11px]">
          <button
            type="button"
            onclick={() => (wDays = [1, 2, 3, 4, 5, 6, 7])}
            class="text-slate-400 hover:text-emerald-300"
          >
            每天
          </button>
          <span class="text-slate-700">·</span>
          <button
            type="button"
            onclick={() => (wDays = [1, 2, 3, 4, 5])}
            class="text-slate-400 hover:text-emerald-300"
          >
            工作日
          </button>
          <span class="text-slate-700">·</span>
          <button
            type="button"
            onclick={() => (wDays = [6, 7])}
            class="text-slate-400 hover:text-emerald-300"
          >
            仅周末
          </button>
        </div>
      </div>
      <div class="grid grid-cols-7 gap-1.5">
        {#each WEEKDAY_ITEMS as item (item.day)}
          {@const active = wDays.includes(item.day)}
          <button
            type="button"
            onclick={() => toggleWeekday(item.day)}
            class="rounded-lg border py-1.5 text-center text-xs font-medium transition {active
              ? 'border-emerald-500/50 bg-emerald-500/20 text-emerald-300'
              : 'border-slate-800 bg-[#09101f] text-slate-500 hover:border-slate-700 hover:text-slate-300'}"
          >
            周{item.label}
          </button>
        {/each}
      </div>
    </div>
    <div>
      <div class="mb-1 flex items-center justify-between">
        <label for="w-pause" class="text-slate-300">临时暂停至（含当天，留空不暂停）</label>
        {#if wPausedUntil}
          <button
            type="button"
            onclick={() => (wPausedUntil = '')}
            class="text-[11px] text-amber-300 hover:underline"
          >
            清除暂停
          </button>
        {/if}
      </div>
      <input
        id="w-pause"
        type="date"
        bind:value={wPausedUntil}
        class="w-full rounded-lg border border-slate-700 bg-[#09101f] px-3 py-1.5 font-mono text-sm text-slate-100"
      />
    </div>
    <div class="flex items-center justify-between rounded-lg border border-slate-800 bg-[#09101f] px-3 py-2">
      <span class="text-slate-300">启用天气定时推送</span>
      <Switch bind:checked={wEnabled} label="启用天气订阅" />
    </div>
  </div>
  {#snippet footer()}
    <button
      type="button"
      onclick={() => (editingWeather = null)}
      class="rounded-lg border border-slate-700 bg-slate-800 px-3.5 py-1.5 text-xs text-slate-300"
    >
      取消
    </button>
    <button
      type="button"
      disabled={wSaving}
      onclick={handleSaveWeather}
      class="rounded-lg bg-emerald-500 px-4 py-1.5 text-xs font-semibold text-slate-950 disabled:opacity-50"
    >
      {wSaving ? '保存中…' : '保存订阅'}
    </button>
  {/snippet}
</Modal>
