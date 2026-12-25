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
  class="relative inline-flex h-5 w-9 shrink-0 cursor-pointer items-center rounded-full border transition-colors duration-150 disabled:cursor-not-allowed disabled:opacity-50"
  style="background-color: {checked ? 'var(--accent)' : 'var(--switch-off-bg)'}; border-color: {checked ? 'var(--accent-border)' : 'var(--switch-off-border)'};"
>
  <span
    class="inline-block h-3.5 w-3.5 rounded-full bg-white shadow-sm transition-transform duration-150 {checked
      ? 'translate-x-[18px]'
      : 'translate-x-[3px]'}"
  ></span>
</button>
