<script lang="ts">
  import { flip } from 'svelte/animate';
  import CustomSelect from './ui/CustomSelect.svelte';
  import Modal from './ui/Modal.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    createBackup,
    createMonitorSource,
    createReminder,
    deleteMonitorSource,
    deleteReminder,
    deleteWeatherSub,
    saveMonitorSourcesOrder,
    testMonitorSource,
    testWeatherSub,
    toggleMonitorSource,
    triggerMonitorCheck,
    triggerTestPush,
    updateMonitorSource,
    updateWeatherSub,
  } from '../lib/api';
  import { confirmDialog } from '../lib/confirm.svelte';
  import { formatBytes, safeExternalUrl, shortId } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type {
    MonitorOverview,
    MonitorSource,
    SourceTestResult,
    WeatherSubItem,
  } from '../lib/types';

  let {
    overview,
    onrefresh,
    onoverviewPatched,
    onsourcesReordered,
  }: {
    overview: MonitorOverview;
    onrefresh: () => Promise<void> | void;
    onoverviewPatched?: (updater: (cur: MonitorOverview) => MonitorOverview) => void;
    onsourcesReordered?: (order: string[], custom: boolean) => void;
  } = $props();

  function cleanEventText(raw: string): string {
    return raw
      .replace(/(?:https?:\/\/|\b)(?:t\.co|pic\.twitter\.com)\/[A-Za-z0-9._~:/?#[\]@!$&'()*+,;=%-]+/gi, '')
      .replace(/\s+/g, ' ')
      .trim();
  }

  function eventStatusLabel(st: string): string {
    switch (st) {
      case 'sent':
        return '已推送';
      case 'pending':
        return '待推送';
      case 'seeded':
        return '历史基线';
      case 'suppressed':
        return '已去重';
      case 'failed':
        return '失败';
      default:
        return st;
    }
  }

  function sourceTypeLabel(t: string): string {
    switch (t) {
      case 'rss':
        return 'RSS';
      case 'json_api':
        return 'JSON 接口';
      case 'v2ex':
        return 'V2EX';
      case 'aihot':
        return 'AIHOT';
      case 'resetbeacon':
        return 'Reset Beacon';
      case 'antigravity_resets':
        return 'Antigravity 专源';
      default:
        return t;
    }
  }

  let checking = $state(false);
  let pushing = $state(false);
  let testingSourceName = $state<string | null>(null);
  let sourceBusy = $state<Record<string, boolean>>({});
  let sourceTestModal = $state<SourceTestResult | null>(null);

  // Custom Monitor Source Modal (Item 7c)
  let customSrcOpen = $state(false);
  let editingCustomSrcName = $state<string | null>(null);
  let csName = $state('');
  let csLabel = $state('');
  let csType = $state('rss');
  let csTier = $state<'community' | 'official'>('community');
  let csUrl = $state('');
  let csInterval = $state(180);
  let csEnabled = $state(true);
  let csSaving = $state(false);

  // Reminders & Hot Backup state (Items 1 & 7b)
  let remSession = $state('');
  let remSpec = $state('');
  let remSaving = $state(false);
  let backupCreating = $state(false);

  const remTargetOptions = $derived([
    ...overview.targets.map((t) => ({
      value: `${t.target_type}:${t.target_id}`,
      label: `${t.label || shortId(t.target_id)} (${t.target_type})`,
    })),
    { value: '__custom__', label: '手动输入会话 ID…' },
  ]);
  let remSelectedTarget = $state('');
  const validRemSelectedTarget = $derived(
    remSelectedTarget === '__custom__'
      ? '__custom__'
      : remSelectedTarget &&
          overview.targets.some((t) => `${t.target_type}:${t.target_id}` === remSelectedTarget)
        ? remSelectedTarget
        : ''
  );
  const effectiveRemSession = $derived(
    validRemSelectedTarget === '__custom__'
      ? remSession.trim()
      : validRemSelectedTarget ||
          (overview.targets[0]
            ? `${overview.targets[0].target_type}:${overview.targets[0].target_id}`
            : remSession.trim())
  );

  function openNewCustomSource() {
    editingCustomSrcName = null;
    csName = '';
    csLabel = '';
    csType = 'rss';
    csTier = 'community';
    csUrl = '';
    csInterval = 180;
    csEnabled = true;
    customSrcOpen = true;
  }

  function openEditCustomSource(s: MonitorSource) {
    editingCustomSrcName = s.name;
    csName = s.name;
    csLabel = s.label;
    csType = s.type;
    csTier = s.tier;
    csUrl = s.url;
    csInterval = s.interval_seconds;
    csEnabled = s.enabled;
    customSrcOpen = true;
  }

  async function handleSaveCustomSource() {
    csSaving = true;
    try {
      const payload = {
        label: csLabel.trim() || csName.trim(),
        source_type: csType,
        tier: csTier,
        url: csUrl.trim(),
        enabled: csEnabled,
        interval_seconds: Math.max(30, Math.round(Number(csInterval) || 180)),
      };
      if (editingCustomSrcName) {
        await updateMonitorSource(editingCustomSrcName, payload);
        toast.success(`已更新数据源 ${editingCustomSrcName}`);
      } else {
        await createMonitorSource({ name: csName.trim(), ...payload });
        toast.success(`已新增自定义数据源 ${csName.trim()}`);
      }
      customSrcOpen = false;
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存数据源失败');
    } finally {
      csSaving = false;
    }
  }

  async function handleDeleteCustomSource(s: MonitorSource) {
    const ok = await confirmDialog.ask({
      title: `删除自定义源「${s.label}」`,
      message: `将永久移除数据源 ${s.name}，不再轮询抓取。`,
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    try {
      await deleteMonitorSource(s.name);
      toast.success(`已删除数据源 ${s.name}`);
      if (onoverviewPatched) {
        onoverviewPatched((cur) => ({
          ...cur,
          sources: cur.sources.filter((x) => x.name !== s.name),
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除数据源失败');
    }
  }

  async function handleCreateBackup() {
    backupCreating = true;
    try {
      const res = await createBackup();
      toast.success(`已生成热备：${res.backup.filename} (${formatBytes(res.backup.size_bytes)})`);
      if (onoverviewPatched && res.backups) {
        onoverviewPatched((cur) => ({ ...cur, backups: res.backups }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '热备失败');
    } finally {
      backupCreating = false;
    }
  }

  async function handleCreateReminder(ev: SubmitEvent) {
    ev.preventDefault();
    const sk = effectiveRemSession;
    if (!sk) {
      toast.error('请先选择推送对象或手动填写会话标识');
      return;
    }
    if (!remSpec.trim()) return;
    remSaving = true;
    try {
      const res = await createReminder(sk, remSpec.trim());
      remSpec = '';
      toast.success('已创建定时提醒');
      if (onoverviewPatched && res.reminder) {
        onoverviewPatched((cur) => ({
          ...cur,
          reminders: [res.reminder, ...(cur.reminders ?? []).filter((r) => r.id !== res.reminder.id)],
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '创建提醒失败');
    } finally {
      remSaving = false;
    }
  }

  async function handleDeleteReminder(r: { id: number; content: string }) {
    const ok = await confirmDialog.ask({
      title: '删除定时提醒',
      message: `确定取消提醒「${r.content}」吗？`,
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    try {
      await deleteReminder(r.id);
      toast.success(`已删除提醒 #${r.id}`);
      if (onoverviewPatched) {
        onoverviewPatched((cur) => ({
          ...cur,
          reminders: (cur.reminders ?? []).filter((x) => x.id !== r.id),
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除提醒失败');
    }
  }

  // Long-press drag-and-drop reorder state for monitor sources
  const LONG_PRESS_MS = 280;
  const MOVE_CANCEL_PX = 8;
  const SWAP_HYSTERESIS_PX = 16;

  let sourceGridEl = $state<HTMLDivElement | null>(null);
  let pendingOrder = $state<string[] | null>(null);
  let orderSaving = $state(false);
  let pressingName = $state<string | null>(null);
  let draggingName = $state<string | null>(null);
  let dragCardPos = $state({ x: 0, y: 0, width: 0, height: 0 });

  let saveSeq = 0;
  let pressTimer: ReturnType<typeof setTimeout> | null = null;
  let activePointerId: number | null = null;
  let activeCardEl: HTMLElement | null = null;
  let pressStartX = 0;
  let pressStartY = 0;
  let pointerClientX = 0;
  let pointerClientY = 0;
  let grabOffsetX = 0;
  let grabOffsetY = 0;
  let preDragOrder: string[] = [];
  let lastSwappedFromIdx: number | null = null;
  let lastSwapX = 0;
  let lastSwapY = 0;
  let autoScrollRaf: number | null = null;
  let dropRafId: number | null = null;
  let suppressClickUntil = 0;
  let windowListenersAttached = false;
  let touchBlockerAttached = false;

  const displayedSources = $derived.by(() => {
    const list = overview.sources;
    if (!pendingOrder || pendingOrder.length === 0) return list;
    const byName = new Map(list.map((s) => [s.name, s]));
    const out: MonitorSource[] = [];
    const seen = new Set<string>();
    for (const name of pendingOrder) {
      const item = byName.get(name);
      if (item && !seen.has(name)) {
        seen.add(name);
        out.push(item);
      }
    }
    for (const item of list) {
      if (!seen.has(item.name)) {
        seen.add(item.name);
        out.push(item);
      }
    }
    return out;
  });

  const draggingSource = $derived(
    draggingName ? displayedSources.find((s) => s.name === draggingName) ?? null : null
  );

  const isCustomOrder = $derived(Boolean(overview.source_order_custom));

  function isInteractiveTarget(target: EventTarget | null): boolean {
    if (!(target instanceof Element)) return false;
    return Boolean(
      target.closest('button, a, input, select, textarea, [role="switch"], [data-no-drag]')
    );
  }

  function preventTouchScroll(e: TouchEvent) {
    if (draggingName !== null && e.cancelable) {
      e.preventDefault();
    }
  }

  function stopAutoScroll() {
    if (autoScrollRaf !== null) {
      cancelAnimationFrame(autoScrollRaf);
      autoScrollRaf = null;
    }
  }

  function cancelPendingDropUpdate() {
    if (dropRafId !== null) {
      cancelAnimationFrame(dropRafId);
      dropRafId = null;
    }
  }

  function scheduleDropTargetUpdate() {
    if (dropRafId !== null) return;
    dropRafId = requestAnimationFrame(() => {
      dropRafId = null;
      updateDropTarget();
    });
  }

  function detachWindowListeners() {
    if (windowListenersAttached) {
      window.removeEventListener('pointermove', handleWindowPointerMove);
      window.removeEventListener('pointerup', handleWindowPointerUp);
      window.removeEventListener('pointercancel', handleWindowPointerCancel);
      window.removeEventListener('keydown', handleWindowKeyDown);
      window.removeEventListener('blur', handleWindowBlur);
      windowListenersAttached = false;
    }
    if (touchBlockerAttached) {
      window.removeEventListener('touchmove', preventTouchScroll);
      touchBlockerAttached = false;
    }
  }

  function attachWindowListeners() {
    if (windowListenersAttached) return;
    window.addEventListener('pointermove', handleWindowPointerMove);
    window.addEventListener('pointerup', handleWindowPointerUp);
    window.addEventListener('pointercancel', handleWindowPointerCancel);
    window.addEventListener('keydown', handleWindowKeyDown);
    window.addEventListener('blur', handleWindowBlur);
    windowListenersAttached = true;
  }

  function teardownDragSession() {
    if (pressTimer !== null) {
      clearTimeout(pressTimer);
      pressTimer = null;
    }
    stopAutoScroll();
    cancelPendingDropUpdate();
    detachWindowListeners();
    if (sourceGridEl && activePointerId !== null) {
      try {
        if (sourceGridEl.hasPointerCapture(activePointerId)) {
          sourceGridEl.releasePointerCapture(activePointerId);
        }
      } catch {
        // ignore synthetic or detached pointer capture errors
      }
    }
    if (typeof document !== 'undefined') {
      document.body.style.userSelect = '';
      document.body.style.cursor = '';
    }
    pressingName = null;
    draggingName = null;
    activePointerId = null;
    activeCardEl = null;
    lastSwappedFromIdx = null;
  }

  function updateDropTarget() {
    if (!draggingName || !pendingOrder || !sourceGridEl) return;
    const currentIdx = pendingOrder.indexOf(draggingName);
    if (currentIdx === -1) return;

    const gridRect = sourceGridEl.getBoundingClientRect();
    const px = pointerClientX - gridRect.left;
    const py = pointerClientY - gridRect.top;
    const slots = sourceGridEl.children;
    let targetIdx = -1;

    for (let i = 0; i < slots.length; i++) {
      if (i === currentIdx) continue;
      const el = slots[i] as HTMLElement;
      const left = el.offsetLeft;
      const top = el.offsetTop;
      if (px >= left && px <= left + el.offsetWidth && py >= top && py <= top + el.offsetHeight) {
        targetIdx = i;
        break;
      }
    }

    // Allow dropping into empty trailing cells on an incomplete last row
    if (
      targetIdx === -1 &&
      slots.length > 0 &&
      px >= 0 &&
      px <= sourceGridEl.clientWidth &&
      py >= 0 &&
      py <= sourceGridEl.clientHeight
    ) {
      const lastEl = slots[slots.length - 1] as HTMLElement;
      if (py >= lastEl.offsetTop && px > lastEl.offsetLeft + lastEl.offsetWidth) {
        targetIdx = slots.length - 1;
      }
    }

    if (targetIdx === -1 || targetIdx === currentIdx) return;

    if (targetIdx === lastSwappedFromIdx) {
      const movedSinceSwap = Math.hypot(pointerClientX - lastSwapX, pointerClientY - lastSwapY);
      if (movedSinceSwap < SWAP_HYSTERESIS_PX) return;
    }

    const next = [...pendingOrder];
    const [moved] = next.splice(currentIdx, 1);
    next.splice(targetIdx, 0, moved);
    pendingOrder = next;
    lastSwappedFromIdx = currentIdx;
    lastSwapX = pointerClientX;
    lastSwapY = pointerClientY;
  }

  function runAutoScrollStep() {
    if (!draggingName) {
      autoScrollRaf = null;
      return;
    }
    const topZone = 96;
    const bottomZone = 76;
    const vh = window.innerHeight;
    let dy = 0;
    if (pointerClientY < topZone) {
      dy = -Math.ceil(((topZone - pointerClientY) / topZone) * 12);
    } else if (pointerClientY > vh - bottomZone) {
      dy = Math.ceil(((pointerClientY - (vh - bottomZone)) / bottomZone) * 12);
    }
    if (dy !== 0) {
      window.scrollBy(0, dy);
      updateDropTarget();
      autoScrollRaf = requestAnimationFrame(runAutoScrollStep);
    } else {
      autoScrollRaf = null;
    }
  }

  function maybeStartAutoScroll() {
    if (!draggingName || autoScrollRaf !== null) return;
    const vh = window.innerHeight;
    if (pointerClientY < 96 || pointerClientY > vh - 76) {
      autoScrollRaf = requestAnimationFrame(runAutoScrollStep);
    }
  }

  function activateDrag(sourceName: string) {
    pressTimer = null;
    if (pressingName !== sourceName || !activeCardEl) return;
    const rect = activeCardEl.getBoundingClientRect();
    grabOffsetX = pointerClientX - rect.left;
    grabOffsetY = pointerClientY - rect.top;
    dragCardPos = {
      x: rect.left,
      y: rect.top,
      width: rect.width,
      height: rect.height,
    };
    window.getSelection?.()?.removeAllRanges();
    preDragOrder = displayedSources.map((s) => s.name);
    pendingOrder = [...preDragOrder];
    lastSwappedFromIdx = null;
    pressingName = null;
    draggingName = sourceName;
    document.body.style.userSelect = 'none';
    document.body.style.cursor = 'grabbing';
    if (!touchBlockerAttached) {
      window.addEventListener('touchmove', preventTouchScroll, { passive: false });
      touchBlockerAttached = true;
    }
    try {
      if (sourceGridEl && activePointerId !== null) {
        sourceGridEl.setPointerCapture(activePointerId);
      }
    } catch {
      // ignore if pointer capture is unsupported
    }
    try {
      navigator.vibrate?.(15);
    } catch {
      // ignore
    }
  }

  function handleCardPointerDown(e: PointerEvent, sourceName: string, cardEl: HTMLElement) {
    if (displayedSources.length < 2) return;
    if (e.pointerType === 'mouse' && e.button !== 0) return;
    if (draggingName !== null || pressingName !== null) return;
    if (isInteractiveTarget(e.target)) return;

    activePointerId = e.pointerId;
    activeCardEl = cardEl;
    pressStartX = e.clientX;
    pressStartY = e.clientY;
    pointerClientX = e.clientX;
    pointerClientY = e.clientY;
    pressingName = sourceName;
    attachWindowListeners();
    pressTimer = setTimeout(() => activateDrag(sourceName), LONG_PRESS_MS);
  }

  function longPressCard(node: HTMLElement, sourceName: string) {
    let currentName = sourceName;
    const onDown = (e: PointerEvent) => handleCardPointerDown(e, currentName, node);
    const onCtx = (e: MouseEvent) => handleCardContextMenu(e);
    node.addEventListener('pointerdown', onDown);
    node.addEventListener('contextmenu', onCtx);
    return {
      update(nextName: string) {
        currentName = nextName;
      },
      destroy() {
        node.removeEventListener('pointerdown', onDown);
        node.removeEventListener('contextmenu', onCtx);
      },
    };
  }

  function handleWindowPointerMove(e: PointerEvent) {
    if (activePointerId !== null && e.pointerId !== activePointerId) return;
    pointerClientX = e.clientX;
    pointerClientY = e.clientY;

    if (pressingName !== null && draggingName === null) {
      const dist = Math.hypot(e.clientX - pressStartX, e.clientY - pressStartY);
      if (dist > MOVE_CANCEL_PX) {
        teardownDragSession();
      }
      return;
    }

    if (draggingName !== null) {
      dragCardPos = {
        ...dragCardPos,
        x: e.clientX - grabOffsetX,
        y: e.clientY - grabOffsetY,
      };
      scheduleDropTargetUpdate();
      maybeStartAutoScroll();
    }
  }

  function finishDrag(commit: boolean) {
    const wasDragging = draggingName !== null;
    if (wasDragging && commit && dropRafId !== null) {
      cancelPendingDropUpdate();
      updateDropTarget();
    }
    const finalOrder = pendingOrder ? [...pendingOrder] : null;
    const origOrder = [...preDragOrder];
    teardownDragSession();

    if (!wasDragging) return;
    suppressClickUntil = performance.now() + 260;

    if (!commit || !finalOrder) {
      pendingOrder = null;
      return;
    }

    const changed =
      finalOrder.length === origOrder.length &&
      finalOrder.some((name, idx) => name !== origOrder[idx]);
    if (!changed) {
      pendingOrder = null;
      return;
    }

    void persistSourceOrder(finalOrder, false);
  }

  function handleWindowPointerUp(e: PointerEvent) {
    if (activePointerId !== null && e.pointerId !== activePointerId) return;
    finishDrag(true);
  }

  function handleWindowPointerCancel(e: PointerEvent) {
    if (activePointerId !== null && e.pointerId !== activePointerId) return;
    finishDrag(false);
  }

  function handleWindowKeyDown(e: KeyboardEvent) {
    if (e.key === 'Escape' && (draggingName !== null || pressingName !== null)) {
      e.preventDefault();
      finishDrag(false);
    }
  }

  function handleWindowBlur() {
    if (draggingName !== null || pressingName !== null) {
      finishDrag(false);
    }
  }

  function handleGridClickCapture(e: MouseEvent) {
    if (performance.now() < suppressClickUntil) {
      e.preventDefault();
      e.stopPropagation();
    }
  }

  function handleCardContextMenu(e: MouseEvent) {
    if (pressingName !== null || draggingName !== null) {
      e.preventDefault();
    }
  }

  async function persistSourceOrder(nextOrder: string[], isReset: boolean) {
    const seq = ++saveSeq;
    orderSaving = true;
    try {
      const res = await saveMonitorSourcesOrder(isReset ? [] : nextOrder);
      if (seq !== saveSeq) return;
      if (onsourcesReordered) {
        onsourcesReordered(res.order, res.source_order_custom);
        pendingOrder = null;
      } else {
        await onrefresh();
        if (seq === saveSeq) pendingOrder = null;
      }
      toast.success(isReset ? '已恢复默认排序' : '数据源排序已保存');
    } catch (err) {
      if (seq !== saveSeq) return;
      pendingOrder = null;
      toast.error(err instanceof Error ? err.message : '保存排序失败');
    } finally {
      if (seq === saveSeq) orderSaving = false;
    }
  }

  function handleResetSourceOrder() {
    if (orderSaving || draggingName !== null) return;
    pendingOrder = null;
    void persistSourceOrder([], true);
  }

  function handleMoveSource(name: string, delta: -1 | 1) {
    if (orderSaving || draggingName !== null) return;
    const names = displayedSources.map((s) => s.name);
    const idx = names.indexOf(name);
    const targetIdx = idx + delta;
    if (idx === -1 || targetIdx < 0 || targetIdx >= names.length) return;
    const next = [...names];
    const [moved] = next.splice(idx, 1);
    next.splice(targetIdx, 0, moved);
    pendingOrder = next;
    void persistSourceOrder(next, false);
  }

  $effect(() => {
    return () => {
      teardownDragSession();
    };
  });

  // Weather edit & preview state
  const WEEKDAY_ITEMS = [
    { day: 1, label: '一' },
    { day: 2, label: '二' },
    { day: 3, label: '三' },
    { day: 4, label: '四' },
    { day: 5, label: '五' },
    { day: 6, label: '六' },
    { day: 7, label: '日' },
  ];
  let editingWeather = $state<WeatherSubItem | null>(null);
  let wLocation = $state('');
  let wMode = $state<'daily' | 'rain_snow'>('daily');
  let wTime = $state('07:30');
  let wDays = $state<number[]>([1, 2, 3, 4, 5, 6, 7]);
  let wPausedUntil = $state('');
  let wEnabled = $state(true);
  let wSaving = $state(false);
  let wTestingKey = $state<string | null>(null);
  let weatherPreviewModal = $state<{ title: string; message: string; isRainSnow: boolean } | null>(null);

  function parseWeekdaysList(raw?: string): number[] {
    const parsed = (raw || '')
      .split(',')
      .map((s) => Number(s.trim()))
      .filter((n) => Number.isInteger(n) && n >= 1 && n <= 7);
    const uniq = Array.from(new Set(parsed)).sort((a, b) => a - b);
    return uniq.length > 0 ? uniq : [1, 2, 3, 4, 5, 6, 7];
  }

  function toggleWeekday(day: number) {
    if (wDays.includes(day)) {
      if (wDays.length <= 1) {
        toast.info('至少保留 1 天；如需彻底关闭请关闭下方开关');
        return;
      }
      wDays = wDays.filter((d) => d !== day);
    } else {
      wDays = [...wDays, day].sort((a, b) => a - b);
    }
  }

  const eventCountEntries = $derived(
    Object.entries(overview.event_counts || {}).filter(([, v]) => v > 0)
  );

  async function handleCheckNow() {
    checking = true;
    try {
      const res = await triggerMonitorCheck();
      const summary = `检查完成：源 ${res.sources_checked}（304: ${res.sources_not_modified}，失败: ${res.sources_failed}），新事件 ${res.new_events}，发送 ${res.sent}`;
      if (res.sources_failed > 0) {
        toast.info(summary);
      } else {
        toast.success(summary);
      }
      await onrefresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '检查失败');
    } finally {
      checking = false;
    }
  }

  async function handleTestPush() {
    pushing = true;
    try {
      const res = await triggerTestPush();
      const okCnt = res.results.filter((r) => r.ok).length;
      const total = res.results.length;
      if (total === 0) {
        toast.info('当前没有可推送的 QQ 目标');
      } else if (okCnt === total) {
        toast.success(`测试推送完成：${okCnt}/${total} 成功`);
      } else if (okCnt === 0) {
        const firstErr = res.results.find((r) => r.error)?.error || '全部推送失败';
        toast.error(`测试推送失败（0/${total}）：${firstErr}`);
      } else {
        toast.info(`测试推送部分成功：${okCnt}/${total}`);
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '推送测试失败');
    } finally {
      pushing = false;
    }
  }

  async function handleToggleSource(name: string, enabled: boolean) {
    if (sourceBusy[name]) return;
    sourceBusy = { ...sourceBusy, [name]: true };
    try {
      const res = await toggleMonitorSource(name, enabled);
      toast.success(`${name} 已${res.enabled ? '启用' : '禁用'}`);
      if (onoverviewPatched) {
        onoverviewPatched((cur) => ({
          ...cur,
          sources: cur.sources.map((s) =>
            s.name === name
              ? { ...s, enabled: res.enabled, overridden: res.enabled !== s.default_enabled }
              : s
          ),
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '切换失败');
    } finally {
      const next = { ...sourceBusy };
      delete next[name];
      sourceBusy = next;
    }
  }

  async function handleTestSource(name: string) {
    testingSourceName = name;
    try {
      sourceTestModal = await testMonitorSource(name);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '单源探测失败');
    } finally {
      testingSourceName = null;
    }
  }

  function openWeatherEdit(w: WeatherSubItem) {
    editingWeather = w;
    wLocation = w.location_query || w.location_name;
    wMode = w.mode;
    wTime = w.notify_time;
    wDays = parseWeekdaysList(w.weekdays);
    wPausedUntil = w.paused_active ? w.paused_until : '';
    wEnabled = w.enabled;
  }

  async function handleSaveWeather() {
    if (!editingWeather) return;
    wSaving = true;
    try {
      const origLoc = (editingWeather.location_query || editingWeather.location_name).trim();
      const trimmedLoc = wLocation.trim();
      const res = await updateWeatherSub({
        session_key: editingWeather.session_key,
        location_query: trimmedLoc && trimmedLoc !== origLoc ? trimmedLoc : undefined,
        mode: wMode,
        notify_time: wTime.trim(),
        weekdays: wDays.join(','),
        paused_until: wPausedUntil.trim(),
        enabled: wEnabled,
      });
      toast.success('天气订阅已更新');
      editingWeather = null;
      if (onoverviewPatched && res.subscription) {
        onoverviewPatched((cur) => ({
          ...cur,
          weather_subscriptions: cur.weather_subscriptions.map((x) =>
            x.session_key === res.subscription.session_key ? res.subscription : x
          ),
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新天气订阅失败');
    } finally {
      wSaving = false;
    }
  }

  async function handleTestWeather(w: WeatherSubItem, send: boolean) {
    wTestingKey = `${w.session_key}:${send ? 'send' : 'preview'}`;
    try {
      const res = await testWeatherSub(w.session_key, send);
      if (send) {
        toast.success(`已向 ${w.label || shortId(w.target_id)} 推送测试天气`);
      } else {
        weatherPreviewModal = {
          title: `天气预报预览 · ${w.location_name}`,
          message: res.message,
          isRainSnow: res.is_rain_or_snow,
        };
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '天气测试失败');
    } finally {
      wTestingKey = null;
    }
  }

  async function handleDeleteWeather(w: WeatherSubItem) {
    const ok = await confirmDialog.ask({
      title: `删除天气订阅`,
      message: `确定移除「${w.label || shortId(w.target_id)}」的 ${w.location_name} 天气提醒吗？`,
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    try {
      await deleteWeatherSub(w.session_key);
      toast.success('已删除天气订阅');
      if (onoverviewPatched) {
        onoverviewPatched((cur) => ({
          ...cur,
          weather_subscriptions: cur.weather_subscriptions.filter(
            (x) => x.session_key !== w.session_key
          ),
        }));
      } else {
        await onrefresh();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败');
    }
  }
</script>

{#snippet sourceCardBody(s: MonitorSource, isOverlay: boolean, idx: number)}
  <div>
    <div class="flex items-start justify-between gap-2">
      <div class="min-w-0">
        <div class="flex items-center gap-1.5">
          <span class="truncate font-semibold text-[var(--text-primary)]">{s.label}</span>
          <span
            class="ui-badge shrink-0 px-1.5 py-0.5 text-[11px] {s.tier === 'official'
              ? 'ui-badge-emerald'
              : 'ui-badge-sky'}"
          >
            {s.tier === 'official' ? '权威' : '社区'}
          </span>
          {#if s.is_custom}
            <span class="ui-badge ui-badge-violet shrink-0 px-1.5 py-0.5 text-[11px]">自定义</span>
          {/if}
        </div>
        <div class="mt-0.5 text-[11px] text-[var(--text-faint)]">
          {sourceTypeLabel(s.type)} · 每 {s.interval_seconds} 秒
        </div>
      </div>
      {#if isOverlay}
        <span
          class="relative inline-flex h-[22px] w-[38px] shrink-0 items-center rounded-full"
          style="background-color: {s.enabled ? 'var(--accent)' : 'var(--switch-off-bg)'};"
        >
          <span
            class="inline-block h-[18px] w-[18px] rounded-full bg-white shadow-sm {s.enabled
              ? 'translate-x-[18px]'
              : 'translate-x-[2px]'}"
          ></span>
        </span>
      {:else}
        <Switch
          checked={s.enabled}
          disabled={Boolean(sourceBusy[s.name])}
          label={`切换数据源 ${s.name}`}
          onchange={(v) => handleToggleSource(s.name, v)}
        />
      {/if}
    </div>

    <div class="mt-2 space-y-0.5 text-[11px] text-[var(--text-muted)]">
      <div>最近检查：{s.last_checked_at || '尚未检查'}</div>
      <div>
        抓取 {s.last_raw_count} 条 · 累计命中 {s.total_seen} · {s.last_duration_ms}ms
      </div>
      {#if s.last_error}
        <div class="mt-1.5 rounded-lg bg-[var(--tone-rose-bg)] px-2.5 py-1.5 text-[var(--tone-rose-text)] break-words">
          {#if s.last_error.includes('Schema')}
            <span class="ui-badge ui-badge-amber mr-1 px-1 py-0.5 text-[11px] font-semibold">Schema 异常</span>
          {/if}
          异常({s.consecutive_errors}): {s.last_error}
        </div>
      {/if}
    </div>
  </div>

  <div class="mt-2.5 flex items-center justify-between gap-1.5 border-t border-[var(--border-subtle)] pt-2">
    <div class="flex min-w-0 items-center gap-1">
      <span
        class="inline-flex min-w-0 items-center gap-1 text-[11px] text-[var(--text-faint)]"
        title="长按卡片可拖拽调整顺序"
      >
        <svg
          class="h-3 w-3 shrink-0 opacity-60 transition-opacity group-hover:opacity-100"
          viewBox="0 0 12 12"
          fill="currentColor"
          aria-hidden="true"
        >
          <circle cx="3.5" cy="2.5" r="1" />
          <circle cx="8.5" cy="2.5" r="1" />
          <circle cx="3.5" cy="6" r="1" />
          <circle cx="8.5" cy="6" r="1" />
          <circle cx="3.5" cy="9.5" r="1" />
          <circle cx="8.5" cy="9.5" r="1" />
        </svg>
        <span class="truncate">{s.overridden ? '已覆盖' : '默认'}</span>
      </span>
      {#if !isOverlay && displayedSources.length > 1}
        <div class="ml-0.5 inline-flex items-center" data-no-drag>
          <button
            type="button"
            disabled={orderSaving || idx <= 0}
            onclick={() => handleMoveSource(s.name, -1)}
            aria-label={`前移 ${s.label}`}
            title="前移一位"
            class="ui-btn-ghost p-1 disabled:opacity-25"
          >
            <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path fill-rule="evenodd" d="M14.77 12.79a.75.75 0 01-1.06-.02L10 8.832 6.29 12.77a.75.75 0 11-1.08-1.04l4.25-4.5a.75.75 0 011.08 0l4.25 4.5a.75.75 0 01-.02 1.06z" clip-rule="evenodd" />
            </svg>
          </button>
          <button
            type="button"
            disabled={orderSaving || idx >= displayedSources.length - 1}
            onclick={() => handleMoveSource(s.name, 1)}
            aria-label={`后移 ${s.label}`}
            title="后移一位"
            class="ui-btn-ghost p-1 disabled:opacity-25"
          >
            <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path fill-rule="evenodd" d="M5.23 7.21a.75.75 0 011.06.02L10 11.168l3.71-3.938a.75.75 0 111.08 1.04l-4.25 4.5a.75.75 0 01-1.08 0l-4.25-4.5a.75.75 0 01.02-1.06z" clip-rule="evenodd" />
            </svg>
          </button>
        </div>
      {/if}
    </div>

    {#if isOverlay}
      <span class="ui-btn-secondary px-2 py-0.5 text-[11px]">单源测试</span>
    {:else}
      <div class="flex shrink-0 items-center gap-1">
        {#if s.is_custom}
          <button
            type="button"
            onclick={() => openEditCustomSource(s)}
            class="ui-btn-secondary px-2 py-0.5 text-[11px]"
          >
            编辑
          </button>
          <button
            type="button"
            onclick={() => handleDeleteCustomSource(s)}
            class="ui-btn-danger px-2 py-0.5 text-[11px]"
          >
            删除
          </button>
        {/if}
        <button
          type="button"
          disabled={testingSourceName === s.name}
          onclick={() => handleTestSource(s.name)}
          class="ui-btn-secondary px-2 py-0.5 text-[11px]"
        >
          {testingSourceName === s.name ? '探测中…' : '单源测试'}
        </button>
      </div>
    {/if}
  </div>
{/snippet}

<div class="space-y-5">
  <!-- Control & Targets Bar -->
  <section class="ui-panel p-4">
    <div class="flex flex-wrap items-center justify-between gap-3">
      <div class="space-y-1.5">
        <div class="flex flex-wrap items-center gap-2">
          <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
            监控运行状态与推送目标
          </h2>
          <span class="ui-badge ui-badge-emerald rounded-full px-2 py-0.5 text-[11px]">
            通道：{overview.qq_mode === 'websocket' ? 'WebSocket 长连接' : overview.qq_mode === 'webhook' ? 'Webhook 回调' : overview.qq_mode}
          </span>
          {#if overview.qq_dry_run}
            <span class="ui-badge ui-badge-amber rounded-full px-2 py-0.5 text-[11px]">
              演练模式（不实际发 QQ）
            </span>
          {/if}
          <span class="text-xs text-[var(--text-muted)]">待重试：{overview.pending_pushes}</span>
          {#each eventCountEntries as [st, cnt] (st)}
            <span class="ui-badge ui-badge-neutral px-1.5 py-0.5 text-[11px]">
              {eventStatusLabel(st)} {cnt}
            </span>
          {/each}
          {#if overview.last_failover}
            <span
              class="ui-badge ui-badge-amber rounded-full px-2 py-0.5 text-[11px]"
              title={overview.last_failover.reason}
            >
              最近备援：{overview.last_failover.from} → {overview.last_failover.to}
            </span>
          {/if}
        </div>
        <div class="flex flex-wrap gap-1.5 pt-0.5">
          {#if overview.targets.length === 0}
            <span class="text-xs text-[var(--text-faint)]">
              暂无 QQ 订阅目标（在 QQ 发 /subscribe 自动登记）
            </span>
          {:else}
            {#each overview.targets as t (`${t.target_type}:${t.target_id}`)}
              <span class="ui-well px-2.5 py-0.5 text-[11px] text-[var(--text-secondary)]">
                {t.target_type} · {t.label || shortId(t.target_id)} ({t.origin})
              </span>
            {/each}
          {/if}
        </div>
      </div>

      <div class="flex flex-wrap items-center gap-2">
        <button
          type="button"
          disabled={checking}
          onclick={handleCheckNow}
          class="ui-btn-primary px-3.5 py-1.5 text-xs"
        >
          {checking ? '检查中…' : '立即全量检查'}
        </button>
        <button
          type="button"
          disabled={pushing}
          onclick={handleTestPush}
          class="ui-btn-secondary px-3.5 py-1.5 text-xs"
        >
          {pushing ? '发送中…' : '发送测试通知'}
        </button>
      </div>
    </div>
  </section>

  <!-- Weather Subscriptions -->
  <section class="ui-panel p-4">
    <div class="mb-3 flex items-center justify-between">
      <div>
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          区级天气定时提醒 ({overview.weather_subscriptions.length})
        </h2>
        <p class="mt-0.5 text-xs text-[var(--text-muted)]">
          QQ 发送 /weather 地区 或在聊天中直接口语调整（如“周末别发天气了”“改成8点发”），也可在此管理
        </p>
      </div>
    </div>
    {#if overview.weather_subscriptions.length === 0}
      <p class="py-4 text-center text-xs text-[var(--text-faint)]">暂无天气订阅记录</p>
    {:else}
      <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
        {#each overview.weather_subscriptions as w (w.session_key)}
          <div class="ui-well p-3 text-xs">
            <div class="flex items-start justify-between gap-2">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="font-semibold text-[var(--text-primary)]">{w.location_name}</span>
                  <span class="ui-badge ui-badge-sky px-1.5 py-0.5 text-[11px]">
                    {w.mode === 'daily' ? '定时播报' : '仅雨雪'} · {w.weekdays_label || '每天'} {w.notify_time}
                  </span>
                  {#if w.paused_active && w.paused_until}
                    <span class="ui-badge ui-badge-amber px-1.5 py-0.5 text-[11px]">
                      暂停至 {w.paused_until}
                    </span>
                  {/if}
                  {#if !w.enabled}
                    <span class="ui-badge ui-badge-neutral px-1.5 py-0.5 text-[11px]">已停用</span>
                  {/if}
                </div>
                <div class="mt-1 text-[11px] text-[var(--text-muted)]">
                  对象：{w.label || shortId(w.target_id)} · 上次推送：{w.last_notified_date || '无'}
                </div>
                {#if w.last_summary}
                  <div class="mt-1 text-[11px] text-[var(--text-secondary)]">{w.last_summary}</div>
                {/if}
              </div>
              <div class="flex shrink-0 items-center gap-1">
                <button
                  type="button"
                  disabled={wTestingKey !== null}
                  onclick={() => handleTestWeather(w, false)}
                  class="ui-btn-secondary px-2 py-1 text-[11px]"
                >
                  {wTestingKey === `${w.session_key}:preview` ? '加载中…' : '预览'}
                </button>
                <button
                  type="button"
                  disabled={wTestingKey !== null}
                  onclick={() => handleTestWeather(w, true)}
                  class="ui-btn-secondary px-2 py-1 text-[11px]"
                >
                  {wTestingKey === `${w.session_key}:send` ? '发送中…' : '推送'}
                </button>
                <button
                  type="button"
                  onclick={() => openWeatherEdit(w)}
                  class="ui-btn-secondary px-2 py-1 text-[11px]"
                >
                  编辑
                </button>
                <button
                  type="button"
                  onclick={() => handleDeleteWeather(w)}
                  class="ui-btn-danger px-2 py-1 text-[11px]"
                >
                  删除
                </button>
              </div>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </section>

  <!-- Scheduled Reminders & SQLite Hot Backups (Items 1 & 7b) -->
  <div class="grid grid-cols-1 gap-5 xl:grid-cols-2">
    <section class="ui-panel p-4">
      <div class="mb-3">
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          定时提醒与个人备忘 ({(overview.reminders || []).length})
        </h2>
        <p class="mt-0.5 text-xs text-[var(--text-muted)]">
          支持在聊天中随口说或发 /remind 创建，60 分钟内短时提醒优先复用回复通道，不占主动额度
        </p>
      </div>
      <form onsubmit={handleCreateReminder} class="mb-3 flex flex-wrap gap-2">
        {#if overview.targets.length > 0 && validRemSelectedTarget !== '__custom__'}
          <div class="w-44">
            <CustomSelect
              size="sm"
              ariaLabel="提醒推送对象"
              options={remTargetOptions}
              value={validRemSelectedTarget || `${overview.targets[0].target_type}:${overview.targets[0].target_id}`}
              onchange={(v) => (remSelectedTarget = v)}
            />
          </div>
        {:else}
          <div class="flex items-center gap-1">
            <input
              type="text"
              bind:value={remSession}
              aria-label="提醒目标会话标识"
              placeholder="会话 ID（如 c2c:xxx）"
              class="ui-input w-40 px-2.5 py-1.5 font-mono text-xs"
            />
            {#if overview.targets.length > 0}
              <button
                type="button"
                onclick={() => (remSelectedTarget = '')}
                class="ui-btn-ghost px-1.5 py-1 text-[11px]"
              >
                选已有
              </button>
            {/if}
          </div>
        {/if}
        <input
          type="text"
          bind:value={remSpec}
          aria-label="提醒时间与内容"
          placeholder="如：20分钟后 拿快递 / 每周五 17:00 写周报"
          class="ui-input min-w-[12rem] flex-1 px-2.5 py-1.5 text-xs"
        />
        <button
          type="submit"
          disabled={remSaving || !remSpec.trim() || !effectiveRemSession}
          class="ui-btn-accent-soft px-3 py-1.5 text-xs"
        >
          <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
          </svg>
          <span>{remSaving ? '创建中…' : '新增'}</span>
        </button>
      </form>
      {#if (overview.reminders || []).length === 0}
        <p class="py-3 text-center text-xs text-[var(--text-faint)]">暂无待执行提醒</p>
      {:else}
        <div class="ui-list max-h-56 overflow-y-auto text-xs">
          {#each overview.reminders || [] as r (r.id)}
            <div class="ui-list-row">
              <div class="min-w-0">
                <div class="flex flex-wrap items-center gap-1.5">
                  <span class="font-medium text-[var(--text-primary)]">{r.content}</span>
                  <span class="ui-badge ui-badge-sky px-1.5 py-0.5 text-[11px]">{r.repeat_label}</span>
                  {#if r.has_passive_reply}
                    <span class="ui-badge ui-badge-emerald px-1.5 py-0.5 text-[11px]">免额度通道</span>
                  {/if}
                </div>
                <div class="mt-0.5 text-[11px] text-[var(--text-muted)]">
                  #{r.id} · {r.fire_local} · {r.label || shortId(r.session_key)}
                </div>
              </div>
              <button
                type="button"
                onclick={() => handleDeleteReminder(r)}
                class="ui-btn-danger shrink-0 px-2 py-1 text-[11px]"
              >
                删除
              </button>
            </div>
          {/each}
        </div>
      {/if}
    </section>

    <section class="ui-panel p-4">
      <div class="mb-3 flex items-center justify-between gap-2">
        <div>
          <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
            数据库在线备份 ({(overview.backups || []).length} / 7)
          </h2>
          <p class="mt-0.5 text-xs text-[var(--text-muted)]">
            每日凌晨自动在线快照，滚动保留最近 7 份，支持随时一键备份与下载
          </p>
        </div>
        <button
          type="button"
          disabled={backupCreating}
          onclick={handleCreateBackup}
          class="ui-btn-accent-soft shrink-0 px-3 py-1.5 text-xs"
        >
          {backupCreating ? '备份中…' : '立即备份'}
        </button>
      </div>
      {#if (overview.backups || []).length === 0}
        <p class="py-6 text-center text-xs text-[var(--text-faint)]">
          尚未生成备份文件，点击右上角「立即备份」即可打包当前完整记忆与配置
        </p>
      {:else}
        <div class="ui-list max-h-56 overflow-y-auto text-xs">
          {#each overview.backups || [] as b (b.filename)}
            <div class="ui-list-row">
              <div class="min-w-0">
                <div class="truncate font-mono font-medium text-[var(--text-primary)]">{b.filename}</div>
                <div class="text-[11px] text-[var(--text-muted)]">{formatBytes(b.size_bytes)}</div>
              </div>
              <a
                href={`/api/monitor/backups/${encodeURIComponent(b.filename)}`}
                download={b.filename}
                class="ui-btn-secondary shrink-0 px-2.5 py-1 text-[11px]"
              >
                下载
              </a>
            </div>
          {/each}
        </div>
      {/if}
    </section>
  </div>

  <!-- Monitoring Sources (Unwrapped Flat Panel Grid — Zero Nested Cards) -->
  <section class="space-y-2.5">
    <div class="flex flex-wrap items-center justify-between gap-2 px-0.5">
      <div>
        <h2 class="text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
          监控数据源 <span class="font-normal text-[var(--text-muted)]">({displayedSources.length})</span>
        </h2>
        <p class="mt-0.5 text-xs text-[var(--text-muted)]">
          支持动态启停、单源探测，长按卡片或点击上下箭头可调整顺序
        </p>
      </div>
      <div class="flex items-center gap-2">
        {#if draggingName}
          <span class="ui-badge ui-badge-emerald rounded-full px-2.5 py-0.5 text-[11px]">
            拖动调整顺序 · 松手保存 · Esc 取消
          </span>
        {:else if orderSaving}
          <span class="text-[11px] text-[var(--text-muted)]">保存排序中…</span>
        {:else if isCustomOrder}
          <button
            type="button"
            onclick={handleResetSourceOrder}
            class="ui-btn-secondary px-2.5 py-1 text-[11px]"
          >
            恢复默认排序
          </button>
        {/if}
        <button
          type="button"
          onclick={openNewCustomSource}
          class="ui-btn-accent-soft px-2.5 py-1 text-[11px]"
        >
          <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path d="M10.75 4.75a.75.75 0 00-1.5 0v4.5h-4.5a.75.75 0 000 1.5h4.5v4.5a.75.75 0 001.5 0v-4.5h4.5a.75.75 0 000-1.5h-4.5v-4.5z" />
          </svg>
          <span>新增自定义源</span>
        </button>
      </div>
    </div>

    <div
      bind:this={sourceGridEl}
      onclickcapture={handleGridClickCapture}
      class="relative grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3"
    >
      {#each displayedSources as s, idx (s.name)}
        {@const isDragged = draggingName === s.name}
        {@const isPressing = pressingName === s.name}
        <div animate:flip={{ duration: 180 }} class="relative h-full">
          <div
            use:longPressCard={s.name}
            class="ui-panel group relative flex h-full flex-col justify-between overflow-hidden p-3.5 text-xs transition-all duration-150 {isDragged
              ? 'border-dashed border-[var(--accent-border)] bg-[var(--accent-soft)]'
              : isPressing
                ? 'scale-[0.985] select-none border-[var(--accent)]'
                : s.enabled
                  ? 'hover:border-[var(--border-strong)]'
                  : 'opacity-65 hover:border-[var(--border-default)]'}"
          >
            {#if isDragged}
              <div
                class="pointer-events-none flex h-full flex-col justify-between opacity-0"
                aria-hidden="true"
              >
                {@render sourceCardBody(s, true, idx)}
              </div>
              <div class="pointer-events-none absolute inset-0 flex items-center justify-center text-[11px] font-medium text-[var(--accent-text)]">
                松手放置到此处
              </div>
            {:else}
              {@render sourceCardBody(s, false, idx)}
            {/if}

            {#if isPressing}
              <div
                class="hold-progress-bar pointer-events-none absolute inset-x-0 bottom-0 h-0.5 origin-left"
                style="background-color: var(--accent);"
              ></div>
            {/if}
          </div>
        </div>
      {/each}
    </div>
  </section>

  {#if draggingSource}
    <div
      aria-hidden="true"
      class="pointer-events-none fixed left-0 top-0 z-50 flex flex-col justify-between rounded-[0.875rem] bg-[var(--bg-elevated)] p-3.5 text-xs"
      style="width: {dragCardPos.width}px; min-height: {dragCardPos.height}px; transform: translate3d({dragCardPos.x}px, {dragCardPos.y}px, 0) scale(1.03); will-change: transform; box-shadow: var(--shadow-drag);"
    >
      {@render sourceCardBody(draggingSource, true, -1)}
    </div>
  {/if}

  <!-- Latest Reset Events (Borderless Grouped Inset Feed) -->
  <section class="ui-panel p-4">
    <h2 class="mb-3 text-sm font-semibold tracking-[-0.01em] text-[var(--text-primary)]">
      近期重置事件记录 ({overview.latest_events.length})
    </h2>
    {#if overview.latest_events.length === 0}
      <p class="py-6 text-center text-xs text-[var(--text-faint)]">暂无记录到的重置公告</p>
    {:else}
      <div class="ui-list text-xs">
        {#each overview.latest_events as ev (ev.fingerprint)}
          {@const extUrl = safeExternalUrl(ev.url)}
          {@const cleanTitle = cleanEventText(ev.title)}
          {@const cleanTitleZh = cleanEventText(ev.title_zh || '')}
          {@const cleanTitleEn = cleanEventText(ev.title_en || '')}
          {@const cleanSummary = cleanEventText(ev.summary)}
          {@const cleanSummaryZh = cleanEventText(ev.summary_zh || '')}
          {@const cleanSummaryEn = cleanEventText(ev.summary_en || '')}
          {@const primaryTitle = cleanTitleZh || cleanTitle}
          {@const origTitle = cleanTitleZh ? cleanTitle : cleanTitleEn}
          {@const primarySummary = cleanSummaryZh || cleanSummary}
          {@const origSummary = cleanSummaryZh ? cleanSummary : cleanSummaryEn}
          {@const showSummary =
            !!primarySummary &&
            cleanSummary !== cleanTitle &&
            primarySummary !== primaryTitle &&
            !primaryTitle.includes(primarySummary)}
          <div class="ui-list-row block py-3">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="ui-badge ui-badge-emerald px-1.5 py-0.5">
                  {ev.product_label}
                </span>
                <span class="ui-badge ui-badge-neutral px-1.5 py-0.5">
                  {ev.tier === 'official' ? '权威' : '社区'} · {ev.kind_label}
                </span>
                {#if ev.scope}
                  <span class="text-[var(--text-muted)]">范围：{ev.scope}</span>
                {/if}
                {#if ev.author}
                  <span class="font-mono text-[11px] text-[var(--text-muted)]">{ev.author}</span>
                {/if}
                {#if ev.reset_at}
                  <span class="ui-badge ui-badge-amber px-1.5 py-0.5">
                    重置：{ev.reset_at}
                  </span>
                {/if}
              </div>
              <div class="flex items-center gap-2 text-[11px] text-[var(--text-faint)]">
                <span>
                  {ev.published_is_fallback ? '收录' : '发布'}：{ev.published_at} · {ev.source_label}
                </span>
                {#if extUrl}
                  <a
                    href={extUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="inline-flex items-center gap-0.5 font-medium text-[var(--tone-sky-text)] hover:underline"
                  >
                    <span>原帖</span>
                    <svg class="h-3 w-3" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
                      <path
                        fill-rule="evenodd"
                        d="M5.22 14.78a.75.75 0 001.06 0l7.22-7.22v5.69a.75.75 0 001.5 0v-7.5a.75.75 0 00-.75-.75h-7.5a.75.75 0 000 1.5h5.69l-7.22 7.22a.75.75 0 000 1.06z"
                        clip-rule="evenodd"
                      />
                    </svg>
                  </a>
                {/if}
              </div>
            </div>
            <p class="mt-1.5 font-medium text-[var(--text-primary)]">{primaryTitle}</p>
            {#if origTitle && origTitle !== primaryTitle}
              <p class="mt-0.5 text-[11px] text-[var(--text-faint)]">原文：{origTitle}</p>
            {/if}
            {#if showSummary}
              <p class="mt-1 line-clamp-2 text-[11px] leading-relaxed text-[var(--text-muted)]">
                {primarySummary}
              </p>
              {#if origSummary && origSummary !== primarySummary}
                <p class="mt-0.5 line-clamp-2 text-[11px] text-[var(--text-faint)]">
                  原文：{origSummary}
                </p>
              {/if}
            {/if}
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>

<!-- Single Source Probe Modal -->
<Modal
  open={sourceTestModal !== null}
  title={sourceTestModal ? `数据源探测 · ${sourceTestModal.label}` : ''}
  maxWidth="max-w-xl"
  dismissOnBackdrop={true}
  onclose={() => (sourceTestModal = null)}
>
  {#if sourceTestModal}
    <div class="space-y-3 text-xs">
      <div class="flex flex-wrap items-center gap-2">
        <span
          class="ui-badge rounded-full px-2.5 py-0.5 {sourceTestModal.ok
            ? 'ui-badge-emerald'
            : 'ui-badge-rose'}"
        >
          {sourceTestModal.ok ? '探测正常' : '探测失败'}
        </span>
        <span class="text-[var(--text-muted)]">耗时 {sourceTestModal.duration_ms}ms</span>
        <span class="text-[var(--text-muted)]">
          原始 {sourceTestModal.raw_count} 条 · 命中 {sourceTestModal.matched_count} 条
        </span>
      </div>
      {#if sourceTestModal.error}
        <div class="rounded-lg border border-[var(--tone-rose-border)] bg-[var(--tone-rose-bg)] p-2.5 text-[var(--tone-rose-text)]">
          {sourceTestModal.error}
        </div>
      {/if}
      {#if sourceTestModal.samples.length > 0}
        <div class="space-y-2">
          <div class="text-[var(--text-muted)]">最新命中样例：</div>
          {#each sourceTestModal.samples as sm, i (i)}
            <div class="ui-well p-2.5">
              <div class="text-[11px] font-medium text-[var(--accent-text)]">
                [{sm.product_label} · {sm.kind_label} · {sm.confidence}] {sm.published_at}
              </div>
              <div class="mt-1 text-[var(--text-primary)]">{sm.title}</div>
            </div>
          {/each}
        </div>
      {:else if sourceTestModal.ok}
        <p class="text-[var(--text-muted)]">当前无命中重置关键词的条目（源本身连接正常）。</p>
      {/if}
    </div>
  {/if}
</Modal>

<!-- Weather Preview Modal -->
<Modal
  open={weatherPreviewModal !== null}
  title={weatherPreviewModal ? weatherPreviewModal.title : ''}
  maxWidth="max-w-lg"
  dismissOnBackdrop={true}
  onclose={() => (weatherPreviewModal = null)}
>
  {#if weatherPreviewModal}
    <div class="space-y-3 text-xs">
      <div class="flex items-center gap-2">
        <span
          class="ui-badge rounded-full px-2.5 py-0.5 {weatherPreviewModal.isRainSnow
            ? 'ui-badge-sky'
            : 'ui-badge-emerald'}"
        >
          {weatherPreviewModal.isRainSnow ? '有雨雪（会触发仅雨雪模式）' : '无雨雪'}
        </span>
      </div>
      <div class="ui-well whitespace-pre-wrap p-3.5 text-sm leading-relaxed text-[var(--text-primary)]">
        {weatherPreviewModal.message}
      </div>
    </div>
  {/if}
</Modal>

<!-- Weather Subscription Edit Modal -->
<Modal
  open={editingWeather !== null}
  title={editingWeather ? `编辑天气订阅 · ${editingWeather.location_name}` : ''}
  maxWidth="max-w-md"
  onclose={() => (editingWeather = null)}
>
  <div class="space-y-3.5 text-xs">
    <div>
      <label for="w-loc" class="mb-1 block font-medium text-[var(--text-secondary)]">
        城市 / 区县名称
      </label>
      <input
        id="w-loc"
        type="text"
        bind:value={wLocation}
        placeholder="例如 烟台莱山区 / 杭州余杭区"
        class="ui-input w-full px-3 py-2 text-sm"
      />
    </div>
    <div class="grid grid-cols-2 gap-3">
      <div>
        <span class="mb-1 block font-medium text-[var(--text-secondary)]">提醒模式</span>
        <CustomSelect
          ariaLabel="天气提醒模式"
          options={[
            { value: 'daily', label: '每天提醒' },
            { value: 'rain_snow', label: '仅雨雪提醒' },
          ]}
          value={wMode}
          onchange={(v) => (wMode = v as 'daily' | 'rain_snow')}
        />
      </div>
      <div>
        <label for="w-time" class="mb-1 block font-medium text-[var(--text-secondary)]">
          推送时间
        </label>
        <input
          id="w-time"
          type="time"
          bind:value={wTime}
          class="ui-input w-full px-3 py-1.5 font-mono text-sm"
        />
      </div>
    </div>
    <div>
      <div class="mb-1.5 flex items-center justify-between">
        <span class="font-medium text-[var(--text-secondary)]">推送星期</span>
        <div class="flex items-center gap-1.5 text-[11px]">
          <button
            type="button"
            onclick={() => (wDays = [1, 2, 3, 4, 5, 6, 7])}
            class="cursor-pointer text-[var(--text-muted)] hover:text-[var(--accent-text)]"
          >
            每天
          </button>
          <span class="text-[var(--border-strong)]">·</span>
          <button
            type="button"
            onclick={() => (wDays = [1, 2, 3, 4, 5])}
            class="cursor-pointer text-[var(--text-muted)] hover:text-[var(--accent-text)]"
          >
            工作日
          </button>
          <span class="text-[var(--border-strong)]">·</span>
          <button
            type="button"
            onclick={() => (wDays = [6, 7])}
            class="cursor-pointer text-[var(--text-muted)] hover:text-[var(--accent-text)]"
          >
            仅周末
          </button>
        </div>
      </div>
      <div class="grid grid-cols-7 gap-1.5">
        {#each WEEKDAY_ITEMS as item (item.day)}
          {@const active = wDays.includes(item.day)}
          <button
            type="button"
            onclick={() => toggleWeekday(item.day)}
            class="cursor-pointer rounded-lg border py-1.5 text-center text-xs font-medium transition-colors duration-150 {active
              ? 'border-[var(--accent-border)] bg-[var(--accent-soft)] text-[var(--accent-text)]'
              : 'border-[var(--border-subtle)] bg-[var(--bg-recessed)] text-[var(--text-muted)] hover:border-[var(--border-default)] hover:text-[var(--text-primary)]'}"
          >
            周{item.label}
          </button>
        {/each}
      </div>
    </div>
    <div>
      <div class="mb-1 flex items-center justify-between">
        <label for="w-pause" class="font-medium text-[var(--text-secondary)]">
          临时暂停至（含当天，留空不暂停）
        </label>
        {#if wPausedUntil}
          <button
            type="button"
            onclick={() => (wPausedUntil = '')}
            class="cursor-pointer text-[11px] text-[var(--tone-amber-text)] hover:underline"
          >
            清除暂停
          </button>
        {/if}
      </div>
      <input
        id="w-pause"
        type="date"
        bind:value={wPausedUntil}
        class="ui-input w-full px-3 py-1.5 font-mono text-sm"
      />
    </div>
    <div class="ui-well flex items-center justify-between px-3 py-2">
      <span class="text-[var(--text-secondary)]">启用天气定时推送</span>
      <Switch bind:checked={wEnabled} label="启用天气订阅" />
    </div>
  </div>
  {#snippet footer()}
    <button
      type="button"
      onclick={() => (editingWeather = null)}
      class="ui-btn-secondary px-3.5 py-1.5 text-xs"
    >
      取消
    </button>
    <button
      type="button"
      disabled={wSaving}
      onclick={handleSaveWeather}
      class="ui-btn-primary px-4 py-1.5 text-xs"
    >
      {wSaving ? '保存中…' : '保存订阅'}
    </button>
  {/snippet}
</Modal>

<!-- Custom Monitor Source Modal (Item 7c) -->
<Modal
  open={customSrcOpen}
  title={editingCustomSrcName ? `编辑自定义数据源 · ${editingCustomSrcName}` : '新增自定义监控数据源'}
  maxWidth="max-w-md"
  onclose={() => (customSrcOpen = false)}
>
  <div class="space-y-3 text-xs">
    {#if !editingCustomSrcName}
      <div>
        <label for="cs-name" class="mb-1 block font-medium text-[var(--text-secondary)]">
          唯一标识（字母/数字/下划线）
        </label>
        <input
          id="cs-name"
          type="text"
          bind:value={csName}
          placeholder="如 my_rss_feed"
          class="ui-input w-full px-3 py-1.5 font-mono text-sm"
        />
      </div>
    {/if}
    <div>
      <label for="cs-label" class="mb-1 block font-medium text-[var(--text-secondary)]">显示名称</label>
      <input
        id="cs-label"
        type="text"
        bind:value={csLabel}
        placeholder="如 OpenAI 官方博客 RSS"
        class="ui-input w-full px-3 py-1.5 text-sm"
      />
    </div>
    <div class="grid grid-cols-2 gap-3">
      <div>
        <span class="mb-1 block font-medium text-[var(--text-secondary)]">抓取器类型</span>
        <CustomSelect
          ariaLabel="抓取器类型"
          options={[
            { value: 'rss', label: 'RSS / Atom' },
            { value: 'json_api', label: 'JSON API' },
            { value: 'v2ex', label: 'V2EX' },
            { value: 'aihot', label: 'AIHOT' },
            { value: 'resetbeacon', label: 'ResetBeacon' },
            { value: 'antigravity_resets', label: 'Antigravity Resets' },
          ]}
          value={csType}
          onchange={(v) => (csType = v)}
        />
      </div>
      <div>
        <span class="mb-1 block font-medium text-[var(--text-secondary)]">权威级别</span>
        <CustomSelect
          ariaLabel="权威级别"
          options={[
            { value: 'community', label: '社区来源' },
            { value: 'official', label: '官方权威' },
          ]}
          value={csTier}
          onchange={(v) => (csTier = v as 'community' | 'official')}
        />
      </div>
    </div>
    <div>
      <label for="cs-url" class="mb-1 block font-medium text-[var(--text-secondary)]">数据源 URL</label>
      <input
        id="cs-url"
        type="text"
        bind:value={csUrl}
        placeholder="https://example.com/feed.xml"
        class="ui-input w-full px-3 py-1.5 font-mono text-xs"
      />
    </div>
    <div class="grid grid-cols-2 gap-3">
      <div>
        <label for="cs-int" class="mb-1 block font-medium text-[var(--text-secondary)]">轮询间隔 (秒)</label>
        <input
          id="cs-int"
          type="number"
          min="30"
          max="86400"
          bind:value={csInterval}
          class="ui-input w-full px-3 py-1.5 text-sm"
        />
      </div>
      <div class="ui-well flex items-center justify-between px-3 py-2 self-end">
        <span class="text-[var(--text-secondary)]">启用</span>
        <Switch bind:checked={csEnabled} label="启用数据源" />
      </div>
    </div>
  </div>
  {#snippet footer()}
    <button
      type="button"
      onclick={() => (customSrcOpen = false)}
      class="ui-btn-secondary px-3.5 py-1.5 text-xs"
    >
      取消
    </button>
    <button
      type="button"
      disabled={csSaving || (!editingCustomSrcName && !csName.trim()) || !csUrl.trim()}
      onclick={handleSaveCustomSource}
      class="ui-btn-primary px-4 py-1.5 text-xs"
    >
      {csSaving ? '保存中…' : '保存数据源'}
    </button>
  {/snippet}
</Modal>
