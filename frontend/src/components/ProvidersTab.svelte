<script lang="ts">
  import CustomSelect from './ui/CustomSelect.svelte';
  import Modal from './ui/Modal.svelte';
  import Switch from './ui/Switch.svelte';
  import ProviderModal from './ProviderModal.svelte';
  import {
    activateProvider,
    clearProviderUsage,
    deleteProvider,
    fetchProviderQuota,
    patchProviderFailover,
    patchProviderThinking,
    testProvider,
  } from '../lib/api';
  import { confirmDialog } from '../lib/confirm.svelte';
  import {
    formatCompactTokens,
    MODEL_THINKING_OPTIONS,
    protocolLabel,
    THINKING_EFFORT_OPTIONS,
  } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { ProviderPreset, ProviderPublic, QuotaInfo } from '../lib/types';

  let {
    presets = [],
    providers = [],
    proxyConfigured = false,
    onproviderPatched,
    onusageChanged,
    onrefresh,
  }: {
    presets: ProviderPreset[];
    providers: ProviderPublic[];
    proxyConfigured: boolean;
    onproviderPatched?: (p: Partial<ProviderPublic> & { id: number }) => void;
    onusageChanged?: () => Promise<void> | void;
    onrefresh: () => Promise<void> | void;
  } = $props();

  let modalOpen = $state(false);
  let editingProvider = $state<ProviderPublic | null>(null);
  let selectedPreset = $state<ProviderPreset | null>(null);
  let busyMap = $state<Record<string, boolean>>({});
  let expandedUsage = $state<Record<number, boolean>>({});
  let expandedConfig = $state<Record<number, boolean>>({});
  let quotaModal = $state<{ providerId: number; fallbackName: string; quota: QuotaInfo } | null>(
    null
  );
  const quotaModalProvider = $derived(
    quotaModal ? (providers.find((p) => p.id === quotaModal!.providerId) ?? null) : null
  );

  function compactUrl(url: string): string {
    return url.replace(/^https?:\/\//i, '').replace(/\/+$/, '');
  }

  function effortShortLabel(effort: string): string {
    switch (effort) {
      case 'off':
        return '关';
      case 'minimal':
        return '极轻';
      case 'low':
        return '低';
      case 'medium':
        return '中';
      case 'high':
        return '高';
      case 'xhigh':
        return '极高';
      default:
        return effort;
    }
  }

  function formatQuotaMoney(val: number | null, currency: string): string {
    if (val == null || !Number.isFinite(val)) return '—';
    const cur = (currency || '').trim();
    const num = Math.abs(val) >= 100 ? val.toFixed(2) : val.toFixed(4).replace(/\.?0+$/, '');
    if (cur === 'USD' || cur === '$') return `$${num}`;
    if (cur === 'CNY' || cur === 'RMB' || cur === '¥') return `¥${num}`;
    return cur ? `${num} ${cur}` : num;
  }

  function openNewFromPreset(p: ProviderPreset | null) {
    editingProvider = null;
    selectedPreset = p;
    modalOpen = true;
  }

  function openEdit(p: ProviderPublic) {
    editingProvider = p;
    selectedPreset = null;
    modalOpen = true;
  }

  async function withBusy(key: string, fn: () => Promise<void>) {
    busyMap = { ...busyMap, [key]: true };
    try {
      await fn();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '操作失败');
    } finally {
      const next = { ...busyMap };
      delete next[key];
      busyMap = next;
    }
  }

  function handleActivate(p: ProviderPublic, model?: string) {
    withBusy(`act-${p.id}`, async () => {
      const res = await activateProvider(p.id, model);
      toast.success(model ? `已切换到 ${p.name} / ${model}` : `已启用供应商 ${p.name}`);
      if (onproviderPatched && res.provider) {
        onproviderPatched(res.provider);
      } else {
        await onrefresh();
      }
    });
  }

  function handleThinkingToggle(p: ProviderPublic, enabled: boolean) {
    withBusy(`think-${p.id}`, async () => {
      const res = await patchProviderThinking(p.id, { thinking_enabled: enabled });
      toast.success(enabled ? `${p.name} 已开启思考` : `${p.name} 已关闭思考`);
      if (onproviderPatched && res.provider) {
        onproviderPatched(res.provider);
      } else {
        await onrefresh();
      }
    });
  }

  function handleDefaultEffort(p: ProviderPublic, effort: string) {
    withBusy(`think-${p.id}`, async () => {
      const res = await patchProviderThinking(p.id, { thinking_effort: effort });
      toast.success(`默认思考强度已设为 ${effort}`);
      if (onproviderPatched && res.provider) {
        onproviderPatched(res.provider);
      } else {
        await onrefresh();
      }
    });
  }

  function handleModelEffort(p: ProviderPublic, model: string, effort: string) {
    withBusy(`think-${p.id}`, async () => {
      const res = await patchProviderThinking(p.id, { model, effort });
      toast.success(`${model} 思考强度已更新`);
      if (onproviderPatched && res.provider) {
        onproviderPatched(res.provider);
      } else {
        await onrefresh();
      }
    });
  }

  function handleFailoverToggle(p: ProviderPublic, enabled: boolean) {
    withBusy(`fb-${p.id}`, async () => {
      const res = await patchProviderFailover(p.id, { fallback_enabled: enabled });
      toast.success(enabled ? `${p.name} 已加入自动备援链` : `${p.name} 已移出自动备援链`);
      if (onproviderPatched && res.provider) {
        onproviderPatched(res.provider);
      } else {
        await onrefresh();
      }
    });
  }

  function handlePriorityChange(p: ProviderPublic, el: HTMLInputElement) {
    const fallbackVal = p.priority ?? 100;
    const raw = el.value.trim();
    if (!raw) {
      el.value = String(fallbackVal);
      return;
    }
    const num = Number(raw);
    if (!Number.isFinite(num)) {
      el.value = String(fallbackVal);
      return;
    }
    const prio = Math.max(1, Math.min(999, Math.round(num)));
    el.value = String(prio);
    if (prio === fallbackVal) return;
    withBusy(`fb-${p.id}`, async () => {
      try {
        const res = await patchProviderFailover(p.id, { priority: prio });
        toast.success(`${p.name} 备援优先级已设为 ${prio}`);
        if (onproviderPatched && res.provider) {
          onproviderPatched(res.provider);
        } else {
          await onrefresh();
        }
      } catch (err) {
        el.value = String(fallbackVal);
        throw err;
      }
    });
  }

  function handleQuickTest(p: ProviderPublic) {
    withBusy(`test-${p.id}`, async () => {
      const res = await testProvider({ provider_id: p.id });
      toast.success(`${p.name} (${res.model}) 连通正常 · ${res.latency_ms}ms`);
    });
  }

  function handleQuota(p: ProviderPublic) {
    withBusy(`quota-${p.id}`, async () => {
      const res = await fetchProviderQuota(p.id);
      if (onproviderPatched) {
        onproviderPatched({ id: p.id, last_quota: res.quota });
      } else {
        await onrefresh();
      }
      quotaModal = { providerId: p.id, fallbackName: p.name, quota: res.quota };
    });
  }

  async function handleClearUsage(p: ProviderPublic) {
    const ok = await confirmDialog.ask({
      title: `清零「${p.name}」用量统计`,
      message: '将清空此供应商在本机记录的今日、本月及累计 Token 计数，不影响服务端账单。',
      confirmLabel: '清零统计',
      destructive: true,
    });
    if (!ok) return;
    withBusy(`clr-${p.id}`, async () => {
      await clearProviderUsage(p.id);
      toast.success('已清零用量统计');
      await Promise.all([onrefresh(), onusageChanged?.()]);
    });
  }

  async function handleDelete(p: ProviderPublic) {
    const ok = await confirmDialog.ask({
      title: `删除供应商「${p.name}」`,
      message: '删除后其配置与本地用量统计将被移除，且无法恢复。',
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    withBusy(`del-${p.id}`, async () => {
      await deleteProvider(p.id);
      toast.success(`已删除供应商 ${p.name}`);
      await Promise.all([onrefresh(), onusageChanged?.()]);
    });
  }
</script>

<div class="space-y-4">
  <!-- Compact Quick-Add Strip -->
  <section class="ui-panel px-4 py-3">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex items-baseline gap-2">
        <h2 class="text-[13px] font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          快速添加供应商
        </h2>
        <span class="hidden text-xs text-[var(--text-muted)] sm:inline">
          支持 OpenAI / Responses / Anthropic / Gemini 与中转站
        </span>
      </div>
      <button
        type="button"
        onclick={() => openNewFromPreset(null)}
        class="ui-btn-accent-soft px-2.5 py-1 text-xs"
      >
        <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
        </svg>
        <span>自定义供应商</span>
      </button>
    </div>

    {#if presets.length > 0}
      <div class="mt-2.5 flex flex-wrap gap-1.5">
        {#each presets as preset (preset.id)}
          <button
            type="button"
            title={preset.hint}
            onclick={() => openNewFromPreset(preset)}
            class="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--bg-recessed)] px-2.5 py-1 text-xs text-[var(--text-primary)] transition-colors hover:bg-[var(--accent-soft)] hover:text-[var(--accent-text)]"
          >
            <span class="font-medium">{preset.name}</span>
            <span class="text-[11px] text-[var(--text-faint)]">{protocolLabel(preset.protocol)}</span>
          </button>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Saved Providers Grid -->
  <section class="space-y-2.5">
    <div class="flex items-baseline justify-between px-0.5">
      <h2 class="text-[13px] font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
        已保存的供应商 <span class="font-normal text-[var(--text-muted)]">({providers.length})</span>
      </h2>
      <span class="text-[11px] text-[var(--text-faint)]">Key 仅存于服务端，此处脱敏展示</span>
    </div>

    {#if providers.length === 0}
      <div class="ui-panel border-dashed p-10 text-center">
        <p class="text-sm font-medium text-[var(--text-secondary)]">尚未添加任何模型供应商</p>
        <p class="mt-1 text-xs text-[var(--text-muted)]">
          点击上方任意模板或「自定义供应商」即可完成配置
        </p>
      </div>
    {:else}
      <div class="grid grid-cols-1 gap-3.5 lg:grid-cols-2">
        {#each providers as p (p.id)}
          {@const usage = p.usage}
          {@const modelChips = p.models.length > 0 ? p.models : p.model ? [p.model] : []}
          {@const showUsage = Boolean(expandedUsage[p.id])}
          {@const showCfg = Boolean(expandedConfig[p.id])}
          <article
            class="ui-panel flex flex-col justify-between p-4 transition-colors duration-150"
            style={p.is_active ? 'border-color: var(--accent-border);' : ''}
          >
            <div class="space-y-3">
              <!-- Compact Header + Single-Line Meta -->
              <div class="space-y-1">
                <div class="flex items-center justify-between gap-2">
                  <div class="flex min-w-0 items-center gap-2">
                    <span
                      class="h-2 w-2 shrink-0 rounded-full"
                      style="background-color: {p.is_active ? 'var(--accent-text)' : 'var(--border-strong)'};"
                    ></span>
                    <h3 class="truncate text-[15px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]">
                      {p.name}
                    </h3>
                    <span class="shrink-0 text-[11px] text-[var(--text-muted)]">
                      {protocolLabel(p.protocol)}
                    </span>
                    {#if p.use_proxy}
                      <span class="ui-badge ui-badge-violet shrink-0 px-1.5 py-0.5 text-[11px]">代理</span>
                    {/if}
                  </div>

                  {#if p.is_active}
                    <span class="ui-badge ui-badge-emerald shrink-0 rounded-full px-2.5 py-0.5 text-[11px]">
                      使用中
                    </span>
                  {:else}
                    <button
                      type="button"
                      disabled={busyMap[`act-${p.id}`]}
                      onclick={() => handleActivate(p)}
                      class="ui-btn-secondary shrink-0 px-2.5 py-1 text-[11px]"
                    >
                      设为当前
                    </button>
                  {/if}
                </div>

                <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5 pl-4 font-mono text-[11px] text-[var(--text-muted)]">
                  <span class="max-w-[16rem] truncate sm:max-w-[20rem]" title={p.base_url}>
                    {compactUrl(p.base_url)}
                  </span>
                  <span class="text-[var(--text-faint)]">·</span>
                  <span>{p.has_api_key ? p.api_key_masked : '未设 Key'}</span>
                </div>
              </div>

              <!-- Clean Single-Layer Model Chips (Click to Switch) -->
              {#if modelChips.length > 0}
                <div class="flex flex-wrap gap-1.5 pl-4">
                  {#each modelChips as m (m)}
                    {@const isCurrentModel = p.is_active && p.model === m}
                    {@const isDefaultOnly = !p.is_active && p.model === m}
                    {@const customEffort = p.thinking_enabled ? p.model_thinking[m] : undefined}
                    <button
                      type="button"
                      disabled={busyMap[`act-${p.id}`]}
                      onclick={() => handleActivate(p, m)}
                      title={isCurrentModel ? '当前正在使用的模型' : `点击切换到 ${m}`}
                      class="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-0.5 font-mono text-[11px] transition-colors disabled:opacity-50 {isCurrentModel
                        ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent-text)]'
                        : isDefaultOnly
                          ? 'bg-[var(--bg-recessed)] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]'
                          : 'bg-[var(--bg-recessed)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'}"
                    >
                      <span>{m}</span>
                      {#if customEffort}
                        <span class="font-sans text-[11px] opacity-70">
                          ·{effortShortLabel(customEffort)}
                        </span>
                      {/if}
                    </button>
                  {/each}
                </div>
              {/if}

              <!-- Single-Line Token Strip + Supported Balance Pill + Expandable Breakdown -->
              <div class="space-y-2 border-t border-[var(--border-subtle)] pt-2.5">
                <div class="flex flex-wrap items-center justify-between gap-2 text-xs">
                  <div class="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px]">
                    <span title={`今日调用 ${usage?.today.calls ?? 0} 次`}>
                      <span class="text-[var(--text-muted)]">今日</span>
                      <span class="ml-1 font-semibold text-[var(--text-primary)]">
                        {formatCompactTokens(usage?.today.total_tokens)}
                      </span>
                    </span>
                    <span title={`本月调用 ${usage?.month.calls ?? 0} 次`}>
                      <span class="text-[var(--text-muted)]">本月</span>
                      <span class="ml-1 font-semibold text-[var(--text-primary)]">
                        {formatCompactTokens(usage?.month.total_tokens)}
                      </span>
                    </span>
                    <span title={`累计调用 ${usage?.total.calls ?? 0} 次`}>
                      <span class="text-[var(--text-muted)]">累计</span>
                      <span class="ml-1 font-semibold text-[var(--text-primary)]">
                        {formatCompactTokens(usage?.total.total_tokens)}
                      </span>
                    </span>
                  </div>

                  <div class="flex items-center gap-2">
                    {#if p.last_quota?.supported && p.last_quota?.ok}
                      <button
                        type="button"
                        onclick={() => {
                          if (p.last_quota) {
                            quotaModal = {
                              providerId: p.id,
                              fallbackName: p.name,
                              quota: p.last_quota,
                            };
                          }
                        }}
                        title={`查询于 ${p.last_quota.checked_at}，点击查看详情`}
                        class="ui-badge ui-badge-emerald cursor-pointer rounded-full px-2 py-0.5 text-[11px]"
                      >
                        {p.last_quota.summary}
                      </button>
                    {/if}

                    <button
                      type="button"
                      aria-expanded={showUsage}
                      onclick={() => (expandedUsage = { ...expandedUsage, [p.id]: !showUsage })}
                      class="inline-flex cursor-pointer items-center gap-0.5 text-[11px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-primary)]"
                    >
                      <span>明细</span>
                      <svg
                        class="h-3.5 w-3.5 transition-transform duration-150 {showUsage ? 'rotate-180' : ''}"
                        viewBox="0 0 20 20"
                        fill="currentColor"
                        aria-hidden="true"
                      >
                        <path
                          fill-rule="evenodd"
                          d="M5.23 7.21a.75.75 0 011.06.02L10 11.168l3.71-3.938a.75.75 0 111.08 1.04l-4.25 4.5a.75.75 0 01-1.08 0l-4.25-4.5a.75.75 0 01.02-1.06z"
                          clip-rule="evenodd"
                        />
                      </svg>
                    </button>
                  </div>
                </div>

                {#if showUsage}
                  <div class="ui-list text-[11px]">
                    <div class="ui-list-row">
                      <span class="text-[var(--text-muted)]">
                        今日 {usage?.today.calls ?? 0} 次 · 本月 {usage?.month.calls ?? 0} 次 · 累计 {usage?.total.calls ?? 0} 次
                      </span>
                      <button
                        type="button"
                        disabled={busyMap[`clr-${p.id}`]}
                        onclick={() => handleClearUsage(p)}
                        class="cursor-pointer font-medium text-[var(--tone-rose-text)] hover:underline disabled:opacity-40"
                      >
                        清零统计
                      </button>
                    </div>
                    {#if usage && usage.total.total_tokens > 0}
                      <div class="ui-list-row">
                        <span class="text-[var(--text-muted)]">Token 构成</span>
                        <span class="text-[var(--text-secondary)]">
                          输入 {formatCompactTokens(usage.total.prompt_tokens)} · 输出 {formatCompactTokens(usage.total.completion_tokens)}
                          {#if usage.total.reasoning_tokens > 0}
                            · 思考 {formatCompactTokens(usage.total.reasoning_tokens)}
                          {/if}
                        </span>
                      </div>
                    {/if}
                    {#if usage && usage.by_model.length > 0}
                      {#each usage.by_model as bm (bm.model)}
                        <div class="ui-list-row">
                          <span class="truncate font-mono text-[var(--text-secondary)]">{bm.model}</span>
                          <span class="shrink-0 text-[var(--text-muted)]">
                            {formatCompactTokens(bm.total_tokens)} ({bm.calls} 次)
                          </span>
                        </div>
                      {/each}
                    {/if}
                  </div>
                {/if}
              </div>

              <!-- Progressive Disclosure: Thinking & Failover -->
              <div class="space-y-2 border-t border-[var(--border-subtle)] pt-2">
                <button
                  type="button"
                  aria-expanded={showCfg}
                  onclick={() => (expandedConfig = { ...expandedConfig, [p.id]: !showCfg })}
                  class="flex w-full cursor-pointer items-center justify-between text-[11px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-primary)]"
                >
                  <span>
                    思考：<span class="font-medium text-[var(--text-secondary)]">
                      {p.effective_thinking === 'off' ? '已关闭' : effortShortLabel(p.effective_thinking)}
                    </span>
                    <span class="mx-1.5 text-[var(--text-faint)]">·</span>
                    备援：<span class="font-medium text-[var(--text-secondary)]">
                      {p.fallback_enabled !== false ? `已开启 (#${p.priority ?? 100})` : '已关闭'}
                    </span>
                  </span>
                  <span class="inline-flex items-center gap-0.5">
                    <span>{showCfg ? '收起' : '调整'}</span>
                    <svg
                      class="h-3.5 w-3.5 transition-transform duration-150 {showCfg ? 'rotate-180' : ''}"
                      viewBox="0 0 20 20"
                      fill="currentColor"
                      aria-hidden="true"
                    >
                      <path
                        fill-rule="evenodd"
                        d="M5.23 7.21a.75.75 0 011.06.02L10 11.168l3.71-3.938a.75.75 0 111.08 1.04l-4.25 4.5a.75.75 0 01-1.08 0l-4.25-4.5a.75.75 0 01.02-1.06z"
                        clip-rule="evenodd"
                      />
                    </svg>
                  </span>
                </button>

                {#if showCfg}
                  <div class="ui-list text-xs">
                    <div class="ui-list-row">
                      <div class="flex items-center gap-2">
                        <span class="font-medium text-[var(--text-primary)]">开启思考</span>
                        {#if p.thinking_enabled}
                          <div class="w-32">
                            <CustomSelect
                              size="sm"
                              ariaLabel={`${p.name} 默认思考强度`}
                              options={THINKING_EFFORT_OPTIONS}
                              value={p.thinking_effort}
                              disabled={busyMap[`think-${p.id}`]}
                              onchange={(v) => handleDefaultEffort(p, v)}
                            />
                          </div>
                        {/if}
                      </div>
                      <Switch
                        checked={p.thinking_enabled}
                        disabled={busyMap[`think-${p.id}`]}
                        label="切换思考开关"
                        onchange={(v) => handleThinkingToggle(p, v)}
                      />
                    </div>

                    {#if p.thinking_enabled && p.models.length > 0}
                      {#each p.models as m (m)}
                        <div class="ui-list-row">
                          <span class="truncate font-mono text-[11px] text-[var(--text-secondary)]">{m}</span>
                          <div class="w-24 shrink-0">
                            <CustomSelect
                              size="sm"
                              ariaLabel={`${m} 思考强度`}
                              options={MODEL_THINKING_OPTIONS}
                              value={p.model_thinking[m] || 'inherit'}
                              disabled={busyMap[`think-${p.id}`]}
                              onchange={(v) => handleModelEffort(p, m, v)}
                            />
                          </div>
                        </div>
                      {/each}
                    {/if}

                    <div class="ui-list-row">
                      <div class="flex items-center gap-2">
                        <span
                          class="font-medium text-[var(--text-primary)]"
                          title="主供应商 429/5xx/超时时自动切换到备援供应商（优先级数字越小越先尝试）"
                        >
                          自动备援
                        </span>
                        {#if p.fallback_enabled !== false}
                          <div class="flex items-center gap-1 text-[11px] text-[var(--text-muted)]">
                            <span>优先级</span>
                            <input
                              type="number"
                              min="1"
                              max="999"
                              value={p.priority ?? 100}
                              aria-label="备援优先级"
                              disabled={busyMap[`fb-${p.id}`]}
                              onchange={(e) => handlePriorityChange(p, e.currentTarget as HTMLInputElement)}
                              class="ui-input w-14 px-1.5 py-0.5 text-center font-mono text-[11px]"
                            />
                          </div>
                        {/if}
                      </div>
                      <Switch
                        checked={p.fallback_enabled !== false}
                        disabled={busyMap[`fb-${p.id}`]}
                        label="允许作为备援供应商"
                        onchange={(v) => handleFailoverToggle(p, v)}
                      />
                    </div>
                  </div>
                {/if}
              </div>
            </div>

            <!-- Quiet Action Footer -->
            <div class="mt-3 flex flex-wrap items-center gap-1.5 border-t border-[var(--border-subtle)] pt-2.5">
              <button
                type="button"
                disabled={busyMap[`test-${p.id}`]}
                onclick={() => handleQuickTest(p)}
                class="ui-btn-secondary px-2.5 py-1 text-xs"
              >
                {busyMap[`test-${p.id}`] ? '测试中…' : '测试连接'}
              </button>
              <button
                type="button"
                disabled={busyMap[`quota-${p.id}`]}
                onclick={() => handleQuota(p)}
                class="ui-btn-secondary px-2.5 py-1 text-xs"
              >
                {busyMap[`quota-${p.id}`] ? '查询中…' : '查额度'}
              </button>
              <button
                type="button"
                onclick={() => openEdit(p)}
                class="ui-btn-secondary px-2.5 py-1 text-xs"
              >
                编辑
              </button>
              <button
                type="button"
                disabled={busyMap[`del-${p.id}`]}
                onclick={() => handleDelete(p)}
                class="ui-btn-danger ml-auto px-2.5 py-1 text-xs"
              >
                删除
              </button>
            </div>
          </article>
        {/each}
      </div>
    {/if}
  </section>
</div>

<!-- Quota Result Modal (On-Demand Alert for Unsupported / Permission Denied / Balance Details) -->
<Modal
  open={quotaModal !== null}
  title={quotaModal
    ? `${quotaModalProvider?.name ?? quotaModal.fallbackName} · 额度查询`
    : '额度查询'}
  maxWidth="max-w-sm"
  dismissOnBackdrop={true}
  onclose={() => (quotaModal = null)}
>
  {#if quotaModal}
    {@const q = quotaModal.quota}
    <div class="space-y-3.5">
      <div class="flex items-start gap-3">
        {#if q.supported && q.ok}
          <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-[var(--accent-soft)] text-[var(--accent-text)]">
            <svg class="h-5 w-5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M16.704 4.153a.75.75 0 01.143 1.052l-8 10.5a.75.75 0 01-1.127.075l-4.5-4.5a.75.75 0 011.06-1.06l3.894 3.893 7.48-9.817a.75.75 0 011.05-.143z"
                clip-rule="evenodd"
              />
            </svg>
          </div>
        {:else if !q.supported}
          <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-[var(--tone-amber-bg)] text-[var(--tone-amber-text)]">
            <svg class="h-5 w-5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-7-4a1 1 0 11-2 0 1 1 0 012 0zM9 9a.75.75 0 000 1.5h.253a.25.25 0 01.244.304l-.459 2.066A1.75 1.75 0 0010.747 15H11a.75.75 0 000-1.5h-.253a.25.25 0 01-.244-.304l.459-2.066A1.75 1.75 0 009.253 9H9z"
                clip-rule="evenodd"
              />
            </svg>
          </div>
        {:else}
          <div class="flex h-9 w-9 shrink-0 items-center justify-center rounded-full bg-[var(--tone-rose-bg)] text-[var(--tone-rose-text)]">
            <svg class="h-5 w-5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-8-5a.75.75 0 01.75.75v4.5a.75.75 0 01-1.5 0v-4.5A.75.75 0 0110 5zm0 10a1 1 0 100-2 1 1 0 000 2z"
                clip-rule="evenodd"
              />
            </svg>
          </div>
        {/if}

        <div class="min-w-0">
          <div class="text-sm font-semibold leading-snug text-[var(--text-primary)]">
            {q.summary}
          </div>
          {#if q.checked_at}
            <div class="mt-0.5 text-[11px] text-[var(--text-faint)]">
              查询时间：{q.checked_at}
            </div>
          {/if}
        </div>
      </div>

      {#if q.supported && (q.unlimited || q.remaining != null || q.used != null || q.total != null)}
        <div class="ui-list text-xs">
          {#if q.unlimited || q.remaining != null}
            <div class="ui-list-row">
              <span class="text-[var(--text-muted)]">剩余额度</span>
              <span class="font-semibold text-[var(--accent-text)]">
                {q.unlimited ? '不限额' : formatQuotaMoney(q.remaining, q.currency)}
              </span>
            </div>
          {/if}
          {#if q.used != null}
            <div class="ui-list-row">
              <span class="text-[var(--text-muted)]">已使用</span>
              <span class="font-medium text-[var(--text-primary)]">
                {formatQuotaMoney(q.used, q.currency)}
              </span>
            </div>
          {/if}
          {#if q.total != null}
            <div class="ui-list-row">
              <span class="text-[var(--text-muted)]">总额度</span>
              <span class="font-medium text-[var(--text-primary)]">
                {formatQuotaMoney(q.total, q.currency)}
              </span>
            </div>
          {/if}
        </div>
      {/if}

      {#if q.detail}
        <p class="rounded-xl bg-[var(--bg-recessed)] px-3 py-2.5 text-xs leading-relaxed text-[var(--text-secondary)]">
          {q.detail}
        </p>
      {/if}
    </div>
  {/if}

  {#snippet footer()}
    {#if quotaModalProvider}
      {@const prov = quotaModalProvider}
      <button
        type="button"
        disabled={busyMap[`quota-${prov.id}`]}
        onclick={() => handleQuota(prov)}
        class="ui-btn-secondary mr-auto px-3 py-1.5 text-xs"
      >
        {busyMap[`quota-${prov.id}`] ? '查询中…' : '重新查询'}
      </button>
    {/if}
    <button
      type="button"
      onclick={() => (quotaModal = null)}
      class="ui-btn-primary px-4 py-1.5 text-xs"
    >
      知道了
    </button>
  {/snippet}
</Modal>

<ProviderModal
  open={modalOpen}
  editing={editingProvider}
  preset={selectedPreset}
  {proxyConfigured}
  onclose={() => (modalOpen = false)}
  onsaved={onrefresh}
/>
