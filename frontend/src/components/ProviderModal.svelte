<script lang="ts">
  import Modal from './ui/Modal.svelte';
  import CustomSelect from './ui/CustomSelect.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    createProvider,
    isAbortError,
    probeProviderModels,
    testProvider,
    updateProvider,
  } from '../lib/api';
  import { MODEL_THINKING_OPTIONS, THINKING_EFFORT_OPTIONS } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { Protocol, ProviderPreset, ProviderPublic, ThinkingEffort } from '../lib/types';

  let {
    open = false,
    editing = null,
    preset = null,
    proxyConfigured = false,
    onclose,
    onsaved,
  }: {
    open: boolean;
    editing: ProviderPublic | null;
    preset: ProviderPreset | null;
    proxyConfigured: boolean;
    onclose: () => void;
    onsaved: () => void;
  } = $props();

  const protocolOptions = [
    { value: 'openai', label: 'OpenAI 兼容 (/chat/completions)' },
    { value: 'openai_responses', label: 'OpenAI Responses (/responses)' },
    { value: 'anthropic', label: 'Anthropic Claude (/messages)' },
    { value: 'gemini', label: 'Google Gemini (v1beta)' },
  ];

  let name = $state('');
  let protocol = $state<Protocol>('openai');
  let baseUrl = $state('');
  let apiKey = $state('');
  let clearApiKey = $state(false);
  let showKey = $state(false);
  let model = $state('');
  let modelsText = $state('');
  let thinkingEnabled = $state(false);
  let thinkingEffort = $state('medium');
  let modelThinking = $state<Record<string, string>>({});
  let useProxy = $state(false);
  let headersJson = $state('');
  let showAdvanced = $state(false);

  let fetchedModels = $state<string[]>([]);
  let fetchingModels = $state(false);
  let testing = $state(false);
  let saving = $state(false);
  let testOutput = $state('');
  let modalSession = 0;

  const baseUrlPlaceholder = $derived(
    protocol === 'anthropic'
      ? 'https://api.anthropic.com'
      : protocol === 'gemini'
        ? 'https://generativelanguage.googleapis.com'
        : 'https://api.openai.com/v1'
  );

  const modalTitle = $derived(
    editing ? `编辑供应商 · ${editing.name}` : preset ? `添加 ${preset.name}` : '添加自定义供应商'
  );

  const parsedModelsList = $derived.by(() => {
    const out: string[] = [];
    const seen = new Set<string>();
    const add = (m: string) => {
      const s = m.trim();
      if (s && !seen.has(s)) {
        seen.add(s);
        out.push(s);
      }
    };
    add(model);
    for (const part of modelsText.split(/[\n,，]+/)) {
      add(part);
    }
    return out;
  });

  $effect(() => {
    modalSession += 1;
    modelsCtrl?.abort();
    testCtrl?.abort();
    if (!open) {
      saving = false;
      fetchingModels = false;
      testing = false;
      return;
    }
    saving = false;
    testOutput = '';
    fetchedModels = [];
    fetchingModels = false;
    testing = false;
    showKey = false;
    clearApiKey = false;
    if (editing) {
      name = editing.name;
      protocol = editing.protocol;
      baseUrl = editing.base_url;
      apiKey = '';
      model = editing.model;
      modelsText = editing.models.join(', ');
      thinkingEnabled = editing.thinking_enabled;
      thinkingEffort = editing.thinking_effort || 'medium';
      modelThinking = { ...editing.model_thinking };
      useProxy = editing.use_proxy;
      const hdrs =
        Object.keys(editing.extra_headers || {}).length > 0
          ? JSON.stringify(editing.extra_headers, null, 2)
          : '';
      headersJson = hdrs;
      showAdvanced = editing.use_proxy || hdrs.length > 0;
    } else if (preset) {
      name = preset.name;
      protocol = preset.protocol;
      baseUrl = preset.base_url;
      apiKey = '';
      model = preset.model;
      modelsText = preset.models.join(', ');
      thinkingEnabled = false;
      thinkingEffort = 'medium';
      modelThinking = {};
      useProxy = false;
      headersJson = '';
      showAdvanced = false;
    } else {
      name = '';
      protocol = 'openai';
      baseUrl = 'https://api.openai.com/v1';
      apiKey = '';
      model = 'gpt-4.1-mini';
      modelsText = '';
      thinkingEnabled = false;
      thinkingEffort = 'medium';
      modelThinking = {};
      useProxy = false;
      headersJson = '';
      showAdvanced = false;
    }
  });

  function parseExtraHeaders(): Record<string, string> | null {
    const raw = headersJson.trim();
    if (!raw) return {};
    try {
      const obj = JSON.parse(raw) as unknown;
      if (!obj || typeof obj !== 'object' || Array.isArray(obj)) {
        toast.error('自定义请求头必须是 JSON 对象');
        return null;
      }
      const out: Record<string, string> = {};
      for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
        out[k] = String(v ?? '');
      }
      return out;
    } catch {
      toast.error('自定义请求头 JSON 格式有误');
      return null;
    }
  }

  function buildProbePayload(): Record<string, unknown> | null {
    const headers = parseExtraHeaders();
    if (headers === null) return null;
    return {
      provider_id: editing?.id ?? null,
      name: name.trim() || '测试供应商',
      protocol,
      base_url: baseUrl.trim(),
      api_key: apiKey.trim() || null,
      model: model.trim(),
      extra_headers: headers,
      use_proxy: useProxy,
      thinking_enabled: thinkingEnabled,
      thinking_effort: thinkingEffort,
      model_thinking: modelThinking,
    };
  }

  let modelsCtrl: AbortController | null = null;
  let testCtrl: AbortController | null = null;

  $effect(() => {
    return () => {
      modelsCtrl?.abort();
      testCtrl?.abort();
    };
  });

  async function handleFetchModels() {
    const payload = buildProbePayload();
    if (!payload) return;
    modelsCtrl?.abort();
    const ctrl = new AbortController();
    modelsCtrl = ctrl;
    const seq = modalSession;
    fetchingModels = true;
    try {
      const res = await probeProviderModels(payload, ctrl.signal);
      if (seq !== modalSession || ctrl.signal.aborted) return;
      fetchedModels = res.models;
      if (res.models.length > 0 && !model.trim()) {
        model = res.models[0];
      }
      toast.success(`拉取到 ${res.count} 个模型`);
    } catch (err) {
      if (seq !== modalSession || isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '拉取模型失败');
    } finally {
      if (seq === modalSession && modelsCtrl === ctrl) fetchingModels = false;
    }
  }

  async function handleTest() {
    const payload = buildProbePayload();
    if (!payload) return;
    testCtrl?.abort();
    const ctrl = new AbortController();
    testCtrl = ctrl;
    const seq = modalSession;
    testing = true;
    testOutput = '';
    try {
      const res = await testProvider(payload, ctrl.signal);
      if (seq !== modalSession || ctrl.signal.aborted) return;
      testOutput = `成功（${res.latency_ms}ms · ${res.model} · 思考:${res.thinking_effort}）：${res.reply}`;
      toast.success(`连接测试成功 (${res.latency_ms}ms)`);
    } catch (err) {
      if (seq !== modalSession || isAbortError(err)) return;
      const msg = err instanceof Error ? err.message : '连接测试失败';
      testOutput = `测试失败：${msg}`;
      toast.error(msg);
    } finally {
      if (seq === modalSession && testCtrl === ctrl) testing = false;
    }
  }

  async function handleSave(setActive: boolean) {
    if (!name.trim() || !baseUrl.trim() || !model.trim()) {
      toast.error('请填写供应商名称、Base URL 和默认模型 ID');
      return;
    }
    const headers = parseExtraHeaders();
    if (headers === null) return;

    const cleanMt: Record<string, ThinkingEffort> = {};
    for (const [mk, mv] of Object.entries(modelThinking)) {
      if (mv && mv !== 'inherit') {
        cleanMt[mk] = mv as ThinkingEffort;
      }
    }

    const payload: Record<string, unknown> = {
      name: name.trim(),
      protocol,
      base_url: baseUrl.trim(),
      api_key: apiKey.trim() || null,
      clear_api_key: clearApiKey,
      model: model.trim(),
      models: parsedModelsList,
      extra_headers: headers,
      use_proxy: useProxy,
      set_active: setActive ? true : null,
      thinking_enabled: thinkingEnabled,
      thinking_effort: thinkingEffort,
      model_thinking: cleanMt,
    };

    const seq = modalSession;
    saving = true;
    try {
      if (editing) {
        await updateProvider(editing.id, payload);
        toast.success(setActive ? '已更新并设为当前供应商' : '已更新供应商配置');
      } else {
        await createProvider(payload);
        toast.success(setActive ? '已添加并设为当前供应商' : '已保存供应商');
      }
      onsaved();
      if (seq === modalSession) {
        onclose();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存失败');
    } finally {
      if (seq === modalSession) {
        saving = false;
      }
    }
  }

  function addModelToList(m: string) {
    const s = m.trim();
    if (!s) return;
    if (!model.trim()) {
      model = s;
    }
    const existing = modelsText
      .split(/[\n,，]+/)
      .map((x) => x.trim())
      .filter(Boolean);
    if (!existing.includes(s)) {
      modelsText = modelsText.trim() ? `${modelsText.trim()}, ${s}` : s;
    }
  }

  function setModelEffort(m: string, val: string) {
    const next = { ...modelThinking };
    if (!val || val === 'inherit') {
      delete next[m];
    } else {
      next[m] = val;
    }
    modelThinking = next;
  }
</script>

<Modal {open} title={modalTitle} maxWidth="max-w-2xl" {onclose}>
  <div class="space-y-4">
    <div class="grid grid-cols-1 gap-4 sm:grid-cols-2">
      <div>
        <label for="prov-name" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
          供应商名称
        </label>
        <input
          id="prov-name"
          type="text"
          bind:value={name}
          placeholder="如 OpenAI / DeepSeek / 中转站"
          class="ui-input w-full px-3 py-2 text-sm"
        />
      </div>
      <div>
        <span class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">接口协议</span>
        <CustomSelect
          ariaLabel="接口协议"
          options={protocolOptions}
          value={protocol}
          onchange={(v) => (protocol = v as Protocol)}
        />
      </div>
    </div>

    <div>
      <label for="prov-url" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
        Base URL
      </label>
      <input
        id="prov-url"
        type="text"
        bind:value={baseUrl}
        placeholder={baseUrlPlaceholder}
        class="ui-input w-full px-3 py-2 font-mono text-sm"
      />
    </div>

    <div>
      <div class="mb-1.5 flex items-center justify-between">
        <label for="prov-key" class="text-xs font-medium text-[var(--text-secondary)]">API Key</label>
        {#if editing?.has_api_key}
          <label class="flex cursor-pointer items-center gap-1.5 text-xs text-[var(--text-muted)]">
            <input type="checkbox" bind:checked={clearApiKey} />
            清空已存 Key（当前：{editing.api_key_masked}）
          </label>
        {/if}
      </div>
      <div class="flex gap-2">
        <input
          id="prov-key"
          type={showKey ? 'text' : 'password'}
          bind:value={apiKey}
          disabled={clearApiKey}
          placeholder={editing?.has_api_key ? '留空则保持原 API Key 不变' : 'sk-...（本地 Ollama 可留空）'}
          class="ui-input flex-1 px-3 py-2 font-mono text-sm"
        />
        <button
          type="button"
          onclick={() => (showKey = !showKey)}
          class="ui-btn-secondary px-3 text-xs"
        >
          {showKey ? '隐藏' : '显示'}
        </button>
      </div>
    </div>

    <div>
      <label for="prov-model" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
        默认模型 ID
      </label>
      <div class="flex gap-2">
        <input
          id="prov-model"
          type="text"
          bind:value={model}
          placeholder="例如 gpt-5.4 / gemini-2.5-flash"
          class="ui-input flex-1 px-3 py-2 font-mono text-sm"
        />
        <button
          type="button"
          disabled={fetchingModels}
          onclick={handleFetchModels}
          class="ui-btn-sky-soft px-3.5 text-xs"
        >
          {fetchingModels ? '拉取中…' : '拉取模型'}
        </button>
      </div>
      {#if fetchedModels.length > 0}
        <div class="ui-well mt-2 max-h-32 overflow-y-auto p-2.5">
          <div class="mb-1.5 text-[11px] text-[var(--text-muted)]">
            点击设为默认并加入快捷列表（共 {fetchedModels.length} 个）：
          </div>
          <div class="flex flex-wrap gap-1.5">
            {#each fetchedModels.slice(0, 80) as fm (fm)}
              <button
                type="button"
                onclick={() => {
                  model = fm;
                  addModelToList(fm);
                }}
                class="cursor-pointer rounded-md border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-0.5 font-mono text-[11px] text-[var(--text-secondary)] transition-colors hover:border-[var(--accent-border)] hover:text-[var(--accent-text)]"
              >
                {fm}
              </button>
            {/each}
          </div>
        </div>
      {/if}
    </div>

    <div>
      <label for="prov-models" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
        常用快捷模型列表（逗号或换行分隔，支持卡片一键切换与 QQ /model 切换）
      </label>
      <textarea
        id="prov-models"
        rows="2"
        bind:value={modelsText}
        placeholder="gpt-5.4, gpt-4.1-mini, o4-mini"
        class="ui-input w-full px-3 py-2 font-mono text-xs"
      ></textarea>
    </div>

    <!-- Thinking config (macOS Grouped Inset List) -->
    <div class="ui-list text-xs">
      <div class="ui-list-row">
        <div class="flex items-center gap-2.5">
          <span class="text-[13px] font-medium text-[var(--text-primary)]">开启思考</span>
          {#if thinkingEnabled}
            <div class="w-32">
              <CustomSelect
                size="sm"
                ariaLabel="默认思考强度"
                options={THINKING_EFFORT_OPTIONS}
                bind:value={thinkingEffort}
              />
            </div>
          {/if}
        </div>
        <Switch bind:checked={thinkingEnabled} label="开启思考 Thinking" />
      </div>

      {#if thinkingEnabled && parsedModelsList.length > 0}
        <div class="ui-list-row bg-transparent py-1.5 text-[11px] text-[var(--text-muted)]">
          <span>各模型独立思考强度（不支持的参数值自动兼容降级）</span>
        </div>
        {#each parsedModelsList as m (m)}
          <div class="ui-list-row">
            <span class="truncate font-mono text-xs text-[var(--text-secondary)]">
              {m}
              {#if m === model.trim()}
                <span class="ml-1 font-sans text-[11px] font-medium text-[var(--accent-text)]">(默认)</span>
              {/if}
            </span>
            <div class="w-24 shrink-0">
              <CustomSelect
                size="sm"
                ariaLabel={`${m} 思考强度`}
                options={MODEL_THINKING_OPTIONS}
                value={modelThinking[m] || 'inherit'}
                onchange={(v) => setModelEffort(m, v)}
              />
            </div>
          </div>
        {/each}
      {/if}
    </div>

    <!-- Advanced options -->
    <div class="ui-well px-3.5 py-2.5">
      <button
        type="button"
        aria-expanded={showAdvanced}
        onclick={() => (showAdvanced = !showAdvanced)}
        class="flex w-full cursor-pointer items-center justify-between text-xs font-medium text-[var(--text-secondary)]"
      >
        <span>高级选项（代理与自定义请求头）</span>
        <span class="inline-flex items-center gap-1 text-[var(--text-muted)]">
          <span>{showAdvanced ? '收起' : '展开'}</span>
          <svg
            class="h-3.5 w-3.5 transition-transform duration-150 {showAdvanced ? 'rotate-180' : ''}"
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
      {#if showAdvanced}
        <div class="mt-3 space-y-3 border-t border-[var(--border-subtle)] pt-3">
          <div class="flex items-center justify-between">
            <div>
              <div class="text-xs font-medium text-[var(--text-primary)]">通过全局代理访问此供应商</div>
              <div class="text-[11px] text-[var(--text-muted)]">
                {proxyConfigured ? '已检测到全局代理，开启后将走代理池' : '当前未配置 HTTP_PROXY / config.app.proxy'}
              </div>
            </div>
            <Switch bind:checked={useProxy} label="使用代理" />
          </div>
          <div>
            <label for="prov-headers" class="mb-1 block text-xs text-[var(--text-secondary)]">
              自定义 HTTP 请求头（JSON 对象，可选）
            </label>
            <textarea
              id="prov-headers"
              rows="2"
              bind:value={headersJson}
              placeholder={'{"HTTP-Referer": "https://example.com"}'}
              class="ui-input w-full px-3 py-2 font-mono text-xs"
            ></textarea>
          </div>
        </div>
      {/if}
    </div>

    {#if testOutput}
      <div
        class="rounded-xl px-3.5 py-2.5 text-xs leading-relaxed {testOutput.startsWith('成功')
          ? 'bg-[var(--accent-soft)] text-[var(--accent-text)]'
          : 'bg-[var(--tone-rose-bg)] text-[var(--tone-rose-text)]'}"
      >
        {testOutput}
      </div>
    {/if}
  </div>

  {#snippet footer()}
    <button
      type="button"
      disabled={testing || saving}
      onclick={handleTest}
      class="ui-btn-secondary mr-auto px-3 py-1.5 text-xs"
    >
      {testing ? '测试中…' : '测试连接'}
    </button>
    <button
      type="button"
      disabled={saving}
      onclick={onclose}
      class="ui-btn-ghost px-3 py-1.5 text-xs"
    >
      取消
    </button>
    {#if editing?.is_active}
      <button
        type="button"
        disabled={saving}
        onclick={() => handleSave(false)}
        class="ui-btn-primary px-4 py-1.5 text-xs"
      >
        {saving ? '保存中…' : '保存更改'}
      </button>
    {:else}
      <button
        type="button"
        disabled={saving}
        onclick={() => handleSave(false)}
        class="ui-btn-secondary px-3 py-1.5 text-xs"
      >
        仅保存
      </button>
      <button
        type="button"
        disabled={saving}
        onclick={() => handleSave(true)}
        class="ui-btn-primary px-4 py-1.5 text-xs"
      >
        {saving ? '保存中…' : '保存并设为当前'}
      </button>
    {/if}
  {/snippet}
</Modal>
