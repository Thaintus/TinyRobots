<script lang="ts">
  import { toast } from '../../lib/toast.svelte';
</script>

<div class="pointer-events-none fixed bottom-4 right-4 z-[80] flex max-w-sm flex-col gap-2">
  {#each toast.items as item (item.id)}
    <div
      role="status"
      class="ui-toast-enter pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-2.5 text-sm backdrop-blur-md"
      style="background-color: {item.kind === 'success'
        ? 'var(--toast-success-bg)'
        : item.kind === 'error'
          ? 'var(--toast-error-bg)'
          : 'var(--toast-info-bg)'}; border-color: {item.kind === 'success'
        ? 'var(--accent-border)'
        : item.kind === 'error'
          ? 'var(--tone-rose-border)'
          : 'var(--tone-sky-border)'}; color: {item.kind === 'success'
        ? 'var(--accent-text)'
        : item.kind === 'error'
          ? 'var(--tone-rose-text)'
          : 'var(--tone-sky-text)'}; box-shadow: var(--shadow-float);"
    >
      {#if item.kind === 'success'}
        <svg class="mt-0.5 h-4 w-4 shrink-0" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M10 18a8 8 0 100-16 8 8 0 000 16zm3.857-9.809a.75.75 0 00-1.214-.882l-3.483 4.79-1.88-1.88a.75.75 0 10-1.06 1.061l2.5 2.5a.75.75 0 001.137-.089l4-5.5z"
            clip-rule="evenodd"
          />
        </svg>
      {:else if item.kind === 'error'}
        <svg class="mt-0.5 h-4 w-4 shrink-0" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-8-5a.75.75 0 01.75.75v4.5a.75.75 0 01-1.5 0v-4.5A.75.75 0 0110 5zm0 10a1 1 0 100-2 1 1 0 000 2z"
            clip-rule="evenodd"
          />
        </svg>
      {:else}
        <svg class="mt-0.5 h-4 w-4 shrink-0" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-7-4a1 1 0 11-2 0 1 1 0 012 0zM9 9a.75.75 0 000 1.5h.253a.25.25 0 01.244.304l-.459 2.066A1.75 1.75 0 0010.747 15H11a.75.75 0 000-1.5h-.253a.25.25 0 01-.244-.304l.459-2.066A1.75 1.75 0 009.253 9H9z"
            clip-rule="evenodd"
          />
        </svg>
      {/if}
      <span class="flex-1 text-[13px] font-medium leading-relaxed text-[var(--text-primary)]">
        {item.message}
      </span>
      <button
        type="button"
        onclick={() => toast.dismiss(item.id)}
        aria-label="关闭提示"
        class="mt-0.5 shrink-0 rounded p-0.5 opacity-65 transition hover:opacity-100"
      >
        <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
          <path
            d="M6.28 5.22a.75.75 0 00-1.06 1.06L8.94 10l-3.72 3.72a.75.75 0 101.06 1.06L10 11.06l3.72 3.72a.75.75 0 101.06-1.06L11.06 10l3.72-3.72a.75.75 0 00-1.06-1.06L10 8.94 6.28 5.22z"
          />
        </svg>
      </button>
    </div>
  {/each}
</div>
