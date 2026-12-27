export type Protocol = 'openai' | 'openai_responses' | 'anthropic' | 'gemini';
export type ThinkingEffort = 'off' | 'minimal' | 'low' | 'medium' | 'high' | 'xhigh';
export type DefaultThinkingEffort = Exclude<ThinkingEffort, 'off'>;
export type TabId = 'providers' | 'chat' | 'history' | 'memes' | 'monitor';

export interface AuthMeResponse {
  configured: boolean;
  authenticated: boolean;
  tls: boolean;
}

export interface ProviderPreset {
  id: string;
  name: string;
  protocol: Protocol;
  base_url: string;
  model: string;
  models: string[];
  hint: string;
}

export interface UsageBucket {
  calls: number;
  prompt_tokens: number;
  completion_tokens: number;
  reasoning_tokens: number;
  total_tokens: number;
}

export interface ModelUsageEntry extends UsageBucket {
  model: string;
}

export interface ProviderUsageSummary {
  total: UsageBucket;
  today: UsageBucket;
  month: UsageBucket;
  by_model: ModelUsageEntry[];
  last_used_at: string;
  last_used_local: string;
}

export interface QuotaInfo {
  ok: boolean;
  supported: boolean;
  currency: string;
  used: number | null;
  total: number | null;
  remaining: number | null;
  unlimited: boolean;
  summary: string;
  detail: string;
  checked_at: string;
}

export interface ProviderPublic {
  id: number;
  name: string;
  protocol: Protocol;
  base_url: string;
  has_api_key: boolean;
  api_key_masked: string;
  model: string;
  models: string[];
  extra_headers: Record<string, string>;
  use_proxy: boolean;
  is_active: boolean;
  thinking_enabled: boolean;
  thinking_effort: DefaultThinkingEffort;
  model_thinking: Record<string, ThinkingEffort>;
  effective_thinking: ThinkingEffort;
  last_quota: QuotaInfo | null;
  fallback_enabled?: boolean;
  priority?: number;
  usage?: ProviderUsageSummary;
  created_at: string;
  updated_at: string;
}

export interface ProviderTestResult {
  ok: boolean;
  reply: string;
  model: string;
  latency_ms: number;
  prompt_tokens: number | null;
  completion_tokens: number | null;
  reasoning_tokens: number | null;
  total_tokens: number | null;
  thinking_effort: string;
}

export interface ChatSettingsPublic {
  enabled: boolean;
  system_prompt: string;
  temperature: number;
  max_tokens: number;
  history_turns: number;
  timeout_seconds: number;
  inject_reset_context: boolean;
  human_mode: boolean;
  split_bubbles: boolean;
  memory_enabled: boolean;
  meme_enabled: boolean;
  meme_cooldown_turns: number;
  meme_online_search: boolean;
  meme_auto_save_online: boolean;
  has_memecub_api_key: boolean;
  memecub_api_key_masked: string;
  memory_provider_id: number | null;
  memory_model: string;
  memory_batch_messages: number;
  memory_idle_minutes: number;
  memory_recall_enabled: boolean;
  memory_familiarity_enabled: boolean;
  debounce_seconds: number;
  daily_state_enabled: boolean;
  daily_user_limit: number;
  daily_token_limit: number;
  image_gen_enabled: boolean;
  image_model: string;
  daily_image_limit: number;
  failover_enabled: boolean;
  tool_calling_enabled: boolean;
  typing_delay_enabled: boolean;
  proactive_daily_limit: number;
  embedding_provider_id: number | null;
  embedding_model: string;
  night_reflection_enabled: boolean;
  voice_stt_enabled: boolean;
  stt_model: string;
  voice_tts_enabled: boolean;
  tts_model: string;
  tts_voice: string;
  updated_at: string;
}

export interface DailyState {
  date: string;
  text: string;
  custom: boolean;
}

export interface TodayUsageStats {
  date: string;
  requests: number;
  tokens: number;
  user_turns: number;
  active_sessions: number;
}

export interface ChatSettingsBundle {
  settings: ChatSettingsPublic;
  daily_state: DailyState;
  today_usage: TodayUsageStats;
}

export interface ChatSessionItem {
  session_key: string;
  session_type: 'c2c' | 'group' | 'channel' | 'web' | 'other';
  target_id: string;
  label: string;
  message_count: number;
  user_count: number;
  assistant_count: number;
  memory_count: number;
  first_message_at: string;
  last_message_at: string;
  first_message_local: string;
  last_message_local: string;
  last_role: string;
  last_preview: string;
}

export interface ChatMessageItem {
  id: number;
  session_key: string;
  session_type: string;
  target_id: string;
  label: string;
  role: 'user' | 'assistant';
  content: string;
  provider_name: string;
  model: string;
  created_at: string;
  created_local: string;
  date_local: string;
  time_local: string;
}

export interface UserMemoryItem {
  id: number;
  session_key: string;
  fact: string;
  kind: 'fact' | 'episode';
  event_date: string;
  follow_up: boolean;
  archived: boolean;
  created_at: string;
  updated_at: string;
  updated_local?: string;
}

export interface SessionNotes {
  rolling_summary: string;
  summary_through_id: number;
  persona_note: string;
  affinity: number;
  affinity_tier: string;
  affinity_label: string;
  mood?: string;
  mood_updated_at?: string;
  slang?: string[];
}

export interface SessionFamiliarity extends SessionNotes {
  level: string;
  label: string;
  active_days: number;
  total_user_turns: number;
  last_message_id: number;
  last_curated_at: string;
  last_curated_local?: string;
  uncurated_count: number;
  overflow_count?: number;
  checkin_enabled?: boolean;
  last_checkin_at?: string;
  last_checkin_local?: string;
}

export interface PlaygroundMessage {
  clientKey?: string;
  id?: number;
  role: 'user' | 'assistant';
  content: string;
  provider_name?: string;
  model?: string;
  created_at?: string;
  meme_id?: number | null;
  image_data_url?: string | null;
}

export interface MemePublic {
  id: number;
  filename: string;
  mime_type: string;
  size_bytes: number;
  tags: string;
  enabled: boolean;
  source_session: string;
  source_label?: string;
  use_count: number;
  created_at: string;
  created_local?: string;
  created?: boolean;
  url: string;
}

export interface MemeStats {
  total_count: number;
  enabled_count: number;
  total_bytes: number;
  max_bytes: number;
  max_count: number;
}

export interface RemoteMemeItem {
  url: string;
  preview_url: string;
  title: string;
  filename: string;
  tags: string;
  source: string;
  kind: string;
  size_bytes: number;
}

export interface BqbCategory {
  name: string;
  label: string;
  tag_name: string;
}

export interface MonitorSource {
  name: string;
  label: string;
  type: string;
  tier: 'official' | 'community';
  url: string;
  enabled: boolean;
  default_enabled: boolean;
  overridden: boolean;
  is_custom?: boolean;
  interval_seconds: number;
  options?: Record<string, unknown>;
  last_checked_at: string | null;
  last_error: string | null;
  consecutive_errors: number;
  total_seen: number;
  last_raw_count: number;
  last_duration_ms: number;
}

export interface ResetEventItem {
  fingerprint: string;
  product: string;
  product_label: string;
  tier: string;
  event_kind: string;
  kind_label: string;
  scope: string;
  title: string;
  title_zh?: string;
  title_en?: string;
  summary: string;
  summary_zh?: string;
  summary_en?: string;
  source_label: string;
  author: string;
  published_at: string;
  published_is_fallback?: boolean;
  reset_at?: string;
  url: string;
  tweet_id: string | null;
}

export interface PushTargetItem {
  target_type: string;
  target_id: string;
  origin: string;
  label: string;
}

export interface WeatherSubItem {
  session_key: string;
  target_type: string;
  target_id: string;
  location_query: string;
  location_name: string;
  latitude: number;
  longitude: number;
  mode: 'daily' | 'rain_snow';
  notify_time: string;
  weekdays: string;
  weekdays_label?: string;
  paused_until: string;
  paused_active?: boolean;
  enabled: boolean;
  last_notified_date: string;
  last_checked_date: string;
  last_summary: string;
  updated_at: string;
  label: string;
}

export interface ReminderItem {
  id: number;
  session_key: string;
  label: string;
  content: string;
  fire_at: string;
  fire_local: string;
  repeat_rule: string;
  repeat_label: string;
  notify_time: string;
  has_passive_reply: boolean;
  status: string;
}

export interface BackupItem {
  filename: string;
  size_bytes: number;
  created_at: string;
}

export interface FailoverEventInfo {
  from: string;
  to: string;
  model: string;
  reason: string;
  at: string;
}

export interface BookmarkItem {
  id: number;
  session_key: string;
  label: string;
  url: string;
  title: string;
  summary: string;
  tags: string;
  created_at: string;
  updated_at: string;
  updated_local: string;
}

export interface CustomToolItem {
  id: number;
  name: string;
  description: string;
  method: string;
  url: string;
  headers: Record<string, string>;
  params_schema: Record<string, unknown>;
  enabled: boolean;
  updated_at: string;
}

export interface MonitorOverview {
  qq_mode: string;
  qq_dry_run: boolean;
  qq_has_credentials: boolean;
  targets: PushTargetItem[];
  pending_pushes: number;
  event_counts: Record<string, number>;
  chat_enabled: boolean;
  active_provider: ProviderPublic | null;
  sources: MonitorSource[];
  source_order_custom?: boolean;
  latest_events: ResetEventItem[];
  weather_subscriptions: WeatherSubItem[];
  reminders?: ReminderItem[];
  backups?: BackupItem[];
  last_failover?: FailoverEventInfo | null;
}

export interface SourceTestResult {
  ok: boolean;
  name: string;
  label: string;
  url: string;
  enabled: boolean;
  duration_ms: number;
  raw_count: number;
  matched_count: number;
  error: string | null;
  samples: {
    product: string;
    product_label: string;
    confidence: string;
    kind_label: string;
    published_at: string;
    title: string;
  }[];
}
