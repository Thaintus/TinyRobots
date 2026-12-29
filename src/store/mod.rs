pub mod chat;
pub mod extras;
pub mod memes;
pub mod monitor;
pub mod providers;
pub mod weather;

pub use extras::{CustomSourceInput, CustomToolInput};
pub use providers::{ProviderInput, UsageRecord};

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use rand::Rng;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use thiserror::Error;

use crate::formatter::get_zone;
use crate::models::{iso_utc, truncate_chars, ChatSettings, DailyState, DEFAULT_AFFINITY};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Validation(String),
    #[error("Conflict: {0}")]
    Conflict(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Clone)]
pub struct Store {
    pub db_path: PathBuf,
    pub memes_dir: PathBuf,
    conn: Arc<Mutex<Connection>>,
    backup_lock: Arc<Mutex<()>>,
    chat_settings_cache: Arc<RwLock<Option<Arc<ChatSettings>>>>,
    fts_enabled: bool,
}

const DAILY_MOODS_MON: &[&str] = &[
    "周一早起怨念极重，全靠冰饮续命",
    "周一魂还没从周末收回来，只想摸鱼",
    "周一有点犯懒，但心态居然还行",
];
const DAILY_MOODS_FRI: &[&str] = &[
    "周五心情起飞，已经开始倒计时下班",
    "周五自带雀跃buff，看啥都顺眼",
    "熬到周五了，人虽累但精神贼好",
];
const DAILY_MOODS_WEEKEND: &[&str] = &[
    "周末睡到自然醒，整个人松弛得很",
    "周末懒洋洋宅着，主打一个啥也不急",
    "周末电量满格，心情美滋滋",
];
const DAILY_MOODS_WORK: &[&str] = &[
    "今天状态平稳，一边搬砖一边顺手摸鱼",
    "今天略微犯困，不过嘴皮子依然利索",
    "今天莫名心情不错，想跟人唠两句闲嗑",
    "今天有点想摆烂，全靠干饭撑着",
    "今天脑子还挺清醒，偶尔想皮一下",
    "今天节奏慢悠悠的，懒得跟琐事较劲",
    "今天精神头还行，适合边听歌边混过去",
];
const DAILY_FOODS: &[&str] = &[
    "红烧牛肉面加煎蛋",
    "三分糖冰奶茶配小吃",
    "猪脚饭多浇汁",
    "脆皮烧鸭饭",
    "番茄鸡蛋拌面",
    "烤冷面加烤肠",
    "麻辣拌多放麻酱",
    "生椰拿铁配吐司",
    "黄焖鸡米饭微辣",
    "葱油拌面配卤蛋",
    "鲜虾云吞面",
    "柠檬茶配炸鸡",
    "酸菜鱼米饭",
    "铁板鱿鱼配炒饭",
    "沙县蒸饺配拌面",
    "螺蛳粉加炸蛋",
    "煎饼果子加薄脆",
    "煲仔饭锅巴",
    "关东煮配饭团",
    "椒麻鸡拌面",
];
const DAILY_PLANS_WORK: &[&str] = &[
    "下班窝着刷两集剧",
    "晚上早点躺平刷手机（嘴上说说）",
    "晚饭后下楼溜达吹吹风",
    "晚上打两把轻松小游戏",
    "戴耳机听歌发会儿呆",
    "晚上早点洗漱追点老番",
    "回家顺手把收藏夹里的视频清一清",
    "晚上去买点水果窝沙发上吃",
];
const DAILY_PLANS_WEEKEND: &[&str] = &[
    "下午补个回笼觉",
    "瘫着把囤的剧和视频清一清",
    "出门晃悠买杯冰饮晒太阳",
    "宅家打游戏听歌摆烂",
    "顺手把桌角杂物归置一下再躺平",
    "找部老电影配零食慢悠悠看",
    "傍晚出门散个步顺便觅食",
];
const DAILY_MICRO_EVENTS: &[&str] = &[
    "刚刷到个笑死人的沙雕视频",
    "顺手把桌面乱七八糟的数据线理顺了",
    "刚才发呆盯了会儿窗外",
    "耳机里循环到一首老歌还挺上头",
    "刚泡了杯热茶差点烫到嘴",
    "楼下路过一只圆滚滚的流浪猫",
    "手机电量常年徘徊在 30% 边缘",
    "刚清理了一波攒了好久的截图",
    "本来想早睡结果昨晚又多刷了半小时",
    "刚伸了个大懒腰骨头嘎嘣响",
    "今天风声听着有点大",
    "刚把待办清单划掉一项成就感拉满",
];

impl Store {
    pub fn open(db_path: impl AsRef<Path>) -> StoreResult<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let memes_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("memes");

        let conn = Connection::open(&db_path)?;
        conn.busy_timeout(Duration::from_secs(15))?;
        conn.set_prepared_statement_cache_capacity(96);
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA foreign_keys=ON;
            PRAGMA cache_size=-2048;
            PRAGMA temp_store=DEFAULT;
            PRAGMA mmap_size=0;
            PRAGMA wal_autocheckpoint=512;
            PRAGMA journal_size_limit=2097152;
            ",
        )?;

        let fts_enabled = Self::init_schema(&conn)?;
        Ok(Self {
            db_path,
            memes_dir,
            conn: Arc::new(Mutex::new(conn)),
            backup_lock: Arc::new(Mutex::new(())),
            chat_settings_cache: Arc::new(RwLock::new(None)),
            fts_enabled,
        })
    }

    pub fn fts_enabled(&self) -> bool {
        self.fts_enabled
    }

    pub(crate) fn lock_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn cached_chat_settings(&self) -> Option<Arc<ChatSettings>> {
        self.chat_settings_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_chat_settings_cache(&self, settings: ChatSettings) -> Arc<ChatSettings> {
        let arc = Arc::new(settings);
        *self
            .chat_settings_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&arc));
        arc
    }

    pub(crate) fn invalidate_chat_settings_cache(&self) {
        *self
            .chat_settings_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn close(&self) {
        let conn = self.lock_conn();
        let _ = conn.execute_batch("PRAGMA optimize;");
    }

    fn init_schema(conn: &Connection) -> StoreResult<bool> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS seen_events (
                fingerprint TEXT PRIMARY KEY,
                source_name TEXT NOT NULL,
                source_label TEXT NOT NULL,
                tier TEXT NOT NULL,
                product TEXT NOT NULL,
                title TEXT NOT NULL,
                summary TEXT NOT NULL,
                url TEXT NOT NULL,
                original_url TEXT NOT NULL,
                canonical_url TEXT NOT NULL,
                tweet_id TEXT,
                author TEXT NOT NULL,
                event_kind TEXT NOT NULL,
                scope TEXT NOT NULL,
                confidence TEXT NOT NULL,
                attribution TEXT NOT NULL,
                published_at TEXT NOT NULL,
                published_is_fallback INTEGER NOT NULL DEFAULT 0,
                first_seen_at TEXT NOT NULL,
                status TEXT NOT NULL,
                suppress_reason TEXT,
                match_reasons_json TEXT NOT NULL DEFAULT '[]',
                extra_json TEXT NOT NULL DEFAULT '{}'
            );

            CREATE INDEX IF NOT EXISTS idx_seen_tweet_id ON seen_events(tweet_id);
            CREATE INDEX IF NOT EXISTS idx_seen_canonical_url ON seen_events(canonical_url);
            CREATE INDEX IF NOT EXISTS idx_seen_product_tier_pub ON seen_events(product, tier, published_at);
            CREATE INDEX IF NOT EXISTS idx_seen_status_first ON seen_events(status, first_seen_at);
            CREATE INDEX IF NOT EXISTS idx_seen_published_at ON seen_events(published_at DESC);

            CREATE TABLE IF NOT EXISTS source_state (
                source_name TEXT PRIMARY KEY,
                initialized INTEGER NOT NULL DEFAULT 0,
                etag TEXT,
                last_modified TEXT,
                last_checked_at TEXT,
                last_success_at TEXT,
                last_error TEXT,
                consecutive_errors INTEGER NOT NULL DEFAULT 0,
                total_seen INTEGER NOT NULL DEFAULT 0,
                last_raw_count INTEGER NOT NULL DEFAULT 0,
                last_duration_ms INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS source_overrides (
                source_name TEXT PRIMARY KEY,
                enabled INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS subscribers (
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                label TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                PRIMARY KEY (target_type, target_id)
            );

            CREATE TABLE IF NOT EXISTS push_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                fingerprint TEXT NOT NULL,
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at TEXT NOT NULL,
                last_error TEXT,
                created_at TEXT NOT NULL,
                sent_at TEXT,
                UNIQUE(fingerprint, target_type, target_id),
                FOREIGN KEY(fingerprint) REFERENCES seen_events(fingerprint) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_push_queue_status_next ON push_queue(status, next_attempt_at);

            CREATE TABLE IF NOT EXISTS app_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS llm_providers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                protocol TEXT NOT NULL,
                base_url TEXT NOT NULL,
                api_key TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL,
                models_json TEXT NOT NULL DEFAULT '[]',
                extra_headers_json TEXT NOT NULL DEFAULT '{}',
                use_proxy INTEGER NOT NULL DEFAULT 0,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL DEFAULT 1,
                system_prompt TEXT NOT NULL,
                temperature REAL NOT NULL DEFAULT 0.9,
                max_tokens INTEGER NOT NULL DEFAULT 1024,
                history_turns INTEGER NOT NULL DEFAULT 10,
                timeout_seconds REAL NOT NULL DEFAULT 45.0,
                inject_reset_context INTEGER NOT NULL DEFAULT 1,
                human_mode INTEGER NOT NULL DEFAULT 1,
                split_bubbles INTEGER NOT NULL DEFAULT 1,
                memory_enabled INTEGER NOT NULL DEFAULT 1,
                meme_enabled INTEGER NOT NULL DEFAULT 1,
                meme_cooldown_turns INTEGER NOT NULL DEFAULT 2,
                meme_online_search INTEGER NOT NULL DEFAULT 1,
                meme_auto_save_online INTEGER NOT NULL DEFAULT 1,
                memecub_api_key TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chat_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                provider_name TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL
            );

            DROP INDEX IF EXISTS idx_chat_messages_session;
            CREATE INDEX IF NOT EXISTS idx_chat_messages_session_id_created ON chat_messages(session_key, id, created_at);
            CREATE INDEX IF NOT EXISTS idx_chat_messages_session_role_time ON chat_messages(session_key, role, created_at);
            CREATE INDEX IF NOT EXISTS idx_chat_messages_role_created ON chat_messages(role, created_at, session_key);
            CREATE INDEX IF NOT EXISTS idx_chat_messages_weather ON chat_messages(session_key, id DESC) WHERE role = 'assistant' AND model = 'weather';

            CREATE TABLE IF NOT EXISTS session_labels (
                session_key TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS llm_usage_logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider_id INTEGER,
                provider_name TEXT NOT NULL,
                model TEXT NOT NULL,
                source TEXT NOT NULL DEFAULT 'chat',
                thinking_effort TEXT NOT NULL DEFAULT '',
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                total_tokens INTEGER NOT NULL DEFAULT 0,
                latency_ms INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_llm_usage_provider_time ON llm_usage_logs(provider_id, created_at);
            DROP INDEX IF EXISTS idx_llm_usage_created;
            CREATE INDEX IF NOT EXISTS idx_llm_usage_created_tokens ON llm_usage_logs(created_at, total_tokens);

            CREATE TABLE IF NOT EXISTS user_memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                fact TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'fact',
                event_date TEXT NOT NULL DEFAULT '',
                follow_up INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(session_key, fact)
            );

            CREATE INDEX IF NOT EXISTS idx_user_memories_session ON user_memories(session_key, id);

            CREATE TABLE IF NOT EXISTS memory_cursor (
                session_key TEXT PRIMARY KEY,
                last_message_id INTEGER NOT NULL DEFAULT 0,
                last_curated_at TEXT NOT NULL DEFAULT '',
                active_days INTEGER NOT NULL DEFAULT 0,
                last_active_date TEXT NOT NULL DEFAULT '',
                total_user_turns INTEGER NOT NULL DEFAULT 0,
                rolling_summary TEXT NOT NULL DEFAULT '',
                summary_through_id INTEGER NOT NULL DEFAULT 0,
                persona_note TEXT NOT NULL DEFAULT '',
                affinity INTEGER NOT NULL DEFAULT 20
            );

            CREATE TABLE IF NOT EXISTS memes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                filename TEXT NOT NULL,
                storage_name TEXT NOT NULL UNIQUE,
                mime_type TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                sha256 TEXT NOT NULL UNIQUE,
                tags TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                source_session TEXT NOT NULL DEFAULT '',
                use_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS weather_subscriptions (
                session_key TEXT PRIMARY KEY,
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                location_query TEXT NOT NULL,
                location_name TEXT NOT NULL,
                latitude REAL NOT NULL,
                longitude REAL NOT NULL,
                mode TEXT NOT NULL DEFAULT 'rain_snow',
                notify_time TEXT NOT NULL DEFAULT '07:30',
                weekdays TEXT NOT NULL DEFAULT '1,2,3,4,5,6,7',
                paused_until TEXT NOT NULL DEFAULT '',
                enabled INTEGER NOT NULL DEFAULT 1,
                last_notified_date TEXT NOT NULL DEFAULT '',
                last_checked_date TEXT NOT NULL DEFAULT '',
                last_summary TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS custom_sources (
                name TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                source_type TEXT NOT NULL,
                tier TEXT NOT NULL DEFAULT 'community',
                url TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                interval_seconds INTEGER NOT NULL DEFAULT 180,
                options_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS reminders (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                target_type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                content TEXT NOT NULL,
                fire_at TEXT NOT NULL,
                repeat_rule TEXT NOT NULL DEFAULT '',
                notify_time TEXT NOT NULL DEFAULT '',
                reply_msg_id TEXT NOT NULL DEFAULT '',
                reply_msg_expires_at TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL,
                fired_at TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_reminders_status_fire ON reminders(status, fire_at);
            CREATE INDEX IF NOT EXISTS idx_reminders_session ON reminders(session_key, status, fire_at);

            CREATE TABLE IF NOT EXISTS bookmarks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT NOT NULL,
                url TEXT NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                summary TEXT NOT NULL DEFAULT '',
                tags TEXT NOT NULL DEFAULT '',
                embedding BLOB,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(session_key, url)
            );
            CREATE INDEX IF NOT EXISTS idx_bookmarks_session ON bookmarks(session_key, updated_at DESC);

            CREATE TABLE IF NOT EXISTS custom_tools (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL,
                method TEXT NOT NULL DEFAULT 'GET',
                url TEXT NOT NULL,
                headers_json TEXT NOT NULL DEFAULT '{}',
                params_schema_json TEXT NOT NULL DEFAULT '{}',
                enabled INTEGER NOT NULL DEFAULT 1,
                updated_at TEXT NOT NULL
            );
            ",
        )?;

        // Lightweight additive migrations matching TinyRobots Python Store 1:1 (all 33 columns)
        let chat_migrations: &[(&str, &str)] = &[
            ("human_mode", "ALTER TABLE chat_settings ADD COLUMN human_mode INTEGER NOT NULL DEFAULT 1"),
            ("split_bubbles", "ALTER TABLE chat_settings ADD COLUMN split_bubbles INTEGER NOT NULL DEFAULT 1"),
            ("memory_enabled", "ALTER TABLE chat_settings ADD COLUMN memory_enabled INTEGER NOT NULL DEFAULT 1"),
            ("meme_enabled", "ALTER TABLE chat_settings ADD COLUMN meme_enabled INTEGER NOT NULL DEFAULT 1"),
            ("meme_cooldown_turns", "ALTER TABLE chat_settings ADD COLUMN meme_cooldown_turns INTEGER NOT NULL DEFAULT 2"),
            ("meme_online_search", "ALTER TABLE chat_settings ADD COLUMN meme_online_search INTEGER NOT NULL DEFAULT 1"),
            ("meme_auto_save_online", "ALTER TABLE chat_settings ADD COLUMN meme_auto_save_online INTEGER NOT NULL DEFAULT 1"),
            ("memecub_api_key", "ALTER TABLE chat_settings ADD COLUMN memecub_api_key TEXT NOT NULL DEFAULT ''"),
            ("memory_provider_id", "ALTER TABLE chat_settings ADD COLUMN memory_provider_id INTEGER"),
            ("memory_model", "ALTER TABLE chat_settings ADD COLUMN memory_model TEXT NOT NULL DEFAULT ''"),
            ("memory_batch_messages", "ALTER TABLE chat_settings ADD COLUMN memory_batch_messages INTEGER NOT NULL DEFAULT 10"),
            ("memory_idle_minutes", "ALTER TABLE chat_settings ADD COLUMN memory_idle_minutes INTEGER NOT NULL DEFAULT 10"),
            ("memory_recall_enabled", "ALTER TABLE chat_settings ADD COLUMN memory_recall_enabled INTEGER NOT NULL DEFAULT 1"),
            ("memory_familiarity_enabled", "ALTER TABLE chat_settings ADD COLUMN memory_familiarity_enabled INTEGER NOT NULL DEFAULT 1"),
            ("debounce_seconds", "ALTER TABLE chat_settings ADD COLUMN debounce_seconds REAL NOT NULL DEFAULT 2.0"),
            ("daily_state_enabled", "ALTER TABLE chat_settings ADD COLUMN daily_state_enabled INTEGER NOT NULL DEFAULT 1"),
            ("daily_user_limit", "ALTER TABLE chat_settings ADD COLUMN daily_user_limit INTEGER NOT NULL DEFAULT 80"),
            ("daily_token_limit", "ALTER TABLE chat_settings ADD COLUMN daily_token_limit INTEGER NOT NULL DEFAULT 0"),
            ("image_gen_enabled", "ALTER TABLE chat_settings ADD COLUMN image_gen_enabled INTEGER NOT NULL DEFAULT 1"),
            ("image_model", "ALTER TABLE chat_settings ADD COLUMN image_model TEXT NOT NULL DEFAULT 'gpt-image-2.6-flare'"),
            ("daily_image_limit", "ALTER TABLE chat_settings ADD COLUMN daily_image_limit INTEGER NOT NULL DEFAULT 10"),
            ("failover_enabled", "ALTER TABLE chat_settings ADD COLUMN failover_enabled INTEGER NOT NULL DEFAULT 1"),
            ("tool_calling_enabled", "ALTER TABLE chat_settings ADD COLUMN tool_calling_enabled INTEGER NOT NULL DEFAULT 1"),
            ("typing_delay_enabled", "ALTER TABLE chat_settings ADD COLUMN typing_delay_enabled INTEGER NOT NULL DEFAULT 1"),
            ("proactive_daily_limit", "ALTER TABLE chat_settings ADD COLUMN proactive_daily_limit INTEGER NOT NULL DEFAULT 4"),
            ("embedding_provider_id", "ALTER TABLE chat_settings ADD COLUMN embedding_provider_id INTEGER"),
            ("embedding_model", "ALTER TABLE chat_settings ADD COLUMN embedding_model TEXT NOT NULL DEFAULT ''"),
            ("night_reflection_enabled", "ALTER TABLE chat_settings ADD COLUMN night_reflection_enabled INTEGER NOT NULL DEFAULT 1"),
            ("voice_stt_enabled", "ALTER TABLE chat_settings ADD COLUMN voice_stt_enabled INTEGER NOT NULL DEFAULT 0"),
            ("stt_model", "ALTER TABLE chat_settings ADD COLUMN stt_model TEXT NOT NULL DEFAULT 'gpt-4o-mini-transcribe'"),
            ("voice_tts_enabled", "ALTER TABLE chat_settings ADD COLUMN voice_tts_enabled INTEGER NOT NULL DEFAULT 0"),
            ("tts_model", "ALTER TABLE chat_settings ADD COLUMN tts_model TEXT NOT NULL DEFAULT 'gpt-4o-mini-tts'"),
            ("tts_voice", "ALTER TABLE chat_settings ADD COLUMN tts_voice TEXT NOT NULL DEFAULT 'alloy'"),
        ];
        Self::apply_additive_migrations(conn, "chat_settings", chat_migrations)?;

        let mem_migrations: &[(&str, &str)] = &[
            (
                "kind",
                "ALTER TABLE user_memories ADD COLUMN kind TEXT NOT NULL DEFAULT 'fact'",
            ),
            (
                "event_date",
                "ALTER TABLE user_memories ADD COLUMN event_date TEXT NOT NULL DEFAULT ''",
            ),
            (
                "follow_up",
                "ALTER TABLE user_memories ADD COLUMN follow_up INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "archived",
                "ALTER TABLE user_memories ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            ),
            ("embedding", "ALTER TABLE user_memories ADD COLUMN embedding BLOB"),
        ];
        Self::apply_additive_migrations(conn, "user_memories", mem_migrations)?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_user_memories_lookup ON user_memories(session_key, archived, kind, follow_up, event_date);",
        )?;

        let aff_sql = format!(
            "ALTER TABLE memory_cursor ADD COLUMN affinity INTEGER NOT NULL DEFAULT {DEFAULT_AFFINITY}"
        );
        let cur_migrations: &[(&str, &str)] = &[
            ("rolling_summary", "ALTER TABLE memory_cursor ADD COLUMN rolling_summary TEXT NOT NULL DEFAULT ''"),
            ("summary_through_id", "ALTER TABLE memory_cursor ADD COLUMN summary_through_id INTEGER NOT NULL DEFAULT 0"),
            ("persona_note", "ALTER TABLE memory_cursor ADD COLUMN persona_note TEXT NOT NULL DEFAULT ''"),
            ("affinity", &aff_sql),
            (
                "checkin_enabled",
                "ALTER TABLE memory_cursor ADD COLUMN checkin_enabled INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "last_checkin_at",
                "ALTER TABLE memory_cursor ADD COLUMN last_checkin_at TEXT NOT NULL DEFAULT ''",
            ),
            (
                "daily_quota_date",
                "ALTER TABLE memory_cursor ADD COLUMN daily_quota_date TEXT NOT NULL DEFAULT ''",
            ),
            (
                "daily_user_turns",
                "ALTER TABLE memory_cursor ADD COLUMN daily_user_turns INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "daily_image_count",
                "ALTER TABLE memory_cursor ADD COLUMN daily_image_count INTEGER NOT NULL DEFAULT 0",
            ),
            ("mood", "ALTER TABLE memory_cursor ADD COLUMN mood TEXT NOT NULL DEFAULT ''"),
            ("mood_updated_at", "ALTER TABLE memory_cursor ADD COLUMN mood_updated_at TEXT NOT NULL DEFAULT ''"),
            ("slang_json", "ALTER TABLE memory_cursor ADD COLUMN slang_json TEXT NOT NULL DEFAULT '[]'"),
            ("last_msg_id", "ALTER TABLE memory_cursor ADD COLUMN last_msg_id TEXT NOT NULL DEFAULT ''"),
            ("last_msg_at", "ALTER TABLE memory_cursor ADD COLUMN last_msg_at TEXT NOT NULL DEFAULT ''"),
            ("last_reflected_date", "ALTER TABLE memory_cursor ADD COLUMN last_reflected_date TEXT NOT NULL DEFAULT ''"),
        ];
        Self::apply_additive_migrations(conn, "memory_cursor", cur_migrations)?;

        let prov_migrations: &[(&str, &str)] = &[
            ("thinking_enabled", "ALTER TABLE llm_providers ADD COLUMN thinking_enabled INTEGER NOT NULL DEFAULT 0"),
            ("thinking_effort", "ALTER TABLE llm_providers ADD COLUMN thinking_effort TEXT NOT NULL DEFAULT 'medium'"),
            ("model_thinking_json", "ALTER TABLE llm_providers ADD COLUMN model_thinking_json TEXT NOT NULL DEFAULT '{}'"),
            ("last_quota_json", "ALTER TABLE llm_providers ADD COLUMN last_quota_json TEXT NOT NULL DEFAULT ''"),
            ("fallback_enabled", "ALTER TABLE llm_providers ADD COLUMN fallback_enabled INTEGER NOT NULL DEFAULT 1"),
            ("priority", "ALTER TABLE llm_providers ADD COLUMN priority INTEGER NOT NULL DEFAULT 100"),
        ];
        Self::apply_additive_migrations(conn, "llm_providers", prov_migrations)?;

        let weather_migrations: &[(&str, &str)] = &[
            (
                "weekdays",
                "ALTER TABLE weather_subscriptions ADD COLUMN weekdays TEXT NOT NULL DEFAULT '1,2,3,4,5,6,7'",
            ),
            (
                "paused_until",
                "ALTER TABLE weather_subscriptions ADD COLUMN paused_until TEXT NOT NULL DEFAULT ''",
            ),
        ];
        Self::apply_additive_migrations(conn, "weather_subscriptions", weather_migrations)?;

        let reminder_migrations: &[(&str, &str)] = &[
            (
                "attempts",
                "ALTER TABLE reminders ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "next_attempt_at",
                "ALTER TABLE reminders ADD COLUMN next_attempt_at TEXT NOT NULL DEFAULT ''",
            ),
        ];
        Self::apply_additive_migrations(conn, "reminders", reminder_migrations)?;

        // Native SQLite FTS5 trigram index for L3 on-demand history recall
        let fts_enabled = match conn.execute_batch(
            "
            CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
                content,
                content='chat_messages',
                content_rowid='id',
                tokenize='trigram'
            );
            CREATE TRIGGER IF NOT EXISTS trg_cm_fts_ai AFTER INSERT ON chat_messages BEGIN
                INSERT INTO chat_messages_fts(rowid, content) VALUES (new.id, new.content);
            END;
            CREATE TRIGGER IF NOT EXISTS trg_cm_fts_ad AFTER DELETE ON chat_messages BEGIN
                INSERT INTO chat_messages_fts(chat_messages_fts, rowid, content) VALUES ('delete', old.id, old.content);
            END;
            ",
        ) {
            Ok(()) => {
                let has_built: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM app_meta WHERE key = 'chat_fts_trigram_v1'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if has_built.is_none() {
                    conn.execute(
                        "INSERT INTO chat_messages_fts(chat_messages_fts) VALUES ('rebuild')",
                        [],
                    )?;
                    conn.execute(
                        "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('chat_fts_trigram_v1', '1')",
                        [],
                    )?;
                }
                true
            }
            Err(_) => false,
        };

        // Native SQLite FTS5 trigram index for Read-Later Bookmarks
        if fts_enabled {
            conn.execute_batch(
                "
                CREATE VIRTUAL TABLE IF NOT EXISTS bookmarks_fts USING fts5(
                    title,
                    summary,
                    tags,
                    content='bookmarks',
                    content_rowid='id',
                    tokenize='trigram'
                );
                CREATE TRIGGER IF NOT EXISTS trg_bm_fts_ai AFTER INSERT ON bookmarks BEGIN
                    INSERT INTO bookmarks_fts(rowid, title, summary, tags)
                    VALUES (new.id, new.title, new.summary, new.tags);
                END;
                CREATE TRIGGER IF NOT EXISTS trg_bm_fts_ad AFTER DELETE ON bookmarks BEGIN
                    INSERT INTO bookmarks_fts(bookmarks_fts, rowid, title, summary, tags)
                    VALUES ('delete', old.id, old.title, old.summary, old.tags);
                END;
                DROP TRIGGER IF EXISTS trg_bm_fts_au;
                CREATE TRIGGER trg_bm_fts_au AFTER UPDATE OF title, summary, tags ON bookmarks BEGIN
                    INSERT INTO bookmarks_fts(bookmarks_fts, rowid, title, summary, tags)
                    VALUES ('delete', old.id, old.title, old.summary, old.tags);
                    INSERT INTO bookmarks_fts(rowid, title, summary, tags)
                    VALUES (new.id, new.title, new.summary, new.tags);
                END;
                ",
            )?;
            let has_bm_built: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM app_meta WHERE key = 'bookmarks_fts_trigram_v1'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if has_bm_built.is_none() {
                conn.execute(
                    "INSERT INTO bookmarks_fts(bookmarks_fts) VALUES ('rebuild')",
                    [],
                )?;
                conn.execute(
                    "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('bookmarks_fts_trigram_v1', '1')",
                    [],
                )?;
            }
        }

        Ok(fts_enabled)
    }

    fn apply_additive_migrations(
        conn: &Connection,
        table: &str,
        migrations: &[(&str, &str)],
    ) -> StoreResult<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<_, _>>()?;
        for (col, sql) in migrations {
            if !cols.contains(*col) {
                conn.execute(sql, [])?;
            }
        }
        Ok(())
    }

    // -------------------- App Meta & Daily Life State --------------------

    pub fn get_meta(&self, key: &str) -> StoreResult<Option<String>> {
        let conn = self.lock_conn();
        Ok(conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = ?",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> StoreResult<()> {
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES (?, ?)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_meta(&self, key: &str) -> StoreResult<()> {
        let conn = self.lock_conn();
        conn.execute("DELETE FROM app_meta WHERE key = ?", params![key])?;
        Ok(())
    }

    pub fn get_or_create_meta(
        &self,
        key: &str,
        default_value: Option<&str>,
    ) -> StoreResult<String> {
        let conn = self.lock_conn();
        if let Some(existing) = conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = ?",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let val = match default_value {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => {
                let mut bytes = [0u8; 32];
                rand::rng().fill(&mut bytes);
                hex::encode(bytes)
            }
        };
        conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES (?, ?)",
            params![key, val],
        )?;
        Ok(val)
    }

    pub(crate) fn local_day_bounds(
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> (String, String, u32) {
        let tz = get_zone(tz_name);
        let local_now = now.unwrap_or_else(Utc::now).with_timezone(&tz);
        let date = local_now.date_naive();
        let midnight_naive = date.and_hms_opt(0, 0, 0).expect("valid midnight");
        let start_utc = tz
            .from_local_datetime(&midnight_naive)
            .earliest()
            .or_else(|| {
                date.and_hms_opt(1, 0, 0)
                    .and_then(|dt| tz.from_local_datetime(&dt).earliest())
            })
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|| local_now.with_timezone(&Utc));
        let weekday = local_now.weekday().num_days_from_monday(); // 0=Mon..6=Sun
        (
            iso_utc(start_utc),
            date.format("%Y-%m-%d").to_string(),
            weekday,
        )
    }

    fn pick_daily_state_text(weekday: u32, avoid: &str) -> String {
        let moods = match weekday {
            0 => DAILY_MOODS_MON,
            4 => DAILY_MOODS_FRI,
            5 | 6 => DAILY_MOODS_WEEKEND,
            _ => DAILY_MOODS_WORK,
        };
        let plans = if weekday >= 5 {
            DAILY_PLANS_WEEKEND
        } else {
            DAILY_PLANS_WORK
        };
        let mut rng = rand::rng();
        let mut text = String::new();
        for _ in 0..6 {
            let m = moods[rng.random_range(0..moods.len())];
            let f = DAILY_FOODS[rng.random_range(0..DAILY_FOODS.len())];
            let p = plans[rng.random_range(0..plans.len())];
            let ev = DAILY_MICRO_EVENTS[rng.random_range(0..DAILY_MICRO_EVENTS.len())];
            text = format!("{m}；{ev}；今天嘴馋{f}；打算{p}。");
            if text != avoid {
                return text;
            }
        }
        text
    }

    pub fn get_or_create_daily_state(
        &self,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
        reroll: bool,
    ) -> StoreResult<DailyState> {
        let (_, today_str, weekday) = Self::local_day_bounds(tz_name, now);
        let conn = self.lock_conn();
        let row: Option<String> = conn
            .query_row(
                "SELECT value FROM app_meta WHERE key = 'bot_daily_state'",
                [],
                |r| r.get(0),
            )
            .optional()?;

        let mut prev_text = String::new();
        if let Some(raw) = row {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                if parsed.get("date").and_then(|v| v.as_str()) == Some(today_str.as_str()) {
                    if let Some(t) = parsed.get("text").and_then(|v| v.as_str()).map(str::trim) {
                        if !t.is_empty() {
                            prev_text = t.to_string();
                            if !reroll {
                                return Ok(DailyState {
                                    date: today_str,
                                    text: prev_text,
                                    custom: parsed
                                        .get("custom")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                });
                            }
                        }
                    }
                }
            }
        }

        let fresh = Self::pick_daily_state_text(weekday, &prev_text);
        let payload = DailyState {
            date: today_str,
            text: fresh,
            custom: false,
        };
        let serialized = serde_json::to_string(&json!({
            "date": payload.date,
            "text": payload.text,
            "custom": payload.custom,
        }))
        .unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('bot_daily_state', ?)",
            params![serialized],
        )?;
        Ok(payload)
    }

    pub fn set_daily_state(
        &self,
        text: &str,
        tz_name: &str,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<DailyState> {
        let collapsed = crate::models::collapse_whitespace(text);
        let clean = truncate_chars(collapsed.trim(), 180);
        if clean.is_empty() {
            return self.get_or_create_daily_state(tz_name, now, true);
        }
        let (_, today_str, _) = Self::local_day_bounds(tz_name, now);
        let payload = DailyState {
            date: today_str,
            text: clean,
            custom: true,
        };
        let serialized = serde_json::to_string(&json!({
            "date": payload.date,
            "text": payload.text,
            "custom": payload.custom,
        }))
        .unwrap_or_else(|_| "{}".to_string());
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR REPLACE INTO app_meta (key, value) VALUES ('bot_daily_state', ?)",
            params![serialized],
        )?;
        Ok(payload)
    }

    /// Prune old finished push queue rows (>30d), suppressed seen_events (>90d), and usage logs
    /// (>180d) so SQLite stays compact over long-running deployments.
    pub fn prune_old_operational_rows(
        &self,
        now: Option<DateTime<Utc>>,
    ) -> StoreResult<(usize, usize, usize)> {
        let now_utc = now.unwrap_or_else(Utc::now);
        let cut_push = iso_utc(now_utc - chrono::Duration::days(30));
        let cut_seen = iso_utc(now_utc - chrono::Duration::days(90));
        let cut_usage = iso_utc(now_utc - chrono::Duration::days(180));
        let cut_proactive_day = (now_utc - chrono::Duration::days(7))
            .format("%Y-%m-%d")
            .to_string();
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        let pq = tx.execute(
            "DELETE FROM push_queue WHERE status IN ('sent', 'dry_run', 'failed', 'expired') AND created_at < ?",
            params![cut_push],
        )?;
        let seen = tx.execute(
            "
            DELETE FROM seen_events
            WHERE status = 'suppressed' AND first_seen_at < ?
              AND NOT EXISTS (SELECT 1 FROM push_queue pq WHERE pq.fingerprint = seen_events.fingerprint)
            ",
            params![cut_seen],
        )?;
        let usage = tx.execute(
            "DELETE FROM llm_usage_logs WHERE created_at < ?",
            params![cut_usage],
        )?;
        let meta_del = tx
            .execute(
                "DELETE FROM app_meta WHERE key LIKE 'proactive_cnt:%' AND substr(key, 15, 10) < ?",
                params![cut_proactive_day],
            )
            .unwrap_or(0);
        let rem_del = tx
            .execute(
                "DELETE FROM reminders WHERE status IN ('fired', 'cancelled', 'failed') AND created_at < ?",
                params![cut_seen],
            )
            .unwrap_or(0);
        tx.commit()?;
        if pq + seen + usage + meta_del + rem_del > 0 {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
        let _ = conn.execute_batch("PRAGMA optimize;");
        Ok((pq, seen, usage))
    }
}
