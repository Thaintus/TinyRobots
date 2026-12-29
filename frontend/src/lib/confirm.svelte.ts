export interface ConfirmOptions {
  title: string;
  message?: string;
  confirmLabel?: string;
  cancelLabel?: string;
  destructive?: boolean;
}

interface ActiveConfirm extends ConfirmOptions {
  resolve: (accepted: boolean) => void;
}

class ConfirmStore {
  current = $state<ActiveConfirm | null>(null);

  ask(options: ConfirmOptions): Promise<boolean> {
    if (this.current) {
      this.current.resolve(false);
    }
    return new Promise<boolean>((resolve) => {
      this.current = {
        confirmLabel: options.destructive ? '删除' : '确定',
        cancelLabel: '取消',
        destructive: false,
        ...options,
        resolve,
      };
    });
  }

  settle(accepted: boolean) {
    const active = this.current;
    if (!active) return;
    this.current = null;
    active.resolve(accepted);
  }
}

export const confirmDialog = new ConfirmStore();
