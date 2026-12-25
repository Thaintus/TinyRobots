<script lang="ts">
  import { theme } from '../../lib/theme.svelte';

  let { showLabels = false }: { showLabels?: boolean } = $props();
</script>

<div
  role="group"
  aria-label="界面主题切换"
  class="inline-flex items-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-recessed)] p-0.5"
>
  <button
    type="button"
    aria-pressed={theme.mode === 'light'}
    title="切换至白昼模式"
    onclick={() => theme.set('light')}
    class="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium transition-all duration-150 {theme.mode === 'light'
      ? 'bg-[var(--bg-surface)] text-[var(--tone-amber-text)] shadow-xs ring-1 ring-[var(--border-subtle)]'
      : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'}"
  >
    <svg class="h-3.5 w-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41" />
    </svg>
    {#if showLabels}
      <span>白昼</span>
    {/if}
  </button>
  <button
    type="button"
    aria-pressed={theme.mode === 'dark'}
    title="切换至黑夜模式"
    onclick={() => theme.set('dark')}
    class="inline-flex cursor-pointer items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium transition-all duration-150 {theme.mode === 'dark'
      ? 'bg-[var(--bg-elevated)] text-[var(--accent-text)] shadow-xs ring-1 ring-[var(--border-subtle)]'
      : 'text-[var(--text-muted)] hover:text-[var(--text-primary)]'}"
  >
    <svg class="h-3.5 w-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" />
    </svg>
    {#if showLabels}
      <span>黑夜</span>
    {/if}
  </button>
</div>
