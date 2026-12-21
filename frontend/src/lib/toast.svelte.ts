export type ToastKind = 'success' | 'error' | 'info';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

class ToastStore {
  items = $state<ToastItem[]>([]);
  private nextId = 1;
  private timers = new Map<number, ReturnType<typeof setTimeout>>();

  push(kind: ToastKind, message: string, durationMs = 3400) {
    const id = this.nextId++;
    if (this.items.length >= 5) {
      const evicted = this.items.slice(0, this.items.length - 4);
      for (const old of evicted) {
        const t = this.timers.get(old.id);
        if (t !== undefined) {
          clearTimeout(t);
          this.timers.delete(old.id);
        }
      }
    }
    this.items = [...this.items.slice(-4), { id, kind, message }];
    const timer = setTimeout(() => {
      this.timers.delete(id);
      this.dismiss(id);
    }, durationMs);
    this.timers.set(id, timer);
  }

  success(message: string) {
    this.push('success', message, 3200);
  }

  error(message: string) {
    this.push('error', message, 4800);
  }

  info(message: string) {
    this.push('info', message, 3400);
  }

  dismiss(id: number) {
    const timer = this.timers.get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
      this.timers.delete(id);
    }
    if (!this.items.some((t) => t.id === id)) return;
    this.items = this.items.filter((t) => t.id !== id);
  }
}

export const toast = new ToastStore();
