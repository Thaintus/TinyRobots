<script lang="ts">
  import CustomSelect from './ui/CustomSelect.svelte';
  import Switch from './ui/Switch.svelte';
  import ProviderModal from './ProviderModal.svelte';
  import {
    activateProvider,
    clearProviderUsage,
    deleteProvider,
    fetchProviderQuota,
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
      await activateProvider(p.id, model);
      toast.success(model ? `已切换到 ${p.name} / ${model}` : `已启用供应商 ${p.name}`);
      await onrefresh();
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
  <section class="rounded-2xl border border-slate-800/80 bg-[#0d1629]/80 p-4">
    <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
      <div>
        <h2 class="text-sm font-semibold text-slate-100">快速添加常用供应商</h2>
        <p class="text-xs text-slate-400">支持 OpenAI / Responses / Anthropic / Gemini 四大协议与任意中转站</p>
      </div>
      <button
        type="button"
        onclick={() => openNewFromPreset(null)}
        class="rounded-lg bg-emerald-500/15 px-3 py-1.5 text-xs font-medium text-emerald-300 ring-1 ring-emerald-500/40 transition hover:bg-emerald-500/25"
      >
        + 自定义供应商
      </button>
    </div>
    <div class="flex flex-wrap gap-2">
      {#each presets as preset (preset.id)}
        <button
          type="button"
          title={preset.hint}
          onclick={() => openNewFromPreset(preset)}
          class="flex items-center gap-1.5 rounded-lg border border-slate-700/70 bg-[#09101f] px-3 py-1.5 text-xs text-slate-200 transition hover:border-emerald-500/50 hover:text-emerald-300"
        >
          <span class="font-medium">{preset.name}</span>
          <span class="rounded bg-slate-800 px-1.5 py-0.5 text-[10px] text-slate-400">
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
        <h2 class="text-sm font-semibold text-slate-100">已保存的供应商 ({providers.length})</h2>
        <p class="text-xs text-slate-400">API Key 仅保存在服务器 SQLite 数据库中，页面仅展示脱敏片段</p>
      </div>
    </div>

    {#if providers.length === 0}
      <div class="rounded-2xl border border-dashed border-slate-700/80 bg-[#0d1629]/50 p-10 text-center">
        <p class="text-sm text-slate-300">尚未添加任何模型供应商</p>
        <p class="mt-1 text-xs text-slate-500">点击上方任意预设模板或「+ 自定义供应商」即可开始配置</p>
      </div>
    {:else}
      <div class="grid grid-cols-1 gap-4 xl:grid-cols-2">
        {#each providers as p (p.id)}
          {@const usage = p.usage}
          <article
            class="flex flex-col justify-between rounded-2xl border p-4 transition {p.is_active
              ? 'border-emerald-500/50 bg-[#0f1c2e] shadow-lg shadow-emerald-950/30'
              : 'border-slate-800/90 bg-[#0d1629]/90 hover:border-slate-700'}"
          >
            <div class="space-y-3.5">
              <!-- Card Header -->
              <div class="flex items-start justify-between gap-2">
                <div class="flex flex-wrap items-center gap-2">
                  <h3 class="text-base font-semibold text-slate-100">{p.name}</h3>
                  <span class="rounded-md border border-sky-500/30 bg-sky-500/10 px-2 py-0.5 text-[11px] font-medium text-sky-300">
                    {protocolLabel(p.protocol)}
                  </span>
                  {#if p.use_proxy}
                    <span class="rounded-md border border-violet-500/30 bg-violet-500/10 px-2 py-0.5 text-[11px] text-violet-300">
                      代理
                    </span>
                  {/if}
                </div>
                {#if p.is_active}
                  <span class="shrink-0 rounded-full border border-emerald-500/40 bg-emerald-500/15 px-2.5 py-0.5 text-xs font-medium text-emerald-300">
                    ● 使用中
                  </span>
                {:else}
                  <button
                    type="button"
                    disabled={busyMap[`act-${p.id}`]}
                    onclick={() => handleActivate(p)}
                    class="shrink-0 rounded-lg border border-slate-700 bg-slate-800/80 px-2.5 py-1 text-xs text-slate-200 hover:border-emerald-500/50 hover:text-emerald-300"
                  >
                    设为当前
                  </button>
                {/if}
              </div>

              <!-- Meta info -->
              <dl class="grid grid-cols-[4.5rem_1fr] gap-x-2 gap-y-1 text-xs">
                <dt class="text-slate-400">接口</dt>
                <dd class="truncate font-mono text-slate-300">{p.base_url}</dd>
                <dt class="text-slate-400">默认模型</dt>
                <dd class="truncate font-mono text-emerald-300">{p.model}</dd>
                <dt class="text-slate-400">API Key</dt>
                <dd class="font-mono text-slate-400">{p.has_api_key ? p.api_key_masked : '（未设置）'}</dd>
              </dl>

              <!-- Thinking & Quick Model Switcher -->
              <div class="rounded-xl border border-slate-800/90 bg-[#09101f] p-3">
                <div class="flex flex-wrap items-center justify-between gap-2">
                  <div class="flex items-center gap-2">
                    <Switch
                      checked={p.thinking_enabled}
                      disabled={busyMap[`think-${p.id}`]}
                      label="切换思考开关"
                      onchange={(v) => handleThinkingToggle(p, v)}
                    />
                    <span class="text-xs font-medium text-slate-200">开启思考</span>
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
                  <span class="rounded-md border border-slate-700/70 bg-slate-800/70 px-2 py-0.5 text-[11px] text-slate-300">
                    当前：{p.effective_thinking === 'off' ? '已关闭' : p.effective_thinking}
                  </span>
                </div>

                {#if p.models.length > 0}
                  <div class="mt-2.5 flex flex-wrap gap-1.5">
                    {#each p.models as m (m)}
                      <div
                        class="flex items-center gap-1 rounded-lg border px-1.5 py-0.5 {p.is_active && p.model === m
                          ? 'border-emerald-500/50 bg-emerald-500/15 text-emerald-200'
                          : 'border-slate-700/80 bg-[#0d1629] text-slate-300'}"
                      >
                        <button
                          type="button"
                          disabled={busyMap[`act-${p.id}`]}
                          onclick={() => handleActivate(p, m)}
                          class="px-1 font-mono text-[11px] hover:text-emerald-300 disabled:opacity-50"
                          title="点击切换为当前模型"
                        >
                          {m}
                        </button>
                        <div class="w-16">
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

              <!-- Usage & Quota Card -->
              <div class="rounded-xl border border-slate-800/90 bg-[#09101f] p-3">
                <div class="mb-2 flex items-center justify-between">
                  <span class="text-xs font-medium text-slate-300">已用额度 / 本机 Token</span>
                  <button
                    type="button"
                    onclick={() => handleClearUsage(p)}
                    class="text-[11px] text-slate-400 hover:text-rose-300"
                  >
                    清零统计
                  </button>
                </div>
                <div class="grid grid-cols-3 gap-2">
                  <div class="rounded-lg border border-slate-800/80 bg-[#0d1629] p-2">
                    <div class="text-[11px] text-slate-400">今日</div>
                    <div class="mt-0.5 text-sm font-semibold text-slate-100">
                      {formatCompactTokens(usage?.today.total_tokens)}
                    </div>
                    <div class="text-[10px] text-slate-500">{usage?.today.calls ?? 0} 次</div>
                  </div>
                  <div class="rounded-lg border border-slate-800/80 bg-[#0d1629] p-2">
                    <div class="text-[11px] text-slate-400">本月</div>
                    <div class="mt-0.5 text-sm font-semibold text-slate-100">
                      {formatCompactTokens(usage?.month.total_tokens)}
                    </div>
                    <div class="text-[10px] text-slate-500">{usage?.month.calls ?? 0} 次</div>
                  </div>
                  <div class="rounded-lg border border-slate-800/80 bg-[#0d1629] p-2">
                    <div class="text-[11px] text-slate-400">累计</div>
                    <div class="mt-0.5 text-sm font-semibold text-slate-100">
                      {formatCompactTokens(usage?.total.total_tokens)}
                    </div>
                    <div class="text-[10px] text-slate-500">{usage?.total.calls ?? 0} 次</div>
                  </div>
                </div>
                {#if usage && usage.total.total_tokens > 0}
                  <div class="mt-1.5 text-[11px] text-slate-500">
                    输入 {formatCompactTokens(usage.total.prompt_tokens)} · 输出 {formatCompactTokens(usage.total.completion_tokens)}
                    {#if usage.total.reasoning_tokens > 0}
                      · 思考 {formatCompactTokens(usage.total.reasoning_tokens)}
                    {/if}
                  </div>
                {/if}

                {#if p.last_quota}
                  <div class="mt-2 rounded-lg border border-slate-800 bg-[#0d1629] px-2.5 py-2 text-xs">
                    <div class="flex items-center justify-between gap-2">
                      <span class={p.last_quota.supported ? 'font-medium text-emerald-300' : 'font-medium text-slate-200'}>
                        {p.last_quota.summary}
                      </span>
                      <span class="shrink-0 text-[10px] text-slate-500">{p.last_quota.checked_at}</span>
                    </div>
                    {#if p.last_quota.detail}
                      <p class="mt-1 text-[11px] leading-relaxed text-slate-400">{p.last_quota.detail}</p>
                    {/if}
                  </div>
                {/if}

                {#if usage && usage.by_model.length > 0}
                  <button
                    type="button"
                    onclick={() => (expandedUsage = { ...expandedUsage, [p.id]: !expandedUsage[p.id] })}
                    class="mt-2 text-[11px] text-slate-400 hover:text-slate-200"
                  >
                    {expandedUsage[p.id] ? '▼' : '▸'} 按模型用量明细 ({usage.by_model.length})
                  </button>
                  {#if expandedUsage[p.id]}
                    <div class="mt-1.5 space-y-1 border-t border-slate-800 pt-1.5">
                      {#each usage.by_model as bm (bm.model)}
                        <div class="flex items-center justify-between text-[11px] text-slate-300">
                          <span class="truncate font-mono">{bm.model}</span>
                          <span class="shrink-0 text-slate-400">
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
            <div class="mt-4 flex flex-wrap items-center gap-2 border-t border-slate-800/80 pt-3">
              <button
                type="button"
                disabled={busyMap[`test-${p.id}`]}
                onclick={() => handleQuickTest(p)}
                class="rounded-lg border border-slate-700/80 bg-slate-800/70 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700 disabled:opacity-50"
              >
                {busyMap[`test-${p.id}`] ? '测试中…' : '测试连接'}
              </button>
              <button
                type="button"
                disabled={busyMap[`quota-${p.id}`]}
                onclick={() => handleQuota(p)}
                class="rounded-lg border border-slate-700/80 bg-slate-800/70 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700 disabled:opacity-50"
              >
                {busyMap[`quota-${p.id}`] ? '查询中…' : '查额度'}
              </button>
              <button
                type="button"
                onclick={() => openEdit(p)}
                class="rounded-lg border border-slate-700/80 bg-slate-800/70 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700"
              >
                编辑
              </button>
              <button
                type="button"
                disabled={busyMap[`del-${p.id}`]}
                onclick={() => handleDelete(p)}
                class="ml-auto rounded-lg border border-rose-500/30 bg-rose-500/10 px-3 py-1.5 text-xs text-rose-300 hover:bg-rose-500/20 disabled:opacity-50"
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
