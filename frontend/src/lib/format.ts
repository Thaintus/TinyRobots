import type { Protocol } from './types';

export function shortId(id: string): string {
  const s = (id || '').trim();
  if (s.length <= 14) return s;
  return `${s.slice(0, 8)}…${s.slice(-4)}`;
}

export function formatCompactTokens(n: number | null | undefined): string {
  const v = Number(n ?? 0);
  if (!Number.isFinite(v) || v <= 0) return '0';
  if (v >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`;
  if (v >= 1_000) return `${(v / 1_000).toFixed(1)}K`;
  return String(Math.round(v));
}

export function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return '0 B';
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

export function protocolLabel(protocol: Protocol | string): string {
  switch (protocol) {
    case 'openai':
      return 'OpenAI 兼容';
    case 'openai_responses':
      return 'Responses';
    case 'anthropic':
      return 'Anthropic';
    case 'gemini':
      return 'Gemini';
    default:
      return protocol;
  }
}

export function sessionTypeBadge(stype: string): { label: string; cls: string } {
  switch (stype) {
    case 'c2c':
      return { label: '私聊', cls: 'bg-emerald-500/15 text-emerald-300 border-emerald-500/30' };
    case 'group':
      return { label: '群聊', cls: 'bg-sky-500/15 text-sky-300 border-sky-500/30' };
    case 'channel':
      return { label: '频道', cls: 'bg-violet-500/15 text-violet-300 border-violet-500/30' };
    case 'web':
      return { label: '演练', cls: 'bg-amber-500/15 text-amber-300 border-amber-500/30' };
    default:
      return { label: '其他', cls: 'bg-slate-700/50 text-slate-300 border-slate-600/50' };
  }
}

export function affinityBadgeClass(tier: string): string {
  switch (tier) {
    case 'cold':
      return 'bg-rose-500/15 text-rose-300 border-rose-500/30';
    case 'guarded':
      return 'bg-amber-500/15 text-amber-300 border-amber-500/30';
    case 'warming':
      return 'bg-cyan-500/15 text-cyan-300 border-cyan-500/30';
    case 'warm':
      return 'bg-emerald-500/15 text-emerald-300 border-emerald-500/30';
    case 'close':
      return 'bg-fuchsia-500/15 text-fuchsia-300 border-fuchsia-500/30';
    default:
      return 'bg-slate-700/50 text-slate-300 border-slate-600/40';
  }
}

export function affinityTierInfo(score: number): { tier: string; label: string } {
  const s = Math.max(-50, Math.min(100, Math.round(score)));
  if (s < 0) return { tier: 'cold', label: '记仇冷脸' };
  if (s <= 29) return { tier: 'guarded', label: '慢热有点拽' };
  if (s <= 54) return { tier: 'warming', label: '顺眼缓和' };
  if (s <= 79) return { tier: 'warm', label: '嘴硬心软' };
  return { tier: 'close', label: '偏心护短' };
}

export function fileToDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || ''));
    reader.onerror = () => reject(new Error('读取图片失败'));
    reader.readAsDataURL(file);
  });
}

export async function copyText(text: string): Promise<void> {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return;
    } catch {
      // Fall through to execCommand fallback on HTTP / restricted clipboard contexts
    }
  }
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.setAttribute('readonly', '');
  ta.style.position = 'fixed';
  ta.style.opacity = '0';
  document.body.appendChild(ta);
  ta.select();
  const ok = document.execCommand('copy');
  document.body.removeChild(ta);
  if (!ok) {
    throw new Error('浏览器禁止自动复制，请手动选择文本复制');
  }
}

export function extractMemeIds(content: string): number[] {
  const ids: number[] = [];
  const re = /\[表情包\s*#(\d+)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(content)) !== null) {
    const id = Number(m[1]);
    if (Number.isFinite(id) && !ids.includes(id)) ids.push(id);
  }
  return ids;
}

export function safeExternalUrl(raw: string | null | undefined): string | null {
  const s = (raw || '').trim();
  if (!s) return null;
  try {
    const u = new URL(s);
    if (u.protocol === 'http:' || u.protocol === 'https:') {
      return u.toString();
    }
  } catch {
    // ignore invalid URLs
  }
  return null;
}

export const THINKING_EFFORT_OPTIONS = [
  { value: 'minimal', label: '极轻 (minimal)' },
  { value: 'low', label: '低 (low)' },
  { value: 'medium', label: '中 (medium)' },
  { value: 'high', label: '高 (high)' },
  { value: 'xhigh', label: '极高 (xhigh)' },
];

export const MODEL_THINKING_OPTIONS = [
  { value: 'inherit', label: '默认' },
  { value: 'off', label: '关闭' },
  { value: 'minimal', label: '极轻' },
  { value: 'low', label: '低' },
  { value: 'medium', label: '中' },
  { value: 'high', label: '高' },
  { value: 'xhigh', label: '极高' },
];
