export type ToastKind = 'success' | 'error' | 'info';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

interface TimerState {
  handle: ReturnType<typeof setTimeout> | null;
  startedAt: number;
  remainingMs: number;
}

class ToastStore {
  items = $state<ToastItem[]>([]);
  private nextId = 1;
  private timers = new Map<number, TimerState>();

  private startTimer(id: number, delayMs: number) {
    const existing = this.timers.get(id);
    if (existing?.handle) clearTimeout(existing.handle);
    const ms = Math.max(800, delayMs);
    const handle = setTimeout(() => {
      this.timers.delete(id);
      this.dismiss(id);
    }, ms);
    this.timers.set(id, { handle, startedAt: Date.now(), remainingMs: ms });
  }

  push(kind: ToastKind, message: string, durationMs = 3400) {
    const id = this.nextId++;
    if (this.items.length >= 5) {
      const evicted = this.items.slice(0, this.items.length - 4);
      for (const old of evicted) {
        const st = this.timers.get(old.id);
        if (st?.handle) clearTimeout(st.handle);
        this.timers.delete(old.id);
      }
    }
    this.items = [...this.items.slice(-4), { id, kind, message }];
    this.startTimer(id, durationMs);
  }

  pause(id: number) {
    const st = this.timers.get(id);
    if (!st || !st.handle) return;
    clearTimeout(st.handle);
    const elapsed = Date.now() - st.startedAt;
    this.timers.set(id, {
      handle: null,
      startedAt: 0,
      remainingMs: Math.max(1200, st.remainingMs - elapsed),
    });
  }

  resume(id: number) {
    const st = this.timers.get(id);
    if (!st || st.handle !== null) return;
    if (!this.items.some((t) => t.id === id)) return;
    this.startTimer(id, st.remainingMs);
  }

  success(message: string) {
    this.push('success', message, 3200);
  }

  error(message: string) {
    this.push('error', message, 5200);
  }

  info(message: string) {
    this.push('info', message, 3400);
  }

  dismiss(id: number) {
    const st = this.timers.get(id);
    if (st?.handle) clearTimeout(st.handle);
    this.timers.delete(id);
    if (!this.items.some((t) => t.id === id)) return;
    this.items = this.items.filter((t) => t.id !== id);
  }
}

export const toast = new ToastStore();
