import type {
  AuthMeResponse,
  BackupItem,
  BookmarkItem,
  BqbCategory,
  ChatMessageItem,
  ChatSessionItem,
  ChatSettingsBundle,
  ChatSettingsPublic,
  CustomToolItem,
  DailyState,
  MemePublic,
  MemeStats,
  MonitorOverview,
  PlaygroundMessage,
  ProviderPreset,
  ProviderPublic,
  ProviderTestResult,
  QuotaInfo,
  ReminderItem,
  RemoteMemeItem,
  SessionFamiliarity,
  SessionNotes,
  SourceTestResult,
  UserMemoryItem,
  WeatherSubItem,
} from './types';

export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export function isAbortError(err: unknown): boolean {
  return err instanceof DOMException
    ? err.name === 'AbortError'
    : typeof err === 'object' && err !== null && (err as { name?: string }).name === 'AbortError';
}

let unauthorizedHook: (() => void) | null = null;

export function setUnauthorizedHandler(fn: (() => void) | null) {
  unauthorizedHook = fn;
}

export async function apiRequest<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  if (init.body && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json');
  }
  const resp = await fetch(path, {
    credentials: 'same-origin',
    ...init,
    headers,
  });
  if (!resp.ok) {
    let detail = `HTTP ${resp.status}`;
    try {
      const rawText = (await resp.text()).trim();
      if (rawText) {
        try {
          const payload = JSON.parse(rawText) as { detail?: string; error?: string; message?: string };
          detail = payload.detail || payload.error || payload.message || detail;
        } catch {
          detail = rawText.length > 220 ? `${rawText.slice(0, 220)}…` : rawText;
        }
      }
    } catch (err) {
      if (isAbortError(err)) throw err;
      // keep status fallback
    }
    if (resp.status === 401 && !path.startsWith('/api/auth/')) {
      unauthorizedHook?.();
    }
    throw new ApiError(resp.status, detail);
  }
  return (await resp.json()) as T;
}

// -------------------- Auth --------------------

export const fetchAuthMe = () => apiRequest<AuthMeResponse>('/api/auth/me');

export const login = (password: string) =>
  apiRequest<{ ok: boolean }>('/api/auth/login', {
    method: 'POST',
    body: JSON.stringify({ password }),
  });

export const logout = () =>
  apiRequest<{ ok: boolean }>('/api/auth/logout', { method: 'POST' });

// -------------------- Presets & Providers --------------------

export const fetchPresets = () => apiRequest<{ presets: ProviderPreset[] }>('/api/presets');

export const fetchProviders = () =>
  apiRequest<{ providers: ProviderPublic[]; proxy_configured: boolean }>('/api/providers');

export const createProvider = (payload: Record<string, unknown>) =>
  apiRequest<{ provider: ProviderPublic }>('/api/providers', {
    method: 'POST',
    body: JSON.stringify(payload),
  });

export const updateProvider = (id: number, payload: Record<string, unknown>) =>
  apiRequest<{ provider: ProviderPublic }>(`/api/providers/${id}`, {
    method: 'PUT',
    body: JSON.stringify(payload),
  });

export const patchProviderThinking = (id: number, payload: Record<string, unknown>) =>
  apiRequest<{ provider: ProviderPublic }>(`/api/providers/${id}/thinking`, {
    method: 'PATCH',
    body: JSON.stringify(payload),
  });

export const patchProviderFailover = (
  id: number,
  payload: { fallback_enabled?: boolean; priority?: number }
) =>
  apiRequest<{ provider: ProviderPublic }>(`/api/providers/${id}/failover`, {
    method: 'PATCH',
    body: JSON.stringify(payload),
  });

export const activateProvider = (id: number, model?: string) =>
  apiRequest<{ provider: ProviderPublic }>(`/api/providers/${id}/activate`, {
    method: 'POST',
    body: JSON.stringify(model ? { model } : {}),
  });

export const deleteProvider = (id: number) =>
  apiRequest<{ ok: boolean }>(`/api/providers/${id}`, { method: 'DELETE' });

export const probeProviderModels = (payload: Record<string, unknown>, signal?: AbortSignal) =>
  apiRequest<{ models: string[]; count: number }>('/api/providers/models', {
    method: 'POST',
    body: JSON.stringify(payload),
    signal,
  });

export const testProvider = (payload: Record<string, unknown>, signal?: AbortSignal) =>
  apiRequest<ProviderTestResult>('/api/providers/test', {
    method: 'POST',
    body: JSON.stringify(payload),
    signal,
  });

export const fetchProviderQuota = (id: number) =>
  apiRequest<{ ok: boolean; provider_id: number; quota: QuotaInfo }>(
    `/api/providers/${id}/quota`,
    { method: 'POST' }
  );

export const clearProviderUsage = (id: number) =>
  apiRequest<{ ok: boolean; deleted: number }>(`/api/providers/${id}/usage`, {
    method: 'DELETE',
  });

// -------------------- Chat Settings, Daily State & Playground --------------------

export const fetchChatSettings = () => apiRequest<ChatSettingsBundle>('/api/chat/settings');

export const saveChatSettings = (payload: Record<string, unknown>) =>
  apiRequest<ChatSettingsBundle>('/api/chat/settings', {
    method: 'PUT',
    body: JSON.stringify(payload),
  });

export const updateDailyState = (payload: { text?: string; reroll?: boolean }) =>
  apiRequest<{ ok: boolean; daily_state: DailyState }>('/api/chat/daily-state', {
    method: 'POST',
    body: JSON.stringify(payload),
  });

export const fetchPlayground = (signal?: AbortSignal) =>
  apiRequest<{ messages: PlaygroundMessage[] }>('/api/chat/playground', { signal });

export const sendPlayground = (
  message: string,
  images: { data_url: string; filename: string }[] = []
) =>
  apiRequest<{
    reply: string;
    bubbles: string[];
    provider_name: string;
    model: string;
    latency_ms: number;
    meme_id?: number | null;
    image_data_url?: string | null;
  }>('/api/chat/playground', {
    method: 'POST',
    body: JSON.stringify({ message, images }),
  });

export const clearPlayground = () =>
  apiRequest<{ ok: boolean; deleted: number }>('/api/chat/playground', { method: 'DELETE' });

// -------------------- Sessions, Messages & Memories --------------------

export const fetchChatSessions = () =>
  apiRequest<{ sessions: ChatSessionItem[]; total_messages: number; timezone: string }>(
    '/api/chat/sessions'
  );

export const updateSessionLabel = (session_key: string, label: string) =>
  apiRequest<{ ok: boolean; session_key: string; label: string }>('/api/chat/sessions/label', {
    method: 'PATCH',
    body: JSON.stringify({ session_key, label }),
  });

export const clearChatSession = (session_key?: string) => {
  const qs = session_key ? `?session_key=${encodeURIComponent(session_key)}` : '';
  return apiRequest<{ ok: boolean; deleted: number }>(`/api/chat/sessions${qs}`, {
    method: 'DELETE',
  });
};

export const fetchChatMessages = (
  params: {
    session_key?: string;
    q?: string;
    role?: string;
    before_id?: number;
    limit?: number;
  },
  signal?: AbortSignal
) => {
  const sp = new URLSearchParams();
  if (params.session_key) sp.set('session_key', params.session_key);
  if (params.q) sp.set('q', params.q);
  if (params.role) sp.set('role', params.role);
  if (params.before_id) sp.set('before_id', String(params.before_id));
  if (params.limit) sp.set('limit', String(params.limit));
  return apiRequest<{
    messages: ChatMessageItem[];
    total: number;
    has_more: boolean;
    next_before_id: number | null;
    timezone: string;
  }>(`/api/chat/messages?${sp.toString()}`, { signal });
};

export const fetchMemories = (
  session_key: string,
  include_archived = false,
  signal?: AbortSignal
) =>
  apiRequest<{
    session_key: string;
    memories: UserMemoryItem[];
    familiarity: SessionFamiliarity;
  }>(
    `/api/chat/memories?session_key=${encodeURIComponent(session_key)}&include_archived=${include_archived}`,
    { signal }
  );

export const createMemory = (payload: {
  session_key: string;
  fact: string;
  kind: 'fact' | 'episode';
  event_date?: string;
  follow_up?: boolean;
}) =>
  apiRequest<{ ok: boolean; memory: UserMemoryItem }>('/api/chat/memories', {
    method: 'POST',
    body: JSON.stringify(payload),
  });

export const patchMemory = (id: number, payload: Record<string, unknown>) =>
  apiRequest<{ ok: boolean; memory: UserMemoryItem }>(`/api/chat/memories/${id}`, {
    method: 'PATCH',
    body: JSON.stringify(payload),
  });

export const deleteMemory = (id: number) =>
  apiRequest<{ ok: boolean }>(`/api/chat/memories/${id}`, { method: 'DELETE' });

export const clearMemories = (session_key: string) =>
  apiRequest<{ ok: boolean; deleted: number }>(
    `/api/chat/memories?session_key=${encodeURIComponent(session_key)}`,
    { method: 'DELETE' }
  );

export const exportMemoriesMarkdown = (session_key: string) =>
  apiRequest<{ session_key: string; markdown: string }>(
    `/api/chat/memories/export?session_key=${encodeURIComponent(session_key)}`
  );

export const curateMemories = (session_key: string) =>
  apiRequest<Record<string, unknown>>('/api/chat/memories/curate', {
    method: 'POST',
    body: JSON.stringify({ session_key }),
  });

export const compactMemories = (session_key: string) =>
  apiRequest<Record<string, unknown>>('/api/chat/memories/compact', {
    method: 'POST',
    body: JSON.stringify({ session_key }),
  });

export const reflectMemories = (session_key: string) =>
  apiRequest<Record<string, unknown>>('/api/chat/memories/reflect', {
    method: 'POST',
    body: JSON.stringify({ session_key }),
  });

export const saveSessionNotes = (payload: {
  session_key: string;
  persona_note?: string;
  rolling_summary?: string;
  reset_summary_cursor?: boolean;
  affinity?: number;
  checkin_enabled?: boolean;
  mood?: string;
  slang?: string[];
}) =>
  apiRequest<{
    ok: boolean;
    notes: SessionNotes;
    checkin_enabled?: boolean;
    last_checkin_at?: string;
  }>('/api/chat/memories/notes', {
    method: 'PUT',
    body: JSON.stringify(payload),
  });

// -------------------- Bookmarks & Custom Webhook Tools --------------------

export const fetchBookmarks = (session_key?: string, q?: string, signal?: AbortSignal) => {
  const sp = new URLSearchParams();
  if (session_key) sp.set('session_key', session_key);
  if (q) sp.set('q', q);
  const qs = sp.toString();
  return apiRequest<{ bookmarks: BookmarkItem[] }>(`/api/chat/bookmarks${qs ? `?${qs}` : ''}`, {
    signal,
  });
};

export const deleteBookmark = (id: number) =>
  apiRequest<{ ok: boolean }>(`/api/chat/bookmarks/${id}`, { method: 'DELETE' });

export const fetchCustomTools = () =>
  apiRequest<{ tools: CustomToolItem[] }>('/api/chat/tools');

export const saveCustomTool = (payload: {
  name: string;
  description: string;
  method: string;
  url: string;
  headers?: Record<string, string>;
  params_schema?: Record<string, unknown>;
  enabled?: boolean;
}) =>
  apiRequest<{ ok: boolean; tool: CustomToolItem }>('/api/chat/tools', {
    method: 'POST',
    body: JSON.stringify(payload),
  });

export const deleteCustomTool = (id: number) =>
  apiRequest<{ ok: boolean }>(`/api/chat/tools/${id}`, { method: 'DELETE' });

// -------------------- Memes --------------------

export const fetchMemes = () =>
  apiRequest<{ memes: MemePublic[]; stats: MemeStats }>('/api/memes');

export const uploadMemes = (
  items: { data_url: string; filename: string; tags: string; auto_tag: boolean }[]
) =>
  apiRequest<{ memes: MemePublic[]; warnings: string[]; stats: MemeStats }>('/api/memes', {
    method: 'POST',
    body: JSON.stringify({ items }),
  });

export const patchMeme = (id: number, payload: { tags?: string; enabled?: boolean }) =>
  apiRequest<{ meme: MemePublic; stats: MemeStats }>(`/api/memes/${id}`, {
    method: 'PATCH',
    body: JSON.stringify(payload),
  });

export const autoTagMeme = (id: number) =>
  apiRequest<{ meme: MemePublic }>(`/api/memes/${id}/auto-tag`, { method: 'POST' });

export const deleteMeme = (id: number) =>
  apiRequest<{ ok: boolean; stats: MemeStats }>(`/api/memes/${id}`, { method: 'DELETE' });

export const updateMemeRemoteConfig = (payload: {
  meme_online_search?: boolean;
  meme_auto_save_online?: boolean;
  memecub_api_key?: string;
  clear_memecub_api_key?: boolean;
}) =>
  apiRequest<{ ok: boolean; settings: ChatSettingsPublic; cooldown_seconds: number }>(
    '/api/memes/remote/config',
    { method: 'PUT', body: JSON.stringify(payload) }
  );

export const searchMemeCub = (q: string, limit = 18, kind = '', signal?: AbortSignal) =>
  apiRequest<{
    items: RemoteMemeItem[];
    total: number;
    has_api_key: boolean;
    cooldown_seconds: number;
  }>(
    `/api/memes/remote/memecub/search?q=${encodeURIComponent(q)}&limit=${limit}&kind=${encodeURIComponent(kind)}`,
    { signal }
  );

export const fetchBqbCategories = (refresh = false, signal?: AbortSignal) =>
  apiRequest<{ categories: BqbCategory[]; count: number }>(
    `/api/memes/remote/bqb/categories?refresh=${refresh}`,
    { signal }
  );

export const fetchBqbItems = (
  params: {
    category: string;
    q?: string;
    limit?: number;
    offset?: number;
    shuffle?: boolean;
    refresh?: boolean;
  },
  signal?: AbortSignal
) => {
  const sp = new URLSearchParams({ category: params.category });
  if (params.q) sp.set('q', params.q);
  if (params.limit) sp.set('limit', String(params.limit));
  if (params.offset) sp.set('offset', String(params.offset));
  if (params.shuffle) sp.set('shuffle', 'true');
  if (params.refresh) sp.set('refresh', 'true');
  return apiRequest<{
    category: string;
    items: RemoteMemeItem[];
    total: number;
    offset: number;
    limit: number;
  }>(`/api/memes/remote/bqb/items?${sp.toString()}`, { signal });
};

export const importRemoteMemes = (
  items: { url: string; filename: string; tags: string; source: string }[]
) =>
  apiRequest<{
    imported: MemePublic[];
    created_count: number;
    duplicate_count: number;
    failed: string[];
    stats: MemeStats;
  }>('/api/memes/remote/import', {
    method: 'POST',
    body: JSON.stringify({ items }),
  });

// -------------------- Monitor & Weather --------------------

export const fetchMonitorOverview = () =>
  apiRequest<MonitorOverview>('/api/monitor/overview');

export const saveMonitorSourcesOrder = (order: string[]) =>
  apiRequest<{ ok: boolean; order: string[]; source_order_custom: boolean }>(
    '/api/monitor/sources/order',
    { method: 'PUT', body: JSON.stringify({ order }) }
  );

export const toggleMonitorSource = (name: string, enabled: boolean) =>
  apiRequest<{ ok: boolean; name: string; enabled: boolean }>(
    `/api/monitor/sources/${encodeURIComponent(name)}`,
    { method: 'PATCH', body: JSON.stringify({ enabled }) }
  );

export const testMonitorSource = (name: string) =>
  apiRequest<SourceTestResult>(`/api/monitor/sources/${encodeURIComponent(name)}/test`, {
    method: 'POST',
  });

export const triggerMonitorCheck = () =>
  apiRequest<Record<string, number>>('/api/monitor/check', { method: 'POST' });

export const triggerTestPush = (message?: string) =>
  apiRequest<{ results: { target: string; ok: boolean; error?: string }[] }>(
    '/api/monitor/test-push',
    { method: 'POST', body: JSON.stringify(message ? { message } : {}) }
  );

export const updateWeatherSub = (payload: {
  session_key: string;
  mode?: string;
  notify_time?: string;
  weekdays?: string;
  paused_until?: string;
  enabled?: boolean;
  location_query?: string;
}) =>
  apiRequest<{ ok: boolean; subscription: WeatherSubItem }>('/api/weather/subscriptions', {
    method: 'PUT',
    body: JSON.stringify(payload),
  });

export const deleteWeatherSub = (session_key: string) =>
  apiRequest<{ ok: boolean }>(
    `/api/weather/subscriptions?session_key=${encodeURIComponent(session_key)}`,
    { method: 'DELETE' }
  );

export const testWeatherSub = (session_key: string, send = true) =>
  apiRequest<{ ok: boolean; sent: boolean; is_rain_or_snow: boolean; message: string }>(
    '/api/weather/subscriptions/test',
    { method: 'POST', body: JSON.stringify({ session_key, send }) }
  );

export const createMonitorSource = (payload: {
  name: string;
  label: string;
  source_type: string;
  tier: string;
  url: string;
  enabled: boolean;
  interval_seconds: number;
  options?: Record<string, unknown>;
}) =>
  apiRequest<{ ok: boolean }>('/api/monitor/sources', {
    method: 'POST',
    body: JSON.stringify(payload),
  });

export const updateMonitorSource = (
  name: string,
  payload: {
    label: string;
    source_type: string;
    tier: string;
    url: string;
    enabled: boolean;
    interval_seconds: number;
    options?: Record<string, unknown>;
  }
) =>
  apiRequest<{ ok: boolean }>(`/api/monitor/sources/${encodeURIComponent(name)}`, {
    method: 'PUT',
    body: JSON.stringify(payload),
  });

export const deleteMonitorSource = (name: string) =>
  apiRequest<{ ok: boolean }>(`/api/monitor/sources/${encodeURIComponent(name)}`, {
    method: 'DELETE',
  });

export const createBackup = () =>
  apiRequest<{ ok: boolean; backup: BackupItem; backups: BackupItem[] }>('/api/monitor/backups', {
    method: 'POST',
  });

export const createReminder = (session_key: string, spec: string) =>
  apiRequest<{ ok: boolean; reminder: ReminderItem }>('/api/reminders', {
    method: 'POST',
    body: JSON.stringify({ session_key, spec }),
  });

export const deleteReminder = (id: number) =>
  apiRequest<{ ok: boolean }>(`/api/reminders/${id}`, { method: 'DELETE' });
