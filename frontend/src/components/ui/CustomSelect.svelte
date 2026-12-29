<script lang="ts" module>
  let selectSeq = 0;
</script>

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
    ariaLabel,
    ariaLabelledby,
    onchange,
  }: {
    options: SelectOption[];
    value?: string;
    placeholder?: string;
    size?: 'sm' | 'md';
    disabled?: boolean;
    ariaLabel?: string;
    ariaLabelledby?: string;
    onchange?: (next: string) => void;
  } = $props();

  const uid = `csel-${++selectSeq}`;
  const listboxId = `${uid}-list`;

  let open = $state(false);
  let highlightedIdx = $state(-1);
  let rootEl = $state<HTMLDivElement | null>(null);
  let triggerEl = $state<HTMLButtonElement | null>(null);
  let menuEl = $state<HTMLDivElement | null>(null);
  let menuPos = $state({ top: 0, left: 0, width: 160, maxHeight: 240 });

  const selectedLabel = $derived(
    options.find((o) => o.value === value)?.label ?? placeholder
  );
  const activeOptionId = $derived(
    open && highlightedIdx >= 0 && highlightedIdx < options.length
      ? `${uid}-opt-${highlightedIdx}`
      : undefined
  );

  function computeMenuPosition() {
    if (!triggerEl) return;
    const rect = triggerEl.getBoundingClientRect();
    const gap = 6;
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const width = Math.max(rect.width, 136);
    const left = Math.min(Math.max(8, rect.left), Math.max(8, vw - width - 8));
    const spaceBelow = vh - rect.bottom - gap - 12;
    const spaceAbove = rect.top - gap - 12;
    const estHeight = Math.min(240, options.length * (size === 'sm' ? 30 : 34) + 12);

    if (spaceBelow < estHeight && spaceAbove > spaceBelow) {
      const mh = Math.min(240, Math.max(100, spaceAbove));
      const actualH = Math.min(mh, estHeight);
      menuPos = { top: Math.max(8, rect.top - gap - actualH), left, width, maxHeight: mh };
    } else {
      const mh = Math.min(240, Math.max(100, spaceBelow));
      menuPos = { top: rect.bottom + gap, left, width, maxHeight: mh };
    }
  }

  function openMenu() {
    computeMenuPosition();
    const cur = options.findIndex((o) => o.value === value);
    highlightedIdx = cur >= 0 ? cur : 0;
    open = true;
  }

  function toggleOpen() {
    if (disabled) return;
    if (!open) {
      openMenu();
    } else {
      open = false;
    }
  }

  function choose(val: string) {
    open = false;
    if (onchange) {
      onchange(val);
    } else {
      value = val;
    }
    triggerEl?.focus();
  }

  function handleTriggerKeyDown(ev: KeyboardEvent) {
    if (disabled) return;
    if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
      ev.preventDefault();
      if (!open) {
        openMenu();
      } else if (options.length > 0) {
        const delta = ev.key === 'ArrowDown' ? 1 : -1;
        const base = highlightedIdx < 0 ? 0 : highlightedIdx;
        highlightedIdx = (base + delta + options.length) % options.length;
      }
    } else if (ev.key === 'Home' && open && options.length > 0) {
      ev.preventDefault();
      highlightedIdx = 0;
    } else if (ev.key === 'End' && open && options.length > 0) {
      ev.preventDefault();
      highlightedIdx = options.length - 1;
    } else if (ev.key === 'Enter' || ev.key === ' ') {
      if (open && highlightedIdx >= 0 && highlightedIdx < options.length) {
        ev.preventDefault();
        choose(options[highlightedIdx].value);
      }
    } else if (ev.key === 'Tab' && open) {
      open = false;
    }
  }

  $effect(() => {
    if (!open) return;
    const onDocClick = (ev: MouseEvent) => {
      const target = ev.target as Node;
      if (rootEl?.contains(target) || menuEl?.contains(target)) return;
      open = false;
    };
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') {
        ev.preventDefault();
        open = false;
        triggerEl?.focus();
      }
    };
    let posRafId: number | null = null;
    const scheduleReposition = () => {
      if (posRafId !== null) return;
      posRafId = requestAnimationFrame(() => {
        posRafId = null;
        computeMenuPosition();
      });
    };
    const onViewportChange = () => scheduleReposition();
    const onScroll = (ev: Event) => {
      if (menuEl?.contains(ev.target as Node)) return;
      scheduleReposition();
    };
    document.addEventListener('mousedown', onDocClick);
    document.addEventListener('keydown', onKey, true);
    window.addEventListener('resize', onViewportChange);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      if (posRafId !== null) {
        cancelAnimationFrame(posRafId);
        posRafId = null;
      }
      document.removeEventListener('mousedown', onDocClick);
      document.removeEventListener('keydown', onKey, true);
      window.removeEventListener('resize', onViewportChange);
      window.removeEventListener('scroll', onScroll, true);
    };
  });
</script>

<div class="relative inline-block w-full" bind:this={rootEl}>
  <button
    bind:this={triggerEl}
    type="button"
    role="combobox"
    {disabled}
    aria-haspopup="listbox"
    aria-expanded={open}
    aria-controls={open ? listboxId : undefined}
    aria-activedescendant={activeOptionId}
    aria-label={ariaLabel}
    aria-labelledby={ariaLabelledby}
    onclick={toggleOpen}
    onkeydown={handleTriggerKeyDown}
    class="ui-input flex w-full cursor-pointer items-center justify-between gap-2 text-left {size === 'sm'
      ? 'px-2.5 py-1 text-xs'
      : 'px-3 py-1.5 text-sm'}"
  >
    <span class="truncate">{selectedLabel}</span>
    <svg
      class="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)] transition-transform duration-150 {open
        ? 'rotate-180'
        : ''}"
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
      bind:this={menuEl}
      id={listboxId}
      role="listbox"
      aria-label={ariaLabel}
      class="fixed z-[70] overflow-y-auto rounded-xl bg-[var(--bg-elevated)] p-1"
      style="top: {menuPos.top}px; left: {menuPos.left}px; width: {menuPos.width}px; max-height: {menuPos.maxHeight}px; box-shadow: var(--shadow-float);"
    >
      {#each options as opt, idx (opt.value)}
        {@const selected = opt.value === value}
        {@const active = idx === highlightedIdx}
        <button
          id={`${uid}-opt-${idx}`}
          type="button"
          role="option"
          tabindex="-1"
          aria-selected={selected}
          onmouseenter={() => (highlightedIdx = idx)}
          onclick={() => choose(opt.value)}
          class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left transition-colors duration-100 {size === 'sm'
            ? 'text-xs'
            : 'text-sm'} {selected
            ? 'bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]'
            : active
              ? 'bg-[var(--bg-hover)] text-[var(--text-primary)]'
              : 'text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'}"
        >
          <span class="truncate">{opt.label}</span>
          {#if selected}
            <svg
              class="h-3.5 w-3.5 shrink-0 text-[var(--accent-text)]"
              viewBox="0 0 20 20"
              fill="currentColor"
              aria-hidden="true"
            >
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
