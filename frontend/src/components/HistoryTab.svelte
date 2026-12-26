<script lang="ts">
  import { tick, untrack } from 'svelte';
  import MemoryDrawer from './MemoryDrawer.svelte';
  import Modal from './ui/Modal.svelte';
  import {
    clearChatSession,
    deleteBookmark,
    fetchBookmarks,
    fetchChatMessages,
    fetchChatSessions,
    isAbortError,
    updateSessionLabel,
  } from '../lib/api';
  import { copyText, extractMemeIds, safeExternalUrl, sessionTypeBadge, shortId } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { BookmarkItem, ChatMessageItem, ChatSessionItem } from '../lib/types';

  let {
    active = true,
    historyVersion = 0,
    onplaygroundCleared,
  }: {
    active?: boolean;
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

  let streamEl = $state<HTMLDivElement | null>(null);
  let showScrollBottom = $state(false);
  let pendingScrollBottom = false;

  // Read-Later Bookmarks Modal (Item 6)
  let bookmarksOpen = $state(false);
  let bookmarks = $state<BookmarkItem[]>([]);
  let bmQuery = $state('');
  let bmLoading = $state(false);
  let bmReqSeq = 0;
  let bmCtrl: AbortController | null = null;

  async function loadBookmarks() {
    bmCtrl?.abort();
    const ctrl = new AbortController();
    bmCtrl = ctrl;
    const seq = ++bmReqSeq;
    bmLoading = true;
    try {
      const res = await fetchBookmarks(
        selectedSessionKey || undefined,
        bmQuery.trim() || undefined,
        ctrl.signal
      );
      if (destroyed || seq !== bmReqSeq || ctrl.signal.aborted) return;
      bookmarks = res.bookmarks;
    } catch (err) {
      if (destroyed || seq !== bmReqSeq || isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '加载收藏夹失败');
    } finally {
      if (seq === bmReqSeq && bmCtrl === ctrl) bmLoading = false;
    }
  }

  function closeBookmarks() {
    bookmarksOpen = false;
    bmCtrl?.abort();
    bmCtrl = null;
    bmLoading = false;
  }

  function resetBookmarksState() {
    closeBookmarks();
    bmQuery = '';
    bookmarks = [];
  }

  function openBookmarks() {
    bookmarksOpen = true;
    void loadBookmarks();
  }

  async function handleDeleteBookmark(id: number) {
    try {
      await deleteBookmark(id);
      bookmarks = bookmarks.filter((b) => b.id !== id);
      toast.success('已删除收藏');
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除收藏失败');
    }
  }

  const ROLE_FILTERS: { value: string; label: string }[] = [
    { value: '', label: '全部' },
    { value: 'user', label: '对方' },
    { value: 'assistant', label: '坤坤' },
  ];

  function msgDateDay(createdLocal: string): string {
    return createdLocal.length >= 10 ? createdLocal.slice(0, 10) : '';
  }

  function handleStreamScroll() {
    if (!streamEl) return;
    const distFromBottom = streamEl.scrollHeight - streamEl.scrollTop - streamEl.clientHeight;
    showScrollBottom = distFromBottom > 180;
  }

  function scrollToBottom(smooth = true) {
    if (!streamEl) return;
    streamEl.scrollTo({ top: streamEl.scrollHeight, behavior: smooth ? 'smooth' : 'auto' });
    showScrollBottom = false;
  }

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
    msgCtrl?.abort();
    bmCtrl?.abort();
  });

  function resetMessages() {
    messages = [];
    msgTotal = 0;
    hasMore = false;
    nextBeforeId = null;
    showScrollBottom = false;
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
        resetBookmarksState();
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
      const prevHeight = appendOlder ? (streamEl?.scrollHeight ?? 0) : 0;
      const prevTop = appendOlder ? (streamEl?.scrollTop ?? 0) : 0;
      if (appendOlder) {
        messages = [...res.messages, ...messages];
      } else {
        messages = res.messages;
      }
      msgTotal = res.total;
      hasMore = res.has_more;
      nextBeforeId = res.next_before_id;
      if (appendOlder) {
        void tick().then(() => {
          if (streamEl && !destroyed) {
            streamEl.scrollTop = prevTop + (streamEl.scrollHeight - prevHeight);
          }
        });
      } else if (streamEl && streamEl.clientHeight > 0) {
        pendingScrollBottom = false;
        void tick().then(() => {
          if (streamEl && !destroyed) {
            streamEl.scrollTop = streamEl.scrollHeight;
            showScrollBottom = false;
          }
        });
      } else {
        pendingScrollBottom = true;
      }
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

  let lastLoadedHistoryVersion = -1;

  $effect(() => {
    const ver = historyVersion;
    if (!active) return;
    if (lastLoadedHistoryVersion === ver) return;
    lastLoadedHistoryVersion = ver;
    untrack(() => {
      void refreshHistory();
    });
  });

  $effect(() => {
    if (active && pendingScrollBottom) {
      pendingScrollBottom = false;
      void tick().then(() => {
        if (streamEl && !destroyed) {
          streamEl.scrollTop = streamEl.scrollHeight;
          showScrollBottom = false;
        }
      });
    }
  });

  function selectSession(skey: string) {
    if (skey !== selectedSessionKey) {
      resetMessages();
      resetBookmarksState();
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

<!-- Unified Master-Detail Split-Pane Workspace (side-by-side from md / 768px) -->
<section
  class="ui-panel grid grid-cols-1 overflow-hidden md:h-[calc(100vh-11.2rem)] md:min-h-[540px] md:max-h-[860px] md:grid-cols-[268px_minmax(0,1fr)] lg:grid-cols-[304px_minmax(0,1fr)]"
>
  <!-- Left Sidebar: Sessions -->
  <aside class="flex min-h-0 flex-col border-b border-[var(--border-subtle)] bg-[var(--bg-recessed)] md:border-b-0 md:border-r">
    <div class="flex items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-3.5 py-2.5">
      <div class="min-w-0">
        <h2 class="text-xs font-semibold text-[var(--text-primary)]">会话列表</h2>
        <p class="text-[10px] text-[var(--text-faint)]">
          {sessions.length} 个会话 · {totalMessages} 条消息
        </p>
      </div>
      <button
        type="button"
        onclick={() => void refreshHistory()}
        title="刷新会话与聊天记录"
        class="ui-btn-secondary px-2 py-1 text-[11px]"
      >
        <svg class="h-3 w-3" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M21 12a9 9 0 1 1-2.64-6.36L21 8" />
          <path d="M21 3v5h-5" />
        </svg>
        <span>刷新</span>
      </button>
    </div>

    <div class="border-b border-[var(--border-subtle)] p-2">
      <div class="relative">
        <input
          type="text"
          bind:value={sessionFilter}
          placeholder="筛选会话 / OpenID / 备注…"
          class="ui-input w-full bg-[var(--bg-surface)] py-1.5 pl-2.5 pr-7 text-xs"
        />
        {#if sessionFilter}
          <button
            type="button"
            onclick={() => (sessionFilter = '')}
            aria-label="清空会话筛选"
            class="ui-btn-ghost absolute right-1 top-1/2 -translate-y-1/2 rounded p-0.5"
          >
            <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
            </svg>
          </button>
        {/if}
      </div>
    </div>

    <div class="max-h-52 flex-1 space-y-1 overflow-y-auto p-2 md:max-h-none">
      <button
        type="button"
        onclick={() => selectSession('')}
        class="w-full cursor-pointer rounded-xl border px-2.5 py-2 text-left transition-colors duration-150 {selectedSessionKey === ''
          ? 'border-[var(--accent-border)] bg-[var(--bg-active-row)]'
          : 'border-transparent hover:border-[var(--border-subtle)] hover:bg-[var(--bg-surface)]'}"
      >
        <div class="flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <span class="ui-badge ui-badge-emerald px-1.5 py-0.5 text-[10px]">全部</span>
            <span class="text-xs font-semibold text-[var(--text-primary)]">全部会话</span>
          </div>
          <span class="ui-badge ui-badge-neutral rounded-full px-2 py-0.5 text-[10px]">
            {totalMessages}
          </span>
        </div>
        <p class="mt-1 truncate text-[11px] text-[var(--text-muted)]">按时间合并查看所有对话流</p>
      </button>

      {#each filteredSessions as s (s.session_key)}
        {@const badge = sessionTypeBadge(s.session_type)}
        {@const isSelected = selectedSessionKey === s.session_key}
        <button
          type="button"
          onclick={() => selectSession(s.session_key)}
          class="w-full cursor-pointer rounded-xl border px-2.5 py-2 text-left transition-colors duration-150 {isSelected
            ? 'border-[var(--accent-border)] bg-[var(--bg-active-row)]'
            : 'border-transparent hover:border-[var(--border-subtle)] hover:bg-[var(--bg-surface)]'}"
        >
          <div class="flex items-center justify-between gap-1.5">
            <div class="flex min-w-0 items-center gap-1.5">
              <span class="ui-badge shrink-0 px-1.5 py-0.5 text-[10px] leading-none {badge.cls}">
                {badge.label}
              </span>
              <span class="truncate text-xs font-semibold text-[var(--text-primary)]">
                {s.label || shortId(s.target_id)}
              </span>
            </div>
            <span class="shrink-0 text-[10px] tabular-nums text-[var(--text-faint)]">
              {s.last_message_local.slice(5, 16)}
            </span>
          </div>
          <p class="mt-1 truncate text-[11px] text-[var(--text-muted)]">
            {s.last_role === 'assistant' ? '坤坤: ' : ''}{s.last_preview}
          </p>
          <div class="mt-1.5 flex items-center justify-between gap-1 text-[10px] text-[var(--text-faint)]">
            <span>问 {s.user_count} · 答 {s.assistant_count}</span>
            <div class="flex items-center gap-1">
              {#if s.memory_count > 0}
                <span class="ui-badge ui-badge-emerald rounded-full px-1.5 py-0.5 text-[10px] leading-none">
                  记 {s.memory_count}
                </span>
              {/if}
              <span class="ui-badge ui-badge-neutral rounded-full px-1.5 py-0.5 text-[10px] leading-none">
                {s.message_count}
              </span>
            </div>
          </div>
        </button>
      {/each}
    </div>
  </aside>

  <!-- Right Main Panel -->
  <div class="relative flex min-h-[460px] min-w-0 flex-col bg-[var(--bg-surface)] md:min-h-0">
    <!-- Integrated Chat Header & Toolbar -->
    <div class="shrink-0 space-y-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface-2)] px-4 py-2.5">
      <!-- Row 1: Session Title + Actions -->
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="flex min-w-0 flex-wrap items-center gap-2">
          {#if activeSession}
            {@const badge = sessionTypeBadge(activeSession.session_type)}
            <span class="ui-badge shrink-0 px-1.5 py-0.5 text-[10px] {badge.cls}">{badge.label}</span>
            {#if editingLabel}
              <input
                type="text"
                bind:value={labelDraft}
                onkeydown={(e) => {
                  if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229) {
                    e.preventDefault();
                    void handleSaveLabel();
                  } else if (e.key === 'Escape') {
                    editingLabel = false;
                  }
                }}
                placeholder="输入好友备注名"
                class="ui-input w-36 px-2 py-0.5 text-xs"
              />
              <button
                type="button"
                onclick={handleSaveLabel}
                class="ui-btn-primary px-2.5 py-0.5 text-[11px]"
              >
                保存
              </button>
              <button
                type="button"
                onclick={() => (editingLabel = false)}
                class="ui-btn-ghost px-1.5 py-0.5 text-[11px]"
              >
                取消
              </button>
            {:else}
              <span class="truncate text-sm font-semibold text-[var(--text-primary)]">
                {activeSession.label || shortId(activeSession.target_id)}
              </span>
              <button
                type="button"
                onclick={() => handleCopyId(activeSession.session_key)}
                title={`点击复制完整 ID：${activeSession.session_key}`}
                class="ui-badge ui-badge-neutral cursor-pointer px-1.5 py-0.5 font-mono text-[10px] transition-colors hover:border-[var(--tone-sky-border)] hover:text-[var(--tone-sky-text)]"
              >
                {shortId(activeSession.target_id)}
              </button>
              <button
                type="button"
                onclick={() => {
                  labelDraft = activeSession.label;
                  editingLabel = true;
                }}
                class="cursor-pointer text-[11px] text-[var(--text-muted)] transition-colors hover:text-[var(--accent-text)]"
              >
                改备注
              </button>
            {/if}
          {:else}
            <span class="text-sm font-semibold text-[var(--text-primary)]">全部会话消息</span>
          {/if}
          <span class="text-[11px] text-[var(--text-faint)]">
            {messages.length} / {msgTotal} 条
          </span>
        </div>

        <div class="flex shrink-0 items-center gap-1.5">
          <button
            type="button"
            onclick={openBookmarks}
            class="ui-btn-secondary px-2.5 py-1 text-[11px]"
          >
            稍后看收藏
          </button>
          <button
            type="button"
            onclick={handleClearSession}
            class="ui-btn-danger px-2.5 py-1 text-[11px]"
          >
            {activeSession ? '清空此会话' : '清空全部'}
          </button>
        </div>
      </div>

      <!-- Row 2: Search + Instant Segmented Role Filter -->
      <div class="flex flex-wrap items-center gap-2">
        <div class="relative min-w-[160px] flex-1">
          <svg
            class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--text-faint)]"
            viewBox="0 0 20 20"
            fill="currentColor"
            aria-hidden="true"
          >
            <path
              fill-rule="evenodd"
              d="M9 3.5a5.5 5.5 0 100 11 5.5 5.5 0 000-11zM2 9a7 7 0 1112.452 4.391l3.328 3.329a.75.75 0 11-1.06 1.06l-3.329-3.328A7 7 0 012 9z"
              clip-rule="evenodd"
            />
          </svg>
          <input
            type="text"
            bind:value={searchQuery}
            onkeydown={(e) => {
              if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229) {
                e.preventDefault();
                void loadMessages(false);
              }
            }}
            placeholder="搜索聊天内容（回车查找）…"
            class="ui-input w-full py-1.5 pl-8 pr-14 text-xs"
          />
          {#if searchQuery}
            <button
              type="button"
              onclick={() => {
                searchQuery = '';
                void loadMessages(false);
              }}
              aria-label="清空搜索"
              class="ui-btn-ghost absolute right-10 top-1/2 -translate-y-1/2 rounded p-0.5"
            >
              <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
              </svg>
            </button>
          {/if}
          <button
            type="button"
            onclick={() => void loadMessages(false)}
            class="ui-btn-secondary absolute right-1 top-1/2 -translate-y-1/2 px-2 py-0.5 text-[10px]"
          >
            搜
          </button>
        </div>

        <div
          class="inline-flex rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-recessed)] p-0.5"
          role="group"
          aria-label="按发言角色筛选"
        >
          {#each ROLE_FILTERS as opt (opt.value)}
            <button
              type="button"
              onclick={() => {
                if (roleFilter === opt.value) return;
                roleFilter = opt.value;
                void loadMessages(false);
              }}
              class="cursor-pointer rounded-md px-2.5 py-1 text-[11px] font-medium transition-all duration-150 {roleFilter === opt.value
                ? 'bg-[var(--bg-surface)] text-[var(--accent-text)] shadow-xs ring-1 ring-[var(--accent-border)]'
                : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'}"
            >
              {opt.label}
            </button>
          {/each}
        </div>
      </div>
    </div>

    <!-- Collapsible Memory Drawer (single session; compact 1-line bar by default) -->
    {#if activeSession}
      {@const skey = activeSession?.session_key ?? ''}
      <div class="shrink-0 border-b border-[var(--border-subtle)] px-3.5 py-2">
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
    <div
      bind:this={streamEl}
      onscroll={handleStreamScroll}
      class="flex-1 space-y-2.5 overflow-y-auto px-4 py-3"
    >
      {#if hasMore}
        <div class="pb-1 text-center">
          <button
            type="button"
            disabled={loadingMsgs}
            onclick={() => loadMessages(true)}
            class="ui-btn-secondary rounded-full px-3.5 py-1 text-[11px]"
          >
            <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M10 17a.75.75 0 01-.75-.75V5.612L5.29 9.77a.75.75 0 01-1.08-1.04l5.25-5.5a.75.75 0 011.08 0l5.25 5.5a.75.75 0 11-1.08 1.04l-3.96-4.158V16.25A.75.75 0 0110 17z"
                clip-rule="evenodd"
              />
            </svg>
            <span>{loadingMsgs ? '正在加载更早消息…' : '加载更早的消息'}</span>
          </button>
        </div>
      {/if}

      {#if messages.length === 0}
        <div class="py-20 text-center text-xs text-[var(--text-muted)]">
          {loadingMsgs ? '正在加载聊天记录…' : '暂无匹配的聊天记录'}
        </div>
      {:else}
        {#each messages as m, i (m.id)}
          {@const memeIds = m.role === 'assistant' ? extractMemeIds(m.content) : []}
          {@const day = m.date_local || msgDateDay(m.created_local)}
          {@const prevDay = i > 0 ? messages[i - 1].date_local || msgDateDay(messages[i - 1].created_local) : ''}
          {#if day && day !== prevDay}
            <div class="my-2.5 flex items-center justify-center">
              <span class="rounded-full border border-[var(--border-subtle)] bg-[var(--bg-recessed)] px-3 py-0.5 text-[10px] font-medium tabular-nums text-[var(--text-muted)]">
                {day}
              </span>
            </div>
          {/if}
          <div class="cv-msg-row flex flex-col {m.role === 'user' ? 'items-end' : 'items-start'}">
            {#if !activeSession}
              <div class="mb-1 flex items-center gap-1.5 text-[10px] text-[var(--text-faint)]">
                <button
                  type="button"
                  onclick={() => selectSession(m.session_key)}
                  title="点击只看此会话"
                  class="ui-badge ui-badge-neutral cursor-pointer px-1.5 py-0.5 font-medium transition-colors hover:border-[var(--accent-border)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent-text)]"
                >
                  {m.label || shortId(m.target_id)}
                </button>
                <span class="tabular-nums">{m.created_local || m.time_local}</span>
              </div>
            {/if}
            <div
              class="max-w-[84%] whitespace-pre-wrap break-words rounded-2xl px-3.5 py-2 text-[13.5px] leading-relaxed {m.role === 'user'
                ? 'rounded-br-md'
                : 'rounded-bl-md border border-[var(--border-subtle)]'}"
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
                  class="mt-2 max-h-40 rounded-lg border border-[var(--border-subtle)]"
                />
              {/each}
            </div>
            {#if activeSession || m.model}
              <div class="mt-0.5 flex flex-wrap items-center gap-1.5 px-1 text-[10px] tabular-nums text-[var(--text-faint)]">
                {#if activeSession}
                  <span>{m.created_local || m.time_local}</span>
                {/if}
                {#if activeSession && m.model}
                  <span aria-hidden="true">·</span>
                {/if}
                {#if m.model}
                  <span>{m.provider_name} / {m.model}</span>
                {/if}
              </div>
            {/if}
          </div>
        {/each}
      {/if}
    </div>

    {#if showScrollBottom}
      <button
        type="button"
        onclick={() => scrollToBottom(true)}
        class="ui-btn-accent-soft absolute bottom-4 right-4 z-10 rounded-full bg-[var(--bg-elevated)] px-3 py-1.5 text-xs backdrop-blur-md"
        style="box-shadow: var(--shadow-float);"
      >
        <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M10 3a.75.75 0 01.75.75v10.638l3.96-4.158a.75.75 0 111.08 1.04l-5.25 5.5a.75.75 0 01-1.08 0l-5.25-5.5a.75.75 0 111.08-1.04l3.96 4.158V3.75A.75.75 0 0110 3z"
            clip-rule="evenodd"
          />
        </svg>
        <span>回到最新</span>
      </button>
    {/if}
  </div>
</section>

<!-- Read-Later Bookmarks Modal (Item 6) -->
<Modal
  open={bookmarksOpen}
  title={activeSession ? `稍后看收藏 · ${activeSession.label || shortId(activeSession.target_id)}` : '全部稍后看收藏'}
  maxWidth="max-w-2xl"
  onclose={closeBookmarks}
>
  <div class="space-y-3 text-xs">
    <form
      onsubmit={(e) => {
        e.preventDefault();
        void loadBookmarks();
      }}
      class="flex items-center gap-2"
    >
      <input
        type="text"
        bind:value={bmQuery}
        placeholder="搜索收藏标题、要点或标签…"
        class="ui-input flex-1 px-3 py-1.5 text-xs"
      />
      <button type="submit" disabled={bmLoading} class="ui-btn-secondary px-3 py-1.5 text-xs">
        {bmLoading ? '搜索中…' : '检索'}
      </button>
    </form>

    {#if bookmarks.length === 0}
      <p class="py-8 text-center text-[var(--text-muted)]">
        {bmLoading ? '加载中…' : '暂无收藏链接（QQ 发 /bookmark <链接> 或聊天直接说“帮我收藏这个链接”即可存入）'}
      </p>
    {:else}
      <div class="max-h-96 space-y-2 overflow-y-auto">
        {#each bookmarks as bm (bm.id)}
          {@const href = safeExternalUrl(bm.url)}
          <div class="ui-well p-3">
            <div class="flex items-start justify-between gap-2">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5">
                  {#if href}
                    <a
                      {href}
                      target="_blank"
                      rel="noopener noreferrer"
                      class="font-semibold text-[var(--tone-sky-text)] hover:underline"
                    >
                      {bm.title || bm.url}
                    </a>
                  {:else}
                    <span class="font-semibold text-[var(--text-primary)]">{bm.title || bm.url}</span>
                  {/if}
                  {#if bm.tags}
                    <span class="ui-badge ui-badge-emerald px-1.5 py-0.5 text-[10px]">{bm.tags}</span>
                  {/if}
                </div>
                {#if bm.summary}
                  <p class="mt-1 leading-relaxed text-[var(--text-secondary)]">{bm.summary}</p>
                {/if}
                <div class="mt-1 text-[10px] text-[var(--text-faint)]">
                  #{bm.id} · {bm.label || bm.session_key} · {bm.updated_local}
                </div>
              </div>
              <button
                type="button"
                onclick={() => handleDeleteBookmark(bm.id)}
                class="ui-btn-danger shrink-0 px-2 py-0.5 text-[11px]"
              >
                删
              </button>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </div>
</Modal>
