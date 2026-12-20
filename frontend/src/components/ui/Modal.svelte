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
    class="fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-4 backdrop-blur-sm"
    role="dialog"
    aria-modal="true"
    aria-label={title}
  >
    <div
      class="flex max-h-[90vh] w-full flex-col overflow-hidden rounded-2xl border border-slate-700/80 bg-[#0d1628] shadow-2xl shadow-black/70 {maxWidth}"
    >
      <div class="flex items-center justify-between border-b border-slate-800/90 px-5 py-3.5">
        <h3 class="text-base font-semibold text-slate-100">{title}</h3>
        <button
          type="button"
          onclick={onclose}
          aria-label="关闭弹窗"
          class="rounded-lg p-1 text-slate-400 transition hover:bg-slate-800 hover:text-slate-100"
        >
          <svg class="h-5 w-5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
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
        <div class="flex items-center justify-end gap-2 border-t border-slate-800/90 bg-[#0a1222] px-5 py-3">
          {@render footer()}
        </div>
      {/if}
    </div>
  </div>
{/if}
