<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    open = false,
    title = '',
    maxWidth = 'max-w-2xl',
    onclose,
    children,
    footer,
  }: {
    open: boolean;
    title: string;
    maxWidth?: string;
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
  } = $props();

  $effect(() => {
    if (!open) return;
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape' && !ev.defaultPrevented) {
        onclose();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  });
</script>

{#if open}
  <!-- Intentionally does NOT close on backdrop click to prevent accidental form loss -->
  <div
    class="fixed inset-0 z-50 flex items-center justify-center p-4 backdrop-blur-sm"
    style="background-color: var(--backdrop);"
    role="dialog"
    aria-modal="true"
    aria-label={title}
  >
    <div
      class="ui-modal-enter flex max-h-[90vh] w-full flex-col overflow-hidden rounded-2xl border border-[var(--border-default)] bg-[var(--bg-elevated)] {maxWidth}"
      style="box-shadow: var(--shadow-float);"
    >
      <div class="flex items-center justify-between border-b border-[var(--border-subtle)] px-5 py-3.5">
        <h3 class="text-base font-semibold tracking-[-0.01em] text-[var(--text-primary)]">{title}</h3>
        <button
          type="button"
          onclick={onclose}
          aria-label="关闭弹窗"
          class="ui-btn-ghost rounded-lg p-1.5"
        >
          <svg class="h-4.5 w-4.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
            <path
              d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z"
            />
          </svg>
        </button>
      </div>

      <div class="flex-1 overflow-y-auto px-5 py-4">
        {@render children()}
      </div>

      {#if footer}
        <div class="flex items-center justify-end gap-2 border-t border-[var(--border-subtle)] bg-[var(--bg-surface-2)] px-5 py-3">
          {@render footer()}
        </div>
      {/if}
    </div>
  </div>
{/if}
