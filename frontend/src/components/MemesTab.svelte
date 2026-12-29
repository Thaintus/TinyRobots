<script lang="ts">
  import { untrack } from 'svelte';
  import CustomSelect from './ui/CustomSelect.svelte';
  import Switch from './ui/Switch.svelte';
  import {
    autoTagMeme,
    deleteMeme,
    fetchBqbCategories,
    fetchBqbItems,
    fetchMemes,
    importRemoteMemes,
    isAbortError,
    patchMeme,
    searchMemeCub,
    updateMemeRemoteConfig,
    uploadMemes,
  } from '../lib/api';
  import { confirmDialog } from '../lib/confirm.svelte';
  import { fileToDataUrl, formatBytes } from '../lib/format';
  import { toast } from '../lib/toast.svelte';
  import type {
    BqbCategory,
    ChatSettingsPublic,
    MemePublic,
    MemeStats,
    RemoteMemeItem,
  } from '../lib/types';

  let {
    settings,
    active = true,
    onsettingsUpdated,
    onsettingsChanged,
  }: {
    settings: ChatSettingsPublic;
    active?: boolean;
    onsettingsUpdated?: (next: ChatSettingsPublic) => void;
    onsettingsChanged: () => Promise<void> | void;
  } = $props();

  type SubTab = 'local' | 'memecub' | 'bqb';
  let subTab = $state<SubTab>('local');

  // Local library state
  let memes = $state<MemePublic[]>([]);
  let stats = $state<MemeStats | null>(null);
  let localFilter = $state('');
  let debouncedLocalFilter = $state('');
  let uploadTags = $state('');
  let uploadAutoTag = $state(true);
  let uploading = $state(false);
  let dragging = $state(false);

  // Remote config state
  let onlineSearch = $state(untrack(() => settings.meme_online_search));
  let autoSaveOnline = $state(untrack(() => settings.meme_auto_save_online));
  let lastOnlineSearch = untrack(() => settings.meme_online_search);
  let lastAutoSaveOnline = untrack(() => settings.meme_auto_save_online);
  let memecubKey = $state('');
  let clearKey = $state(false);
  let savingRemoteCfg = $state(false);
  let showRemoteCfg = $state(false);

  // MemeCub state
  let mcQuery = $state('无语');
  let mcKind = $state('');
  let mcItems = $state<RemoteMemeItem[]>([]);
  let mcLoading = $state(false);
  let mcCooldown = $state(0);
  let mcCtrl: AbortController | null = null;

  $effect(() => {
    if (mcCooldown <= 0) return;
    const id = window.setInterval(() => {
      mcCooldown = Math.max(0, mcCooldown - 1);
    }, 1000);
    return () => window.clearInterval(id);
  });

  // ChineseBQB state
  let bqbCats = $state<BqbCategory[]>([]);
  let bqbSelectedCat = $state('');
  let bqbFilter = $state('');
  let bqbItems = $state<RemoteMemeItem[]>([]);
  let bqbOffset = $state(0);
  let bqbTotal = $state(0);
  let bqbLoading = $state(false);
  let bqbReqSeq = 0;
  let bqbCtrl: AbortController | null = null;
  let bqbCatCtrl: AbortController | null = null;

  // Batch import selection
  let selectedUrls = $state<Record<string, RemoteMemeItem>>({});
  let importing = $state(false);

  // Editing local tags
  let editingId = $state<number | null>(null);
  let editingTags = $state('');
  let busyMap = $state<Record<number, boolean>>({});

  function setCardBusy(id: number, busy: boolean) {
    if (busy) {
      busyMap = { ...busyMap, [id]: true };
    } else {
      const next = { ...busyMap };
      delete next[id];
      busyMap = next;
    }
  }

  $effect(() => {
    const nextOnline = settings.meme_online_search;
    const nextAuto = settings.meme_auto_save_online;
    if (nextOnline !== lastOnlineSearch) {
      lastOnlineSearch = nextOnline;
      onlineSearch = nextOnline;
    }
    if (nextAuto !== lastAutoSaveOnline) {
      lastAutoSaveOnline = nextAuto;
      autoSaveOnline = nextAuto;
    }
  });

  $effect(() => {
    untrack(() => {
      void loadLocal();
    });
    return () => {
      mcCtrl?.abort();
      bqbCtrl?.abort();
      bqbCatCtrl?.abort();
    };
  });

  $effect(() => {
    const raw = localFilter;
    if (!raw.trim()) {
      debouncedLocalFilter = '';
      return;
    }
    const timer = setTimeout(() => {
      debouncedLocalFilter = raw;
    }, 120);
    return () => clearTimeout(timer);
  });

  const filteredLocal = $derived.by(() => {
    const q = debouncedLocalFilter.trim().toLowerCase();
    if (!q) return memes;
    return memes.filter(
      (m) =>
        m.tags.toLowerCase().includes(q) ||
        m.filename.toLowerCase().includes(q) ||
        String(m.id) === q
    );
  });

  const selectedCount = $derived(Object.keys(selectedUrls).length);

  async function loadLocal() {
    try {
      const res = await fetchMemes();
      memes = res.memes;
      stats = res.stats;
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '加载表情包失败');
    }
  }

  async function handleFiles(fileList: FileList | File[]) {
    if (uploading) return;
    const allImgs = Array.from(fileList)
      .filter((f) => f.type.startsWith('image/'))
      .slice(0, 10);
    if (allImgs.length === 0) {
      toast.error('请选择图片文件（PNG / JPG / GIF / WEBP）');
      return;
    }
    const maxBytes = 4 * 1024 * 1024;
    const arr = allImgs.filter((f) => {
      if (f.size > maxBytes) {
        toast.info(`跳过 ${f.name}（超过 4MB 上限）`);
        return false;
      }
      return true;
    });
    if (arr.length === 0) return;

    uploading = true;
    const tagStr = uploadTags.trim();
    let createdCnt = 0;
    let dupCnt = 0;
    let anyAttempted = false;
    const warnings: string[] = [];
    try {
      for (let i = 0; i < arr.length; i += 2) {
        const chunk = arr.slice(i, i + 2);
        const items = [];
        for (const f of chunk) {
          const data_url = await fileToDataUrl(f);
          items.push({
            data_url,
            filename: f.name || 'meme.png',
            tags: tagStr,
            auto_tag: uploadAutoTag,
          });
        }
        anyAttempted = true;
        const res = await uploadMemes(items);
        warnings.push(...res.warnings);
        const chunkCreated = res.memes.filter((m) => m.created !== false).length;
        createdCnt += chunkCreated;
        dupCnt += res.memes.length - chunkCreated;
        stats = res.stats;
      }
      for (const w of warnings) toast.info(w);
      toast.success(
        dupCnt > 0
          ? `上传完成：新增 ${createdCnt} 张，重复去重 ${dupCnt} 张`
          : `成功入库 ${createdCnt} 张表情包`
      );
      uploadTags = '';
      await loadLocal();
    } catch (err) {
      for (const w of warnings) toast.info(w);
      const errMsg = err instanceof Error ? err.message : '上传失败';
      if (createdCnt + dupCnt > 0) {
        toast.error(`部分已入库（新增 ${createdCnt}，去重 ${dupCnt}），其余失败：${errMsg}`);
      } else {
        toast.error(errMsg);
      }
      if (anyAttempted) {
        await loadLocal();
      }
    } finally {
      uploading = false;
    }
  }

  function handlePaste(ev: ClipboardEvent) {
    if (!active || subTab !== 'local') return;
    const files = ev.clipboardData?.files;
    if (files && files.length > 0) {
      ev.preventDefault();
      void handleFiles(files);
    }
  }

  async function handleSaveTags(m: MemePublic) {
    setCardBusy(m.id, true);
    try {
      const res = await patchMeme(m.id, { tags: editingTags });
      editingId = null;
      memes = memes.map((x) => (x.id === m.id ? { ...x, ...res.meme } : x));
      stats = res.stats;
      toast.success(`#${m.id} 标签已更新`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '更新标签失败');
    } finally {
      setCardBusy(m.id, false);
    }
  }

  async function handleToggleEnabled(m: MemePublic, enabled: boolean) {
    setCardBusy(m.id, true);
    try {
      const res = await patchMeme(m.id, { enabled });
      memes = memes.map((x) => (x.id === m.id ? { ...x, ...res.meme } : x));
      stats = res.stats;
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '切换失败');
    } finally {
      setCardBusy(m.id, false);
    }
  }

  async function handleAutoTag(m: MemePublic) {
    setCardBusy(m.id, true);
    try {
      const res = await autoTagMeme(m.id);
      memes = memes.map((x) => (x.id === m.id ? { ...x, ...res.meme } : x));
      toast.success(`#${m.id} 自动打标：${res.meme.tags}`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : 'AI 打标失败');
    } finally {
      setCardBusy(m.id, false);
    }
  }

  async function handleDelete(m: MemePublic) {
    const ok = await confirmDialog.ask({
      title: `删除表情包 #${m.id}`,
      message: '删除后将从本地表情包库中移除该图片，操作无法恢复。',
      confirmLabel: '删除',
      destructive: true,
    });
    if (!ok) return;
    setCardBusy(m.id, true);
    try {
      const res = await deleteMeme(m.id);
      memes = memes.filter((x) => x.id !== m.id);
      stats = res.stats;
      toast.success(`已删除 #${m.id}`);
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '删除失败');
    } finally {
      setCardBusy(m.id, false);
    }
  }

  async function handleSaveRemoteConfig() {
    savingRemoteCfg = true;
    try {
      const res = await updateMemeRemoteConfig({
        meme_online_search: onlineSearch,
        meme_auto_save_online: autoSaveOnline,
        memecub_api_key: memecubKey.trim() || undefined,
        clear_memecub_api_key: clearKey,
      });
      memecubKey = '';
      clearKey = false;
      mcCooldown = res.cooldown_seconds;
      lastOnlineSearch = res.settings?.meme_online_search ?? onlineSearch;
      lastAutoSaveOnline = res.settings?.meme_auto_save_online ?? autoSaveOnline;
      toast.success('在线表情包配置已保存');
      if (onsettingsUpdated && res.settings) {
        onsettingsUpdated(res.settings);
      } else {
        await onsettingsChanged();
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '保存失败');
    } finally {
      savingRemoteCfg = false;
    }
  }

  async function handleSearchMemeCub(ev?: Event) {
    ev?.preventDefault();
    if (!mcQuery.trim()) return;
    mcCtrl?.abort();
    const ctrl = new AbortController();
    mcCtrl = ctrl;
    mcLoading = true;
    try {
      const res = await searchMemeCub(mcQuery.trim(), 18, mcKind, ctrl.signal);
      if (ctrl.signal.aborted) return;
      mcItems = res.items;
      mcCooldown = res.cooldown_seconds;
      if (res.items.length === 0) toast.info('未找到匹配表情包，换个词试试');
    } catch (err) {
      if (isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : 'MemeCub 搜索失败');
    } finally {
      if (mcCtrl === ctrl) mcLoading = false;
    }
  }

  async function ensureBqbCategories(refresh = false) {
    if (bqbCats.length > 0 && !refresh) return;
    bqbCatCtrl?.abort();
    const ctrl = new AbortController();
    bqbCatCtrl = ctrl;
    bqbLoading = true;
    let autoLoadCat: string | null = null;
    try {
      const res = await fetchBqbCategories(refresh, ctrl.signal);
      if (ctrl.signal.aborted) return;
      bqbCats = res.categories;
      if (!bqbSelectedCat && res.categories.length > 0) {
        bqbSelectedCat = res.categories[0].name;
        autoLoadCat = bqbSelectedCat;
      }
    } catch (err) {
      if (isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '加载 ChineseBQB 分类失败');
    } finally {
      if (bqbCatCtrl === ctrl) bqbLoading = false;
    }
    if (autoLoadCat) {
      void loadBqbCategory(autoLoadCat, false, 0);
    }
  }

  async function loadBqbCategory(cat: string, shuffle = false, offset = 0) {
    bqbCtrl?.abort();
    const ctrl = new AbortController();
    bqbCtrl = ctrl;
    const seq = ++bqbReqSeq;
    bqbSelectedCat = cat;
    bqbOffset = shuffle ? 0 : Math.max(0, offset);
    bqbLoading = true;
    try {
      const res = await fetchBqbItems(
        {
          category: cat,
          q: bqbFilter.trim() || undefined,
          limit: 24,
          offset: bqbOffset,
          shuffle,
        },
        ctrl.signal
      );
      if (seq !== bqbReqSeq || ctrl.signal.aborted) return;
      bqbItems = res.items;
      bqbTotal = res.total;
    } catch (err) {
      if (seq !== bqbReqSeq || isAbortError(err)) return;
      toast.error(err instanceof Error ? err.message : '加载 ChineseBQB 图片失败');
    } finally {
      if (seq === bqbReqSeq && bqbCtrl === ctrl) bqbLoading = false;
    }
  }

  function toggleSelectRemote(item: RemoteMemeItem) {
    const next = { ...selectedUrls };
    if (next[item.url]) {
      delete next[item.url];
    } else {
      if (Object.keys(next).length >= 20) {
        toast.info('单次最多批量导入 20 张');
        return;
      }
      next[item.url] = item;
    }
    selectedUrls = next;
  }

  async function handleBatchImport() {
    const items = Object.values(selectedUrls).map((it) => ({
      url: it.url,
      filename: it.filename,
      tags: it.tags,
      source: it.source,
    }));
    if (items.length === 0) return;
    importing = true;
    try {
      const res = await importRemoteMemes(items);
      selectedUrls = {};
      if (res.failed.length > 0) {
        for (const f of res.failed.slice(0, 3)) {
          toast.error(`导入失败：${f}`);
        }
      }
      toast.success(
        `导入完成：新增 ${res.created_count} 张，去重 ${res.duplicate_count} 张${res.failed.length ? `，失败 ${res.failed.length} 张` : ''}`
      );
      await loadLocal();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : '导入失败');
    } finally {
      importing = false;
    }
  }
</script>

<svelte:window onpaste={handlePaste} />

<div class="space-y-4">
  <!-- Header & Collapsible Remote Config Bar -->
  <section class="ui-panel px-4 py-3">
    <div class="flex flex-wrap items-center justify-between gap-2.5">
      <div class="ui-segment flex-wrap" role="tablist" aria-label="表情包来源切换">
        <button
          type="button"
          role="tab"
          aria-selected={subTab === 'local'}
          onclick={() => (subTab = 'local')}
          class="ui-segment-item px-3 py-1 text-xs"
        >
          本地库 ({stats?.total_count ?? memes.length})
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={subTab === 'memecub'}
          onclick={() => (subTab = 'memecub')}
          class="ui-segment-item px-3 py-1 text-xs"
        >
          MemeCub 搜图
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={subTab === 'bqb'}
          onclick={() => {
            subTab = 'bqb';
            void ensureBqbCategories(false);
          }}
          class="ui-segment-item px-3 py-1 text-xs"
        >
          ChineseBQB 逛库
        </button>
      </div>

      <div class="flex flex-wrap items-center gap-2.5 text-xs text-[var(--text-muted)]">
        {#if stats}
          <span>
            已启用 <strong class="font-semibold text-[var(--text-primary)]">{stats.enabled_count}</strong>/{stats.total_count} · {formatBytes(stats.total_bytes)}
          </span>
        {/if}
        {#if mcCooldown > 0}
          <span class="ui-badge ui-badge-amber px-2 py-0.5 text-[11px]">
            冷却 {mcCooldown}s
          </span>
        {/if}
        <button
          type="button"
          aria-expanded={showRemoteCfg}
          onclick={() => (showRemoteCfg = !showRemoteCfg)}
          class="{showRemoteCfg ? 'ui-btn-accent-soft' : 'ui-btn-secondary'} px-2.5 py-1 text-xs"
        >
          <span>图源设置</span>
          <svg
            class="h-3.5 w-3.5 transition-transform duration-150 {showRemoteCfg ? 'rotate-180' : ''}"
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
      </div>
    </div>

    {#if showRemoteCfg}
      <div class="mt-3 flex flex-wrap items-center gap-3 border-t border-[var(--border-subtle)] pt-3 text-xs">
        <div class="flex items-center gap-1.5">
          <Switch bind:checked={onlineSearch} label="聊时在线搜图" />
          <span class="text-[var(--text-secondary)]">聊时在线直搜</span>
        </div>
        <div class="flex items-center gap-1.5">
          <Switch bind:checked={autoSaveOnline} label="在线搜到自动入库" />
          <span class="text-[var(--text-secondary)]">自动入本地库</span>
        </div>
        <input
          type="password"
          bind:value={memecubKey}
          disabled={clearKey}
          aria-label="MemeCub API Key"
          placeholder={settings.has_memecub_api_key
            ? `MemeCub Key (${settings.memecub_api_key_masked})`
            : '可选 MemeCub API Key'}
          class="ui-input w-52 px-2.5 py-1 font-mono text-xs"
        />
        {#if settings.has_memecub_api_key}
          <label class="flex cursor-pointer items-center gap-1 text-[var(--text-muted)]">
            <input type="checkbox" bind:checked={clearKey} />
            清空
          </label>
        {/if}
        <button
          type="button"
          disabled={savingRemoteCfg}
          onclick={handleSaveRemoteConfig}
          class="ui-btn-primary px-3 py-1 text-xs"
        >
          {savingRemoteCfg ? '保存中…' : '保存配置'}
        </button>
      </div>
    {/if}
  </section>

  <!-- Sub-tab 1: Local Library -->
  {#if subTab === 'local'}
    <section
      aria-label="表情包上传区域"
      ondragover={(e) => {
        e.preventDefault();
        dragging = true;
      }}
      ondragleave={() => (dragging = false)}
      ondrop={(e) => {
        e.preventDefault();
        dragging = false;
        if (e.dataTransfer?.files) void handleFiles(e.dataTransfer.files);
      }}
      class="rounded-2xl border border-dashed px-4 py-3 transition-colors duration-150 {dragging
        ? 'border-[var(--accent-border)] bg-[var(--accent-soft)]'
        : 'border-[var(--border-default)] bg-[var(--bg-surface)]'}"
    >
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="flex items-center gap-2 text-xs text-[var(--text-secondary)]">
          <svg class="h-4 w-4 shrink-0 text-[var(--text-muted)]" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
            <polyline points="17 8 12 3 7 8" />
            <line x1="12" x2="12" y1="3" y2="15" />
          </svg>
          <span>
            拖拽、粘贴
            <kbd class="rounded bg-[var(--bg-recessed)] px-1.5 py-0.5 font-mono text-[11px] text-[var(--text-primary)]">Ctrl+V</kbd>
            或选择图片（≤4MB，自动去重）
          </span>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <input
            type="text"
            bind:value={uploadTags}
            aria-label="上传表情包可选标签"
            placeholder="可选标签（逗号分隔）"
            class="ui-input w-36 px-2.5 py-1 text-xs"
          />
          <label class="flex cursor-pointer items-center gap-1 text-xs text-[var(--text-secondary)]">
            <input type="checkbox" bind:checked={uploadAutoTag} />
            AI 打标
          </label>
          <label class="ui-btn-primary px-3 py-1 text-xs focus-within:outline-2 focus-within:outline-offset-2 focus-within:outline-[var(--focus-ring)]">
            {uploading ? '上传中…' : '选择上传'}
            <input
              type="file"
              accept="image/*"
              multiple
              disabled={uploading}
              class="sr-only"
              onchange={(e) => {
                const inp = e.currentTarget as HTMLInputElement;
                if (inp.files) void handleFiles(inp.files);
                inp.value = '';
              }}
            />
          </label>
        </div>
      </div>
    </section>

    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="relative w-full max-w-xs">
        <svg
          class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--text-faint)]"
          viewBox="0 0 20 20"
          fill="currentColor"
          aria-hidden="true"
        >
          <path
            fill-rule="evenodd"
            d="M9 3.5a5.5 5.5 0 100 11 5.5 5.5 0 000-11zM2 9a7 7 0 1112.452 4.391l3.328 3.329a.75.75 0 11-1.06 1.06l-3.329-3.328A7 7 0 012 9z"
            clip-rule="evenodd"
          />
        </svg>
        <input
          type="text"
          bind:value={localFilter}
          aria-label="筛选本地表情包"
          placeholder="按 #ID / 标签 / 文件名筛选本地表情包…"
          class="ui-input w-full py-1.5 pl-8 pr-3 text-xs"
        />
      </div>
      <button
        type="button"
        onclick={loadLocal}
        class="ui-btn-secondary px-3 py-1.5 text-xs"
      >
        刷新列表
      </button>
    </div>

    {#if filteredLocal.length === 0}
      <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
        {memes.length === 0
          ? '本地库还没有表情包，可拖拽/粘贴上传或去 MemeCub / ChineseBQB 挑选导入'
          : '没有匹配当前筛选条件的表情包'}
      </div>
    {:else}
      <div class="grid grid-cols-2 gap-3 sm:grid-cols-3 md:grid-cols-4 xl:grid-cols-5">
        {#each filteredLocal as m (m.id)}
          <article
            class="ui-panel cv-meme-card flex flex-col overflow-hidden transition-opacity duration-150 {m.enabled
              ? ''
              : 'opacity-55'}"
          >
            <div class="relative flex h-36 items-center justify-center bg-[var(--bg-media)] p-2">
              <img
                src={m.url}
                alt={m.tags || m.filename}
                loading="lazy"
                decoding="async"
                class="max-h-full max-w-full rounded object-contain"
              />
              <span class="absolute left-1.5 top-1.5 rounded-md bg-black/60 px-1.5 py-0.5 font-mono text-[11px] font-medium text-white backdrop-blur-xs">
                #{m.id}
              </span>
              <span class="absolute right-1.5 top-1.5 rounded-md bg-black/60 px-1.5 py-0.5 text-[11px] text-white/90 backdrop-blur-xs">
                用 {m.use_count}
              </span>
            </div>
            <div class="flex flex-1 flex-col justify-between gap-2 p-2.5 text-xs">
              {#if editingId === m.id}
                <div class="space-y-1.5">
                  <input
                    type="text"
                    bind:value={editingTags}
                    aria-label={`编辑表情包 #${m.id} 标签`}
                    onkeydown={(e) => {
                      if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229) {
                        e.preventDefault();
                        void handleSaveTags(m);
                      } else if (e.key === 'Escape') {
                        editingId = null;
                      }
                    }}
                    class="ui-input w-full px-2 py-1 text-xs"
                  />
                  <div class="flex justify-end gap-1.5">
                    <button
                      type="button"
                      onclick={() => (editingId = null)}
                      class="ui-btn-ghost px-1.5 py-0.5 text-[11px]"
                    >
                      取消
                    </button>
                    <button
                      type="button"
                      onclick={() => handleSaveTags(m)}
                      class="ui-btn-primary px-2 py-0.5 text-[11px]"
                    >
                      保存
                    </button>
                  </div>
                </div>
              {:else}
                <button
                  type="button"
                  onclick={() => {
                    editingId = m.id;
                    editingTags = m.tags;
                  }}
                  class="line-clamp-2 cursor-pointer text-left text-[11px] leading-snug text-[var(--text-secondary)] transition-colors hover:text-[var(--accent-text)]"
                  title="点击编辑标签"
                >
                  {m.tags || '（无标签，点击添加）'}
                </button>
              {/if}

              <div class="flex items-center justify-between gap-1 border-t border-[var(--border-subtle)] pt-2">
                <Switch
                  checked={m.enabled}
                  disabled={Boolean(busyMap[m.id])}
                  label={`启用表情包 #${m.id}`}
                  onchange={(v) => handleToggleEnabled(m, v)}
                />
                <div class="flex items-center gap-1">
                  <button
                    type="button"
                    disabled={Boolean(busyMap[m.id])}
                    onclick={() => handleAutoTag(m)}
                    class="ui-btn-secondary px-1.5 py-0.5 text-[11px]"
                  >
                    打标
                  </button>
                  <button
                    type="button"
                    disabled={Boolean(busyMap[m.id])}
                    onclick={() => handleDelete(m)}
                    class="ui-btn-danger px-1.5 py-0.5 text-[11px]"
                  >
                    删除
                  </button>
                </div>
              </div>
            </div>
          </article>
        {/each}
      </div>
    {/if}
  {:else if subTab === 'memecub'}
    <!-- Sub-tab 2: MemeCub Search -->
    <form onsubmit={handleSearchMemeCub} class="flex flex-wrap items-center gap-2">
      <input
        type="text"
        bind:value={mcQuery}
        aria-label="MemeCub 搜索关键词"
        placeholder="输入中文情绪关键词，如 无语、摆烂猫、笑死…"
        class="ui-input min-w-[14rem] flex-1 px-3 py-2 text-xs"
      />
      <div class="w-28">
        <CustomSelect
          size="sm"
          ariaLabel="表情包类型"
          options={[
            { value: '', label: '全部类型' },
            { value: 'meme', label: '梗图' },
            { value: 'gif', label: 'GIF 动图' },
            { value: 'sticker', label: '贴纸' },
          ]}
          value={mcKind}
          onchange={(v) => (mcKind = v)}
        />
      </div>
      <button
        type="submit"
        disabled={mcLoading}
        class="ui-btn-primary px-4 py-2 text-xs"
      >
        {mcLoading ? '搜索中…' : '搜索 MemeCub'}
      </button>
      {#if selectedCount > 0}
        <button
          type="button"
          onclick={() => (selectedUrls = {})}
          class="ui-btn-secondary px-3 py-2 text-xs"
        >
          清空已选
        </button>
        <button
          type="button"
          disabled={importing}
          onclick={handleBatchImport}
          class="ui-btn-primary px-4 py-2 text-xs"
        >
          {importing ? '导入中…' : `一键入库 (${selectedCount})`}
        </button>
      {/if}
    </form>

    {#if mcItems.length === 0}
      <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
        {mcLoading ? '正在搜索 MemeCub…' : '输入情绪关键词并点击「搜索 MemeCub」，即可批量挑选表情包入库'}
      </div>
    {:else}
      <div class="grid grid-cols-2 gap-3 sm:grid-cols-3 md:grid-cols-4 xl:grid-cols-6">
        {#each mcItems as it (it.url)}
          {@const checked = Boolean(selectedUrls[it.url])}
          <button
            type="button"
            aria-pressed={checked}
            onclick={() => toggleSelectRemote(it)}
            class="relative flex cursor-pointer flex-col overflow-hidden rounded-xl border text-left transition-colors duration-150 {checked
              ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
              : 'border-[var(--border-subtle)] bg-[var(--bg-surface)] hover:border-[var(--border-strong)]'}"
          >
            <div class="relative flex h-32 items-center justify-center bg-[var(--bg-media)] p-2">
              <img
                src={it.preview_url}
                alt={it.title}
                loading="lazy"
                decoding="async"
                class="max-h-full max-w-full object-contain"
              />
              {#if checked}
                <span
                  aria-hidden="true"
                  class="absolute right-1.5 top-1.5 flex h-5 w-5 items-center justify-center rounded-full bg-[var(--accent)] text-[var(--accent-fg)]"
                >
                  <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor">
                    <path fill-rule="evenodd" d="M16.704 4.153a.75.75 0 01.143 1.052l-8 10.5a.75.75 0 01-1.127.075l-4.5-4.5a.75.75 0 011.06-1.06l3.894 3.893 7.48-9.817a.75.75 0 011.05-.143z" clip-rule="evenodd" />
                  </svg>
                </span>
              {/if}
            </div>
            <div class="p-2 text-[11px] text-[var(--text-secondary)]">
              <div class="truncate font-medium text-[var(--text-primary)]">{it.title || it.filename}</div>
              <div class="truncate text-[11px] text-[var(--text-faint)]">{it.tags}</div>
            </div>
          </button>
        {/each}
      </div>
    {/if}
  {:else}
    <!-- Sub-tab 3: ChineseBQB -->
    <div class="space-y-3">
      <div class="flex flex-wrap items-center gap-1.5">
        {#each bqbCats as c (c.name)}
          <button
            type="button"
            onclick={() => loadBqbCategory(c.name, false)}
            class="cursor-pointer rounded-lg border px-2.5 py-1 text-xs transition-colors duration-150 {bqbSelectedCat === c.name
              ? 'border-[var(--accent-border)] bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]'
              : 'border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]'}"
          >
            {c.label}
          </button>
        {/each}
      </div>

      <div class="flex flex-wrap items-center gap-2">
        <input
          type="text"
          bind:value={bqbFilter}
          aria-label="在当前分类内筛选关键词"
          onkeydown={(e) => {
            if (e.key === 'Enter' && !e.isComposing && e.keyCode !== 229 && bqbSelectedCat) {
              e.preventDefault();
              void loadBqbCategory(bqbSelectedCat, false, 0);
            }
          }}
          placeholder="在当前分类内筛选关键词…"
          class="ui-input w-56 px-3 py-1.5 text-xs"
        />
        <button
          type="button"
          disabled={bqbLoading || !bqbSelectedCat}
          onclick={() => loadBqbCategory(bqbSelectedCat, false, 0)}
          class="ui-btn-secondary px-3 py-1.5 text-xs"
        >
          筛选
        </button>
        <button
          type="button"
          disabled={bqbLoading || !bqbSelectedCat}
          onclick={() => loadBqbCategory(bqbSelectedCat, true, 0)}
          class="ui-btn-secondary px-3 py-1.5 text-xs"
        >
          随机一批
        </button>
        {#if bqbTotal > 24}
          <div class="flex items-center gap-1.5 text-[11px] text-[var(--text-muted)]">
            <button
              type="button"
              disabled={bqbLoading || bqbOffset <= 0}
              onclick={() => loadBqbCategory(bqbSelectedCat, false, Math.max(0, bqbOffset - 24))}
              class="ui-btn-secondary px-2 py-1 text-[11px]"
            >
              上一页
            </button>
            <span>{bqbOffset + 1}-{Math.min(bqbOffset + bqbItems.length, bqbTotal)} / {bqbTotal}</span>
            <button
              type="button"
              disabled={bqbLoading || bqbOffset + 24 >= bqbTotal}
              onclick={() => loadBqbCategory(bqbSelectedCat, false, bqbOffset + 24)}
              class="ui-btn-secondary px-2 py-1 text-[11px]"
            >
              下一页
            </button>
          </div>
        {/if}
        {#if selectedCount > 0}
          <div class="ml-auto flex items-center gap-2">
            <button
              type="button"
              onclick={() => (selectedUrls = {})}
              class="ui-btn-secondary px-3 py-1.5 text-xs"
            >
              清空已选
            </button>
            <button
              type="button"
              disabled={importing}
              onclick={handleBatchImport}
              class="ui-btn-primary px-4 py-1.5 text-xs"
            >
              {importing ? '导入中…' : `一键入库 (${selectedCount})`}
            </button>
          </div>
        {/if}
      </div>

      {#if bqbItems.length === 0}
        <div class="ui-panel p-10 text-center text-xs text-[var(--text-muted)]">
          {bqbLoading ? '正在加载分类图片…' : '选择上方分类或清空筛选条件即可浏览 ChineseBQB 图库'}
        </div>
      {:else}
        <div class="grid grid-cols-2 gap-3 sm:grid-cols-3 md:grid-cols-4 xl:grid-cols-6">
          {#each bqbItems as it (it.url)}
            {@const checked = Boolean(selectedUrls[it.url])}
            <button
              type="button"
              aria-pressed={checked}
              onclick={() => toggleSelectRemote(it)}
              class="relative flex cursor-pointer flex-col overflow-hidden rounded-xl border text-left transition-colors duration-150 {checked
                ? 'border-[var(--accent)] bg-[var(--accent-soft)]'
                : 'border-[var(--border-subtle)] bg-[var(--bg-surface)] hover:border-[var(--border-strong)]'}"
            >
              <div class="relative flex h-32 items-center justify-center bg-[var(--bg-media)] p-2">
                <img
                  src={it.preview_url}
                  alt={it.title}
                  loading="lazy"
                  decoding="async"
                  class="max-h-full max-w-full object-contain"
                />
                {#if checked}
                  <span
                    aria-hidden="true"
                    class="absolute right-1.5 top-1.5 flex h-5 w-5 items-center justify-center rounded-full bg-[var(--accent)] text-[var(--accent-fg)]"
                  >
                    <svg class="h-3.5 w-3.5" viewBox="0 0 20 20" fill="currentColor">
                      <path fill-rule="evenodd" d="M16.704 4.153a.75.75 0 01.143 1.052l-8 10.5a.75.75 0 01-1.127.075l-4.5-4.5a.75.75 0 011.06-1.06l3.894 3.893 7.48-9.817a.75.75 0 011.05-.143z" clip-rule="evenodd" />
                    </svg>
                  </span>
                {/if}
              </div>
              <div class="p-2 text-[11px] text-[var(--text-secondary)]">
                <div class="truncate">{it.title || it.filename}</div>
              </div>
            </button>
          {/each}
        </div>
      {/if}
    </div>
  {/if}
</div>
