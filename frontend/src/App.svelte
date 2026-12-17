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
  let refreshing = $state(false);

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

  const activeProvider = $derived(providers.find((p) => p.is_active) ?? null);
  const enabledSourcesCount = $derived(
    overview ? overview.sources.filter((s) => s.enabled).length : 0
  );

  async function refreshAll() {
    if (!authenticated) return;
    refreshing = true;
    try {
      const [pRes, prRes, csRes, ovRes] = await Promise.all([
        fetchPresets(),
        fetchProviders(),
        fetchChatSettings(),
        fetchMonitorOverview(),
      ]);
      presets = pRes.presets;
      providers = prRes.providers;
      proxyConfigured = prRes.proxy_configured;
      chatSettings = csRes.settings;
      dailyState = csRes.daily_state;
      todayUsage = csRes.today_usage;
      overview = ovRes;
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '加载控制台数据失败');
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

  async function handleLogout() {
    try {
      await logout();
    } finally {
      authenticated = false;
      toast.info('已退出登录');
    }
  }

  $effect(() => {
    setUnauthorizedHandler(() => {
      authenticated = false;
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
  <div class="min-h-screen pb-10">
    <!-- Topbar -->
    <header class="sticky top-0 z-30 border-b border-slate-800/90 bg-[#091121]/90 backdrop-blur-md">
      <div class="mx-auto max-w-7xl px-4 py-3">
        <div class="flex flex-wrap items-center justify-between gap-3">
          <div class="flex items-center gap-3">
            <div class="flex h-9 w-9 items-center justify-center rounded-xl bg-emerald-500/15 text-emerald-400 ring-1 ring-emerald-500/35">
              <svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
                <rect x="4" y="6" width="16" height="12" rx="3" />
                <circle cx="9.5" cy="11.5" r="1.2" fill="currentColor" />
                <circle cx="14.5" cy="11.5" r="1.2" fill="currentColor" />
                <path d="M9 15h6M12 6V3" stroke-linecap="round" />
              </svg>
            </div>
            <div>
              <h1 class="text-sm font-semibold tracking-tight text-slate-100">
                坤坤 · QQ 机器人控制台
              </h1>
              <p class="text-[11px] text-slate-400">
                Codex / Antigravity 重置监控 &amp; AI 长期记忆聊天 · Rust + Svelte 5
              </p>
            </div>
          </div>

          <div class="flex items-center gap-2">
            {#if overview}
              <span class="rounded-full border border-emerald-500/35 bg-emerald-500/10 px-2.5 py-1 text-xs font-medium text-emerald-300">
                ● {overview.qq_mode === 'websocket' ? 'WebSocket' : overview.qq_mode}
                {overview.qq_dry_run ? ' (Dry-Run)' : ' 在线'}
              </span>
            {/if}
            <button
              type="button"
              disabled={refreshing}
              onclick={refreshAll}
              class="rounded-lg border border-slate-700/80 bg-slate-800/70 px-3 py-1.5 text-xs text-slate-200 transition hover:bg-slate-700 disabled:opacity-50"
            >
              {refreshing ? '刷新中…' : '刷新'}
            </button>
            <button
              type="button"
              onclick={handleLogout}
              class="rounded-lg border border-slate-800 px-3 py-1.5 text-xs text-slate-400 transition hover:bg-slate-800/70 hover:text-slate-100"
            >
              退出
            </button>
          </div>
        </div>

        <!-- Tab Navigation -->
        <nav aria-label="控制台面板切换" class="mt-3">
          <div class="flex flex-wrap gap-1.5" role="tablist">
            {#each tabs as tab (tab.id)}
              <button
                type="button"
                role="tab"
                aria-selected={activeTab === tab.id}
                onclick={() => (activeTab = tab.id)}
                class="rounded-xl px-3.5 py-1.5 text-xs font-medium transition {activeTab === tab.id
                  ? 'bg-emerald-500/15 text-emerald-300 ring-1 ring-emerald-500/40'
                  : 'text-slate-400 hover:bg-slate-800/70 hover:text-slate-200'}"
              >
                {tab.label}
              </button>
            {/each}
          </div>
        </nav>
      </div>
    </header>

    <main class="mx-auto max-w-7xl space-y-5 px-4 pt-5">
      <!-- 4-Card KPI Strip -->
      <section class="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <div class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/85 p-3.5">
          <div class="text-[11px] text-slate-400">当前对话模型</div>
          <div class="mt-1 truncate font-mono text-sm font-semibold text-emerald-300">
            {activeProvider ? activeProvider.model : '未配置'}
          </div>
          <div class="mt-0.5 truncate text-[11px] text-slate-500">
            {activeProvider
              ? `${activeProvider.name} · 思考 ${activeProvider.effective_thinking}`
              : '请在下方添加供应商'}
          </div>
        </div>
        <div class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/85 p-3.5">
          <div class="text-[11px] text-slate-400">今日 Token 消耗</div>
          <div class="mt-1 text-sm font-semibold text-slate-100">
            {formatCompactTokens(todayUsage.tokens)}
          </div>
          <div class="mt-0.5 text-[11px] text-slate-500">
            {todayUsage.requests} 次调用 · {todayUsage.user_turns} 轮对话
          </div>
        </div>
        <div class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/85 p-3.5">
          <div class="text-[11px] text-slate-400">重置监控源 / 订阅</div>
          <div class="mt-1 text-sm font-semibold text-sky-300">
            {enabledSourcesCount} / {overview?.sources.length ?? 0} 源启用
          </div>
          <div class="mt-0.5 text-[11px] text-slate-500">
            {overview?.targets.length ?? 0} 个推送目标 · {overview?.weather_subscriptions.length ?? 0} 个天气提醒
          </div>
        </div>
        <div class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/85 p-3.5">
          <div class="text-[11px] text-slate-400">今日小状态</div>
          <div class="mt-1 line-clamp-2 text-xs leading-relaxed text-slate-200">
            {dailyState.text || '（今日状态未生成）'}
          </div>
        </div>
      </section>

      <!-- Active Tab Panel -->
      {#if activeTab === 'providers'}
        <ProvidersTab {presets} {providers} {proxyConfigured} onrefresh={refreshAll} />
      {:else if activeTab === 'chat' && chatSettings}
        <ChatSettingsTab
          settings={chatSettings}
          {dailyState}
          {todayUsage}
          {providers}
          onupdated={refreshAll}
        />
      {:else if activeTab === 'history'}
        <HistoryTab />
      {:else if activeTab === 'memes' && chatSettings}
        <MemesTab settings={chatSettings} onsettingsChanged={refreshAll} />
      {:else if activeTab === 'monitor' && overview}
        <MonitorTab {overview} onrefresh={refreshAll} />
      {/if}
    </main>
  </div>
{/if}

<ToastStack />
