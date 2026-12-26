<script lang="ts">
  import CustomSelect from './ui/CustomSelect.svelte';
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
  import {
    formatCompactTokens,
    MODEL_THINKING_OPTIONS,
    protocolLabel,
    THINKING_EFFORT_OPTIONS,
  } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { ProviderPreset, ProviderPublic } from '../lib/types';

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
      toast.info(`${p.name}：${res.quota.summary}`);
      if (onproviderPatched) {
        onproviderPatched({ id: p.id, last_quota: res.quota });
      } else {
        await onrefresh();
      }
    });
  }

  function handleClearUsage(p: ProviderPublic) {
    if (!confirm(`确定清零「${p.name}」的本机 Token 统计吗？`)) return;
    withBusy(`clr-${p.id}`, async () => {
      await clearProviderUsage(p.id);
      toast.success('已清零用量统计');
      await Promise.all([onrefresh(), onusageChanged?.()]);
    });
  }

  function handleDelete(p: ProviderPublic) {
    if (!confirm(`确定删除供应商「${p.name}」吗？该操作不可恢复。`)) return;
    withBusy(`del-${p.id}`, async () => {
      await deleteProvider(p.id);
      toast.success(`已删除供应商 ${p.name}`);
      await Promise.all([onrefresh(), onusageChanged?.()]);
    });
  }
</script>

<div class="space-y-5">
  <!-- Quick Preset Strip -->
  <section class="ui-panel p-4">
    <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
      <div>
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          快速添加常用供应商
        </h2>
        <p class="mt-0.5 text-xs text-[var(--text-muted)]">
          支持 OpenAI / Responses / Anthropic / Gemini 四大协议与任意中转站
        </p>
      </div>
      <button
        type="button"
        onclick={() => openNewFromPreset(null)}
        class="ui-btn-accent-soft px-3 py-1.5 text-xs"
      >
        <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
        </svg>
        <span>自定义供应商</span>
      </button>
    </div>
    <div class="flex flex-wrap gap-2">
      {#each presets as preset (preset.id)}
        <button
          type="button"
          title={preset.hint}
          onclick={() => openNewFromPreset(preset)}
          class="group inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface-2)] px-3 py-1.5 text-xs text-[var(--text-secondary)] transition-colors duration-150 hover:border-[var(--accent-border)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent-text)]"
        >
          <span class="font-medium">{preset.name}</span>
          <span class="ui-badge ui-badge-neutral px-1.5 py-0.5 text-[10px]">
            {protocolLabel(preset.protocol)}
          </span>
        </button>
      {/each}
    </div>
  </section>

  <!-- Saved Providers Grid -->
  <section>
    <div class="mb-3 flex items-center justify-between">
      <div>
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          已保存的供应商 ({providers.length})
        </h2>
        <p class="mt-0.5 text-xs text-[var(--text-muted)]">
          API Key 仅保存在服务器 SQLite 数据库中，页面仅展示脱敏片段
        </p>
      </div>
    </div>

    {#if providers.length === 0}
      <div class="ui-panel border-dashed p-10 text-center">
        <p class="text-sm font-medium text-[var(--text-secondary)]">尚未添加任何模型供应商</p>
        <p class="mt-1 text-xs text-[var(--text-muted)]">
          点击上方任意预设模板或「自定义供应商」即可开始配置
        </p>
      </div>
    {:else}
      <div class="grid grid-cols-1 gap-4 xl:grid-cols-2">
        {#each providers as p (p.id)}
          {@const usage = p.usage}
          <article
            class="ui-panel flex flex-col justify-between p-4 transition-colors duration-150"
            style={p.is_active ? 'border-color: var(--accent-border);' : ''}
          >
            <div class="space-y-4">
              <!-- Card Header -->
              <div class="flex items-start justify-between gap-2">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-base font-semibold tracking-[-0.015em] text-[var(--text-primary)]">
                    {p.name}
                  </h3>
                  <span class="ui-badge ui-badge-sky px-2 py-0.5 text-[11px]">
                    {protocolLabel(p.protocol)}
                  </span>
                  {#if p.use_proxy}
                    <span class="ui-badge ui-badge-violet px-2 py-0.5 text-[11px]">代理</span>
                  {/if}
                </div>
                {#if p.is_active}
                  <span class="ui-badge ui-badge-emerald shrink-0 rounded-full px-2.5 py-0.5 text-xs">
                    <span class="h-1.5 w-1.5 rounded-full bg-[var(--accent-text)]"></span>
                    <span>使用中</span>
                  </span>
                {:else}
                  <button
                    type="button"
                    disabled={busyMap[`act-${p.id}`]}
                    onclick={() => handleActivate(p)}
                    class="ui-btn-secondary shrink-0 px-2.5 py-1 text-xs"
                  >
                    设为当前
                  </button>
                {/if}
              </div>

              <!-- Meta info -->
              <dl class="grid grid-cols-[4.5rem_1fr] gap-x-2.5 gap-y-1.5 text-xs">
                <dt class="text-[var(--text-muted)]">接口</dt>
                <dd class="truncate font-mono text-[var(--text-secondary)]">{p.base_url}</dd>
                <dt class="text-[var(--text-muted)]">默认模型</dt>
                <dd class="truncate font-mono font-medium text-[var(--accent-text)]">{p.model}</dd>
                <dt class="text-[var(--text-muted)]">API Key</dt>
                <dd class="font-mono text-[var(--text-muted)]">
                  {p.has_api_key ? p.api_key_masked : '（未设置）'}
                </dd>
              </dl>

              <!-- Thinking & Quick Model Switcher -->
              <div class="space-y-2.5 border-t border-[var(--border-subtle)] pt-3.5">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex items-center gap-2">
                    <Switch
                      checked={p.thinking_enabled}
                      disabled={busyMap[`think-${p.id}`]}
                      label="切换思考开关"
                      onchange={(v) => handleThinkingToggle(p, v)}
                    />
                    <span class="text-xs font-medium text-[var(--text-secondary)]">开启思考</span>
                    <div class="w-32">
                      <CustomSelect
                        size="sm"
                        options={THINKING_EFFORT_OPTIONS}
                        value={p.thinking_effort}
                        disabled={!p.thinking_enabled || busyMap[`think-${p.id}`]}
                        onchange={(v) => handleDefaultEffort(p, v)}
                      />
                    </div>
                  </div>
                  <div class="flex items-center gap-2">
                    <div class="flex items-center gap-1.5" title="主供应商 429/5xx/超时时自动切换到备援供应商（优先级数字越小越先尝试）">
                      <Switch
                        checked={p.fallback_enabled !== false}
                        disabled={busyMap[`fb-${p.id}`]}
                        label="允许作为备援供应商"
                        onchange={(v) => handleFailoverToggle(p, v)}
                      />
                      <span class="text-[11px] text-[var(--text-muted)]">备援</span>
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
                    <span class="ui-badge ui-badge-neutral px-2 py-0.5 text-[11px]">
                      思考：{p.effective_thinking === 'off' ? '已关闭' : p.effective_thinking}
                    </span>
                  </div>
                </div>

                {#if p.models.length > 0}
                  <div class="flex flex-wrap gap-1.5">
                    {#each p.models as m (m)}
                      {@const isCurrentModel = p.is_active && p.model === m}
                      <div
                        class="flex items-center gap-1 rounded-lg border px-1.5 py-0.5 transition-colors {isCurrentModel
                          ? 'border-[var(--accent-border)] bg-[var(--accent-soft)] text-[var(--accent-text)]'
                          : 'border-[var(--border-subtle)] bg-[var(--bg-recessed)] text-[var(--text-secondary)]'}"
                      >
                        <button
                          type="button"
                          disabled={busyMap[`act-${p.id}`]}
                          onclick={() => handleActivate(p, m)}
                          class="cursor-pointer px-1 font-mono text-[11px] font-medium transition-colors hover:text-[var(--accent-text)] disabled:opacity-50"
                          title="点击切换为当前模型"
                        >
                          {m}
                        </button>
                        <div class="w-[4.75rem]">
                          <CustomSelect
                            size="sm"
                            options={MODEL_THINKING_OPTIONS}
                            value={p.model_thinking[m] || 'inherit'}
                            disabled={!p.thinking_enabled || busyMap[`think-${p.id}`]}
                            onchange={(v) => handleModelEffort(p, m, v)}
                          />
                        </div>
                      </div>
                    {/each}
                  </div>
                {/if}
              </div>

              <!-- Usage & Quota Section (flat recessed strip, no nested-card clutter) -->
              <div class="space-y-2.5 border-t border-[var(--border-subtle)] pt-3.5">
                <div class="flex items-center justify-between">
                  <span class="text-xs font-medium text-[var(--text-secondary)]">已用额度 / 本机 Token</span>
                  <button
                    type="button"
                    onclick={() => handleClearUsage(p)}
                    class="cursor-pointer text-[11px] text-[var(--text-muted)] transition-colors hover:text-[var(--tone-rose-text)]"
                  >
                    清零统计
                  </button>
                </div>

                <div class="ui-well grid grid-cols-3 divide-x divide-[var(--border-subtle)]">
                  <div class="px-3 py-2">
                    <div class="text-[11px] text-[var(--text-muted)]">今日</div>
                    <div class="mt-0.5 text-sm font-semibold text-[var(--text-primary)]">
                      {formatCompactTokens(usage?.today.total_tokens)}
                    </div>
                    <div class="text-[10px] text-[var(--text-faint)]">{usage?.today.calls ?? 0} 次</div>
                  </div>
                  <div class="px-3 py-2">
                    <div class="text-[11px] text-[var(--text-muted)]">本月</div>
                    <div class="mt-0.5 text-sm font-semibold text-[var(--text-primary)]">
                      {formatCompactTokens(usage?.month.total_tokens)}
                    </div>
                    <div class="text-[10px] text-[var(--text-faint)]">{usage?.month.calls ?? 0} 次</div>
                  </div>
                  <div class="px-3 py-2">
                    <div class="text-[11px] text-[var(--text-muted)]">累计</div>
                    <div class="mt-0.5 text-sm font-semibold text-[var(--text-primary)]">
                      {formatCompactTokens(usage?.total.total_tokens)}
                    </div>
                    <div class="text-[10px] text-[var(--text-faint)]">{usage?.total.calls ?? 0} 次</div>
                  </div>
                </div>

                {#if usage && usage.total.total_tokens > 0}
                  <div class="text-[11px] text-[var(--text-muted)]">
                    输入 {formatCompactTokens(usage.total.prompt_tokens)} · 输出 {formatCompactTokens(usage.total.completion_tokens)}
                    {#if usage.total.reasoning_tokens > 0}
                      · 思考 {formatCompactTokens(usage.total.reasoning_tokens)}
                    {/if}
                  </div>
                {/if}

                {#if p.last_quota}
                  <div class="ui-well px-3 py-2 text-xs">
                    <div class="flex items-center justify-between gap-2">
                      <span
                        class="font-medium {p.last_quota.supported
                          ? 'text-[var(--accent-text)]'
                          : 'text-[var(--text-primary)]'}"
                      >
                        {p.last_quota.summary}
                      </span>
                      <span class="shrink-0 text-[10px] text-[var(--text-faint)]">
                        {p.last_quota.checked_at}
                      </span>
                    </div>
                    {#if p.last_quota.detail}
                      <p class="mt-1 text-[11px] leading-relaxed text-[var(--text-muted)]">
                        {p.last_quota.detail}
                      </p>
                    {/if}
                  </div>
                {/if}

                {#if usage && usage.by_model.length > 0}
                  <button
                    type="button"
                    onclick={() => (expandedUsage = { ...expandedUsage, [p.id]: !expandedUsage[p.id] })}
                    class="inline-flex cursor-pointer items-center gap-1 text-[11px] text-[var(--text-muted)] transition-colors hover:text-[var(--text-primary)]"
                  >
                    <svg
                      class="h-3.5 w-3.5 transition-transform duration-150 {expandedUsage[p.id]
                        ? 'rotate-90'
                        : ''}"
                      viewBox="0 0 20 20"
                      fill="currentColor"
                      aria-hidden="true"
                    >
                      <path
                        fill-rule="evenodd"
                        d="M7.21 14.77a.75.75 0 01.02-1.06L11.168 10 7.23 6.29a.75.75 0 111.04-1.08l4.5 4.25a.75.75 0 010 1.08l-4.5 4.25a.75.75 0 01-1.06-.02z"
                        clip-rule="evenodd"
                      />
                    </svg>
                    <span>按模型用量明细 ({usage.by_model.length})</span>
                  </button>
                  {#if expandedUsage[p.id]}
                    <div class="space-y-1 border-t border-[var(--border-subtle)] pt-1.5">
                      {#each usage.by_model as bm (bm.model)}
                        <div class="flex items-center justify-between text-[11px] text-[var(--text-secondary)]">
                          <span class="truncate font-mono">{bm.model}</span>
                          <span class="shrink-0 text-[var(--text-muted)]">
                            {formatCompactTokens(bm.total_tokens)} ({bm.calls} 次)
                          </span>
                        </div>
                      {/each}
                    </div>
                  {/if}
                {/if}
              </div>
            </div>

            <!-- Action Footer -->
            <div class="mt-4 flex flex-wrap items-center gap-2 border-t border-[var(--border-subtle)] pt-3">
              <button
                type="button"
                disabled={busyMap[`test-${p.id}`]}
                onclick={() => handleQuickTest(p)}
                class="ui-btn-secondary px-3 py-1.5 text-xs"
              >
                {busyMap[`test-${p.id}`] ? '测试中…' : '测试连接'}
              </button>
              <button
                type="button"
                disabled={busyMap[`quota-${p.id}`]}
                onclick={() => handleQuota(p)}
                class="ui-btn-secondary px-3 py-1.5 text-xs"
              >
                {busyMap[`quota-${p.id}`] ? '查询中…' : '查额度'}
              </button>
              <button
                type="button"
                onclick={() => openEdit(p)}
                class="ui-btn-secondary px-3 py-1.5 text-xs"
              >
                编辑
              </button>
              <button
                type="button"
                disabled={busyMap[`del-${p.id}`]}
                onclick={() => handleDelete(p)}
                class="ui-btn-danger ml-auto px-3 py-1.5 text-xs"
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

<ProviderModal
  open={modalOpen}
  editing={editingProvider}
  preset={selectedPreset}
  {proxyConfigured}
  onclose={() => (modalOpen = false)}
  onsaved={onrefresh}
/>
