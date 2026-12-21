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
        <label for="prov-name" class="mb-1.5 block text-xs font-medium text-slate-300">供应商名称</label>
        <input
          id="prov-name"
          type="text"
          bind:value={name}
          placeholder="如 OpenAI / DeepSeek / 中转站"
          class="w-full rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 text-sm text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
        />
      </div>
      <div>
        <span class="mb-1.5 block text-xs font-medium text-slate-300">接口协议</span>
        <CustomSelect
          options={protocolOptions}
          value={protocol}
          onchange={(v) => (protocol = v as Protocol)}
        />
      </div>
    </div>

    <div>
      <label for="prov-url" class="mb-1.5 block text-xs font-medium text-slate-300">Base URL</label>
      <input
        id="prov-url"
        type="text"
        bind:value={baseUrl}
        placeholder={baseUrlPlaceholder}
        class="w-full rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 font-mono text-sm text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
      />
    </div>

    <div>
      <div class="mb-1.5 flex items-center justify-between">
        <label for="prov-key" class="text-xs font-medium text-slate-300">API Key</label>
        {#if editing?.has_api_key}
          <label class="flex cursor-pointer items-center gap-1.5 text-xs text-slate-400">
            <input type="checkbox" bind:checked={clearApiKey} class="rounded border-slate-600" />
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
          class="flex-1 rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 font-mono text-sm text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none disabled:opacity-50"
        />
        <button
          type="button"
          onclick={() => (showKey = !showKey)}
          class="rounded-lg border border-slate-700/80 bg-slate-800/60 px-3 text-xs text-slate-300 hover:bg-slate-700/70"
        >
          {showKey ? '隐藏' : '显示'}
        </button>
      </div>
    </div>

    <div>
      <label for="prov-model" class="mb-1.5 block text-xs font-medium text-slate-300">默认模型 ID</label>
      <div class="flex gap-2">
        <input
          id="prov-model"
          type="text"
          bind:value={model}
          placeholder="例如 gpt-5.4 / gemini-2.5-flash"
          class="flex-1 rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 font-mono text-sm text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
        />
        <button
          type="button"
          disabled={fetchingModels}
          onclick={handleFetchModels}
          class="rounded-lg border border-sky-500/40 bg-sky-500/10 px-3.5 text-xs font-medium text-sky-300 transition hover:bg-sky-500/20 disabled:opacity-50"
        >
          {fetchingModels ? '拉取中…' : '拉取模型'}
        </button>
      </div>
      {#if fetchedModels.length > 0}
        <div class="mt-2 max-h-32 overflow-y-auto rounded-lg border border-slate-800 bg-[#09101f] p-2">
          <div class="mb-1 text-[11px] text-slate-400">点击设为默认并加入快捷列表（共 {fetchedModels.length} 个）：</div>
          <div class="flex flex-wrap gap-1.5">
            {#each fetchedModels.slice(0, 80) as fm (fm)}
              <button
                type="button"
                onclick={() => {
                  model = fm;
                  addModelToList(fm);
                }}
                class="rounded-md border border-slate-700/80 bg-slate-800/70 px-2 py-0.5 font-mono text-[11px] text-slate-200 hover:border-emerald-500/60 hover:text-emerald-300"
              >
                {fm}
              </button>
            {/each}
          </div>
        </div>
      {/if}
    </div>

    <div>
      <label for="prov-models" class="mb-1.5 block text-xs font-medium text-slate-300">
        常用快捷模型列表（逗号或换行分隔，支持卡片一键切换与 QQ /model 切换）
      </label>
      <textarea
        id="prov-models"
        rows="2"
        bind:value={modelsText}
        placeholder="gpt-5.4, gpt-4.1-mini, o4-mini"
        class="w-full rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 font-mono text-xs text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
      ></textarea>
    </div>

    <!-- Thinking config -->
    <div class="rounded-xl border border-slate-800 bg-[#0a1222] p-3.5">
      <div class="flex flex-wrap items-center justify-between gap-3">
        <div class="flex items-center gap-2.5">
          <Switch bind:checked={thinkingEnabled} label="开启思考 Thinking" />
          <span class="text-sm font-medium text-slate-200">开启思考 (Thinking)</span>
        </div>
        <div class="flex items-center gap-2">
          <span class="text-xs text-slate-400">默认强度</span>
          <div class="w-36">
            <CustomSelect
              size="sm"
              options={THINKING_EFFORT_OPTIONS}
              bind:value={thinkingEffort}
              disabled={!thinkingEnabled}
            />
          </div>
        </div>
      </div>

      {#if parsedModelsList.length > 0}
        <div class="mt-3 space-y-1.5 border-t border-slate-800/80 pt-3">
          <div class="text-[11px] text-slate-400">各模型独立思考强度（不支持的参数值将自动兼容降级）</div>
          {#each parsedModelsList as m (m)}
            <div class="flex items-center justify-between gap-2 rounded-lg bg-[#0d1629] px-3 py-1.5">
              <span class="truncate font-mono text-xs text-slate-200">
                {m}
                {#if m === model.trim()}
                  <span class="ml-1 text-[10px] text-emerald-400">(默认)</span>
                {/if}
              </span>
              <div class="w-24 shrink-0">
                <CustomSelect
                  size="sm"
                  options={MODEL_THINKING_OPTIONS}
                  value={modelThinking[m] || 'inherit'}
                  disabled={!thinkingEnabled}
                  onchange={(v) => setModelEffort(m, v)}
                />
              </div>
            </div>
          {/each}
        </div>
      {/if}
    </div>

    <!-- Advanced options -->
    <div class="rounded-xl border border-slate-800 bg-[#0a1222] px-3.5 py-2.5">
      <button
        type="button"
        onclick={() => (showAdvanced = !showAdvanced)}
        class="flex w-full items-center justify-between text-xs font-medium text-slate-300"
      >
        <span>高级选项（代理与自定义请求头）</span>
        <span class="text-slate-500">{showAdvanced ? '收起 ▲' : '展开 ▼'}</span>
      </button>
      {#if showAdvanced}
        <div class="mt-3 space-y-3 border-t border-slate-800/80 pt-3">
          <div class="flex items-center justify-between">
            <div>
              <div class="text-xs font-medium text-slate-200">通过全局代理访问此供应商</div>
              <div class="text-[11px] text-slate-400">
                {proxyConfigured ? '已检测到全局代理，开启后将走代理池' : '当前未配置 HTTP_PROXY / config.app.proxy'}
              </div>
            </div>
            <Switch bind:checked={useProxy} label="使用代理" />
          </div>
          <div>
            <label for="prov-headers" class="mb-1 block text-xs text-slate-300">
              自定义 HTTP 请求头（JSON 对象，可选）
            </label>
            <textarea
              id="prov-headers"
              rows="2"
              bind:value={headersJson}
              placeholder={'{"HTTP-Referer": "https://example.com"}'}
              class="w-full rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-2 font-mono text-xs text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
            ></textarea>
          </div>
        </div>
      {/if}
    </div>

    {#if testOutput}
      <div
        class="rounded-xl border px-3.5 py-2.5 text-xs leading-relaxed {testOutput.startsWith('成功')
          ? 'border-emerald-500/40 bg-emerald-950/40 text-emerald-200'
          : 'border-rose-500/40 bg-rose-950/40 text-rose-200'}"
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
      class="mr-auto rounded-lg border border-slate-700 bg-slate-800/80 px-3.5 py-2 text-xs font-medium text-slate-200 transition hover:bg-slate-700 disabled:opacity-50"
    >
      {testing ? '测试中…' : '测试连接'}
    </button>
    <button
      type="button"
      disabled={saving}
      onclick={() => handleSave(false)}
      class="rounded-lg border border-slate-700 bg-slate-800/80 px-3.5 py-2 text-xs font-medium text-slate-200 transition hover:bg-slate-700 disabled:opacity-50"
    >
      仅保存
    </button>
    <button
      type="button"
      disabled={saving}
      onclick={() => handleSave(true)}
      class="rounded-lg bg-emerald-500 px-4 py-2 text-xs font-semibold text-slate-950 transition hover:bg-emerald-400 disabled:opacity-50"
    >
      {saving ? '保存中…' : '保存并设为当前'}
    </button>
  {/snippet}
</Modal>
