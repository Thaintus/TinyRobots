<script lang="ts">
  import { confirmDialog } from '../../lib/confirm.svelte';

  let cancelBtn = $state<HTMLButtonElement | null>(null);
  let confirmBtn = $state<HTMLButtonElement | null>(null);

  $effect(() => {
    const req = confirmDialog.current;
    if (!req) return;
    const prevFocus = document.activeElement as HTMLElement | null;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';
    queueMicrotask(() => (req.destructive ? cancelBtn : confirmBtn)?.focus());
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') {
        ev.preventDefault();
        confirmDialog.settle(false);
        return;
      }
      if (ev.key === 'Tab') {
        ev.preventDefault();
        if (document.activeElement === cancelBtn) {
          confirmBtn?.focus();
        } else {
          cancelBtn?.focus();
        }
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      document.body.style.overflow = prevOverflow;
      prevFocus?.focus?.();
    };
  });
</script>

{#if confirmDialog.current}
  {@const req = confirmDialog.current}
  <div class="fixed inset-0 z-[90] flex items-center justify-center p-4">
    <button
      type="button"
      tabindex="-1"
      aria-label="取消操作"
      onclick={() => confirmDialog.settle(false)}
      class="fixed inset-0 cursor-default backdrop-blur-md"
      style="background-color: var(--backdrop);"
    ></button>
    <div
      role="alertdialog"
      aria-modal="true"
      aria-labelledby="confirm-dialog-title"
      aria-describedby={req.message ? 'confirm-dialog-desc' : undefined}
      tabindex="-1"
      class="ui-modal-enter relative z-10 w-full max-w-[360px] overflow-hidden rounded-2xl bg-[var(--bg-elevated)] p-5 text-center outline-none"
      style="box-shadow: var(--shadow-float);"
    >
      <div
        class="mx-auto mb-3 flex h-10 w-10 items-center justify-center rounded-full {req.destructive
          ? 'bg-[var(--tone-rose-bg)] text-[var(--tone-rose-text)]'
          : 'bg-[var(--accent-soft)] text-[var(--accent-text)]'}"
      >
        {#if req.destructive}
          <svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M12 9v4m0 4h.01" />
            <path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0Z" />
          </svg>
        {:else}
          <svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <circle cx="12" cy="12" r="9" />
            <path d="M12 8v4m0 4h.01" />
          </svg>
        {/if}
      </div>

      <h3
        id="confirm-dialog-title"
        class="text-[15px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]"
      >
        {req.title}
      </h3>
      {#if req.message}
        <p
          id="confirm-dialog-desc"
          class="mt-1.5 text-xs leading-relaxed text-[var(--text-muted)]"
        >
          {req.message}
        </p>
      {/if}

      <div class="mt-5 grid grid-cols-2 gap-2.5">
        <button
          bind:this={cancelBtn}
          type="button"
          onclick={() => confirmDialog.settle(false)}
          class="ui-btn-secondary py-2 text-xs"
        >
          {req.cancelLabel || '取消'}
        </button>
        <button
          bind:this={confirmBtn}
          type="button"
          onclick={() => confirmDialog.settle(true)}
          class="{req.destructive ? 'ui-btn-danger-solid' : 'ui-btn-primary'} py-2 text-xs"
        >
          {req.confirmLabel || '确定'}
        </button>
      </div>
    </div>
  </div>
{/if}
