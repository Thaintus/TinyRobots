<script lang="ts">
  import { untrack } from 'svelte';
  import CustomSelect from './ui/CustomSelect.svelte';
  import MemoryDrawer from './MemoryDrawer.svelte';
  import {
    clearChatSession,
    fetchChatMessages,
    fetchChatSessions,
    isAbortError,
    updateSessionLabel,
  } from '../lib/api';
  import { copyText, extractMemeIds, sessionTypeBadge, shortId } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { ChatMessageItem, ChatSessionItem } from '../lib/types';

  let {
    historyVersion = 0,
    onplaygroundCleared,
  }: {
    historyVersion?: number;
    onplaygroundCleared?: () => void;
  } = $props();

  let sessions = $state<ChatSessionItem[]>([]);
  let totalMessages = $state(0);
  let sessionFilter = $state('');
  let selectedSessionKey = $state<string>('');

  let messages = $state<ChatMessageItem[]>([]);
  let msgTotal = $state(0);
  let hasMore = $state(false);
  let nextBeforeId = $state<number | null>(null);
  let searchQuery = $state('');
  let roleFilter = $state('');
  let loadingMsgs = $state(false);
  let msgReqSeq = 0;
  let msgCtrl: AbortController | null = null;
  let sessionReqSeq = 0;
  let pendingMsgReload = false;

  let editingLabel = $state(false);
  let labelDraft = $state('');

  const filteredSessions = $derived.by(() => {
    const q = sessionFilter.trim().toLowerCase();
    if (!q) return sessions;
    return sessions.filter(
      (s) =>
        s.session_key.toLowerCase().includes(q) ||
        s.label.toLowerCase().includes(q) ||
        s.target_id.toLowerCase().includes(q)
    );
  });

  const activeSession = $derived(
    sessions.find((s) => s.session_key === selectedSessionKey) ?? null
  );

  let destroyed = false;
  $effect(() => () => {
    destroyed = true;
  });

  function resetMessages() {
    messages = [];
    msgTotal = 0;
    hasMore = false;
    nextBeforeId = null;
  }

  async function loadSessions(forceReloadMsgs = false): Promise<boolean> {
    if (destroyed) return false;
    if (forceReloadMsgs) pendingMsgReload = true;
    const seq = ++sessionReqSeq;
    try {
      const res = await fetchChatSessions();
      if (destroyed || seq !== sessionReqSeq) return false;
      sessions = res.sessions;
      totalMessages = res.total_messages;
      let deselected = false;
      if (selectedSessionKey && !sessions.some((s) => s.session_key === selectedSessionKey)) {
        selectedSessionKey = '';
        editingLabel = false;
        resetMessages();
        deselected = true;
      }
      if (pendingMsgReload || deselected) {
        pendingMsgReload = false;
        void loadMessages(false);
      }
      return true;
    } catch (err) {
      if (destroyed || seq !== sessionReqSeq) return false;
      pendingMsgReload = false;
      toast.error(err instanceof Error ? err.message : '加载会话列表失败');
      return false;
    }
  }

  function handleMemoryChanged() {
    void loadSessions(false);
  }

  async function loadMessages(appendOlder = false) {
    if (destroyed) return;
    msgCtrl?.abort();
    const ctrl = new AbortController();
    msgCtrl = ctrl;
    const seq = ++msgReqSeq;
    loadingMsgs = true;
    try {
      const res = await fetchChatMessages(
        {
          session_key: selectedSessionKey || undefined,
          q: searchQuery.trim() || undefined,
          role: roleFilter || undefined,
          before_id: appendOlder && nextBeforeId ? nextBeforeId : undefined,
          limit: 100,
        },
        ctrl.signal
      );
      if (destroyed || seq !== msgReqSeq || ctrl.signal.aborted) return;
      if (appendOlder) {
        messages = [...res.messages, ...messages];
      } else {
        messages = res.messages;
      }
      msgTotal = res.total;
      hasMore = res.has_more;
      nextBeforeId = res.next_before_id;
    } catch (err) {
      if (destroyed || seq !== msgReqSeq || isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '加载聊天记录失败');
    } finally {
      if (seq === msgReqSeq && msgCtrl === ctrl) loadingMsgs = false;
    }
  }

  function refreshHistory() {
    if (!selectedSessionKey) {
      void loadSessions(false);
      void loadMessages(false);
      return;
    }
    void loadSessions(true);
  }

  $effect(() => {
    void historyVersion;
    untrack(() => {
      void refreshHistory();
    });
    return () => {
      msgCtrl?.abort();
    };
  });

  function selectSession(skey: string) {
    if (skey !== selectedSessionKey) {
      resetMessages();
    }
    selectedSessionKey = skey;
    editingLabel = false;
    void loadMessages(false);
  }

  function applySessionMemoryDelta(skey: string, delta: number) {
    sessions = sessions.map((s) =>
      s.session_key === skey ? { ...s, memory_count: Math.max(0, s.memory_count + delta) } : s
    );
  }

  async function handleSaveLabel() {
    if (!activeSession) return;
    const skey = activeSession.session_key;
    try {
      const res = await updateSessionLabel(skey, labelDraft);
      if (destroyed) return;
      if (selectedSessionKey === skey) {
        editingLabel = false;
      }
      sessions = sessions.map((s) =>
        s.session_key === skey ? { ...s, label: res.label } : s
      );
      messages = messages.map((m) =>
        m.session_key === skey ? { ...m, label: res.label } : m
      );
      toast.success('会话备注已更新');
    } catch (err) {
      if (destroyed) return;
      toast.error(err instanceof Error ? err.message : '保存备注失败');
    }
  }

  async function handleCopyId(id: string) {
    try {
      await copyText(id);
      toast.success('已复制会话 ID');
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '复制失败');
    }
  }

  async function handleClearSession() {
    const clearedKey = activeSession?.session_key ?? '';
    const label = activeSession
      ? activeSession.label || shortId(activeSession.target_id)
      : '全部会话';
    if (!confirm(`确定清空「${label}」的对话记录吗？（L1/L2 长期记忆与好感度将保留）`)) return;
    try {
      const res = await clearChatSession(clearedKey || undefined);
      if (destroyed) return;
      toast.success(`已清空 ${res.deleted} 条记录`);
      if (!clearedKey || clearedKey === 'web:playground') {
        onplaygroundCleared?.();
      }
      await loadSessions(true);
    } catch (err) {
      if (destroyed) return;
      toast.error(err instanceof Error ? err.message : '清空失败');
    }
  }
</script>

<div class="space-y-4">
  <!-- Top search bar -->
  <div class="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 px-4 py-3">
    <div>
      <h2 class="text-sm font-semibold text-slate-100">对话记录与记忆管理</h2>
      <p class="text-xs text-slate-400">
        共 {sessions.length} 个会话 · {totalMessages} 条消息（单会话最多保留 2000 条）
      </p>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <input
        type="text"
        bind:value={searchQuery}
        onkeydown={(e) => {
          if (e.key === 'Enter') void loadMessages(false);
        }}
        placeholder="搜索聊天内容…"
        class="w-48 rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-1.5 text-xs text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
      />
      <div class="w-28">
        <CustomSelect
          size="sm"
          options={[
            { value: '', label: '全部消息' },
            { value: 'user', label: '仅对方' },
            { value: 'assistant', label: '仅坤坤' },
          ]}
          value={roleFilter}
          onchange={(v) => {
            roleFilter = v;
            void loadMessages(false);
          }}
        />
      </div>
      <button
        type="button"
        onclick={() => void refreshHistory()}
        class="rounded-lg border border-slate-700 bg-slate-800/80 px-3 py-1.5 text-xs text-slate-200 hover:bg-slate-700"
      >
        刷新记录
      </button>
    </div>
  </div>

  <!-- Two-column layout -->
  <div class="grid grid-cols-1 gap-4 lg:grid-cols-12">
    <!-- Left Sidebar: Sessions -->
    <aside class="flex max-h-64 flex-col rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 lg:col-span-4 lg:max-h-[760px]">
      <div class="border-b border-slate-800 p-3">
        <input
          type="text"
          bind:value={sessionFilter}
          placeholder="筛选 OpenID / 备注…"
          class="w-full rounded-lg border border-slate-700/80 bg-[#09101f] px-3 py-1.5 text-xs text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
        />
      </div>

      <div class="flex-1 space-y-1.5 overflow-y-auto p-2.5">
        <button
          type="button"
          onclick={() => selectSession('')}
          class="w-full rounded-xl border p-2.5 text-left transition {selectedSessionKey === ''
            ? 'border-emerald-500/50 bg-emerald-500/10'
            : 'border-transparent bg-[#09101f]/70 hover:border-slate-700'}"
        >
          <div class="flex items-center justify-between">
            <span class="text-xs font-semibold text-slate-100">全部会话</span>
            <span class="rounded-full bg-slate-800 px-2 py-0.5 text-[11px] text-slate-300">
              {totalMessages}
            </span>
          </div>
          <p class="mt-1 text-[11px] text-slate-400">按时间顺序合并查看所有用户对话</p>
        </button>

        {#each filteredSessions as s (s.session_key)}
          {@const badge = sessionTypeBadge(s.session_type)}
          <button
            type="button"
            onclick={() => selectSession(s.session_key)}
            class="w-full rounded-xl border p-2.5 text-left transition {selectedSessionKey === s.session_key
              ? 'border-emerald-500/50 bg-emerald-500/10'
              : 'border-slate-800/60 bg-[#09101f]/70 hover:border-slate-700'}"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="shrink-0 rounded border px-1.5 py-0.5 text-[10px] {badge.cls}">
                  {badge.label}
                </span>
                <span class="truncate text-xs font-medium text-slate-100">
                  {s.label || shortId(s.target_id)}
                </span>
              </div>
              <span class="shrink-0 rounded-full bg-slate-800 px-1.5 py-0.5 text-[10px] text-slate-300">
                {s.message_count}
              </span>
            </div>
            <p class="mt-1.5 truncate text-[11px] text-slate-400">
              {s.last_role === 'assistant' ? '坤坤: ' : ''}{s.last_preview}
            </p>
            <div class="mt-1 flex items-center justify-between text-[10px] text-slate-500">
              <span>问 {s.user_count} / 答 {s.assistant_count}{s.memory_count > 0 ? ` · 记 ${s.memory_count}` : ''}</span>
              <span>{s.last_message_local.slice(5, 16)}</span>
            </div>
          </button>
        {/each}
      </div>
    </aside>

    <!-- Right Main Panel -->
    <div class="flex max-h-[760px] flex-col rounded-2xl border border-slate-800/80 bg-[#0d1629]/90 lg:col-span-8">
      <!-- Session Header -->
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-slate-800 px-4 py-3">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          {#if activeSession}
            {@const badge = sessionTypeBadge(activeSession.session_type)}
            <span class="rounded border px-2 py-0.5 text-[11px] {badge.cls}">{badge.label}</span>
            {#if editingLabel}
              <input
                type="text"
                bind:value={labelDraft}
                placeholder="输入好友备注名"
                class="w-36 rounded-md border border-emerald-500/60 bg-[#09101f] px-2 py-0.5 text-xs text-slate-100"
              />
              <button
                type="button"
                onclick={handleSaveLabel}
                class="rounded bg-emerald-500 px-2 py-0.5 text-xs font-semibold text-slate-950"
              >
                保存
              </button>
              <button
                type="button"
                onclick={() => (editingLabel = false)}
                class="text-xs text-slate-400"
              >
                取消
              </button>
            {:else}
              <span class="font-semibold text-slate-100">
                {activeSession.label || shortId(activeSession.target_id)}
              </span>
              <span class="truncate font-mono text-[11px] text-slate-500">
                {activeSession.target_id}
              </span>
              <button
                type="button"
                onclick={() => {
                  labelDraft = activeSession.label;
                  editingLabel = true;
                }}
                class="text-xs text-slate-400 hover:text-emerald-300"
              >
                改备注
              </button>
              <button
                type="button"
                onclick={() => handleCopyId(activeSession.session_key)}
                class="text-xs text-slate-400 hover:text-sky-300"
              >
                复制 ID
              </button>
            {/if}
          {:else}
            <span class="font-semibold text-slate-100">全部会话消息</span>
          {/if}
          <span class="text-xs text-slate-500">已显示 {messages.length} / {msgTotal} 条</span>
        </div>

        <button
          type="button"
          onclick={handleClearSession}
          class="rounded-lg border border-rose-500/30 bg-rose-500/10 px-3 py-1 text-xs text-rose-300 hover:bg-rose-500/20"
        >
          {activeSession ? '清空此会话' : '清空全部'}
        </button>
      </div>

      <!-- Memory Drawer (single session) -->
      {#if activeSession}
        {@const skey = activeSession?.session_key ?? ''}
        <div class="border-b border-slate-800/80 p-3">
          {#key skey}
            <MemoryDrawer
              sessionKey={skey}
              onmemoryDelta={applySessionMemoryDelta}
              onchanged={handleMemoryChanged}
            />
          {/key}
        </div>
      {/if}

      <!-- Message Stream -->
      <div class="flex-1 space-y-3 overflow-y-auto p-4">
        {#if hasMore}
          <div class="text-center">
            <button
              type="button"
              disabled={loadingMsgs}
              onclick={() => loadMessages(true)}
              class="rounded-lg border border-slate-700 bg-slate-800/80 px-3.5 py-1 text-xs text-slate-300 hover:bg-slate-700"
            >
              {loadingMsgs ? '加载中…' : '加载更早的消息'}
            </button>
          </div>
        {/if}

        {#if messages.length === 0}
          <div class="py-14 text-center text-xs text-slate-500">
            {loadingMsgs ? '正在加载记录…' : '暂无匹配的聊天记录'}
          </div>
        {:else}
          {#each messages as m (m.id)}
            {@const memeIds = m.role === 'assistant' ? extractMemeIds(m.content) : []}
            <div class="cv-msg-row flex flex-col {m.role === 'user' ? 'items-end' : 'items-start'}">
              {#if !activeSession}
                <span class="mb-1 text-[10px] text-slate-500">
                  {m.label || shortId(m.target_id)} · {m.created_local}
                </span>
              {/if}
              <div
                class="max-w-[82%] whitespace-pre-wrap break-words rounded-2xl px-3.5 py-2 text-sm leading-relaxed {m.role === 'user'
                  ? 'bg-emerald-500 text-slate-950'
                  : 'border border-slate-700/70 bg-[#142038] text-slate-100'}"
              >
                {m.content}
                {#each memeIds as mid (mid)}
                  <img
                    src={`/api/memes/${mid}/file`}
                    alt={`表情包 #${mid}`}
                    loading="lazy"
                    decoding="async"
                    class="mt-2 max-h-40 rounded-lg border border-slate-700/70"
                  />
                {/each}
              </div>
              <span class="mt-1 text-[10px] text-slate-500">
                {m.time_local}{#if m.model} · {m.provider_name} / {m.model}{/if}
              </span>
            </div>
          {/each}
        {/if}
      </div>
    </div>
  </div>
</div>
