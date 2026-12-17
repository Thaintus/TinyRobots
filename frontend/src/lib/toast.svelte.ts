export type ToastKind = 'success' | 'error' | 'info';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

class ToastStore {
  items = $state<ToastItem[]>([]);
  private nextId = 1;

  push(kind: ToastKind, message: string, durationMs = 3400) {
    const id = this.nextId++;
    this.items = [...this.items.slice(-4), { id, kind, message }];
    setTimeout(() => {
      this.dismiss(id);
    }, durationMs);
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
    this.items = this.items.filter((t) => t.id !== id);
  }
}

export const toast = new ToastStore();
