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
  class="relative inline-flex h-[22px] w-[38px] shrink-0 cursor-pointer items-center rounded-full transition-colors duration-200 ease-out disabled:cursor-not-allowed disabled:opacity-45"
  style="background-color: {checked ? 'var(--accent)' : 'var(--switch-off-bg)'};"
>
  <span
    class="inline-block h-[18px] w-[18px] rounded-full bg-white transition-transform duration-200 {checked
      ? 'translate-x-[18px]'
      : 'translate-x-[2px]'}"
    style="box-shadow: 0 1px 3px rgba(0, 0, 0, 0.24), 0 0.5px 1px rgba(0, 0, 0, 0.12); transition-timing-function: cubic-bezier(0.2, 0.8, 0.2, 1);"
  ></span>
</button>
