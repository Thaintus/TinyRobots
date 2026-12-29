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
    reflectMemories,
    saveSessionNotes,
  } from '../lib/api';
  import { confirmDialog } from '../lib/confirm.svelte';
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
  let reflecting = $state(false);
  let slangSaving = $state(false);
  let newSlang = $state('');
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

  async function handleDeleteMem(m: UserMemoryItem) {
    if (busyIds[m.id]) return;
    const ok = await confirmDialog.ask({
      title: '删除记忆词条',
      message: `确定移除「${m.fact}」吗？`,
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    const skey = sessionKey;
    setRowBusy(m.id, true);
    try {
      await deleteMemory(m.id);
      const target = memories.find((x) => x.id === m.id);
      memories = memories.filter((x) => x.id !== m.id);
      if (target && !target.archived) {
        if (onmemoryDelta) onmemoryDelta(skey, -1);
        else onchanged?.();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败');
    } finally {
      setRowBusy(m.id, false);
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
      if (destroyed) return;
      if (res.skipped) {
        toast.info(`跳过归纳：${skipReasonLabel(res.reason, '暂无新消息')}`);
      } else {
        toast.success(
          `归纳完成：+${res.added_facts} 画像 / +${res.added_episodes} 日记 / 好感 ${Number(res.affinity_delta) >= 0 ? '+' : ''}${res.affinity_delta}`
        );
      }
      await load();
      if (!destroyed) onchanged?.();
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '归纳失败');
    } finally {
      if (!destroyed) curating = false;
    }
  }

  async function handleCompact() {
    compacting = true;
    try {
      const res = await compactMemories(sessionKey);
      if (destroyed) return;
      if (res.skipped) {
        toast.info(`跳过压缩：${skipReasonLabel(res.reason, '溢出消息不足')}`);
      } else {
        toast.success(`已压缩 ${res.processed_messages} 条前情摘要`);
      }
      await load();
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '压缩失败');
    } finally {
      if (!destroyed) compacting = false;
    }
  }

  async function handleReflect() {
    reflecting = true;
    try {
      const res = await reflectMemories(sessionKey);
      if (destroyed) return;
      if (res.skipped) {
        toast.info(`跳过反思：${skipReasonLabel(res.reason, '消息不足')}`);
      } else {
        toast.success(
          `夜间反思完成：印象${res.persona_updated ? '已更新' : '保持'} / +${res.slang_added ?? 0} 黑话 / 归档 ${res.archived_stale ?? 0}`
        );
      }
      await load();
      if (!destroyed) onchanged?.();
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '夜间反思失败');
    } finally {
      if (!destroyed) reflecting = false;
    }
  }

  async function handleAddSlang(ev: SubmitEvent) {
    ev.preventDefault();
    const item = newSlang.trim();
    if (!item || !familiarity || slangSaving) return;
    if (Array.from(item).length < 2) {
      toast.error('黑话/共同梗至少需要 2 个字符');
      return;
    }
    const existing = familiarity.slang || [];
    if (existing.some((s) => s.toLowerCase() === item.toLowerCase())) {
      toast.info('这条黑话已经在列表里啦');
      return;
    }
    if (existing.length >= 12) {
      toast.error('单个会话最多保留 12 条黑话/共同梗，请先移除旧条目');
      return;
    }
    slangSaving = true;
    const next = [...existing, item];
    try {
      const res = await saveSessionNotes({ session_key: sessionKey, slang: next });
      if (destroyed) return;
      const savedSlang = Array.isArray(res.notes?.slang)
        ? (res.notes.slang as string[])
        : next;
      newSlang = '';
      familiarity = { ...familiarity, slang: savedSlang };
      toast.success('已添加熟人黑话');
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '保存黑话失败');
    } finally {
      if (!destroyed) slangSaving = false;
    }
  }

  async function handleRemoveSlang(item: string) {
    if (!familiarity || slangSaving) return;
    slangSaving = true;
    const next = (familiarity.slang || []).filter((s) => s !== item);
    try {
      const res = await saveSessionNotes({ session_key: sessionKey, slang: next });
      if (destroyed) return;
      const savedSlang = Array.isArray(res.notes?.slang)
        ? (res.notes.slang as string[])
        : next;
      familiarity = { ...familiarity, slang: savedSlang };
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '移除黑话失败');
    } finally {
      if (!destroyed) slangSaving = false;
    }
  }

  async function handleClearMood() {
    if (!familiarity) return;
    try {
      await saveSessionNotes({ session_key: sessionKey, mood: '' });
      if (destroyed) return;
      familiarity = { ...familiarity, mood: '' };
      toast.success('已重置短期心情');
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '重置心情失败');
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
    const ok = await confirmDialog.ask({
      title: '清空长期记忆词条',
      message: '将移除此会话的所有画像与日记记忆词条，对话记录与好感度不受影响。',
      confirmLabel: '清空记忆',
      destructive: true,
    });
    if (!ok) return;
    try {
      await clearMemories(sessionKey);
      if (destroyed) return;
      toast.success('已清空记忆条目');
      await load();
      if (!destroyed) onchanged?.();
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '清空失败');
    }
  }

  async function handleSaveNotes(patch: {
    persona_note?: string;
    rolling_summary?: string;
    reset_summary_cursor?: boolean;
    affinity?: number;
  }) {
    try {
      const res = await saveSessionNotes({ session_key: sessionKey, ...patch });
      if (destroyed) return;
      editingPersona = false;
      editingSummary = false;
      editingAffinity = false;
      if (patch.reset_summary_cursor) {
        await load();
      } else if (familiarity && res.notes) {
        familiarity = {
          ...familiarity,
          persona_note: res.notes.persona_note,
          rolling_summary: res.notes.rolling_summary,
          summary_through_id: res.notes.summary_through_id,
          affinity: res.notes.affinity,
          affinity_tier: res.notes.affinity_tier,
          affinity_label: res.notes.affinity_label,
          mood: res.notes.mood ?? familiarity.mood,
          slang: res.notes.slang ?? familiarity.slang,
          checkin_enabled: res.checkin_enabled ?? familiarity.checkin_enabled,
        };
      }
      toast.success('已保存会话印象与态度');
    } catch (err) {
      if (!destroyed) toast.error(err instanceof Error ? err.message : '保存失败');
    }
  }
</script>

<div class="ui-well text-xs">
  <!-- Compact Always-Visible Summary Strip -->
  <div class="flex flex-wrap items-center justify-between gap-2 px-3 py-2">
    <div class="flex flex-wrap items-center gap-1.5">
      <button
        type="button"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
        class="inline-flex cursor-pointer items-center gap-1.5 font-semibold text-[var(--text-primary)] transition-colors hover:text-[var(--accent-text)]"
      >
        <svg
          class="h-3.5 w-3.5 text-[var(--text-muted)] transition-transform duration-150 {expanded
            ? 'rotate-90 text-[var(--accent-text)]'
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
        <span>熟人记忆</span>
      </button>
      <span class="ui-badge ui-badge-neutral rounded-full px-2 py-0.5 text-[11px]">
        {memories.length}
      </span>
      {#if familiarity}
        <span class="ui-badge ui-badge-emerald rounded-full px-2 py-0.5 text-[11px]">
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
          class="ui-badge cursor-pointer rounded-full px-2 py-0.5 text-[11px] transition-opacity hover:opacity-85 {affinityBadgeClass(
            familiarity.affinity_tier
          )}"
          title="点击手动调整好感度 (-50 ~ 100)"
        >
          {familiarity.affinity_label} · {familiarity.affinity}
        </button>
        {#if familiarity.mood}
          <button
            type="button"
            onclick={handleClearMood}
            title="当前短期心情（4小时自动回落，点击重置为平静）"
            class="ui-badge ui-badge-fuchsia cursor-pointer rounded-full px-2 py-0.5 text-[11px]"
          >
            <span>心情：{familiarity.mood}</span>
            <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
            </svg>
          </button>
        {/if}
        {#if familiarity.checkin_enabled}
          <span
            class="ui-badge ui-badge-sky rounded-full px-2 py-0.5 text-[11px]"
            title={familiarity.last_checkin_local
              ? `上次主动惦记：${familiarity.last_checkin_local}`
              : '已开启主动惦记，展开档案可关闭'}
          >
            主动惦记
          </span>
        {/if}
        {#if loading}
          <span class="text-[11px] text-[var(--text-faint)]">同步中…</span>
        {:else if familiarity.uncurated_count > 0}
          <span class="text-[11px] font-medium text-[var(--tone-amber-text)]">
            待归纳 {familiarity.uncurated_count}
          </span>
        {:else}
          <span class="text-[11px] text-[var(--text-faint)]">已同步</span>
        {/if}
      {/if}
    </div>

    <div class="flex items-center gap-1.5">
      <button
        type="button"
        disabled={curating}
        onclick={handleCurate}
        class="ui-btn-secondary px-2 py-1 text-[11px]"
      >
        {curating ? '归纳中…' : '立即归纳'}
      </button>
      <button
        type="button"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
        class="{expanded ? 'ui-btn-accent-soft' : 'ui-btn-secondary'} px-2.5 py-1 text-[11px]"
      >
        {expanded ? '收起档案' : '展开档案'}
      </button>
    </div>
  </div>

  {#if expanded}
    <div class="max-h-96 space-y-3 overflow-y-auto border-t border-[var(--border-subtle)] p-3">
      <!-- Dedicated Maintenance Toolbar + Checkin Row -->
      <div class="flex flex-wrap items-center justify-between gap-2 rounded-lg bg-[var(--bg-surface)] px-3 py-2">
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            disabled={compacting}
            onclick={handleCompact}
            class="ui-btn-secondary px-2 py-1 text-[11px]"
          >
            {compacting
              ? '压缩中…'
              : `压缩前情${familiarity?.overflow_count ? ` (${familiarity.overflow_count})` : ''}`}
          </button>
          <button
            type="button"
            disabled={reflecting}
            onclick={handleReflect}
            title="执行夜间反思：融合近期语气到私人印象、提炼黑话并归档旧日记"
            class="ui-btn-secondary px-2 py-1 text-[11px]"
          >
            {reflecting ? '反思中…' : '夜间反思'}
          </button>
          <button
            type="button"
            onclick={handleCopyMarkdown}
            class="ui-btn-secondary px-2 py-1 text-[11px]"
          >
            复制档案
          </button>
          <label class="ml-1 flex cursor-pointer items-center gap-1 text-[11px] text-[var(--text-muted)]">
            <input type="checkbox" bind:checked={includeArchived} />
            含归档
          </label>
          {#if memories.length > 0}
            <button
              type="button"
              onclick={handleClearAll}
              class="ui-btn-danger px-2 py-1 text-[11px]"
            >
              清空词条
            </button>
          {/if}
        </div>
        {#if familiarity}
          <div
            class="flex items-center gap-2"
            title={familiarity.last_checkin_local
              ? `上次主动惦记：${familiarity.last_checkin_local}`
              : '对到期未完成的待跟进事项克制问候'}
          >
            <span class="text-[11px] font-medium text-[var(--text-secondary)]">主动惦记</span>
            <Switch
              checked={Boolean(familiarity.checkin_enabled)}
              disabled={checkinSaving}
              label="切换主动惦记"
              onchange={handleToggleCheckin}
            />
          </div>
        {/if}
      </div>

      <!-- Affinity Slider Editor -->
      {#if editingAffinity}
        <div class="flex flex-wrap items-center gap-3 rounded-lg bg-[var(--bg-surface)] px-3 py-2">
          <span class="text-[var(--text-secondary)]">好感度：</span>
          <input
            type="range"
            min="-50"
            max="100"
            aria-label="好感度数值"
            bind:value={affinityDraft}
            class="w-40"
          />
          <span class="ui-badge rounded-full px-2 py-0.5 text-[11px] {affinityBadgeClass(liveAffPreview.tier)}">
            {liveAffPreview.label} · {affinityDraft}
          </span>
          <button
            type="button"
            onclick={() => handleSaveNotes({ affinity: affinityDraft })}
            class="ui-btn-primary px-2.5 py-1 text-[11px]"
          >
            保存
          </button>
          <button
            type="button"
            onclick={() => (editingAffinity = false)}
            class="ui-btn-ghost px-1.5 py-1 text-[11px]"
          >
            取消
          </button>
        </div>
      {/if}

      <!-- Quick Add Memory -->
      <form onsubmit={handleAdd} class="flex flex-wrap items-center gap-2">
        <div class="w-28">
          <CustomSelect
            size="sm"
            ariaLabel="记忆类型"
            options={[
              { value: 'fact', label: '长期画像' },
              { value: 'episode', label: '近期日记' },
            ]}
            value={newKind}
            onchange={(v) => (newKind = v as 'fact' | 'episode')}
          />
        </div>
        <input
          type="text"
          bind:value={newFact}
          aria-label="新增记忆内容"
          placeholder="手动补充记忆（点击已有词条可编辑）"
          class="ui-input min-w-[12rem] flex-1 bg-[var(--bg-surface)] px-2.5 py-1.5 text-xs"
        />
        {#if newKind === 'episode'}
          <label class="flex cursor-pointer items-center gap-1 text-[11px] text-[var(--text-secondary)]">
            <input type="checkbox" bind:checked={newFollowUp} />
            待跟进
          </label>
        {/if}
        <button
          type="submit"
          disabled={!newFact.trim()}
          class="ui-btn-accent-soft px-3 py-1.5 text-xs"
        >
          <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
          </svg>
          <span>记住</span>
        </button>
      </form>

      <!-- L1 Facts Chips -->
      {#if facts.length > 0}
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="text-[11px] font-medium text-[var(--text-muted)]">画像：</span>
          {#each facts as m (m.id)}
            {#if editingMemId === m.id}
              <div class="flex items-center gap-1">
                <input
                  type="text"
                  bind:value={editingMemText}
                  aria-label="编辑画像词条"
                  class="ui-input w-44 bg-[var(--bg-surface)] px-2 py-0.5 text-xs"
                />
                <button
                  type="button"
                  onclick={() => handleSaveEdit(m)}
                  class="ui-btn-primary px-2 py-0.5 text-[11px]"
                >
                  保存
                </button>
                <button
                  type="button"
                  onclick={() => (editingMemId = null)}
                  aria-label="取消编辑"
                  class="ui-btn-ghost p-0.5"
                >
                  <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                    <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                  </svg>
                </button>
              </div>
            {:else}
              <span
                class="inline-flex items-center gap-1.5 rounded-full border border-[var(--border-default)] bg-[var(--bg-surface)] px-2.5 py-0.5 text-[11px] text-[var(--text-primary)] {m.archived
                  ? 'opacity-50'
                  : ''}"
              >
                <button
                  type="button"
                  onclick={() => {
                    editingMemId = m.id;
                    editingMemText = m.fact;
                  }}
                  class="cursor-pointer transition-colors hover:text-[var(--accent-text)]"
                >
                  {m.fact}
                </button>
                <button
                  type="button"
                  disabled={!!busyIds[m.id]}
                  onclick={() => handleToggleArchived(m)}
                  title={m.archived ? '恢复为活跃画像' : '归档此条画像'}
                  class="cursor-pointer text-[11px] text-[var(--text-muted)] hover:text-[var(--tone-amber-text)] disabled:opacity-40"
                >
                  {m.archived ? '恢复' : '归档'}
                </button>
                <button
                  type="button"
                  disabled={!!busyIds[m.id]}
                  onclick={() => handleDeleteMem(m)}
                  aria-label="删除记忆"
                  class="-mr-1 cursor-pointer rounded-full p-1 text-[var(--text-muted)] hover:text-[var(--tone-rose-text)] disabled:opacity-40"
                >
                  <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                    <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                  </svg>
                </button>
              </span>
            {/if}
          {/each}
        </div>
      {/if}

      <!-- L2 Episodes -->
      {#if episodes.length > 0}
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="text-[11px] font-medium text-[var(--text-muted)]">日记：</span>
          {#each episodes as m (m.id)}
            {#if editingMemId === m.id}
              <div class="flex flex-wrap items-center gap-1">
                <input
                  type="text"
                  bind:value={editingMemDate}
                  aria-label="事件日期"
                  placeholder="YYYY-MM-DD"
                  class="ui-input w-24 bg-[var(--bg-surface)] px-1.5 py-0.5 font-mono text-[11px]"
                />
                <input
                  type="text"
                  bind:value={editingMemText}
                  aria-label="编辑日记内容"
                  class="ui-input w-48 bg-[var(--bg-surface)] px-2 py-0.5 text-xs"
                />
                <button
                  type="button"
                  onclick={() => handleSaveEdit(m)}
                  class="ui-btn-primary px-2 py-0.5 text-[11px]"
                >
                  保存
                </button>
                <button
                  type="button"
                  onclick={() => (editingMemId = null)}
                  aria-label="取消编辑"
                  class="ui-btn-ghost p-0.5"
                >
                  <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                    <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                  </svg>
                </button>
              </div>
            {:else}
              <span
                class="ui-badge rounded-full px-2.5 py-0.5 text-[11px] {m.follow_up
                  ? 'ui-badge-amber'
                  : 'ui-badge-sky'} {m.archived ? 'opacity-50' : ''}"
              >
                {#if m.event_date}
                  <span class="opacity-75">[{m.event_date.length === 10 ? m.event_date.slice(5) : m.event_date}]</span>
                {/if}
                <button
                  type="button"
                  onclick={() => {
                    editingMemId = m.id;
                    editingMemText = m.fact;
                    editingMemDate = m.event_date;
                  }}
                  class="cursor-pointer hover:underline"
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
                    aria-label={m.follow_up ? '取消待跟进标记' : '标记为待跟进'}
                    class="cursor-pointer opacity-80 hover:opacity-100 disabled:opacity-40"
                  >
                    {#if m.follow_up}
                      <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                        <path
                          fill-rule="evenodd"
                          d="M10.868 2.884c-.321-.772-1.415-.772-1.736 0l-1.83 4.401-4.753.381c-.833.067-1.171 1.107-.536 1.651l3.62 3.102-1.106 4.637c-.194.813.691 1.456 1.405 1.02L10 15.591l4.069 2.485c.713.436 1.598-.207 1.404-1.02l-1.106-4.637 3.62-3.102c.635-.544.297-1.584-.536-1.65l-4.752-.382-1.831-4.401z"
                          clip-rule="evenodd"
                        />
                      </svg>
                    {:else}
                      <svg class="h-3 w-3" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
                        <polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
                      </svg>
                    {/if}
                  </button>
                {/if}
                <button
                  type="button"
                  disabled={!!busyIds[m.id]}
                  onclick={() => handleToggleArchived(m)}
                  title={m.archived ? '恢复日记' : '归档日记'}
                  class="cursor-pointer text-[11px] opacity-75 hover:opacity-100 disabled:opacity-40"
                >
                  {m.archived ? '恢复' : '归档'}
                </button>
                <button
                  type="button"
                  disabled={!!busyIds[m.id]}
                  onclick={() => handleDeleteMem(m)}
                  aria-label="删除日记"
                  class="-mr-1 cursor-pointer rounded-full p-1 opacity-75 hover:text-[var(--tone-rose-text)] hover:opacity-100 disabled:opacity-40"
                >
                  <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                    <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                  </svg>
                </button>
              </span>
            {/if}
          {/each}
        </div>
      {/if}

      <!-- Shared Slang / Inside Jokes (Item 4) -->
      {#if familiarity}
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="text-[11px] font-medium text-[var(--text-muted)]">黑话/梗：</span>
          {#each familiarity.slang || [] as s (s)}
            <span class="ui-badge ui-badge-violet rounded-full px-2.5 py-0.5 text-[11px]">
              <span>{s}</span>
              <button
                type="button"
                onclick={() => handleRemoveSlang(s)}
                aria-label={`移除黑话 ${s}`}
                class="-mr-1 inline-flex cursor-pointer items-center justify-center rounded-full p-1 opacity-75 hover:opacity-100"
              >
                <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                  <path d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z" />
                </svg>
              </button>
            </span>
          {/each}
          <form onsubmit={handleAddSlang} class="inline-flex items-center gap-1">
            <input
              type="text"
              bind:value={newSlang}
              disabled={slangSaving}
              aria-label="新增熟人黑话或共同梗"
              placeholder="新增黑话/专属外号…"
              class="ui-input w-32 bg-[var(--bg-surface)] px-2 py-0.5 text-[11px]"
            />
            <button
              type="submit"
              disabled={slangSaving || Array.from(newSlang.trim()).length < 2}
              aria-label="添加黑话"
              class="ui-btn-secondary p-1 text-[11px]"
            >
              <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
              </svg>
            </button>
          </form>
        </div>
      {/if}

      <!-- Persona Note & Rolling Summary -->
      {#if familiarity}
        <div class="grid grid-cols-1 gap-2.5 xl:grid-cols-2">
          <!-- Persona Note -->
          <div class="rounded-xl bg-[var(--accent-soft)] p-3">
            <div class="mb-1 flex items-center justify-between">
              <span class="font-medium text-[var(--accent-text)]">私人印象</span>
              {#if !editingPersona}
                <button
                  type="button"
                  onclick={() => {
                    personaDraft = familiarity?.persona_note || '';
                    editingPersona = true;
                  }}
                  class="cursor-pointer text-[11px] font-medium text-[var(--accent-text)] opacity-80 hover:opacity-100"
                >
                  编辑
                </button>
              {/if}
            </div>
            {#if editingPersona}
              <textarea
                rows="3"
                bind:value={personaDraft}
                aria-label="编辑私人印象"
                placeholder="坤坤对TA的第一人称私房印象（≤200字）"
                class="ui-input w-full bg-[var(--bg-surface)] p-2 text-xs"
              ></textarea>
              <div class="mt-1.5 flex justify-end gap-2">
                <button
                  type="button"
                  onclick={() => (editingPersona = false)}
                  class="ui-btn-ghost px-2 py-0.5 text-[11px]"
                >
                  取消
                </button>
                <button
                  type="button"
                  onclick={() => handleSaveNotes({ persona_note: personaDraft })}
                  class="ui-btn-primary px-2.5 py-0.5 text-[11px]"
                >
                  保存
                </button>
              </div>
            {:else}
              <p class="leading-relaxed text-[var(--text-secondary)]">
                {familiarity.persona_note || '（暂无，待多聊几轮后自动形成或点击「立即归纳」）'}
              </p>
            {/if}
          </div>

          <!-- Rolling Summary -->
          <div class="rounded-xl bg-[var(--tone-sky-bg)] p-3">
            <div class="mb-1 flex items-center justify-between">
              <span class="font-medium text-[var(--tone-sky-text)]">前情摘要</span>
              <div class="flex items-center gap-2">
                {#if !editingSummary}
                  <button
                    type="button"
                    onclick={() => {
                      summaryDraft = familiarity?.rolling_summary || '';
                      editingSummary = true;
                    }}
                    class="cursor-pointer text-[11px] font-medium text-[var(--tone-sky-text)] opacity-80 hover:opacity-100"
                  >
                    编辑
                  </button>
                  {#if familiarity.rolling_summary}
                    <button
                      type="button"
                      onclick={async () => {
                        const ok = await confirmDialog.ask({
                          title: '重置前情摘要',
                          message: '将清空当前前情摘要并重新计算压缩进度。',
                          confirmLabel: '重置',
                          destructive: true,
                        });
                        if (ok) {
                          void handleSaveNotes({ rolling_summary: '', reset_summary_cursor: true });
                        }
                      }}
                      class="cursor-pointer text-[11px] font-medium text-[var(--tone-rose-text)] opacity-80 hover:opacity-100"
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
                aria-label="编辑前情摘要"
                placeholder="第一人称前情小本本（≤360字）"
                class="ui-input w-full bg-[var(--bg-surface)] p-2 text-xs"
              ></textarea>
              <div class="mt-1.5 flex justify-end gap-2">
                <button
                  type="button"
                  onclick={() => (editingSummary = false)}
                  class="ui-btn-ghost px-2 py-0.5 text-[11px]"
                >
                  取消
                </button>
                <button
                  type="button"
                  onclick={() => handleSaveNotes({ rolling_summary: summaryDraft })}
                  class="ui-btn-primary px-2.5 py-0.5 text-[11px]"
                >
                  保存
                </button>
              </div>
            {:else}
              <p class="leading-relaxed text-[var(--text-secondary)]">
                {familiarity.rolling_summary || '（对话超过近期窗口后自动滚动压缩）'}
              </p>
            {/if}
          </div>
        </div>
      {/if}
    </div>
  {/if}
</div>
