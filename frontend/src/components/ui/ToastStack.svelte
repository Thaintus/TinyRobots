<script lang="ts">
  import { toast } from '../../lib/toast.svelte';
</script>

<div class="pointer-events-none fixed bottom-4 right-4 z-[60] flex max-w-sm flex-col gap-2">
  {#each toast.items as item (item.id)}
    <div
      role="status"
      class="pointer-events-auto flex items-start justify-between gap-3 rounded-xl border px-3.5 py-2.5 text-sm shadow-xl backdrop-blur {item.kind === 'success'
        ? 'border-emerald-500/40 bg-emerald-950/90 text-emerald-200'
        : item.kind === 'error'
          ? 'border-rose-500/40 bg-rose-950/90 text-rose-200'
          : 'border-sky-500/40 bg-slate-900/95 text-sky-200'}"
    >
      <span class="leading-relaxed">{item.message}</span>
      <button
        type="button"
        onclick={() => toast.dismiss(item.id)}
        aria-label="关闭提示"
        class="shrink-0 opacity-60 transition hover:opacity-100"
      >
        ✕
      </button>
    </div>
  {/each}
</div>
