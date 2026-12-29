<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    open = false,
    title = '',
    maxWidth = 'max-w-2xl',
    dismissOnBackdrop = false,
    onclose,
    children,
    footer,
  }: {
    open: boolean;
    title: string;
    maxWidth?: string;
    dismissOnBackdrop?: boolean;
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
  } = $props();

  const FOCUSABLE =
    'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

  let dialogEl = $state<HTMLDivElement | null>(null);
  let bodyEl = $state<HTMLDivElement | null>(null);
  let footerEl = $state<HTMLDivElement | null>(null);

  $effect(() => {
    if (!open) return;
    const prevFocus = document.activeElement as HTMLElement | null;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = 'hidden';

    queueMicrotask(() => {
      const target =
        bodyEl?.querySelector<HTMLElement>(FOCUSABLE) ??
        footerEl?.querySelector<HTMLElement>('.ui-btn-primary, button:not([disabled])') ??
        dialogEl;
      target?.focus?.();
    });

    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape' && !ev.defaultPrevented) {
        onclose();
        return;
      }
      if (ev.key === 'Tab' && !ev.defaultPrevented && dialogEl) {
        const nodes = Array.from(dialogEl.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
          (el) => el.offsetParent !== null
        );
        if (nodes.length === 0) {
          ev.preventDefault();
          dialogEl.focus();
          return;
        }
        const first = nodes[0];
        const last = nodes[nodes.length - 1];
        const cur = document.activeElement as HTMLElement | null;
        if (ev.shiftKey) {
          if (!cur || cur === first || !dialogEl.contains(cur)) {
            ev.preventDefault();
            last.focus();
          }
        } else if (!cur || cur === last || !dialogEl.contains(cur)) {
          ev.preventDefault();
          first.focus();
        }
      }
    };
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('keydown', onKey);
      document.body.style.overflow = prevOverflow;
      prevFocus?.focus?.();
    };
  });
</script>

{#if open}
  <div class="fixed inset-0 z-50 flex items-center justify-center p-4">
    <button
      type="button"
      tabindex="-1"
      aria-label="关闭弹窗"
      onclick={() => {
        if (dismissOnBackdrop) onclose();
      }}
      class="fixed inset-0 backdrop-blur-md {dismissOnBackdrop ? 'cursor-pointer' : 'cursor-default'}"
      style="background-color: var(--backdrop);"
    ></button>
    <div
      bind:this={dialogEl}
      role="dialog"
      aria-modal="true"
      aria-label={title}
      tabindex="-1"
      class="ui-modal-enter relative z-10 flex max-h-[90vh] w-full flex-col overflow-hidden rounded-2xl bg-[var(--bg-elevated)] outline-none {maxWidth}"
      style="box-shadow: var(--shadow-float);"
    >
      <div class="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
        <h3 class="text-[15px] font-semibold tracking-[-0.015em] text-[var(--text-primary)]">{title}</h3>
        <button
          type="button"
          onclick={onclose}
          aria-label="关闭弹窗"
          class="ui-btn-ghost rounded-full p-1"
        >
          <svg class="h-4 w-4" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path
              d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z"
            />
          </svg>
        </button>
      </div>

      <div bind:this={bodyEl} class="flex-1 overflow-y-auto px-5 py-4">
        {@render children()}
      </div>

      {#if footer}
        <div
          bind:this={footerEl}
          class="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] bg-[var(--bg-surface-2)] px-5 py-3"
        >
          {@render footer()}
        </div>
      {/if}
    </div>
  </div>
{/if}
