<script lang="ts">
  import CustomSelect from './ui/CustomSelect.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    clearMemories,
    compactMemories,
    createMemory,
    curateMemories,
    deleteMemory,
    exportMemoriesMarkdown,
    fetchMemories,
    isAbortError,
    patchMemory,
    saveSessionNotes,
  } from '../lib/api';
  import { affinityBadgeClass, affinityTierInfo, copyText } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type { SessionFamiliarity, UserMemoryItem } from '../lib/types';

  let {
    sessionKey,
    onmemoryDelta,
    onchanged,
  }: {
    sessionKey: string;
    onmemoryDelta?: (sessionKey: string, delta: number) => void;
    onchanged?: () => void;
  } = $props();

  let loading = $state(false);
  let includeArchived = $state(false);
  let memories = $state<UserMemoryItem[]>([]);
  let familiarity = $state<SessionFamiliarity | null>(null);

  let newKind = $state<'fact' | 'episode'>('fact');
  let newFact = $state('');
  let newFollowUp = $state(false);

  let editingPersona = $state(false);
  let personaDraft = $state('');
  let editingSummary = $state(false);
  let summaryDraft = $state('');
  let editingAffinity = $state(false);
  let affinityDraft = $state(20);

  let editingMemId = $state<number | null>(null);
  let editingMemText = $state('');
  let editingMemDate = $state('');
  let checkinSaving = $state(false);
  let loadSeq = 0;
  let loadCtrl: AbortController | null = null;

  let curating = $state(false);
  let compacting = $state(false);
  let expanded = $state(false);
  let busyIds = $state<Record<number, boolean>>({});
  let destroyed = false;

  $effect(() => () => {
    destroyed = true;
  });

  function setRowBusy(id: number, busy: boolean) {
    if (busy) {
      busyIds = { ...busyIds, [id]: true };
    } else {
      const next = { ...busyIds };
      delete next[id];
      busyIds = next;
    }
  }

  const facts = $derived(memories.filter((m) => m.kind === 'fact'));
  const episodes = $derived(memories.filter((m) => m.kind === 'episode'));
  const liveAffPreview = $derived(affinityTierInfo(affinityDraft));

  function skipReasonLabel(reason: unknown, fallback: string): string {
    const r = String(reason || '').trim();
    switch (r) {
      case 'too_few_messages':
        return '新消息条数不足，暂无需处理';
      case 'busy':
        return '后台已有任务在处理中，请稍候';
      case 'no_provider':
        return '尚未配置可用的模型供应商';
      case 'cleared':
        return '会话记录已清空';
      case 'empty_summary':
        return '模型未返回有效摘要';
      case 'invalid':
        return '会话参数无效';
      default:
        return r || fallback;
    }
  }

  async function load() {
    if (destroyed || !sessionKey) return;
    const skey = sessionKey;
    loadCtrl?.abort();
    const ctrl = new AbortController();
    loadCtrl = ctrl;
    const seq = ++loadSeq;
    loading = true;
    try {
      const res = await fetchMemories(skey, includeArchived, ctrl.signal);
      if (destroyed || seq !== loadSeq || ctrl.signal.aborted) return;
      memories = res.memories;
      familiarity = res.familiarity;
      personaDraft = res.familiarity.persona_note;
      summaryDraft = res.familiarity.rolling_summary;
      affinityDraft = res.familiarity.affinity;
    } catch (err) {
      if (destroyed || seq !== loadSeq || isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '加载记忆失败');
    } finally {
      if (seq === loadSeq && loadCtrl === ctrl) loading = false;
    }
  }

  $effect(() => {
    void sessionKey;
    void includeArchived;
    editingPersona = false;
    editingSummary = false;
    editingAffinity = false;
    editingMemId = null;
    void load();
    return () => {
      loadCtrl?.abort();
    };
  });

  async function handleAdd(ev: SubmitEvent) {
    ev.preventDefault();
    if (!newFact.trim()) return;
    const skey = sessionKey;
    try {
      const res = await createMemory({
        session_key: skey,
        fact: newFact.trim(),
        kind: newKind,
        follow_up: newKind === 'episode' ? newFollowUp : false,
      });
      newFact = '';
      newFollowUp = false;
      const prev = memories.find((m) => m.id === res.memory.id);
      const isNewActive = !prev || prev.archived;
      const entersKindCap = isNewActive || prev.kind !== res.memory.kind;
      const activeKindCount = memories.filter(
        (m) => m.kind === res.memory.kind && !m.archived
      ).length;
      toast.success('已写入记忆');
      // When adding or converting a memory into a kind already at the 20/kind cap, backend evicts/archives the oldest row -> reload cleanly
      if (entersKindCap && activeKindCount >= 20) {
        await load();
        onchanged?.();
      } else {
        memories = prev
          ? memories.map((m) => (m.id === res.memory.id ? res.memory : m))
          : [res.memory, ...memories];
        if (isNewActive) {
          if (onmemoryDelta) onmemoryDelta(skey, 1);
          else onchanged?.();
        }
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '写入记忆失败');
    }
  }

  async function handleSaveEdit(m: UserMemoryItem) {
    if (!editingMemText.trim()) return;
    try {
      const patch: Record<string, unknown> = { fact: editingMemText.trim() };
      if (m.kind === 'episode') {
        patch.event_date = editingMemDate.trim();
      }
      const res = await patchMemory(m.id, patch);
      editingMemId = null;
      toast.success('已更新记忆');
      // If backend deduplicated into another existing row (id changed), reload cleanly so keyed {#each} never duplicates
      if (res.memory.id !== m.id) {
        await load();
        onchanged?.();
      } else {
        memories = memories.map((x) => (x.id === m.id ? res.memory : x));
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新失败');
    }
  }

  async function handleToggleArchived(m: UserMemoryItem) {
    if (busyIds[m.id]) return;
    const skey = sessionKey;
    setRowBusy(m.id, true);
    try {
      const nextArchived = !m.archived;
      const res = await patchMemory(m.id, { archived: nextArchived });
      const liveBefore = memories.find((x) => x.id === m.id);
      if (!includeArchived && res.memory.archived) {
        memories = memories.filter((x) => x.id !== m.id);
      } else {
        memories = memories.map((x) => (x.id === m.id ? res.memory : x));
      }
      toast.success(res.memory.archived ? '已归档该记忆' : '已恢复该记忆');
      if (liveBefore && liveBefore.archived !== res.memory.archived) {
        if (onmemoryDelta) onmemoryDelta(skey, res.memory.archived ? -1 : 1);
        else onchanged?.();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '归档状态切换失败');
    } finally {
      setRowBusy(m.id, false);
    }
  }

  async function handleToggleCheckin(next: boolean) {
    checkinSaving = true;
    try {
      await saveSessionNotes({ session_key: sessionKey, checkin_enabled: next });
      if (familiarity) {
        familiarity = { ...familiarity, checkin_enabled: next };
      }
      toast.success(next ? '已开启本会话主动惦记' : '已关闭本会话主动惦记');
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新主动惦记失败');
    } finally {
      checkinSaving = false;
    }
  }

  async function handleDeleteMem(id: number) {
    if (busyIds[id]) return;
    const skey = sessionKey;
    setRowBusy(id, true);
    try {
      await deleteMemory(id);
      const target = memories.find((x) => x.id === id);
      memories = memories.filter((x) => x.id !== id);
      if (target && !target.archived) {
        if (onmemoryDelta) onmemoryDelta(skey, -1);
        else onchanged?.();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败');
    } finally {
      setRowBusy(id, false);
    }
  }

  async function handleToggleFollowUp(m: UserMemoryItem) {
    if (busyIds[m.id]) return;
    setRowBusy(m.id, true);
    try {
      const res = await patchMemory(m.id, { follow_up: !m.follow_up });
      memories = memories.map((x) => (x.id === m.id ? res.memory : x));
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新状态失败');
    } finally {
      setRowBusy(m.id, false);
    }
  }

  async function handleCurate() {
    curating = true;
    try {
      const res = await curateMemories(sessionKey);
      if (res.skipped) {
        toast.info(`跳过归纳：${skipReasonLabel(res.reason, '暂无新消息')}`);
      } else {
        toast.success(
          `归纳完成：+${res.added_facts} 画像 / +${res.added_episodes} 日记 / 好感 ${Number(res.affinity_delta) >= 0 ? '+' : ''}${res.affinity_delta}`
        );
      }
      await load();
      onchanged?.();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '归纳失败');
    } finally {
      curating = false;
    }
  }

  async function handleCompact() {
    compacting = true;
    try {
      const res = await compactMemories(sessionKey);
      if (res.skipped) {
        toast.info(`跳过压缩：${skipReasonLabel(res.reason, '溢出消息不足')}`);
      } else {
        toast.success(`已压缩 ${res.processed_messages} 条前情摘要`);
      }
      await load();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '压缩失败');
    } finally {
      compacting = false;
    }
  }

  async function handleCopyMarkdown() {
    try {
      const res = await exportMemoriesMarkdown(sessionKey);
      await copyText(res.markdown);
      toast.success('已复制 Markdown 记忆档案到剪贴板');
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '复制失败');
    }
  }

  async function handleClearAll() {
    if (!confirm('确定清空此会话的 L1/L2 记忆词条吗？')) return;
    try {
      await clearMemories(sessionKey);
      toast.success('已清空记忆条目');
      await load();
      onchanged?.();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '清空失败');
    }
  }

  async function handleSaveNotes(patch: {
    persona_note?: string;
    rolling_summary?: string;
    reset_summary_cursor?: boolean;
    affinity?: number;
  }) {
    try {
      await saveSessionNotes({ session_key: sessionKey, ...patch });
      editingPersona = false;
      editingSummary = false;
      editingAffinity = false;
      toast.success('已保存会话印象与态度');
      await load();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存失败');
    }
  }
</script>

<div class="rounded-xl border border-slate-800/90 bg-[#0a1324] text-xs">
  <!-- Compact Always-Visible Summary Strip -->
  <div class="flex flex-wrap items-center justify-between gap-2 px-3 py-2">
    <div class="flex flex-wrap items-center gap-1.5">
      <button
        type="button"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
        class="inline-flex items-center gap-1.5 font-semibold text-slate-200 transition hover:text-emerald-300"
      >
        <svg
          class="h-3.5 w-3.5 text-slate-400 transition-transform {expanded ? 'rotate-90 text-emerald-400' : ''}"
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
        <span>熟人记忆</span>
      </button>
      <span class="rounded-full bg-slate-800 px-2 py-0.5 text-[11px] text-slate-300">
        {memories.length}
      </span>
      {#if familiarity}
        <span class="rounded-full border border-emerald-500/30 bg-emerald-500/15 px-2 py-0.5 text-[11px] text-emerald-300">
          {familiarity.label} ({familiarity.active_days}天 · {familiarity.total_user_turns}轮)
        </span>
        <button
          type="button"
          onclick={() => {
            if (!expanded) {
              if (familiarity) affinityDraft = familiarity.affinity;
              editingAffinity = true;
              expanded = true;
            } else {
              if (!editingAffinity && familiarity) {
                affinityDraft = familiarity.affinity;
              }
              editingAffinity = !editingAffinity;
            }
          }}
          class="rounded-full border px-2 py-0.5 text-[11px] transition hover:brightness-110 {affinityBadgeClass(
            familiarity.affinity_tier
          )}"
          title="点击手动调整好感度 (-50 ~ 100)"
        >
          {familiarity.affinity_label} · {familiarity.affinity}
        </button>
        {#if loading}
          <span class="text-[10px] text-slate-500">同步中…</span>
        {:else if familiarity.uncurated_count > 0}
          <span class="text-[11px] text-amber-300">待归纳 {familiarity.uncurated_count}</span>
        {:else}
          <span class="text-[11px] text-slate-500">已同步</span>
        {/if}
        <div
          class="inline-flex items-center gap-1.5 rounded-full border border-slate-700/70 bg-slate-900/80 px-2 py-0.5"
          title={familiarity.last_checkin_local ? `上次主动惦记：${familiarity.last_checkin_local}` : '开启后会对到期未完成的待跟进日记克制问候'}
        >
          <span class="text-[10px] text-slate-300">主动惦记</span>
          <Switch
            checked={Boolean(familiarity.checkin_enabled)}
            disabled={checkinSaving}
            label="切换主动惦记"
            onchange={handleToggleCheckin}
          />
        </div>
      {/if}
    </div>

    <div class="flex flex-wrap items-center gap-1.5">
      <button
        type="button"
        disabled={curating}
        onclick={handleCurate}
        class="rounded-lg border border-slate-700 bg-slate-800/80 px-2 py-1 text-[11px] text-slate-200 hover:border-emerald-500/50 hover:text-emerald-300 disabled:opacity-50"
      >
        {curating ? '归纳中…' : '立即归纳'}
      </button>
      {#if expanded}
        <button
          type="button"
          disabled={compacting}
          onclick={handleCompact}
          class="rounded-lg border border-slate-700 bg-slate-800/80 px-2 py-1 text-[11px] text-slate-200 hover:border-sky-500/50 hover:text-sky-300 disabled:opacity-50"
        >
          {compacting ? '压缩中…' : `压缩前情${familiarity?.overflow_count ? ` (${familiarity.overflow_count})` : ''}`}
        </button>
        <button
          type="button"
          onclick={handleCopyMarkdown}
          class="rounded-lg border border-slate-700 bg-slate-800/80 px-2 py-1 text-[11px] text-slate-300 hover:text-white"
        >
          复制 MD
        </button>
        <label class="ml-0.5 flex cursor-pointer items-center gap-1 text-[11px] text-slate-400">
          <input type="checkbox" bind:checked={includeArchived} />
          含归档
        </label>
        {#if memories.length > 0}
          <button
            type="button"
            onclick={handleClearAll}
            class="rounded-lg px-2 py-1 text-[11px] text-rose-400 hover:bg-rose-500/10"
          >
            清空
          </button>
        {/if}
      {/if}
      <button
        type="button"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
        class="rounded-lg border px-2.5 py-1 text-[11px] font-medium transition {expanded
          ? 'border-emerald-500/40 bg-emerald-500/15 text-emerald-300'
          : 'border-slate-700/80 bg-slate-800/60 text-slate-300 hover:border-slate-600 hover:text-slate-100'}"
      >
        {expanded ? '收起档案' : '展开档案'}
      </button>
    </div>
  </div>

  {#if expanded}
    <div class="max-h-72 space-y-3 overflow-y-auto border-t border-slate-800/80 p-3">

  <!-- Affinity Slider Editor -->
  {#if editingAffinity}
    <div class="flex flex-wrap items-center gap-3 rounded-lg border border-slate-700/70 bg-[#0d1629] px-3 py-2">
      <span class="text-slate-300">好感度：</span>
      <input type="range" min="-50" max="100" bind:value={affinityDraft} class="w-40" />
      <span class="rounded-full border px-2 py-0.5 text-[11px] {affinityBadgeClass(liveAffPreview.tier)}">
        {liveAffPreview.label} · {affinityDraft}
      </span>
      <button
        type="button"
        onclick={() => handleSaveNotes({ affinity: affinityDraft })}
        class="rounded-md bg-emerald-500 px-2.5 py-1 text-[11px] font-semibold text-slate-950"
      >
        保存
      </button>
      <button
        type="button"
        onclick={() => (editingAffinity = false)}
        class="text-[11px] text-slate-400 hover:text-slate-200"
      >
        取消
      </button>
    </div>
  {/if}

  <!-- Quick Add Memory -->
  <form onsubmit={handleAdd} class="flex flex-wrap items-center gap-2">
    <div class="w-24">
      <CustomSelect
        size="sm"
        options={[
          { value: 'fact', label: 'L1 画像' },
          { value: 'episode', label: 'L2 日记' },
        ]}
        value={newKind}
        onchange={(v) => (newKind = v as 'fact' | 'episode')}
      />
    </div>
    <input
      type="text"
      bind:value={newFact}
      placeholder="手动补充记忆（点击已有词条可编辑）"
      class="min-w-[12rem] flex-1 rounded-lg border border-slate-700/80 bg-[#09101f] px-2.5 py-1.5 text-xs text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
    />
    {#if newKind === 'episode'}
      <label class="flex cursor-pointer items-center gap-1 text-[11px] text-slate-300">
        <input type="checkbox" bind:checked={newFollowUp} />
        待跟进
      </label>
    {/if}
    <button
      type="submit"
      disabled={!newFact.trim()}
      class="rounded-lg border border-emerald-500/40 bg-emerald-500/15 px-3 py-1.5 text-xs font-medium text-emerald-300 hover:bg-emerald-500/25 disabled:opacity-50"
    >
      + 记住
    </button>
  </form>

  <!-- L1 Facts Chips -->
  {#if facts.length > 0}
    <div class="flex flex-wrap items-center gap-1.5">
      <span class="text-[11px] text-slate-400">画像：</span>
      {#each facts as m (m.id)}
        {#if editingMemId === m.id}
          <div class="flex items-center gap-1">
            <input
              type="text"
              bind:value={editingMemText}
              class="w-44 rounded-md border border-emerald-500/60 bg-[#09101f] px-2 py-0.5 text-xs text-slate-100"
            />
            <button
              type="button"
              onclick={() => handleSaveEdit(m)}
              class="rounded bg-emerald-500 px-1.5 py-0.5 text-[11px] font-medium text-slate-950"
            >
              存
            </button>
            <button
              type="button"
              onclick={() => (editingMemId = null)}
              class="text-slate-400 hover:text-slate-200"
            >
              ✕
            </button>
          </div>
        {:else}
          <span
            class="inline-flex items-center gap-1.5 rounded-full border border-slate-700/80 bg-slate-800/80 px-2.5 py-0.5 text-[11px] text-slate-200 {m.archived
              ? 'opacity-50'
              : ''}"
          >
            <button
              type="button"
              onclick={() => {
                editingMemId = m.id;
                editingMemText = m.fact;
              }}
              class="hover:text-emerald-300"
            >
              {m.fact}
            </button>
            <button
              type="button"
              disabled={!!busyIds[m.id]}
              onclick={() => handleToggleArchived(m)}
              title={m.archived ? '恢复为活跃画像' : '归档此条画像'}
              class="text-[10px] text-slate-400 hover:text-amber-300 disabled:opacity-40"
            >
              {m.archived ? '恢复' : '档'}
            </button>
            <button
              type="button"
              disabled={!!busyIds[m.id]}
              onclick={() => handleDeleteMem(m.id)}
              aria-label="删除记忆"
              class="text-slate-400 hover:text-rose-400 disabled:opacity-40"
            >
              ×
            </button>
          </span>
        {/if}
      {/each}
    </div>
  {/if}

  <!-- L2 Episodes -->
  {#if episodes.length > 0}
    <div class="flex flex-wrap items-center gap-1.5">
      <span class="text-[11px] text-slate-400">日记：</span>
      {#each episodes as m (m.id)}
        {#if editingMemId === m.id}
          <div class="flex flex-wrap items-center gap-1">
            <input
              type="text"
              bind:value={editingMemDate}
              placeholder="YYYY-MM-DD"
              class="w-24 rounded-md border border-sky-500/50 bg-[#09101f] px-1.5 py-0.5 font-mono text-[11px] text-slate-200"
            />
            <input
              type="text"
              bind:value={editingMemText}
              class="w-48 rounded-md border border-emerald-500/60 bg-[#09101f] px-2 py-0.5 text-xs text-slate-100"
            />
            <button
              type="button"
              onclick={() => handleSaveEdit(m)}
              class="rounded bg-emerald-500 px-1.5 py-0.5 text-[11px] font-medium text-slate-950"
            >
              存
            </button>
            <button
              type="button"
              onclick={() => (editingMemId = null)}
              class="text-slate-400 hover:text-slate-200"
            >
              ✕
            </button>
          </div>
        {:else}
          <span
            class="inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] {m.follow_up
              ? 'border-amber-500/40 bg-amber-500/10 text-amber-200'
              : 'border-sky-500/30 bg-sky-500/10 text-sky-200'} {m.archived ? 'opacity-50' : ''}"
          >
            {#if m.event_date}
              <span class="opacity-70">[{m.event_date.length === 10 ? m.event_date.slice(5) : m.event_date}]</span>
            {/if}
            <button
              type="button"
              onclick={() => {
                editingMemId = m.id;
                editingMemText = m.fact;
                editingMemDate = m.event_date;
              }}
              class="hover:underline"
              title="点击编辑日记内容与日期"
            >
              {m.fact}
            </button>
            {#if !m.archived}
              <button
                type="button"
                disabled={!!busyIds[m.id]}
                onclick={() => handleToggleFollowUp(m)}
                title={m.follow_up ? '取消待跟进标记' : '标记为待跟进'}
                class="opacity-80 hover:opacity-100 disabled:opacity-40"
              >
                {m.follow_up ? '★' : '☆'}
              </button>
            {/if}
            <button
              type="button"
              disabled={!!busyIds[m.id]}
              onclick={() => handleToggleArchived(m)}
              title={m.archived ? '恢复日记' : '归档日记'}
              class="text-[10px] opacity-70 hover:text-amber-200 hover:opacity-100 disabled:opacity-40"
            >
              {m.archived ? '恢复' : '档'}
            </button>
            <button
              type="button"
              disabled={!!busyIds[m.id]}
              onclick={() => handleDeleteMem(m.id)}
              aria-label="删除日记"
              class="opacity-70 hover:text-rose-300 disabled:opacity-40"
            >
              ×
            </button>
          </span>
        {/if}
      {/each}
    </div>
  {/if}

  <!-- Persona Note & Rolling Summary -->
  {#if familiarity}
    <div class="grid grid-cols-1 gap-2 xl:grid-cols-2">
      <!-- Persona Note -->
      <div class="rounded-lg border border-emerald-500/25 bg-emerald-950/20 p-2.5">
        <div class="mb-1 flex items-center justify-between">
          <span class="font-medium text-emerald-300">人格印象 (persona_note)</span>
          <div class="flex items-center gap-2">
            {#if !editingPersona}
              <button
                type="button"
                onclick={() => {
                  personaDraft = familiarity?.persona_note || '';
                  editingPersona = true;
                }}
                class="text-[11px] text-slate-400 hover:text-emerald-300"
              >
                编辑
              </button>
            {/if}
          </div>
        </div>
        {#if editingPersona}
          <textarea
            rows="3"
            bind:value={personaDraft}
            placeholder="坤坤对TA的第一人称私房印象（≤200字）"
            class="w-full rounded-lg border border-slate-700 bg-[#09101f] p-2 text-xs text-slate-100"
          ></textarea>
          <div class="mt-1.5 flex justify-end gap-2">
            <button
              type="button"
              onclick={() => (editingPersona = false)}
              class="text-[11px] text-slate-400"
            >
              取消
            </button>
            <button
              type="button"
              onclick={() => handleSaveNotes({ persona_note: personaDraft })}
              class="rounded bg-emerald-500 px-2.5 py-0.5 text-[11px] font-semibold text-slate-950"
            >
              保存
            </button>
          </div>
        {:else}
          <p class="leading-relaxed text-slate-300">
            {familiarity.persona_note || '（暂无，待多聊几轮后自动形成或点击「立即归纳」）'}
          </p>
        {/if}
      </div>

      <!-- Rolling Summary -->
      <div class="rounded-lg border border-sky-500/25 bg-sky-950/20 p-2.5">
        <div class="mb-1 flex items-center justify-between">
          <span class="font-medium text-sky-300">前情压缩 (rolling_summary)</span>
          <div class="flex items-center gap-2">
            {#if !editingSummary}
              <button
                type="button"
                onclick={() => {
                  summaryDraft = familiarity?.rolling_summary || '';
                  editingSummary = true;
                }}
                class="text-[11px] text-slate-400 hover:text-sky-300"
              >
                编辑
              </button>
              {#if familiarity.rolling_summary}
                <button
                  type="button"
                  onclick={() => {
                    if (confirm('确定清空前情压缩摘要并重置摘要游标吗？')) {
                      void handleSaveNotes({ rolling_summary: '', reset_summary_cursor: true });
                    }
                  }}
                  class="text-[11px] text-slate-400 hover:text-rose-300"
                >
                  重置
                </button>
              {/if}
            {/if}
          </div>
        </div>
        {#if editingSummary}
          <textarea
            rows="3"
            bind:value={summaryDraft}
            placeholder="第一人称前情小本本（≤360字）"
            class="w-full rounded-lg border border-slate-700 bg-[#09101f] p-2 text-xs text-slate-100"
          ></textarea>
          <div class="mt-1.5 flex justify-end gap-2">
            <button
              type="button"
              onclick={() => (editingSummary = false)}
              class="text-[11px] text-slate-400"
            >
              取消
            </button>
            <button
              type="button"
              onclick={() => handleSaveNotes({ rolling_summary: summaryDraft })}
              class="rounded bg-sky-500 px-2.5 py-0.5 text-[11px] font-semibold text-slate-950"
            >
              保存
            </button>
          </div>
        {:else}
          <p class="leading-relaxed text-slate-300">
            {familiarity.rolling_summary || '（对话超过近期窗口后自动滚动压缩）'}
          </p>
        {/if}
      </div>
    </div>
  {/if}

  {#if loading}
    <div class="text-[11px] text-slate-500">同步记忆中…</div>
  {/if}
    </div>
  {/if}
</div>
