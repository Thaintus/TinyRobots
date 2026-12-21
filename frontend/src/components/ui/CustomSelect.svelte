<script lang="ts">
  export interface SelectOption {
    value: string;
    label: string;
  }

  let {
    options,
    value = $bindable(''),
    placeholder = '请选择',
    size = 'md',
    disabled = false,
    onchange,
  }: {
    options: SelectOption[];
    value?: string;
    placeholder?: string;
    size?: 'sm' | 'md';
    disabled?: boolean;
    onchange?: (next: string) => void;
  } = $props();

  let open = $state(false);
  let rootEl = $state<HTMLDivElement | null>(null);

  const selectedLabel = $derived(
    options.find((o) => o.value === value)?.label ?? placeholder
  );

  function choose(val: string) {
    open = false;
    if (onchange) {
      onchange(val);
    } else {
      value = val;
    }
  }

  $effect(() => {
    if (!open) return;
    const onDocClick = (ev: MouseEvent) => {
      if (rootEl && !rootEl.contains(ev.target as Node)) {
        open = false;
      }
    };
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') {
        ev.preventDefault();
        open = false;
      }
    };
    document.addEventListener('mousedown', onDocClick);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onDocClick);
      document.removeEventListener('keydown', onKey, true);
    };
  });
</script>

<div class="relative inline-block w-full" bind:this={rootEl}>
  <button
    type="button"
    {disabled}
    aria-haspopup="listbox"
    aria-expanded={open}
    onclick={() => {
      if (!disabled) open = !open;
    }}
    class="flex w-full items-center justify-between gap-2 rounded-lg border border-slate-700/70 bg-[#09101f] text-left text-slate-100 transition hover:border-slate-500/80 focus:border-emerald-500/70 focus:outline-none disabled:cursor-not-allowed disabled:opacity-50 {size === 'sm'
      ? 'px-2.5 py-1 text-xs'
      : 'px-3 py-2 text-sm'}"
  >
    <span class="truncate">{selectedLabel}</span>
    <svg
      class="h-3.5 w-3.5 shrink-0 text-slate-400 transition-transform {open ? 'rotate-180' : ''}"
      viewBox="0 0 20 20"
      fill="currentColor"
      aria-hidden="true"
    >
      <path
        fill-rule="evenodd"
        d="M5.23 7.21a.75.75 0 011.06.02L10 11.168l3.71-3.938a.75.75 0 111.08 1.04l-4.25 4.5a.75.75 0 01-1.08 0l-4.25-4.5a.75.75 0 01.02-1.06z"
        clip-rule="evenodd"
      />
    </svg>
  </button>

  {#if open}
    <div
      role="listbox"
      class="absolute left-0 right-0 z-50 mt-1 max-h-60 min-w-[8rem] overflow-y-auto rounded-xl border border-slate-700/80 bg-[#0d1629] p-1 shadow-2xl shadow-black/60 backdrop-blur"
    >
      {#each options as opt (opt.value)}
        <button
          type="button"
          role="option"
          aria-selected={opt.value === value}
          onclick={() => choose(opt.value)}
          class="flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left transition {size === 'sm'
            ? 'text-xs'
            : 'text-sm'} {opt.value === value
            ? 'bg-emerald-500/15 font-medium text-emerald-300'
            : 'text-slate-200 hover:bg-slate-800/80'}"
        >
          <span class="truncate">{opt.label}</span>
          {#if opt.value === value}
            <svg class="h-3.5 w-3.5 shrink-0 text-emerald-400" viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <path
                fill-rule="evenodd"
                d="M16.704 4.153a.75.75 0 01.143 1.052l-8 10.5a.75.75 0 01-1.127.075l-4.5-4.5a.75.75 0 011.06-1.06l3.894 3.893 7.48-9.817a.75.75 0 011.05-.143z"
                clip-rule="evenodd"
              />
            </svg>
          {/if}
        </button>
      {/each}
    </div>
  {/if}
</div>
