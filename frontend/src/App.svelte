<script lang="ts">
  import LoginView from './components/LoginView.svelte';
  import ProvidersTab from './components/ProvidersTab.svelte';
  import ChatSettingsTab from './components/ChatSettingsTab.svelte';
  import HistoryTab from './components/HistoryTab.svelte';
  import MemesTab from './components/MemesTab.svelte';
  import MonitorTab from './components/MonitorTab.svelte';
  import ToastStack from './components/ui/ToastStack.svelte';
  import {
    fetchAuthMe,
    fetchChatSettings,
    fetchMonitorOverview,
    fetchPresets,
    fetchProviders,
    logout,
    setUnauthorizedHandler,
  } from './lib/api';
  import { formatCompactTokens } from './lib/format';
  import { toast } from './lib/toast.svelte';
  import type {
    ChatSettingsBundle,
    ChatSettingsPublic,
    DailyState,
    MonitorOverview,
    ProviderPreset,
    ProviderPublic,
    TabId,
    TodayUsageStats,
  } from './lib/types';

  const tabs: { id: TabId; label: string }[] = [
    { id: 'providers', label: '模型与供应商' },
    { id: 'chat', label: '聊天设置' },
    { id: 'history', label: '对话记录' },
    { id: 'memes', label: '表情包库' },
    { id: 'monitor', label: '监控概览' },
  ];

  let authChecking = $state(true);
  let configured = $state(true);
  let authenticated = $state(false);
  let tls = $state(false);

  let activeTab = $state<TabId>('providers');
  let visitedTabs = $state<Record<TabId, boolean>>({
    providers: true,
    chat: false,
    history: false,
    memes: false,
    monitor: false,
  });
  let refreshing = $state(false);

  function selectTab(id: TabId) {
    activeTab = id;
    if (!visitedTabs[id]) {
      visitedTabs = { ...visitedTabs, [id]: true };
    }
  }

  let presets = $state<ProviderPreset[]>([]);
  let providers = $state<ProviderPublic[]>([]);
  let proxyConfigured = $state(false);
  let chatSettings = $state<ChatSettingsPublic | null>(null);
  let dailyState = $state<DailyState>({ date: '', text: '', custom: false });
  let todayUsage = $state<TodayUsageStats>({
    date: '',
    requests: 0,
    tokens: 0,
    user_turns: 0,
    active_sessions: 0,
  });
  let overview = $state<MonitorOverview | null>(null);
  let playgroundVersion = $state(0);
  let historyVersion = $state(0);

  const activeProvider = $derived(providers.find((p) => p.is_active) ?? null);
  const enabledSourcesCount = $derived(
    overview ? overview.sources.filter((s) => s.enabled).length : 0
  );
  const failingSourcesCount = $derived(
    overview ? overview.sources.filter((s) => s.enabled && s.consecutive_errors > 0).length : 0
  );
  let loadError = $state('');

  async function refreshProviders() {
    if (!authenticated) return;
    try {
      const res = await fetchProviders();
      if (!authenticated) return;
      providers = res.providers;
      proxyConfigured = res.proxy_configured;
      // If a provider referenced by `memory_provider_id` was deleted, sync local chatSettings immediately
      if (
        chatSettings?.memory_provider_id != null &&
        !res.providers.some((p) => p.id === chatSettings?.memory_provider_id)
      ) {
        chatSettings = { ...chatSettings, memory_provider_id: null };
      }
    } catch (err) {
      if (!authenticated) return;
      toast.error(err instanceof Error ? err.message : '供应商加载失败');
    }
  }

  async function refreshChatSettings() {
    if (!authenticated) return;
    try {
      const res = await fetchChatSettings();
      if (!authenticated) return;
      chatSettings = res.settings;
      dailyState = res.daily_state;
      todayUsage = res.today_usage;
    } catch (err) {
      if (!authenticated) return;
      toast.error(err instanceof Error ? err.message : '聊天设置加载失败');
    }
  }

  async function refreshMonitor() {
    if (!authenticated) return;
    try {
      const res = await fetchMonitorOverview();
      if (!authenticated) return;
      overview = res;
    } catch (err) {
      if (!authenticated) return;
      toast.error(err instanceof Error ? err.message : '监控概览加载失败');
    }
  }

  function applyProviderPatch(updated: Partial<ProviderPublic> & { id: number }) {
    providers = providers.map((p) =>
      p.id === updated.id
        ? {
            ...p,
            ...updated,
            usage: updated.usage ?? p.usage,
            last_quota: updated.last_quota ?? p.last_quota,
          }
        : p
    );
  }

  function applySettingsBundle(bundle: ChatSettingsBundle) {
    chatSettings = bundle.settings;
    dailyState = bundle.daily_state;
    todayUsage = bundle.today_usage;
  }

  function applySettingsOnly(next: ChatSettingsPublic) {
    chatSettings = next;
  }

  function applyDailyStateOnly(next: DailyState) {
    dailyState = next;
  }

  function applyMonitorSourcesOrder(order: string[], custom: boolean) {
    if (!overview) return;
    const byName = new Map(overview.sources.map((s) => [s.name, s]));
    const seen = new Set<string>();
    const nextSources = [];
    for (const name of order) {
      const item = byName.get(name);
      if (item && !seen.has(name)) {
        seen.add(name);
        nextSources.push(item);
      }
    }
    for (const item of overview.sources) {
      if (!seen.has(item.name)) {
        seen.add(item.name);
        nextSources.push(item);
      }
    }
    overview = {
      ...overview,
      sources: nextSources,
      source_order_custom: custom,
    };
  }

  async function refreshAll() {
    if (!authenticated) return;
    refreshing = true;
    loadError = '';
    try {
      // Static presets only need to be fetched once per session
      const presetsPromise =
        presets.length > 0 ? Promise.resolve({ presets }) : fetchPresets();
      const results = await Promise.allSettled([
        presetsPromise,
        fetchProviders(),
        fetchChatSettings(),
        fetchMonitorOverview(),
      ]);
      if (!authenticated) return;
      const errors: string[] = [];
      if (results[0].status === 'fulfilled') {
        presets = results[0].value.presets;
      } else {
        errors.push(results[0].reason instanceof Error ? results[0].reason.message : '预设加载失败');
      }
      if (results[1].status === 'fulfilled') {
        providers = results[1].value.providers;
        proxyConfigured = results[1].value.proxy_configured;
      } else {
        errors.push(results[1].reason instanceof Error ? results[1].reason.message : '供应商加载失败');
      }
      if (results[2].status === 'fulfilled') {
        chatSettings = results[2].value.settings;
        dailyState = results[2].value.daily_state;
        todayUsage = results[2].value.today_usage;
      } else {
        errors.push(results[2].reason instanceof Error ? results[2].reason.message : '聊天设置加载失败');
      }
      if (results[3].status === 'fulfilled') {
        overview = results[3].value;
      } else {
        errors.push(results[3].reason instanceof Error ? results[3].reason.message : '监控概览加载失败');
      }
      if (errors.length > 0 && authenticated) {
        loadError = errors[0];
        toast.error(errors[0]);
      }
    } finally {
      refreshing = false;
    }
  }

  async function checkAuth() {
    authChecking = true;
    try {
      const me = await fetchAuthMe();
      configured = me.configured;
      authenticated = me.authenticated;
      tls = me.tls;
      if (authenticated) {
        await refreshAll();
      }
    } catch {
      authenticated = false;
    } finally {
      authChecking = false;
    }
  }

  function resetVisitedTabs() {
    activeTab = 'providers';
    playgroundVersion = 0;
    historyVersion = 0;
    visitedTabs = {
      providers: true,
      chat: false,
      history: false,
      memes: false,
      monitor: false,
    };
  }

  async function handleLogout() {
    try {
      await logout();
    } catch {
      // ignore logout transport errors; still clear local session state
    } finally {
      authenticated = false;
      resetVisitedTabs();
      toast.info('已退出登录');
    }
  }

  $effect(() => {
    setUnauthorizedHandler(() => {
      if (!authenticated) return;
      authenticated = false;
      resetVisitedTabs();
      toast.error('登录状态已失效，请重新登录');
    });
    void checkAuth();
    return () => setUnauthorizedHandler(null);
  });
</script>

{#if authChecking}
  <div class="flex min-h-screen items-center justify-center text-sm text-slate-400">
    正在连接 TinyRobots 控制台…
  </div>
{:else if !authenticated}
  <LoginView
    {configured}
    {tls}
    onloggedIn={() => {
      authenticated = true;
      void refreshAll();
    }}
  />
{:else}
  <div class="min-h-screen pb-6">
    <!-- Topbar -->
    <header class="sticky top-0 z-30 border-b border-slate-800/90 bg-[#091121]/92 backdrop-blur-md">
      <div class="mx-auto max-w-7xl px-4 py-2.5">
        <div class="flex flex-wrap items-center justify-between gap-2.5">
          <div class="flex items-center gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-xl bg-emerald-500/15 text-emerald-400 ring-1 ring-emerald-500/35">
              <svg class="h-4.5 w-4.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
                <rect x="4" y="6" width="16" height="12" rx="3" />
                <circle cx="9.5" cy="11.5" r="1.2" fill="currentColor" />
                <circle cx="14.5" cy="11.5" r="1.2" fill="currentColor" />
                <path d="M9 15h6M12 6V3" stroke-linecap="round" />
              </svg>
            </div>
            <div>
              <h1 class="text-sm font-semibold leading-tight tracking-tight text-slate-100">
                坤坤 · QQ 机器人控制台
              </h1>
              <p class="hidden text-[11px] text-slate-400 sm:block">
                Codex / Antigravity 重置监控 &amp; AI 长期记忆聊天
              </p>
            </div>
          </div>

          <!-- Inline Tab Navigation on wide screens -->
          <nav aria-label="控制台面板切换" class="order-3 w-full lg:order-2 lg:w-auto">
            <div class="flex flex-wrap gap-1 rounded-xl border border-slate-800/80 bg-[#0b1325]/90 p-1" role="tablist">
              {#each tabs as tab (tab.id)}
                <button
                  type="button"
                  role="tab"
                  aria-selected={activeTab === tab.id}
                  onclick={() => selectTab(tab.id)}
                  class="rounded-lg px-3 py-1 text-xs font-medium transition {activeTab === tab.id
                    ? 'bg-emerald-500/18 text-emerald-300 ring-1 ring-emerald-500/40'
                    : 'text-slate-400 hover:bg-slate-800/70 hover:text-slate-200'}"
                >
                  {tab.label}
                </button>
              {/each}
            </div>
          </nav>

          <div class="order-2 flex items-center gap-2 lg:order-3">
            {#if overview}
              <span
                class="rounded-full border px-2.5 py-1 text-[11px] font-medium {overview.qq_dry_run || !overview.qq_has_credentials
                  ? 'border-amber-500/40 bg-amber-500/15 text-amber-300'
                  : 'border-emerald-500/35 bg-emerald-500/10 text-emerald-300'}"
              >
                ● {overview.qq_mode === 'websocket' ? 'WebSocket' : overview.qq_mode}
                {!overview.qq_has_credentials
                  ? ' (未配凭据)'
                  : overview.qq_dry_run
                    ? ' (Dry-Run)'
                    : ' 在线'}
              </span>
            {/if}
            <button
              type="button"
              disabled={refreshing}
              onclick={refreshAll}
              class="rounded-lg border border-slate-700/80 bg-slate-800/70 px-2.5 py-1 text-xs text-slate-200 transition hover:bg-slate-700 disabled:opacity-50"
            >
              {refreshing ? '刷新中…' : '刷新'}
            </button>
            <button
              type="button"
              onclick={handleLogout}
              class="rounded-lg border border-slate-800 px-2.5 py-1 text-xs text-slate-400 transition hover:bg-slate-800/70 hover:text-slate-100"
            >
              退出
            </button>
          </div>
        </div>
      </div>
    </header>

    <main class="mx-auto max-w-7xl space-y-3.5 px-4 pt-3.5">
      <!-- Compact 4-Card KPI Ribbon (stays 1-row on >= md 768px) -->
      <section class="grid grid-cols-2 gap-2.5 md:grid-cols-4">
        <button
          type="button"
          onclick={() => selectTab('providers')}
          class="group rounded-xl border border-slate-800/80 bg-[#0d1629]/85 px-3 py-2 text-left transition hover:border-emerald-500/40"
        >
          <div class="flex items-center justify-between gap-2 text-[11px] text-slate-400">
            <span>当前对话模型</span>
            <span class="truncate text-[10px] text-slate-500 group-hover:text-emerald-300/80">
              {activeProvider ? `${activeProvider.name} · ${activeProvider.effective_thinking}` : '去配置'}
            </span>
          </div>
          <div class="mt-0.5 truncate font-mono text-sm font-semibold text-emerald-300">
            {activeProvider ? activeProvider.model : '未配置'}
          </div>
        </button>

        <div class="rounded-xl border border-slate-800/80 bg-[#0d1629]/85 px-3 py-2">
          <div class="flex items-center justify-between gap-2 text-[11px] text-slate-400">
            <span>今日 Token</span>
            <span class="truncate text-[10px] text-slate-500">
              {todayUsage.requests} 次 · {todayUsage.user_turns} 轮
            </span>
          </div>
          <div class="mt-0.5 text-sm font-semibold text-slate-100">
            {formatCompactTokens(todayUsage.tokens)}
          </div>
        </div>

        <button
          type="button"
          onclick={() => selectTab('monitor')}
          class="group rounded-xl border border-slate-800/80 bg-[#0d1629]/85 px-3 py-2 text-left transition hover:border-sky-500/40"
        >
          <div class="flex items-center justify-between gap-1.5 text-[11px] text-slate-400">
            <span>监控 / 订阅</span>
            {#if failingSourcesCount > 0}
              <span class="rounded bg-rose-500/15 px-1.5 py-0.5 text-[10px] font-medium text-rose-300">
                {failingSourcesCount} 异常
              </span>
            {:else}
              <span class="truncate text-[10px] text-slate-500">
                {overview?.targets.length ?? 0} 目标 · {overview?.weather_subscriptions.length ?? 0} 天气
              </span>
            {/if}
          </div>
          <div class="mt-0.5 text-sm font-semibold text-sky-300">
            {enabledSourcesCount} / {overview?.sources.length ?? 0} 源启用
          </div>
        </button>

        <button
          type="button"
          onclick={() => selectTab('chat')}
          title={dailyState.text || '（今日状态未生成）'}
          class="group rounded-xl border border-slate-800/80 bg-[#0d1629]/85 px-3 py-2 text-left transition hover:border-emerald-500/40"
        >
          <div class="flex items-center justify-between gap-2 text-[11px] text-slate-400">
            <span>今日小状态</span>
            <span class="text-[10px] text-slate-500 group-hover:text-emerald-300/80">调整 ›</span>
          </div>
          <div class="mt-0.5 truncate text-xs leading-snug text-slate-200">
            {dailyState.text || '（今日状态未生成）'}
          </div>
        </button>
      </section>

      <!-- Lazy-mounted, retained Tab Panels (avoids unmounting DOM & re-fetching on switch) -->
      <div class:hidden={activeTab !== 'providers'}>
        <ProvidersTab
          {presets}
          {providers}
          {proxyConfigured}
          onproviderPatched={applyProviderPatch}
          onusageChanged={refreshChatSettings}
          onrefresh={refreshProviders}
        />
      </div>

      {#if visitedTabs.chat}
        <div class:hidden={activeTab !== 'chat'}>
          {#if chatSettings}
            <ChatSettingsTab
              settings={chatSettings}
              {dailyState}
              {todayUsage}
              {providers}
              {playgroundVersion}
              onbundleUpdated={applySettingsBundle}
              ondailyStateUpdated={applyDailyStateOnly}
              onplaygroundChanged={(kind) => {
                historyVersion += 1;
                if (kind === 'sent') void refreshProviders();
              }}
              onupdated={refreshChatSettings}
            />
          {:else}
            <div class="rounded-2xl border border-slate-800 bg-[#0d1629]/80 p-10 text-center text-xs text-slate-400">
              <p>{refreshing ? '正在加载聊天设置…' : loadError || '未能加载聊天设置'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshChatSettings}
                  class="mt-3 rounded-lg border border-slate-700 bg-slate-800 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700"
                >
                  重新加载
                </button>
              {/if}
            </div>
          {/if}
        </div>
      {/if}

      {#if visitedTabs.history}
        <div class:hidden={activeTab !== 'history'}>
          <HistoryTab
            active={activeTab === 'history'}
            {historyVersion}
            onplaygroundCleared={() => (playgroundVersion += 1)}
          />
        </div>
      {/if}

      {#if visitedTabs.memes}
        <div class:hidden={activeTab !== 'memes'}>
          {#if chatSettings}
            <MemesTab
              settings={chatSettings}
              active={activeTab === 'memes'}
              onsettingsUpdated={applySettingsOnly}
              onsettingsChanged={refreshChatSettings}
            />
          {:else}
            <div class="rounded-2xl border border-slate-800 bg-[#0d1629]/80 p-10 text-center text-xs text-slate-400">
              <p>{refreshing ? '正在加载表情包配置…' : loadError || '未能加载表情包配置'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshChatSettings}
                  class="mt-3 rounded-lg border border-slate-700 bg-slate-800 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700"
                >
                  重新加载
                </button>
              {/if}
            </div>
          {/if}
        </div>
      {/if}

      {#if visitedTabs.monitor}
        <div class:hidden={activeTab !== 'monitor'}>
          {#if overview}
            <MonitorTab
              {overview}
              onrefresh={refreshMonitor}
              onsourcesReordered={applyMonitorSourcesOrder}
            />
          {:else}
            <div class="rounded-2xl border border-slate-800 bg-[#0d1629]/80 p-10 text-center text-xs text-slate-400">
              <p>{refreshing ? '正在加载监控概览…' : loadError || '未能加载监控概览'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshMonitor}
                  class="mt-3 rounded-lg border border-slate-700 bg-slate-800 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700"
                >
                  重新加载
                </button>
              {/if}
            </div>
          {/if}
        </div>
      {/if}
    </main>
  </div>
{/if}

<ToastStack />
