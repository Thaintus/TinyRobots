<script lang="ts">
  import { untrack } from 'svelte';
  import CustomSelect from './ui/CustomSelect.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    clearPlayground,
    deleteCustomTool,
    fetchCustomTools,
    fetchPlayground,
    isAbortError,
    saveChatSettings,
    saveCustomTool,
    sendPlayground,
    updateDailyState,
  } from '../lib/api';
  import { confirmDialog } from '../lib/confirm.svelte';
  import { extractMemeIds, fileToDataUrl, formatCompactTokens } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type {
    ChatSettingsBundle,
    ChatSettingsPublic,
    CustomToolItem,
    DailyState,
    PlaygroundMessage,
    ProviderPublic,
    TodayUsageStats,
  } from '../lib/types';

  let {
    active = true,
    settings,
    dailyState,
    todayUsage,
    providers = [],
    playgroundVersion = 0,
    onbundleUpdated,
    ondailyStateUpdated,
    onplaygroundChanged,
    onupdated,
  }: {
    active?: boolean;
    settings: ChatSettingsPublic;
    dailyState: DailyState;
    todayUsage: TodayUsageStats;
    providers: ProviderPublic[];
    playgroundVersion?: number;
    onbundleUpdated?: (bundle: ChatSettingsBundle) => void;
    ondailyStateUpdated?: (ds: DailyState) => void;
    onplaygroundChanged?: (kind: 'sent' | 'cleared') => void;
    onupdated: () => Promise<void> | void;
  } = $props();

  const SETTINGS_COMPARE_KEYS: (keyof ChatSettingsPublic)[] = [
    'enabled',
    'system_prompt',
    'temperature',
    'max_tokens',
    'history_turns',
    'timeout_seconds',
    'inject_reset_context',
    'human_mode',
    'split_bubbles',
    'memory_enabled',
    'meme_enabled',
    'meme_cooldown_turns',
    'memory_provider_id',
    'memory_model',
    'memory_batch_messages',
    'memory_idle_minutes',
    'memory_recall_enabled',
    'memory_familiarity_enabled',
    'debounce_seconds',
    'daily_state_enabled',
    'daily_user_limit',
    'daily_token_limit',
    'image_gen_enabled',
    'image_model',
    'daily_image_limit',
    'failover_enabled',
    'tool_calling_enabled',
    'typing_delay_enabled',
    'proactive_daily_limit',
    'embedding_provider_id',
    'embedding_model',
    'night_reflection_enabled',
    'voice_stt_enabled',
    'stt_model',
    'voice_tts_enabled',
    'tts_model',
    'tts_voice',
  ];
  function normalizeSettings(s: ChatSettingsPublic): ChatSettingsPublic {
    return {
      ...s,
      failover_enabled: s.failover_enabled ?? true,
      tool_calling_enabled: s.tool_calling_enabled ?? true,
      typing_delay_enabled: s.typing_delay_enabled ?? true,
      proactive_daily_limit: s.proactive_daily_limit ?? 4,
      embedding_provider_id: s.embedding_provider_id ?? null,
      embedding_model: s.embedding_model ?? '',
      night_reflection_enabled: s.night_reflection_enabled ?? true,
      voice_stt_enabled: s.voice_stt_enabled ?? false,
      stt_model: s.stt_model ?? '',
      voice_tts_enabled: s.voice_tts_enabled ?? false,
      tts_model: s.tts_model ?? '',
      tts_voice: s.tts_voice ?? '',
    };
  }
  let form = $state<ChatSettingsPublic>(untrack(() => normalizeSettings(settings)));
  let lastSettingsStamp = untrack(() => settings.updated_at);
  let baseSettings = $state<ChatSettingsPublic>(untrack(() => normalizeSettings(settings)));
  const formDirty = $derived(
    SETTINGS_COMPARE_KEYS.some((k) => form[k] !== baseSettings[k])
  );

  let customDailyText = $state(untrack(() => dailyState.text));
  let lastDailyStamp = untrack(() => `${dailyState.date}|${dailyState.text}`);
  let baseDailyText = $state(untrack(() => dailyState.text));
  const dailyDirty = $derived(customDailyText !== baseDailyText);

  let saving = $state(false);
  let dailySaving = $state(false);
  let showAdvancedPanel = $state(false);

  $effect(() => {
    if (!active) return;
    const onKey = (ev: KeyboardEvent) => {
      if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === 's') {
        if (!formDirty || saving) return;
        ev.preventDefault();
        void handleSaveSettings();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  // Custom Webhook Tools state (Item 2)
  let customTools = $state<CustomToolItem[]>([]);
  let toolName = $state('');
  let toolDesc = $state('');
  let toolMethod = $state<'GET' | 'POST'>('GET');
  let toolUrl = $state('');
  let toolSaving = $state(false);

  async function loadCustomTools() {
    try {
      const res = await fetchCustomTools();
      if (!destroyed) customTools = res.tools;
    } catch {
      // silent non-critical load
    }
  }

  $effect(() => {
    void loadCustomTools();
  });

  async function handleAddCustomTool(ev: SubmitEvent) {
    ev.preventDefault();
    if (!toolName.trim() || !toolDesc.trim() || !toolUrl.trim()) return;
    toolSaving = true;
    try {
      await saveCustomTool({
        name: toolName.trim(),
        description: toolDesc.trim(),
        method: toolMethod,
        url: toolUrl.trim(),
        enabled: true,
      });
      toolName = '';
      toolDesc = '';
      toolUrl = '';
      toast.success('自定义 Webhook 工具已保存');
      await loadCustomTools();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存工具失败');
    } finally {
      toolSaving = false;
    }
  }

  async function handleDeleteCustomTool(t: CustomToolItem) {
    const ok = await confirmDialog.ask({
      title: `删除自定义工具「${t.name}」`,
      message: '删除后模型将无法再调用此 Webhook 接口。',
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    try {
      await deleteCustomTool(t.id);
      toast.success(`已删除工具 ${t.name}`);
      await loadCustomTools();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除工具失败');
    }
  }

  function handleDiscardSettings() {
    form = { ...baseSettings };
    toast.info('已还原未保存的更改');
  }

  // Playground state
  let pgSeq = 0;
  let pgMessages = $state<PlaygroundMessage[]>([]);
  let pgInput = $state('');
  let pgImages = $state<{ data_url: string; filename: string }[]>([]);
  let pgSending = $state(false);
  let pgClearing = $state(false);
  let pgLoading = $state(false);
  let pgReqSeq = 0;
  let pgCtrl: AbortController | null = null;
  let pgReloadPending = false;
  let destroyed = false;
  let pgScrollEl = $state<HTMLDivElement | null>(null);

  $effect(() => () => {
    destroyed = true;
  });

  function nextClientKey(id?: number): string {
    return id ? `db-${id}` : `tmp-${++pgSeq}`;
  }

  $effect(() => {
    const stamp = settings.updated_at;
    if (!formDirty && stamp !== lastSettingsStamp) {
      form = normalizeSettings(settings);
      baseSettings = normalizeSettings(settings);
      lastSettingsStamp = stamp;
    }
  });

  $effect(() => {
    const serverMemPid = settings.memory_provider_id;
    const serverEmbPid = settings.embedding_provider_id ?? null;
    const validIds = new Set(providers.map((p) => p.id));
    const canValidate = (serverMemPid === null && serverEmbPid === null) || providers.length > 0;
    if (!canValidate) return;
    untrack(() => {
      if (
        baseSettings.memory_provider_id != null &&
        !validIds.has(baseSettings.memory_provider_id)
      ) {
        baseSettings = { ...baseSettings, memory_provider_id: null };
      }
      if (form.memory_provider_id != null && !validIds.has(form.memory_provider_id)) {
        form = { ...form, memory_provider_id: null };
      }
      if (
        baseSettings.embedding_provider_id != null &&
        !validIds.has(baseSettings.embedding_provider_id)
      ) {
        baseSettings = { ...baseSettings, embedding_provider_id: null };
      }
      if (form.embedding_provider_id != null && !validIds.has(form.embedding_provider_id)) {
        form = { ...form, embedding_provider_id: null };
      }
    });
  });

  $effect(() => {
    const stamp = `${dailyState.date}|${dailyState.text}`;
    if (!dailyDirty && stamp !== lastDailyStamp) {
      customDailyText = dailyState.text;
      baseDailyText = dailyState.text;
      lastDailyStamp = stamp;
    }
  });

  $effect(() => {
    void playgroundVersion;
    untrack(() => {
      if (pgSending || pgClearing) {
        pgReloadPending = true;
        return;
      }
      void loadPlayground();
    });
    return () => {
      pgCtrl?.abort();
    };
  });

  $effect(() => {
    const lastKey = pgMessages.at(-1)?.clientKey;
    if (lastKey && pgScrollEl) {
      queueMicrotask(() => {
        if (pgScrollEl) pgScrollEl.scrollTop = pgScrollEl.scrollHeight;
      });
    }
  });

  const memProviderOptions = $derived([
    { value: '', label: '跟随当前对话供应商' },
    ...providers.map((p) => ({ value: String(p.id), label: `${p.name} (${p.model})` })),
  ]);

  async function loadPlayground() {
    if (destroyed || pgSending || pgClearing) return;
    pgReloadPending = false;
    pgCtrl?.abort();
    const ctrl = new AbortController();
    pgCtrl = ctrl;
    const seq = ++pgReqSeq;
    pgLoading = true;
    try {
      const res = await fetchPlayground(ctrl.signal);
      if (destroyed || seq !== pgReqSeq || ctrl.signal.aborted) return;
      pgMessages = res.messages.map((m) => ({
        ...m,
        clientKey: nextClientKey(m.id),
      }));
    } catch (err) {
      if (destroyed || seq !== pgReqSeq || isAbortError(err)) return;
    } finally {
      if (seq === pgReqSeq && pgCtrl === ctrl) pgLoading = false;
    }
  }

  function toInt(val: unknown, fallback: number): number {
    if (val === null || val === undefined || val === '') return fallback;
    const n = Number(val);
    return Number.isFinite(n) ? Math.round(n) : fallback;
  }

  function toFloat(val: unknown, fallback: number): number {
    if (val === null || val === undefined || val === '') return fallback;
    const n = Number(val);
    return Number.isFinite(n) ? n : fallback;
  }

  async function handleSaveSettings() {
    saving = true;
    try {
      const res = await saveChatSettings({
        enabled: form.enabled,
        system_prompt: form.system_prompt,
        temperature: toFloat(form.temperature, settings.temperature),
        max_tokens: toInt(form.max_tokens, settings.max_tokens),
        history_turns: toInt(form.history_turns, settings.history_turns),
        timeout_seconds: toFloat(form.timeout_seconds, settings.timeout_seconds),
        inject_reset_context: form.inject_reset_context,
        human_mode: form.human_mode,
        split_bubbles: form.split_bubbles,
        memory_enabled: form.memory_enabled,
        meme_enabled: form.meme_enabled,
        meme_cooldown_turns: toInt(form.meme_cooldown_turns, settings.meme_cooldown_turns),
        meme_online_search: settings.meme_online_search,
        meme_auto_save_online: settings.meme_auto_save_online,
        memory_provider_id: form.memory_provider_id,
        memory_model: form.memory_model,
        memory_batch_messages: toInt(form.memory_batch_messages, settings.memory_batch_messages),
        memory_idle_minutes: toInt(form.memory_idle_minutes, settings.memory_idle_minutes),
        memory_recall_enabled: form.memory_recall_enabled,
        memory_familiarity_enabled: form.memory_familiarity_enabled,
        debounce_seconds: toFloat(form.debounce_seconds, settings.debounce_seconds),
        daily_state_enabled: form.daily_state_enabled,
        daily_user_limit: toInt(form.daily_user_limit, settings.daily_user_limit),
        daily_token_limit: toInt(form.daily_token_limit, settings.daily_token_limit),
        image_gen_enabled: form.image_gen_enabled,
        image_model: form.image_model,
        daily_image_limit: toInt(form.daily_image_limit, settings.daily_image_limit),
        failover_enabled: form.failover_enabled,
        tool_calling_enabled: form.tool_calling_enabled,
        typing_delay_enabled: form.typing_delay_enabled,
        proactive_daily_limit: toInt(form.proactive_daily_limit, settings.proactive_daily_limit),
        embedding_provider_id: form.embedding_provider_id,
        embedding_model: form.embedding_model,
        night_reflection_enabled: form.night_reflection_enabled,
        voice_stt_enabled: form.voice_stt_enabled,
        stt_model: form.stt_model,
        voice_tts_enabled: form.voice_tts_enabled,
        tts_model: form.tts_model,
        tts_voice: form.tts_voice,
      });
      if (destroyed) return;
      const norm = normalizeSettings(res.settings);
      form = norm;
      baseSettings = { ...norm };
      lastSettingsStamp = res.settings.updated_at;
      toast.success('聊天设置已保存');
      if (onbundleUpdated) {
        onbundleUpdated(res);
      } else {
        await onupdated();
      }
    } catch (err) {
      if (destroyed) return;
      toast.error(err instanceof Error ? err.message : '保存失败');
    } finally {
      saving = false;
    }
  }

  async function handleDailyState(reroll: boolean) {
    dailySaving = true;
    try {
      const res = await updateDailyState(reroll ? { reroll: true } : { text: customDailyText });
      if (destroyed) return;
      customDailyText = res.daily_state.text;
      baseDailyText = res.daily_state.text;
      lastDailyStamp = `${res.daily_state.date}|${res.daily_state.text}`;
      toast.success(reroll ? '已重新随机今日状态' : '今日状态已更新');
      if (ondailyStateUpdated) {
        ondailyStateUpdated(res.daily_state);
      } else {
        await onupdated();
      }
    } catch (err) {
      if (destroyed) return;
      toast.error(err instanceof Error ? err.message : '更新今日状态失败');
    } finally {
      dailySaving = false;
    }
  }

  async function onPickImages(ev: Event) {
    const input = ev.currentTarget as HTMLInputElement;
    const files = Array.from(input.files || []).slice(0, 4 - pgImages.length);
    for (const f of files) {
      if (f.size > 6 * 1024 * 1024) {
        toast.error(`${f.name} 超过 6MB 上限`);
        continue;
      }
      try {
        const data_url = await fileToDataUrl(f);
        pgImages = [...pgImages, { data_url, filename: f.name }].slice(0, 4);
      } catch {
        toast.error(`读取 ${f.name} 失败`);
      }
    }
    input.value = '';
  }

  async function handleSendPlayground(ev?: Event) {
    ev?.preventDefault();
    if (pgSending || pgClearing || (!pgInput.trim() && pgImages.length === 0)) return;
    pgCtrl?.abort();
    ++pgReqSeq;
    pgLoading = false;
    const text = pgInput.trim();
    const imgs = [...pgImages];
    const userKey = nextClientKey();
    pgInput = '';
    pgImages = [];
    pgSending = true;
    pgMessages = [
      ...pgMessages,
      {
        clientKey: userKey,
        role: 'user',
        content: imgs.length ? `[图片×${imgs.length}] ${text}`.trim() : text,
      },
    ];
    try {
      const res = await sendPlayground(text, imgs);
      if (destroyed) return;
      const bubbles = res.bubbles.length ? res.bubbles : [res.reply];
      const nextMsgs: PlaygroundMessage[] = [];
      for (let i = 0; i < bubbles.length; i++) {
        const isLast = i === bubbles.length - 1;
        nextMsgs.push({
          clientKey: nextClientKey(),
          role: 'assistant',
          content: bubbles[i],
          provider_name: res.provider_name,
          model: res.model,
          meme_id: isLast ? res.meme_id : null,
          image_data_url: isLast ? res.image_data_url : null,
        });
      }
      // Cap retained inline base64 data URLs to newest 6 image messages to bound browser RAM
      const merged = [...pgMessages, ...nextMsgs].slice(-60);
      let keptImages = 0;
      for (let i = merged.length - 1; i >= 0; i--) {
        if (merged[i].image_data_url) {
          if (keptImages < 6) {
            keptImages++;
          } else {
            merged[i] = { ...merged[i], image_data_url: null };
          }
        }
      }
      pgMessages = merged;
      onplaygroundChanged?.('sent');
      await onupdated();
    } catch (err) {
      if (destroyed) return;
      pgMessages = pgMessages.filter((m) => m.clientKey !== userKey);
      pgInput = text;
      pgImages = imgs;
      toast.error(err instanceof Error ? err.message : '发送失败');
    } finally {
      pgSending = false;
      if (pgReloadPending && !destroyed) {
        pgReloadPending = false;
        void loadPlayground();
      }
    }
  }

  async function handleClearPlayground() {
    if (pgSending || pgClearing) return;
    pgClearing = true;
    try {
      pgCtrl?.abort();
      ++pgReqSeq;
      pgLoading = false;
      await clearPlayground();
      if (destroyed) return;
      pgMessages = [];
      onplaygroundChanged?.('cleared');
      toast.success('演练场对话已清空');
    } catch (err) {
      if (destroyed) return;
      toast.error(err instanceof Error ? err.message : '清空失败');
    } finally {
      pgClearing = false;
      if (pgReloadPending && !destroyed) {
        pgReloadPending = false;
        void loadPlayground();
      }
    }
  }
</script>

<div class="grid grid-cols-1 gap-5 lg:grid-cols-12">
  <!-- Left: Settings Form -->
  <div class="space-y-4 lg:col-span-7">
    <section class="ui-panel p-5">
      <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
            对话与人格设定
          </h2>
          <p class="mt-0.5 text-xs text-[var(--text-muted)]">
            全局聊天总开关、活人感风格与基础模型参数
          </p>
        </div>
        <div class="flex items-center gap-2">
          <span class="text-xs font-medium text-[var(--text-secondary)]">启用 AI 聊天</span>
          <Switch bind:checked={form.enabled} label="启用 AI 聊天" />
        </div>
      </div>

      <div class="space-y-4">
        <div>
          <label for="sys-prompt" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
            系统人设提示词
          </label>
          <textarea
            id="sys-prompt"
            rows="4"
            bind:value={form.system_prompt}
            class="ui-input w-full px-3 py-2 text-xs leading-relaxed"
          ></textarea>
        </div>

        <div class="grid grid-cols-2 gap-3 sm:grid-cols-3">
          <div>
            <label for="cfg-temp" class="mb-1 block text-xs text-[var(--text-muted)]">
              回复随机度 ({form.temperature})
            </label>
            <input
              id="cfg-temp"
              type="number"
              step="0.05"
              min="0"
              max="2"
              bind:value={form.temperature}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-maxtok" class="mb-1 block text-xs text-[var(--text-muted)]">
              最大输出 Token
            </label>
            <input
              id="cfg-maxtok"
              type="number"
              min="64"
              max="16384"
              bind:value={form.max_tokens}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-turns" class="mb-1 block text-xs text-[var(--text-muted)]">
              近期窗口轮数
            </label>
            <input
              id="cfg-turns"
              type="number"
              min="0"
              max="30"
              bind:value={form.history_turns}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-timeout" class="mb-1 block text-xs text-[var(--text-muted)]">
              请求超时 (秒)
            </label>
            <input
              id="cfg-timeout"
              type="number"
              min="5"
              max="180"
              bind:value={form.timeout_seconds}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-debounce" class="mb-1 block text-xs text-[var(--text-muted)]">
              连发防抖 (秒)
            </label>
            <input
              id="cfg-debounce"
              type="number"
              step="0.5"
              min="0"
              max="8"
              bind:value={form.debounce_seconds}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-memecd" class="mb-1 block text-xs text-[var(--text-muted)]">
              斗图冷却 (轮)
            </label>
            <input
              id="cfg-memecd"
              type="number"
              min="0"
              max="20"
              bind:value={form.meme_cooldown_turns}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
        </div>

        <!-- Grouped macOS Inset Switch Lists (<=4 items per group) -->
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div class="space-y-1.5">
            <div class="px-1 text-[11px] font-medium text-[var(--text-muted)]">聊天风格与节奏</div>
            <div class="ui-list text-xs">
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">活人聊天风格（短句口语）</span>
                <Switch bind:checked={form.human_mode} label="活人聊天风格" />
              </div>
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">多气泡拆分（|| 分条）</span>
                <Switch bind:checked={form.split_bubbles} label="多气泡拆分" />
              </div>
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">拟人打字节奏（气泡停顿）</span>
                <Switch bind:checked={form.typing_delay_enabled} label="拟人打字节奏" />
              </div>
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">开启表情包主动斗图</span>
                <Switch bind:checked={form.meme_enabled} label="开启表情包斗图" />
              </div>
            </div>
          </div>

          <div class="space-y-1.5">
            <div class="px-1 text-[11px] font-medium text-[var(--text-muted)]">上下文与容错</div>
            <div class="ui-list text-xs">
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">今日小状态 &amp; 作息节律</span>
                <Switch bind:checked={form.daily_state_enabled} label="今日小状态" />
              </div>
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">自动注入重置监控上下文</span>
                <Switch bind:checked={form.inject_reset_context} label="自动注入重置上下文" />
              </div>
              <div class="ui-list-row">
                <span class="text-[var(--text-secondary)]">主备模型自动故障转移</span>
                <Switch bind:checked={form.failover_enabled} label="主备模型自动故障转移" />
              </div>
            </div>
          </div>
        </div>

        <!-- Daily State Box -->
        <div class="ui-well p-3">
          <div class="mb-2 flex flex-wrap items-center justify-between gap-2 text-xs">
            <span class="inline-flex items-center gap-1.5 font-medium text-[var(--accent-text)]">
              <span>今日小状态 ({dailyState.date})</span>
              {#if dailyDirty}
                <span class="ui-badge ui-badge-amber rounded-full px-1.5 py-0.5 text-[11px]">待保存</span>
              {/if}
            </span>
            <span class="text-[11px] text-[var(--text-muted)]">
              今日：{todayUsage.requests} 次请求 · {formatCompactTokens(todayUsage.tokens)} tok · {todayUsage.active_sessions} 会话
            </span>
          </div>
          <div class="flex gap-2">
            <input
              type="text"
              bind:value={customDailyText}
              aria-label="今日小状态文本"
              class="ui-input flex-1 bg-[var(--bg-surface)] px-2.5 py-1.5 text-xs"
            />
            <button
              type="button"
              disabled={dailySaving || !dailyDirty}
              onclick={() => handleDailyState(false)}
              class="{dailyDirty ? 'ui-btn-primary' : 'ui-btn-secondary'} px-3 py-1.5 text-xs"
            >
              {dailySaving ? '保存中…' : '保存状态'}
            </button>
            <button
              type="button"
              disabled={dailySaving}
              onclick={() => handleDailyState(true)}
              class="ui-btn-accent-soft px-3 py-1.5 text-xs"
            >
              换一条
            </button>
          </div>
        </div>
      </div>
    </section>

    <!-- Long-Term Memory & Safety Limits -->
    <section class="ui-panel p-5">
      <div class="mb-3.5 flex items-center justify-between gap-2">
        <div>
          <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
            三层长期记忆、生图与安全熔断
          </h2>
          <p class="mt-0.5 text-xs text-[var(--text-muted)]">
            可为记忆归纳与前情压缩单独指定低成本快速模型
          </p>
        </div>
        <Switch bind:checked={form.memory_enabled} label="启用长期记忆" />
      </div>

      <div class="space-y-3.5">
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div>
            <span class="mb-1 block text-xs text-[var(--text-muted)]">记忆归纳专用供应商</span>
            <CustomSelect
              ariaLabel="记忆归纳专用供应商"
              options={memProviderOptions}
              value={form.memory_provider_id ? String(form.memory_provider_id) : ''}
              onchange={(v) => {
                form.memory_provider_id = v ? Number(v) : null;
              }}
            />
          </div>
          <div>
            <label for="cfg-mem-model" class="mb-1 block text-xs text-[var(--text-muted)]">
              记忆归纳模型覆盖（留空跟默认）
            </label>
            <input
              id="cfg-mem-model"
              type="text"
              bind:value={form.memory_model}
              placeholder="例如 gpt-4.1-mini / deepseek-chat"
              class="ui-input w-full px-2.5 py-2 font-mono text-xs"
            />
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3">
          <div>
            <label for="cfg-mbatch" class="mb-1 block text-xs text-[var(--text-muted)]">
              批量阈值 (条)
            </label>
            <input
              id="cfg-mbatch"
              type="number"
              min="4"
              max="50"
              bind:value={form.memory_batch_messages}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div>
            <label for="cfg-midle" class="mb-1 block text-xs text-[var(--text-muted)]">
              空闲归纳 (分钟)
            </label>
            <input
              id="cfg-midle"
              type="number"
              min="1"
              max="180"
              bind:value={form.memory_idle_minutes}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
        </div>

        <div class="ui-list text-xs">
          <div class="ui-list-row">
            <span class="text-[var(--text-secondary)]">历史深度召回（检索过往对话片段）</span>
            <Switch bind:checked={form.memory_recall_enabled} label="历史深度召回" />
          </div>
          <div class="ui-list-row">
            <span class="text-[var(--text-secondary)]">熟度与动态好感度</span>
            <Switch bind:checked={form.memory_familiarity_enabled} label="熟度与好感度" />
          </div>
          <div class="ui-list-row">
            <span class="text-[var(--text-secondary)]">夜间记忆反思（融合语气、提炼黑话与归档）</span>
            <Switch bind:checked={form.night_reflection_enabled} label="夜间记忆反思" />
          </div>
        </div>

        <!-- Co-located Image Gen & Quotas -->
        <div class="space-y-3 border-t border-[var(--border-subtle)] pt-3">
          <div class="ui-list text-xs">
            <div class="ui-list-row">
              <span class="font-medium text-[var(--text-primary)]">启用 AI 画图 / 改图</span>
              <Switch bind:checked={form.image_gen_enabled} label="启用画图改图" />
            </div>
          </div>
          <div class="grid grid-cols-2 gap-3 sm:grid-cols-4">
            <div class="sm:col-span-2">
              <label for="cfg-img-model" class="mb-1 block text-xs text-[var(--text-muted)]">
                生图 / 改图模型
              </label>
              <input
                id="cfg-img-model"
                type="text"
                bind:value={form.image_model}
                disabled={!form.image_gen_enabled}
                class="ui-input w-full px-2.5 py-1.5 font-mono text-xs"
              />
            </div>
            <div>
              <label for="cfg-ilim" class="mb-1 block text-xs text-[var(--text-muted)]">
                单人日生图上限
              </label>
              <input
                id="cfg-ilim"
                type="number"
                min="0"
                max="200"
                bind:value={form.daily_image_limit}
                disabled={!form.image_gen_enabled}
                class="ui-input w-full px-2.5 py-1.5 text-sm"
              />
            </div>
            <div>
              <label for="cfg-ulim" class="mb-1 block text-xs text-[var(--text-muted)]">
                单人日限 (轮, 0=不限)
              </label>
              <input
                id="cfg-ulim"
                type="number"
                min="0"
                max="2000"
                bind:value={form.daily_user_limit}
                class="ui-input w-full px-2.5 py-1.5 text-sm"
              />
            </div>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3 border-t border-[var(--border-subtle)] pt-3">
          <div>
            <label for="cfg-tlim" class="mb-1 block text-xs text-[var(--text-muted)]">
              全服日 Token 熔断 (0=不限)
            </label>
            <input
              id="cfg-tlim"
              type="number"
              min="0"
              step="10000"
              bind:value={form.daily_token_limit}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
          <div title="按优先级（重置 > 提醒 > 天气 > 惦记）控制每个会话每日主动推送条数，0=不限">
            <label for="cfg-plim" class="mb-1 block text-xs text-[var(--text-muted)]">
              主动推送日配额 (条/会话)
            </label>
            <input
              id="cfg-plim"
              type="number"
              min="0"
              max="50"
              bind:value={form.proactive_daily_limit}
              class="ui-input w-full px-2.5 py-1.5 text-sm"
            />
          </div>
        </div>
      </div>
    </section>

    <!-- Collapsible Advanced Capabilities: Embeddings, Voice (STT/TTS) & Custom Webhook Tools -->
    <section class="ui-panel overflow-hidden">
      <button
        type="button"
        aria-expanded={showAdvancedPanel}
        onclick={() => (showAdvancedPanel = !showAdvancedPanel)}
        class="flex w-full cursor-pointer items-center justify-between gap-3 px-5 py-4 text-left transition-colors hover:bg-[var(--bg-hover)]"
      >
        <div class="min-w-0">
          <div class="flex flex-wrap items-center gap-2">
            <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
              进阶能力（语义向量、语音与自定义工具）
            </h2>
            {#if form.tool_calling_enabled}
              <span class="ui-badge ui-badge-emerald rounded-full px-2 py-0.5 text-[11px]">工具已开</span>
            {/if}
            {#if form.voice_stt_enabled || form.voice_tts_enabled}
              <span class="ui-badge ui-badge-sky rounded-full px-2 py-0.5 text-[11px]">语音已开</span>
            {/if}
            {#if customTools.length > 0}
              <span class="ui-badge ui-badge-neutral rounded-full px-2 py-0.5 text-[11px]">
                {customTools.length} 个 Webhook
              </span>
            {/if}
          </div>
          <p class="mt-0.5 text-xs text-[var(--text-muted)]">
            按需展开配置；未启用时不产生额外模型调用
          </p>
        </div>
        <svg
          class="h-4 w-4 shrink-0 text-[var(--text-muted)] transition-transform duration-150 {showAdvancedPanel
            ? 'rotate-180'
            : ''}"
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

      {#if showAdvancedPanel}
        <div class="space-y-4 border-t border-[var(--border-subtle)] px-5 py-4">
          <!-- Lightweight Embedding Vector Recall -->
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <span class="mb-1 block text-xs text-[var(--text-muted)]">语义向量供应商</span>
              <CustomSelect
                ariaLabel="语义向量供应商"
                options={memProviderOptions}
                value={form.embedding_provider_id ? String(form.embedding_provider_id) : ''}
                onchange={(v) => {
                  form.embedding_provider_id = v ? Number(v) : null;
                }}
              />
            </div>
            <div>
              <label for="cfg-emb-model" class="mb-1 block text-xs text-[var(--text-muted)]">
                语义向量模型（留空则关闭）
              </label>
              <input
                id="cfg-emb-model"
                type="text"
                bind:value={form.embedding_model}
                placeholder="如 text-embedding-3-small / text-embedding-004"
                class="ui-input w-full px-2.5 py-2 font-mono text-xs"
              />
            </div>
          </div>

          <!-- Voice STT / TTS -->
          <div class="grid grid-cols-1 gap-3 border-t border-[var(--border-subtle)] pt-3.5 sm:grid-cols-2">
            <div class="ui-well space-y-2 p-3">
              <div class="flex items-center justify-between">
                <span class="text-xs font-medium text-[var(--text-primary)]">语音转文字 (STT)</span>
                <Switch bind:checked={form.voice_stt_enabled} label="启用 QQ 语音听写" />
              </div>
              <input
                type="text"
                bind:value={form.stt_model}
                disabled={!form.voice_stt_enabled}
                aria-label="STT 转写模型"
                placeholder="gpt-4o-mini-transcribe / whisper-1"
                class="ui-input w-full bg-[var(--bg-surface)] px-2.5 py-1.5 font-mono text-xs"
              />
            </div>
            <div class="ui-well space-y-2 p-3">
              <div class="flex items-center justify-between">
                <span class="text-xs font-medium text-[var(--text-primary)]">按需语音回复 (TTS)</span>
                <Switch bind:checked={form.voice_tts_enabled} label="启用按需 TTS 语音回复" />
              </div>
              <div class="grid grid-cols-2 gap-2">
                <input
                  type="text"
                  bind:value={form.tts_model}
                  disabled={!form.voice_tts_enabled}
                  aria-label="TTS 语音模型"
                  placeholder="gpt-4o-mini-tts"
                  class="ui-input w-full bg-[var(--bg-surface)] px-2 py-1.5 font-mono text-xs"
                />
                <input
                  type="text"
                  bind:value={form.tts_voice}
                  disabled={!form.voice_tts_enabled}
                  aria-label="TTS 音色"
                  placeholder="alloy"
                  class="ui-input w-full bg-[var(--bg-surface)] px-2 py-1.5 font-mono text-xs"
                />
              </div>
            </div>
          </div>

          <!-- Co-located Tool Calling Toggle + Custom Webhook Tools -->
          <div class="space-y-2.5 border-t border-[var(--border-subtle)] pt-3.5">
            <div class="ui-list text-xs">
              <div class="ui-list-row">
                <span class="font-medium text-[var(--text-primary)]">原生工具调用（天气 / 提醒 / 搜索 / 收藏）</span>
                <Switch bind:checked={form.tool_calling_enabled} label="原生工具调用" />
              </div>
            </div>
            <div class="flex items-center justify-between pt-1">
              <span class="text-xs font-medium text-[var(--text-secondary)]">
                自定义 HTTP Webhook 工具 ({customTools.length})
              </span>
              <span class="text-[11px] text-[var(--text-faint)]">供模型按需调用，内置内网安全防护</span>
            </div>
            {#if customTools.length > 0}
              <div class="ui-list text-xs">
                {#each customTools as t (t.id)}
                  <div class="ui-list-row">
                    <div class="min-w-0">
                      <div class="flex items-center gap-1.5">
                        <span class="font-mono font-semibold text-[var(--accent-text)]">{t.name}</span>
                        <span class="ui-badge ui-badge-sky px-1.5 py-0.5 text-[11px]">{t.method}</span>
                        <span class="truncate text-[var(--text-secondary)]">{t.description}</span>
                      </div>
                      <div class="mt-0.5 truncate font-mono text-[11px] text-[var(--text-faint)]">{t.url}</div>
                    </div>
                    <button
                      type="button"
                      onclick={() => handleDeleteCustomTool(t)}
                      class="ui-btn-danger shrink-0 px-2 py-1 text-[11px]"
                    >
                      删除
                    </button>
                  </div>
                {/each}
              </div>
            {/if}
            <form onsubmit={handleAddCustomTool} class="grid grid-cols-1 gap-2 sm:grid-cols-12">
              <input
                type="text"
                bind:value={toolName}
                aria-label="自定义工具名称"
                placeholder="工具名 (如 check_vps)"
                class="ui-input px-2.5 py-1.5 font-mono text-xs sm:col-span-3"
              />
              <div class="sm:col-span-2">
                <CustomSelect
                  size="sm"
                  ariaLabel="HTTP 请求方法"
                  options={[
                    { value: 'GET', label: 'GET' },
                    { value: 'POST', label: 'POST' },
                  ]}
                  value={toolMethod}
                  onchange={(v) => (toolMethod = v as 'GET' | 'POST')}
                />
              </div>
              <input
                type="text"
                bind:value={toolUrl}
                aria-label="Webhook 接口地址"
                placeholder="https://api.example.com/status"
                class="ui-input px-2.5 py-1.5 font-mono text-xs sm:col-span-7"
              />
              <input
                type="text"
                bind:value={toolDesc}
                aria-label="工具用途说明"
                placeholder="工具用途说明（模型据此判断何时调用）"
                class="ui-input px-2.5 py-1.5 text-xs sm:col-span-9"
              />
              <button
                type="submit"
                disabled={toolSaving || !toolName.trim() || !toolDesc.trim() || !toolUrl.trim()}
                class="ui-btn-accent-soft px-3 py-1.5 text-xs sm:col-span-3"
              >
                <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                  <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
                </svg>
                <span>{toolSaving ? '添加中…' : '添加工具'}</span>
              </button>
            </form>
          </div>
        </div>
      {/if}
    </section>

    <!-- Single Unified Sticky Save Bar -->
    <div
      class="sticky bottom-3 z-20 flex items-center justify-between gap-3 rounded-2xl px-4 py-2.5 transition-all duration-150 {formDirty
        ? 'bg-[var(--bg-elevated)]'
        : 'ui-panel'}"
      style={formDirty ? 'box-shadow: var(--shadow-float);' : ''}
    >
      <div class="flex items-center gap-2 text-xs">
        {#if formDirty}
          <span class="h-2 w-2 rounded-full bg-[var(--tone-amber-text)]"></span>
          <span class="font-medium text-[var(--text-primary)]">有未保存的设置更改</span>
        {:else}
          <span class="text-[var(--text-muted)]">所有聊天配置均已同步</span>
        {/if}
      </div>
      <div class="flex items-center gap-2">
        {#if formDirty}
          <button
            type="button"
            disabled={saving}
            onclick={handleDiscardSettings}
            class="ui-btn-ghost px-3 py-1.5 text-xs"
          >
            放弃更改
          </button>
        {/if}
        <button
          type="button"
          disabled={saving || !formDirty}
          onclick={handleSaveSettings}
          class="{formDirty ? 'ui-btn-primary' : 'ui-btn-secondary'} px-4 py-1.5 text-xs"
        >
          {saving ? '保存中…' : formDirty ? '保存设置' : '已同步'}
        </button>
      </div>
    </div>
  </div>

  <!-- Right: Sticky Live Playground -->
  <section class="ui-panel flex h-[640px] flex-col overflow-hidden lg:sticky lg:top-16 lg:col-span-5 lg:h-[calc(100vh-5.5rem)] lg:min-h-[540px]">
    <div class="flex items-center justify-between border-b border-[var(--border-subtle)] bg-[var(--bg-surface-2)] px-4 py-3">
      <div>
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          实时对话演练场
        </h2>
        <p class="text-[11px] text-[var(--text-muted)]">
          独立演练会话，支持发图、多气泡与表情包测试
        </p>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          disabled={pgLoading || pgSending || pgClearing}
          onclick={() => loadPlayground()}
          class="ui-btn-secondary px-2.5 py-1 text-xs"
        >
          {pgLoading ? '加载中…' : '刷新'}
        </button>
        <button
          type="button"
          disabled={pgSending || pgClearing}
          onclick={handleClearPlayground}
          class="ui-btn-danger px-2.5 py-1 text-xs"
        >
          {pgClearing ? '清空中…' : '清空'}
        </button>
      </div>
    </div>

    <div bind:this={pgScrollEl} class="flex-1 space-y-3 overflow-y-auto p-4">
      {#if pgMessages.length === 0}
        <div class="flex h-full flex-col items-center justify-center gap-2 text-center text-xs text-[var(--text-muted)]">
          <div class="flex h-10 w-10 items-center justify-center rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-recessed)] text-[var(--text-faint)]">
            <svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
            </svg>
          </div>
          <p class="max-w-[240px] leading-relaxed">
            发送一句日常消息或传一张图，实时测试坤坤的人设、多气泡与表情包效果
          </p>
        </div>
      {:else}
        {#each pgMessages as m (m.clientKey)}
          {@const inlineMemeIds = m.role === 'assistant' ? extractMemeIds(m.content) : []}
          {@const memeIds = m.meme_id && !inlineMemeIds.includes(m.meme_id) ? [...inlineMemeIds, m.meme_id] : inlineMemeIds}
          <div class="flex flex-col {m.role === 'user' ? 'items-end' : 'items-start'}">
            <div
              class="max-w-[85%] whitespace-pre-wrap break-words rounded-2xl px-3.5 py-2 text-[13.5px] leading-relaxed {m.role === 'user'
                ? 'rounded-br-md'
                : 'rounded-bl-md'}"
              style={m.role === 'user'
                ? 'background-color: var(--accent); color: var(--accent-fg);'
                : 'background-color: var(--bg-bubble-bot); color: var(--text-primary);'}
            >
              {m.content}
              {#each memeIds as mid (mid)}
                <img
                  src={`/api/memes/${mid}/file`}
                  alt={`表情包 #${mid}`}
                  loading="lazy"
                  decoding="async"
                  class="mt-2 max-h-36 rounded-lg border border-[var(--border-subtle)]"
                />
              {/each}
              {#if m.image_data_url}
                <img
                  src={m.image_data_url}
                  alt="生成的图片或在线表情包"
                  loading="lazy"
                  decoding="async"
                  class="mt-2 max-h-48 rounded-lg border border-[var(--border-subtle)]"
                />
              {/if}
            </div>
            {#if m.model}
              <span class="mt-1 px-1 text-[11px] text-[var(--text-faint)]">
                {m.provider_name} / {m.model}
              </span>
            {/if}
          </div>
        {/each}
      {/if}
    </div>

    <form
      onsubmit={handleSendPlayground}
      class="border-t border-[var(--border-subtle)] bg-[var(--bg-surface-2)] p-3"
    >
      {#if pgImages.length > 0}
        <div class="mb-2 flex flex-wrap gap-2">
          {#each pgImages as img, i (i)}
            <div class="relative">
              <img
                src={img.data_url}
                alt={img.filename}
                decoding="async"
                class="h-12 w-12 rounded-lg border border-[var(--border-default)] object-cover"
              />
              <button
                type="button"
                aria-label="移除图片"
                onclick={() => (pgImages = pgImages.filter((_, j) => j !== i))}
                class="absolute -right-1.5 -top-1.5 flex h-5 w-5 cursor-pointer items-center justify-center rounded-full bg-[var(--danger-solid)] text-white"
              >
                <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                  <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                </svg>
              </button>
            </div>
          {/each}
        </div>
      {/if}
      <div class="flex items-center gap-2">
        <label
          class="ui-btn-secondary px-2.5 py-2 text-xs focus-within:outline-2 focus-within:outline-offset-2 focus-within:outline-[var(--focus-ring)]"
          title="添加图片（最多 4 张）"
        >
          <svg class="h-4 w-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <rect width="18" height="18" x="3" y="3" rx="2" ry="2" />
            <circle cx="9" cy="9" r="2" />
            <path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" />
          </svg>
          <span>图片</span>
          <input type="file" accept="image/*" multiple class="sr-only" onchange={onPickImages} />
        </label>
        <input
          type="text"
          bind:value={pgInput}
          aria-label="演练场输入消息"
          placeholder="和坤坤聊两句…"
          class="ui-input flex-1 px-3 py-2 text-sm"
        />
        <button
          type="submit"
          disabled={pgSending || pgClearing || (!pgInput.trim() && pgImages.length === 0)}
          class="ui-btn-primary px-4 py-2 text-xs"
        >
          {pgSending ? '思考中…' : '发送'}
        </button>
      </div>
    </form>
  </section>
</div>
