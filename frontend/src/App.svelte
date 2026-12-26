<script lang="ts">
  import LoginView from './components/LoginView.svelte';
  import ProvidersTab from './components/ProvidersTab.svelte';
  import ChatSettingsTab from './components/ChatSettingsTab.svelte';
  import HistoryTab from './components/HistoryTab.svelte';
  import MemesTab from './components/MemesTab.svelte';
  import MonitorTab from './components/MonitorTab.svelte';
  import ThemeToggle from './components/ui/ThemeToggle.svelte';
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
      if (chatSettings) {
        const memGone =
          chatSettings.memory_provider_id != null &&
          !res.providers.some((p) => p.id === chatSettings?.memory_provider_id);
        const embGone =
          chatSettings.embedding_provider_id != null &&
          !res.providers.some((p) => p.id === chatSettings?.embedding_provider_id);
        if (memGone || embGone) {
          chatSettings = {
            ...chatSettings,
            ...(memGone ? { memory_provider_id: null } : {}),
            ...(embGone ? { embedding_provider_id: null } : {}),
          };
        }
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
    const activating = updated.is_active === true;
    providers = providers.map((p) =>
      p.id === updated.id
        ? {
            ...p,
            ...updated,
            usage: updated.usage ?? p.usage,
            last_quota: updated.last_quota ?? p.last_quota,
          }
        : activating
          ? { ...p, is_active: false }
          : p
    );
  }

  function applyOverviewPatch(updater: (cur: MonitorOverview) => MonitorOverview) {
    if (!overview) return;
    overview = updater(overview);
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

{#snippet tabIcon(id: TabId)}
  {#if id === 'providers'}
    <svg class="h-3.5 w-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <rect x="4" y="4" width="16" height="6" rx="2" />
      <rect x="4" y="14" width="16" height="6" rx="2" />
      <path d="M8 7h.01M8 17h.01" />
    </svg>
  {:else if id === 'chat'}
    <svg class="h-3.5 w-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" />
      <circle cx="12" cy="12" r="3" />
    </svg>
  {:else if id === 'history'}
    <svg class="h-3.5 w-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
    </svg>
  {:else if id === 'memes'}
    <svg class="h-3.5 w-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <circle cx="12" cy="12" r="10" />
      <path d="M8 14s1.5 2 4 2 4-2 4-2" />
      <line x1="9" x2="9.01" y1="9" y2="9" />
      <line x1="15" x2="15.01" y1="9" y2="9" />
    </svg>
  {:else}
    <svg class="h-3.5 w-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <polyline points="22 12 18 12 15 21 9 3 6 12 2 12" />
    </svg>
  {/if}
{/snippet}

{#if authChecking}
  <div class="mx-auto max-w-7xl space-y-4 px-4 pt-6">
    <div class="ui-panel flex items-center justify-between px-4 py-3">
      <div class="flex items-center gap-3">
        <div class="h-8 w-8 animate-pulse rounded-xl bg-[var(--bg-recessed)]"></div>
        <div class="space-y-1.5">
          <div class="h-3.5 w-36 animate-pulse rounded bg-[var(--bg-recessed)]"></div>
          <div class="h-2.5 w-48 animate-pulse rounded bg-[var(--bg-recessed)]"></div>
        </div>
      </div>
      <div class="h-7 w-28 animate-pulse rounded-lg bg-[var(--bg-recessed)]"></div>
    </div>
    <div class="grid grid-cols-2 gap-3 md:grid-cols-4">
      {#each [1, 2, 3, 4] as k (k)}
        <div class="ui-panel h-16 animate-pulse p-3">
          <div class="h-2.5 w-20 rounded bg-[var(--bg-recessed)]"></div>
          <div class="mt-2.5 h-4 w-28 rounded bg-[var(--bg-recessed)]"></div>
        </div>
      {/each}
    </div>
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
  <div class="min-h-screen pb-8">
    <!-- Topbar -->
    <header
      class="sticky top-0 z-30 border-b border-[var(--border-subtle)] backdrop-blur-md"
      style="background-color: var(--bg-topbar);"
    >
      <div class="mx-auto max-w-7xl px-4 py-2.5">
        <div class="flex flex-wrap items-center justify-between gap-2.5">
          <!-- Brand -->
          <div class="flex items-center gap-2.5">
            <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-xl border border-[var(--accent-border)] bg-[var(--accent-soft)] text-[var(--accent-text)]">
              <svg class="h-4.5 w-4.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
                <rect x="4" y="6" width="16" height="12" rx="3" />
                <circle cx="9.5" cy="11.5" r="1.2" fill="currentColor" />
                <circle cx="14.5" cy="11.5" r="1.2" fill="currentColor" />
                <path d="M9 15h6M12 6V3" stroke-linecap="round" />
              </svg>
            </div>
            <div>
              <h1 class="text-sm font-semibold leading-tight tracking-[-0.015em] text-[var(--text-primary)]">
                坤坤 · QQ 机器人控制台
              </h1>
              <p class="hidden text-[11px] text-[var(--text-muted)] sm:block">
                Codex / Antigravity 重置监控 &amp; AI 长期记忆聊天
              </p>
            </div>
          </div>

          <!-- Segmented Tab Navigation -->
          <nav aria-label="控制台面板切换" class="order-3 w-full lg:order-2 lg:w-auto">
            <div
              class="flex flex-wrap gap-1 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-recessed)] p-1"
              role="tablist"
            >
              {#each tabs as tab (tab.id)}
                {@const isActive = activeTab === tab.id}
                <button
                  type="button"
                  role="tab"
                  aria-selected={isActive}
                  onclick={() => selectTab(tab.id)}
                  class="inline-flex cursor-pointer items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-xs font-medium transition-all duration-150 {isActive
                    ? 'bg-[var(--bg-surface)] text-[var(--accent-text)] shadow-xs ring-1 ring-[var(--accent-border)]'
                    : 'text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'}"
                >
                  {@render tabIcon(tab.id)}
                  <span>{tab.label}</span>
                </button>
              {/each}
            </div>
          </nav>

          <!-- Right Utility Controls -->
          <div class="order-2 flex items-center gap-2 lg:order-3">
            {#if overview}
              {@const isDegraded = overview.qq_dry_run || !overview.qq_has_credentials}
              <span
                class="ui-badge rounded-full px-2.5 py-1 text-[11px] {isDegraded
                  ? 'ui-badge-amber'
                  : 'ui-badge-emerald'}"
              >
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  style="background-color: {isDegraded ? 'var(--tone-amber-text)' : 'var(--accent-text)'};"
                ></span>
                <span>
                  {overview.qq_mode === 'websocket' ? 'WebSocket' : overview.qq_mode}
                  {!overview.qq_has_credentials
                    ? ' (未配凭据)'
                    : overview.qq_dry_run
                      ? ' (Dry-Run)'
                      : ' 在线'}
                </span>
              </span>
            {/if}

            <ThemeToggle />

            <button
              type="button"
              disabled={refreshing}
              onclick={refreshAll}
              title="刷新控制台数据"
              class="ui-btn-secondary px-2.5 py-1.5 text-xs"
            >
              <svg
                class="h-3.5 w-3.5 {refreshing ? 'animate-spin' : ''}"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
                stroke-linejoin="round"
                aria-hidden="true"
              >
                <path d="M21 12a9 9 0 1 1-2.64-6.36L21 8" />
                <path d="M21 3v5h-5" />
              </svg>
              <span class="hidden sm:inline">{refreshing ? '刷新中' : '刷新'}</span>
            </button>

            <button
              type="button"
              onclick={handleLogout}
              class="ui-btn-ghost border border-[var(--border-subtle)] px-2.5 py-1.5 text-xs"
            >
              退出
            </button>
          </div>
        </div>
      </div>
    </header>

    <main class="mx-auto max-w-7xl space-y-4 px-4 pt-4">
      <!-- Compact 4-Card KPI Ribbon -->
      <section class="grid grid-cols-2 gap-3 md:grid-cols-4" aria-label="运行状态概览">
        <button
          type="button"
          onclick={() => selectTab('providers')}
          class="ui-panel group cursor-pointer px-3.5 py-2.5 text-left transition-colors duration-150 hover:border-[var(--accent-border)]"
        >
          <div class="flex items-center justify-between gap-2 text-[11px] text-[var(--text-muted)]">
            <span>当前对话模型</span>
            <span class="truncate text-[10px] text-[var(--text-faint)] transition-colors group-hover:text-[var(--accent-text)]">
              {activeProvider ? `${activeProvider.name} · ${activeProvider.effective_thinking}` : '去配置'}
            </span>
          </div>
          <div class="mt-1 truncate font-mono text-sm font-semibold text-[var(--accent-text)]">
            {activeProvider ? activeProvider.model : '未配置'}
          </div>
        </button>

        <div class="ui-panel px-3.5 py-2.5">
          <div class="flex items-center justify-between gap-2 text-[11px] text-[var(--text-muted)]">
            <span>今日 Token</span>
            <span class="truncate text-[10px] text-[var(--text-faint)]">
              {todayUsage.requests} 次 · {todayUsage.user_turns} 轮
            </span>
          </div>
          <div class="mt-1 text-sm font-semibold text-[var(--text-primary)]">
            {formatCompactTokens(todayUsage.tokens)}
          </div>
        </div>

        <button
          type="button"
          onclick={() => selectTab('monitor')}
          class="ui-panel group cursor-pointer px-3.5 py-2.5 text-left transition-colors duration-150 hover:border-[var(--tone-sky-border)]"
        >
          <div class="flex items-center justify-between gap-1.5 text-[11px] text-[var(--text-muted)]">
            <span>监控 / 订阅</span>
            {#if failingSourcesCount > 0}
              <span class="ui-badge ui-badge-rose px-1.5 py-0.5 text-[10px]">
                {failingSourcesCount} 异常
              </span>
            {:else}
              <span class="truncate text-[10px] text-[var(--text-faint)]">
                {overview?.targets.length ?? 0} 目标 · {overview?.weather_subscriptions.length ?? 0} 天气
              </span>
            {/if}
          </div>
          <div class="mt-1 text-sm font-semibold text-[var(--tone-sky-text)]">
            {enabledSourcesCount} / {overview?.sources.length ?? 0} 源启用
          </div>
        </button>

        <button
          type="button"
          onclick={() => selectTab('chat')}
          title={dailyState.text || '（今日状态未生成）'}
          class="ui-panel group cursor-pointer px-3.5 py-2.5 text-left transition-colors duration-150 hover:border-[var(--accent-border)]"
        >
          <div class="flex items-center justify-between gap-2 text-[11px] text-[var(--text-muted)]">
            <span>今日小状态</span>
            <span class="inline-flex items-center gap-0.5 text-[10px] text-[var(--text-faint)] transition-colors group-hover:text-[var(--accent-text)]">
              <span>调整</span>
              <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path
                  fill-rule="evenodd"
                  d="M7.21 14.77a.75.75 0 01.02-1.06L11.168 10 7.23 6.29a.75.75 0 111.04-1.08l4.5 4.25a.75.75 0 010 1.08l-4.5 4.25a.75.75 0 01-1.06-.02z"
                  clip-rule="evenodd"
                />
              </svg>
            </span>
          </div>
          <div class="mt-1 truncate text-xs leading-snug text-[var(--text-secondary)]">
            {dailyState.text || '（今日状态未生成）'}
          </div>
        </button>
      </section>

      <!-- Lazy-mounted, retained Tab Panels -->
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
            <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
              <p>{refreshing ? '正在加载聊天设置…' : loadError || '未能加载聊天设置'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshChatSettings}
                  class="ui-btn-secondary mt-3 px-3.5 py-1.5 text-xs"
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
            <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
              <p>{refreshing ? '正在加载表情包配置…' : loadError || '未能加载表情包配置'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshChatSettings}
                  class="ui-btn-secondary mt-3 px-3.5 py-1.5 text-xs"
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
              onoverviewPatched={applyOverviewPatch}
              onsourcesReordered={applyMonitorSourcesOrder}
            />
          {:else}
            <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
              <p>{refreshing ? '正在加载监控概览…' : loadError || '未能加载监控概览'}</p>
              {#if !refreshing}
                <button
                  type="button"
                  onclick={refreshMonitor}
                  class="ui-btn-secondary mt-3 px-3.5 py-1.5 text-xs"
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
