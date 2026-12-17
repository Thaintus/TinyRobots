<script lang="ts">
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

<div class="flex min-h-screen items-center justify-center px-4">
  <div class="w-full max-w-sm rounded-2xl border border-slate-800/90 bg-[#0d1629]/95 p-7 shadow-2xl shadow-black/60">
    <div class="mb-6 flex items-center gap-3">
      <div class="flex h-11 w-11 items-center justify-center rounded-xl bg-emerald-500/15 text-emerald-400 ring-1 ring-emerald-500/30">
        <svg class="h-6 w-6" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
          <rect x="4" y="6" width="16" height="12" rx="3" />
          <circle cx="9.5" cy="11.5" r="1.2" fill="currentColor" />
          <circle cx="14.5" cy="11.5" r="1.2" fill="currentColor" />
          <path d="M9 15h6M12 6V3" stroke-linecap="round" />
        </svg>
      </div>
      <div>
        <h1 class="text-lg font-semibold text-slate-100">坤坤 · 控制台登录</h1>
        <p class="text-xs text-slate-400">
          TinyRobots Rust + Svelte 5 {tls ? '· HTTPS 安全通道' : ''}
        </p>
      </div>
    </div>

    {#if !configured}
      <div class="rounded-xl border border-amber-500/30 bg-amber-950/40 p-4 text-xs leading-relaxed text-amber-200">
        管理控制台尚未配置 <code class="rounded bg-black/40 px-1 py-0.5">ADMIN_PASSWORD</code>，服务端已自动安全锁定。请在服务器
        <code class="rounded bg-black/40 px-1 py-0.5">.env</code> 中设置管理员密码后重启服务。
      </div>
    {:else}
      <form onsubmit={submit} class="space-y-4">
        <div>
          <label for="admin-pwd" class="mb-1.5 block text-xs font-medium text-slate-300">
            管理员密码
          </label>
          <input
            id="admin-pwd"
            type="password"
            autocomplete="current-password"
            bind:value={password}
            placeholder="输入 ADMIN_PASSWORD"
            class="w-full rounded-xl border border-slate-700/80 bg-[#09101f] px-3.5 py-2.5 text-sm text-slate-100 placeholder-slate-500 focus:border-emerald-500/70 focus:outline-none"
          />
        </div>

        {#if errorMsg}
          <p class="rounded-lg border border-rose-500/30 bg-rose-950/50 px-3 py-2 text-xs text-rose-300">
            {errorMsg}
          </p>
        {/if}

        <button
          type="submit"
          disabled={loading || !password.trim()}
          class="w-full rounded-xl bg-emerald-500 px-4 py-2.5 text-sm font-semibold text-slate-950 transition hover:bg-emerald-400 disabled:cursor-not-allowed disabled:opacity-50"
        >
          {loading ? '验证中…' : '进入控制台'}
        </button>
      </form>
    {/if}
  </div>
</div>
