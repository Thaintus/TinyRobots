<script lang="ts">
  import ThemeToggle from './ui/ThemeToggle.svelte';
  import { login } from '../lib/api';
  import { toast } from '../lib/toast.svelte';

  let {
    configured = true,
    tls = false,
    onloggedIn,
  }: {
    configured: boolean;
    tls: boolean;
    onloggedIn: () => void;
  } = $props();

  let password = $state('');
  let showPassword = $state(false);
  let loading = $state(false);
  let errorMsg = $state('');

  async function submit(ev: SubmitEvent) {
    ev.preventDefault();
    if (!password.trim() || loading) return;
    loading = true;
    errorMsg = '';
    try {
      await login(password);
      password = '';
      toast.success('登录成功');
      onloggedIn();
    } catch (err) {
      errorMsg = err instanceof Error ? err.message : '登录失败';
    } finally {
      loading = false;
    }
  }
</script>

<div class="relative flex min-h-screen items-center justify-center px-4 py-10">
  <div class="fixed right-5 top-5 z-10">
    <ThemeToggle showLabels={true} />
  </div>

  <div
    class="ui-panel w-full max-w-[392px] p-7"
    style="box-shadow: var(--shadow-float);"
  >
    <div class="mb-6 flex items-center gap-3.5">
      <div class="flex h-11 w-11 shrink-0 items-center justify-center rounded-xl border border-[var(--accent-border)] bg-[var(--accent-soft)] text-[var(--accent-text)]">
        <svg class="h-6 w-6" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" aria-hidden="true">
          <rect x="4" y="6" width="16" height="12" rx="3" />
          <circle cx="9.5" cy="11.5" r="1.2" fill="currentColor" />
          <circle cx="14.5" cy="11.5" r="1.2" fill="currentColor" />
          <path d="M9 15h6M12 6V3" stroke-linecap="round" />
        </svg>
      </div>
      <div class="min-w-0">
        <h1 class="text-lg font-semibold tracking-[-0.015em] text-[var(--text-primary)]">
          坤坤 · 控制台登录
        </h1>
        <p class="mt-0.5 flex items-center gap-1.5 text-xs text-[var(--text-muted)]">
          <span>TinyRobots</span>
          {#if tls}
            <span class="ui-badge ui-badge-emerald px-1.5 py-0.5 text-[10px]">HTTPS 安全通道</span>
          {/if}
        </p>
      </div>
    </div>

    {#if !configured}
      <div class="rounded-xl border border-[var(--tone-amber-border)] bg-[var(--tone-amber-bg)] p-4 text-xs leading-relaxed text-[var(--tone-amber-text)]">
        管理控制台尚未配置
        <code class="rounded bg-[var(--bg-recessed)] px-1.5 py-0.5 font-mono text-[11px] text-[var(--text-primary)]">ADMIN_PASSWORD</code>
        ，服务端已自动安全锁定。请在服务器
        <code class="rounded bg-[var(--bg-recessed)] px-1.5 py-0.5 font-mono text-[11px] text-[var(--text-primary)]">.env</code>
        中设置管理员密码后重启服务。
      </div>
    {:else}
      <form onsubmit={submit} class="space-y-4">
        <div>
          <label for="admin-pwd" class="mb-1.5 block text-xs font-medium text-[var(--text-secondary)]">
            管理员密码
          </label>
          <div class="relative">
            <input
              id="admin-pwd"
              type={showPassword ? 'text' : 'password'}
              autocomplete="current-password"
              bind:value={password}
              placeholder="输入 ADMIN_PASSWORD"
              class="ui-input w-full py-2.5 pl-3.5 pr-10 text-sm"
            />
            <button
              type="button"
              onclick={() => (showPassword = !showPassword)}
              aria-label={showPassword ? '隐藏密码' : '显示密码'}
              class="ui-btn-ghost absolute right-1.5 top-1/2 -translate-y-1/2 rounded-md p-1.5"
            >
              {#if showPassword}
                <svg class="h-4 w-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M9.88 9.88a3 3 0 1 0 4.24 4.24" />
                  <path d="M10.73 5.08A10.43 10.43 0 0 1 12 5c7 0 10 7 10 7a13.16 13.16 0 0 1-1.67 2.68" />
                  <path d="M6.61 6.61A13.526 13.526 0 0 0 2 12s3 7 10 7a9.74 9.74 0 0 0 5.39-1.61" />
                  <line x1="2" x2="22" y1="2" y2="22" />
                </svg>
              {:else}
                <svg class="h-4 w-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M2 12s3-7 10-7 10 7 10 7-3 7-10 7-10-7-10-7Z" />
                  <circle cx="12" cy="12" r="3" />
                </svg>
              {/if}
            </button>
          </div>
        </div>

        {#if errorMsg}
          <p class="rounded-lg border border-[var(--tone-rose-border)] bg-[var(--tone-rose-bg)] px-3 py-2 text-xs text-[var(--tone-rose-text)]">
            {errorMsg}
          </p>
        {/if}

        <button
          type="submit"
          disabled={loading || !password.trim()}
          class="ui-btn-primary w-full py-2.5 text-sm"
        >
          {loading ? '验证中…' : '进入控制台'}
        </button>
      </form>
    {/if}
  </div>
</div>
