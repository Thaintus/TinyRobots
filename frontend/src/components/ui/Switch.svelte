<script lang="ts">
  let {
    checked = $bindable(false),
    disabled = false,
    label = '',
    onchange,
  }: {
    checked?: boolean;
    disabled?: boolean;
    label?: string;
    onchange?: (next: boolean) => void;
  } = $props();

  function toggle() {
    if (disabled) return;
    const next = !checked;
    if (onchange) {
      onchange(next);
    } else {
      checked = next;
    }
  }
</script>

<button
  type="button"
  role="switch"
  aria-checked={checked}
  aria-label={label || '切换开关'}
  {disabled}
  onclick={toggle}
  class="relative inline-flex h-5 w-9 shrink-0 cursor-pointer items-center rounded-full border transition-colors focus:outline-none focus:ring-2 focus:ring-emerald-500/40 disabled:cursor-not-allowed disabled:opacity-50 {checked
    ? 'border-emerald-400/50 bg-emerald-500'
    : 'border-slate-600/80 bg-slate-800'}"
>
  <span
    class="inline-block h-3.5 w-3.5 transform rounded-full bg-white shadow transition-transform {checked
      ? 'translate-x-[18px]'
      : 'translate-x-[3px]'}"
  ></span>
</button>
