use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::NaiveTime;
use regex::{Captures, Regex};
use serde_json::{Map, Value as JsonValue};
use serde_yaml_ng::Value as YamlValue;
use thiserror::Error;

use crate::models::{Confidence, PushTarget, TargetType, Tier};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Config file not found: {0}")]
    NotFound(PathBuf),
    #[error("Failed to read config file {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),
    #[error("Invalid YAML in config file: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("Invalid config: {0}")]
    Validation(String),
}

fn env_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-(.*?))?\}").expect("valid env regex")
    })
}

fn quiet_hours_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d{1,2}):(\d{2})\s*-\s*(\d{1,2}):(\d{2})$").expect("valid quiet hours regex")
    })
}

/// Load a `.env` file into `env_map` without overwriting existing keys.
pub fn load_dotenv_into(path: &Path, env_map: &mut HashMap<String, String>) {
    let Ok(raw_content) = fs::read_to_string(path) else {
        return;
    };
    let content = raw_content.trim_start_matches('\u{feff}');
    for raw_line in content.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim();
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || env_map.contains_key(key) {
            continue;
        }
        let mut val = v.trim();
        if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            val = &val[1..val.len() - 1];
        }
        env_map.insert(key.to_string(), val.to_string());
    }
}

fn expand_str(s: &str, env_map: &HashMap<String, String>) -> String {
    env_pattern()
        .replace_all(s, |caps: &Captures<'_>| {
            let var_name = &caps[1];
            let default_val = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            // Preserve exact Python `os.environ.get(var_name)` semantics:
            // an explicitly set empty string overrides `:-default`.
            match env_map.get(var_name) {
                Some(v) => v.clone(),
                None => default_val.to_string(),
            }
        })
        .into_owned()
}

fn expand_yaml(val: YamlValue, env_map: &HashMap<String, String>) -> YamlValue {
    match val {
        YamlValue::String(s) => YamlValue::String(expand_str(&s, env_map)),
        YamlValue::Sequence(seq) => {
            YamlValue::Sequence(seq.into_iter().map(|v| expand_yaml(v, env_map)).collect())
        }
        YamlValue::Mapping(map) => {
            let mut out = serde_yaml_ng::Mapping::new();
            for (k, v) in map {
                out.insert(k, expand_yaml(v, env_map));
            }
            YamlValue::Mapping(out)
        }
        other => other,
    }
}

fn yaml_get<'a>(val: &'a YamlValue, key: &str) -> Option<&'a YamlValue> {
    val.as_mapping()
        .and_then(|m| m.get(YamlValue::String(key.to_string())))
}

fn yaml_to_string(val: Option<&YamlValue>, default: &str) -> String {
    match val {
        None | Some(YamlValue::Null) => default.to_string(),
        Some(YamlValue::String(s)) => s.clone(),
        Some(YamlValue::Bool(b)) => if *b { "true" } else { "false" }.to_string(),
        Some(YamlValue::Number(n)) => n.to_string(),
        _ => default.to_string(),
    }
}

fn yaml_to_bool(val: Option<&YamlValue>, default: bool) -> bool {
    match val {
        None | Some(YamlValue::Null) => default,
        Some(YamlValue::Bool(b)) => *b,
        Some(YamlValue::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(default),
        Some(YamlValue::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" | "" => false,
            _ => default,
        },
        _ => default,
    }
}

fn yaml_to_i64(val: Option<&YamlValue>, default: i64) -> Result<i64, ConfigError> {
    match val {
        None | Some(YamlValue::Null) => Ok(default),
        Some(YamlValue::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or_else(|| ConfigError::Validation(format!("Invalid integer value: {n}"))),
        Some(YamlValue::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(default);
            }
            t.parse::<i64>()
                .map_err(|_| ConfigError::Validation(format!("Invalid integer value: {t}")))
        }
        _ => Ok(default),
    }
}

fn yaml_to_f64(val: Option<&YamlValue>, default: f64) -> Result<f64, ConfigError> {
    match val {
        None | Some(YamlValue::Null) => Ok(default),
        Some(YamlValue::Number(n)) => n
            .as_f64()
            .ok_or_else(|| ConfigError::Validation(format!("Invalid float value: {n}"))),
        Some(YamlValue::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(default);
            }
            t.parse::<f64>()
                .map_err(|_| ConfigError::Validation(format!("Invalid float value: {t}")))
        }
        _ => Ok(default),
    }
}

fn yaml_to_str_list(val: Option<&YamlValue>) -> Vec<String> {
    match val {
        None | Some(YamlValue::Null) => Vec::new(),
        Some(YamlValue::String(s)) => s
            .split(',')
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect(),
        Some(YamlValue::Sequence(seq)) => seq
            .iter()
            .filter_map(|item| {
                let s = yaml_to_string(Some(item), "");
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn yaml_to_json(val: &YamlValue) -> JsonValue {
    serde_json::to_value(val).unwrap_or(JsonValue::Null)
}

#[derive(Debug, Clone)]
pub struct AppSettings {
    pub db_path: PathBuf,
    pub log_level: String,
    pub timezone: String,
    pub tick_seconds: u64,
    pub max_concurrency: usize,
    pub http_timeout_seconds: f64,
    pub proxy: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from("data/tinyrobots.db"),
            log_level: "INFO".to_string(),
            timezone: "Asia/Shanghai".to_string(),
            tick_seconds: 15,
            max_concurrency: 6,
            http_timeout_seconds: 15.0,
            proxy: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BehaviorSettings {
    pub seed_on_first_run: bool,
    pub max_event_age_hours: f64,
    pub min_confidence: Confidence,
    pub community_cooldown_hours: f64,
    pub community_self_cooldown_hours: f64,
    pub quiet_hours: String,
    pub max_push_retries: i64,
    pub retry_window_hours: f64,
}

impl Default for BehaviorSettings {
    fn default() -> Self {
        Self {
            seed_on_first_run: true,
            max_event_age_hours: 72.0,
            min_confidence: Confidence::Medium,
            community_cooldown_hours: 12.0,
            community_self_cooldown_hours: 3.0,
            quiet_hours: String::new(),
            max_push_retries: 5,
            retry_window_hours: 24.0,
        }
    }
}

impl BehaviorSettings {
    pub fn quiet_window(&self) -> Result<Option<(NaiveTime, NaiveTime)>, ConfigError> {
        let raw = self.quiet_hours.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let Some(caps) = quiet_hours_pattern().captures(raw) else {
            return Err(ConfigError::Validation(format!(
                "Invalid quiet_hours format: {raw:?} (expected 'HH:MM-HH:MM')"
            )));
        };
        let sh: u32 = caps[1].parse().unwrap_or(99);
        let sm: u32 = caps[2].parse().unwrap_or(99);
        let eh: u32 = caps[3].parse().unwrap_or(99);
        let em: u32 = caps[4].parse().unwrap_or(99);
        let start = NaiveTime::from_hms_opt(sh, sm, 0)
            .ok_or_else(|| ConfigError::Validation(format!("Invalid quiet_hours start: {raw}")))?;
        let end = NaiveTime::from_hms_opt(eh, em, 0)
            .ok_or_else(|| ConfigError::Validation(format!("Invalid quiet_hours end: {raw}")))?;
        Ok(Some((start, end)))
    }
}

#[derive(Debug, Clone)]
pub struct WebhookSettings {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Default for WebhookSettings {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 8080,
            path: "/qq/webhook".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QQSettings {
    pub enabled: bool,
    pub dry_run: bool,
    pub app_id: String,
    pub client_secret: String,
    pub sandbox: bool,
    pub token_url: String,
    pub mode: String,
    pub c2c_openids: Vec<String>,
    pub group_openids: Vec<String>,
    pub channel_ids: Vec<String>,
    pub allow_self_subscribe: bool,
    pub subscribe_token: String,
    pub url_mode: String,
    pub fallback_without_url: bool,
    pub use_wakeup_on_active_c2c: bool,
    pub max_messages_per_minute: usize,
    pub webhook: WebhookSettings,
}

impl Default for QQSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            dry_run: false,
            app_id: String::new(),
            client_secret: String::new(),
            sandbox: false,
            token_url: "https://api.bot.qq.com/app/getAppAccessToken".to_string(),
            mode: "websocket".to_string(),
            c2c_openids: Vec::new(),
            group_openids: Vec::new(),
            channel_ids: Vec::new(),
            allow_self_subscribe: true,
            subscribe_token: String::new(),
            url_mode: "omit".to_string(),
            fallback_without_url: true,
            use_wakeup_on_active_c2c: false,
            max_messages_per_minute: 15,
            webhook: WebhookSettings::default(),
        }
    }
}

impl QQSettings {
    pub fn api_base_url(&self) -> &'static str {
        if self.sandbox {
            "https://sandbox.api.sgroup.qq.com"
        } else {
            "https://api.bot.qq.com"
        }
    }

    pub fn has_credentials(&self) -> bool {
        !self.app_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }

    pub fn effective_dry_run(&self) -> bool {
        !self.enabled || self.dry_run || !self.has_credentials()
    }

    pub fn static_targets(&self) -> Vec<PushTarget> {
        let mut out = Vec::new();
        for oid in &self.c2c_openids {
            out.push(PushTarget::new(TargetType::C2c, oid.clone(), "config"));
        }
        for gid in &self.group_openids {
            out.push(PushTarget::new(TargetType::Group, gid.clone(), "config"));
        }
        for cid in &self.channel_ids {
            out.push(PushTarget::new(TargetType::Channel, cid.clone(), "config"));
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct WebSettings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub admin_password: String,
    pub session_secret: String,
    pub ssl_certfile: String,
    pub ssl_keyfile: String,
    pub session_ttl_hours: u64,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "0.0.0.0".to_string(),
            port: 8080,
            admin_password: String::new(),
            session_secret: String::new(),
            ssl_certfile: String::new(),
            ssl_keyfile: String::new(),
            session_ttl_hours: 168,
        }
    }
}

impl WebSettings {
    pub fn has_password(&self) -> bool {
        !self.admin_password.trim().is_empty()
    }

    pub fn has_tls(&self) -> bool {
        !self.ssl_certfile.trim().is_empty() && !self.ssl_keyfile.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct SourceConfig {
    pub name: String,
    pub label: String,
    pub source_type: String,
    pub tier: Tier,
    pub enabled: bool,
    pub interval_seconds: u64,
    pub url: String,
    pub options: Map<String, JsonValue>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub app: AppSettings,
    pub behavior: BehaviorSettings,
    pub qq: QQSettings,
    pub web: WebSettings,
    pub sources: Vec<SourceConfig>,
    pub config_path: PathBuf,
}

pub fn load_config(config_path: impl AsRef<Path>) -> Result<Config, ConfigError> {
    let mut env_map: HashMap<String, String> = std::env::vars().collect();
    load_config_with_env(config_path, &mut env_map)
}

pub fn load_config_with_env(
    config_path: impl AsRef<Path>,
    env_map: &mut HashMap<String, String>,
) -> Result<Config, ConfigError> {
    let raw_path = config_path.as_ref();
    let abs_path = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(raw_path)
    };
    if !abs_path.exists() {
        return Err(ConfigError::NotFound(abs_path));
    }

    if let Some(parent) = abs_path.parent() {
        load_dotenv_into(&parent.join(".env"), env_map);
    }
    if let Ok(cwd) = std::env::current_dir() {
        load_dotenv_into(&cwd.join(".env"), env_map);
    }

    let raw_yaml =
        fs::read_to_string(&abs_path).map_err(|e| ConfigError::Io(abs_path.clone(), e))?;
    let yaml_text = raw_yaml.trim_start_matches('\u{feff}');
    let parsed_raw: YamlValue = if yaml_text.trim().is_empty() {
        YamlValue::Mapping(serde_yaml_ng::Mapping::new())
    } else {
        serde_yaml_ng::from_str(yaml_text)?
    };
    let expanded = expand_yaml(parsed_raw, env_map);
    if !expanded.is_mapping() {
        return Err(ConfigError::Validation(
            "Top-level YAML config must be a mapping".to_string(),
        ));
    }

    // ---- app ----
    let app_node = yaml_get(&expanded, "app");
    let raw_db_path = PathBuf::from(yaml_to_string(
        app_node.and_then(|n| yaml_get(n, "db_path")),
        "data/tinyrobots.db",
    ));
    let db_path = if raw_db_path.is_absolute() {
        raw_db_path
    } else {
        abs_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(raw_db_path)
    };
    let mut proxy = yaml_to_string(app_node.and_then(|n| yaml_get(n, "proxy")), "")
        .trim()
        .to_string();
    if proxy.is_empty() {
        for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            if let Some(v) = env_map.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                proxy = v.to_string();
                break;
            }
        }
    }
    let app = AppSettings {
        db_path,
        log_level: yaml_to_string(app_node.and_then(|n| yaml_get(n, "log_level")), "INFO")
            .trim()
            .to_ascii_uppercase(),
        timezone: yaml_to_string(
            app_node.and_then(|n| yaml_get(n, "timezone")),
            "Asia/Shanghai",
        )
        .trim()
        .to_string(),
        tick_seconds: yaml_to_i64(app_node.and_then(|n| yaml_get(n, "tick_seconds")), 15)?.max(5)
            as u64,
        max_concurrency: yaml_to_i64(app_node.and_then(|n| yaml_get(n, "max_concurrency")), 6)?
            .max(1) as usize,
        http_timeout_seconds: yaml_to_f64(
            app_node.and_then(|n| yaml_get(n, "http_timeout_seconds")),
            15.0,
        )?
        .max(3.0),
        proxy,
    };

    // ---- behavior ----
    let beh_node = yaml_get(&expanded, "behavior");
    let min_conf_raw = yaml_to_string(
        beh_node.and_then(|n| yaml_get(n, "min_confidence")),
        "medium",
    )
    .trim()
    .to_ascii_lowercase();
    let min_confidence = match min_conf_raw.as_str() {
        "high" => Confidence::High,
        "medium" => Confidence::Medium,
        "low" => Confidence::Low,
        _ => {
            return Err(ConfigError::Validation(format!(
                "Invalid behavior.min_confidence: {min_conf_raw}"
            )));
        }
    };
    let behavior = BehaviorSettings {
        seed_on_first_run: yaml_to_bool(
            beh_node.and_then(|n| yaml_get(n, "seed_on_first_run")),
            true,
        ),
        max_event_age_hours: yaml_to_f64(
            beh_node.and_then(|n| yaml_get(n, "max_event_age_hours")),
            72.0,
        )?
        .max(1.0),
        min_confidence,
        community_cooldown_hours: yaml_to_f64(
            beh_node.and_then(|n| yaml_get(n, "community_cooldown_hours")),
            12.0,
        )?
        .max(0.0),
        community_self_cooldown_hours: yaml_to_f64(
            beh_node.and_then(|n| yaml_get(n, "community_self_cooldown_hours")),
            3.0,
        )?
        .max(0.0),
        quiet_hours: yaml_to_string(beh_node.and_then(|n| yaml_get(n, "quiet_hours")), "")
            .trim()
            .to_string(),
        max_push_retries: yaml_to_i64(beh_node.and_then(|n| yaml_get(n, "max_push_retries")), 5)?
            .max(1),
        retry_window_hours: yaml_to_f64(
            beh_node.and_then(|n| yaml_get(n, "retry_window_hours")),
            24.0,
        )?
        .max(1.0),
    };
    // Eagerly validate quiet_hours syntax
    let _ = behavior.quiet_window()?;

    // ---- qq ----
    let qq_node = yaml_get(&expanded, "qq");
    let wh_node = qq_node.and_then(|n| yaml_get(n, "webhook"));
    let mut wh_path = yaml_to_string(wh_node.and_then(|n| yaml_get(n, "path")), "/qq/webhook")
        .trim()
        .to_string();
    if !wh_path.starts_with('/') {
        wh_path.insert(0, '/');
    }
    let webhook = WebhookSettings {
        host: yaml_to_string(wh_node.and_then(|n| yaml_get(n, "host")), "0.0.0.0")
            .trim()
            .to_string(),
        port: yaml_to_i64(wh_node.and_then(|n| yaml_get(n, "port")), 8080)?.clamp(1, 65535) as u16,
        path: wh_path,
    };

    let qq_mode = yaml_to_string(qq_node.and_then(|n| yaml_get(n, "mode")), "websocket")
        .trim()
        .to_ascii_lowercase();
    if !matches!(qq_mode.as_str(), "websocket" | "webhook" | "push_only") {
        return Err(ConfigError::Validation(format!(
            "Invalid qq.mode: {qq_mode}"
        )));
    }
    let url_mode = yaml_to_string(qq_node.and_then(|n| yaml_get(n, "url_mode")), "omit")
        .trim()
        .to_ascii_lowercase();
    if !matches!(url_mode.as_str(), "omit" | "raw") {
        return Err(ConfigError::Validation(format!(
            "Invalid qq.url_mode: {url_mode}"
        )));
    }
    let qq = QQSettings {
        enabled: yaml_to_bool(qq_node.and_then(|n| yaml_get(n, "enabled")), true),
        dry_run: yaml_to_bool(qq_node.and_then(|n| yaml_get(n, "dry_run")), false),
        app_id: yaml_to_string(qq_node.and_then(|n| yaml_get(n, "app_id")), "")
            .trim()
            .to_string(),
        client_secret: yaml_to_string(qq_node.and_then(|n| yaml_get(n, "client_secret")), "")
            .trim()
            .to_string(),
        sandbox: yaml_to_bool(qq_node.and_then(|n| yaml_get(n, "sandbox")), false),
        token_url: yaml_to_string(
            qq_node.and_then(|n| yaml_get(n, "token_url")),
            "https://api.bot.qq.com/app/getAppAccessToken",
        )
        .trim()
        .to_string(),
        mode: qq_mode,
        c2c_openids: yaml_to_str_list(qq_node.and_then(|n| yaml_get(n, "c2c_openids"))),
        group_openids: yaml_to_str_list(qq_node.and_then(|n| yaml_get(n, "group_openids"))),
        channel_ids: yaml_to_str_list(qq_node.and_then(|n| yaml_get(n, "channel_ids"))),
        allow_self_subscribe: yaml_to_bool(
            qq_node.and_then(|n| yaml_get(n, "allow_self_subscribe")),
            true,
        ),
        subscribe_token: yaml_to_string(qq_node.and_then(|n| yaml_get(n, "subscribe_token")), "")
            .trim()
            .to_string(),
        url_mode,
        fallback_without_url: yaml_to_bool(
            qq_node.and_then(|n| yaml_get(n, "fallback_without_url")),
            true,
        ),
        use_wakeup_on_active_c2c: yaml_to_bool(
            qq_node.and_then(|n| yaml_get(n, "use_wakeup_on_active_c2c")),
            false,
        ),
        max_messages_per_minute: yaml_to_i64(
            qq_node.and_then(|n| yaml_get(n, "max_messages_per_minute")),
            15,
        )?
        .clamp(1, 20) as usize,
        webhook,
    };

    // ---- web ----
    let web_node = yaml_get(&expanded, "web");
    let env_fallback = |raw: String, env_key: &str| -> String {
        let t = raw.trim().to_string();
        if !t.is_empty() {
            t
        } else {
            env_map
                .get(env_key)
                .map(|v| v.trim().to_string())
                .unwrap_or_default()
        }
    };
    let web = WebSettings {
        enabled: yaml_to_bool(web_node.and_then(|n| yaml_get(n, "enabled")), true),
        host: yaml_to_string(web_node.and_then(|n| yaml_get(n, "host")), "0.0.0.0")
            .trim()
            .to_string(),
        port: yaml_to_i64(web_node.and_then(|n| yaml_get(n, "port")), 8080)?.clamp(1, 65535) as u16,
        admin_password: env_fallback(
            yaml_to_string(web_node.and_then(|n| yaml_get(n, "admin_password")), ""),
            "ADMIN_PASSWORD",
        ),
        session_secret: env_fallback(
            yaml_to_string(web_node.and_then(|n| yaml_get(n, "session_secret")), ""),
            "WEB_SESSION_SECRET",
        ),
        ssl_certfile: env_fallback(
            yaml_to_string(web_node.and_then(|n| yaml_get(n, "ssl_certfile")), ""),
            "WEB_SSL_CERTFILE",
        ),
        ssl_keyfile: env_fallback(
            yaml_to_string(web_node.and_then(|n| yaml_get(n, "ssl_keyfile")), ""),
            "WEB_SSL_KEYFILE",
        ),
        session_ttl_hours: yaml_to_i64(
            web_node.and_then(|n| yaml_get(n, "session_ttl_hours")),
            168,
        )?
        .max(1) as u64,
    };

    // ---- sources ----
    let mut sources = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let known_keys: HashSet<&str> = [
        "name",
        "label",
        "type",
        "tier",
        "enabled",
        "interval_seconds",
        "url",
    ]
    .into_iter()
    .collect();

    if let Some(YamlValue::Sequence(seq)) = yaml_get(&expanded, "sources") {
        for (idx, item) in seq.iter().enumerate() {
            let Some(map) = item.as_mapping() else {
                return Err(ConfigError::Validation(format!(
                    "sources[{idx}] must be a mapping"
                )));
            };
            let name = yaml_to_string(yaml_get(item, "name"), "")
                .trim()
                .to_string();
            let source_type = yaml_to_string(yaml_get(item, "type"), "")
                .trim()
                .to_ascii_lowercase();
            let url = yaml_to_string(yaml_get(item, "url"), "").trim().to_string();
            if name.is_empty() || source_type.is_empty() || url.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "sources[{idx}] must define non-empty name, type, and url"
                )));
            }
            if !seen_names.insert(name.clone()) {
                return Err(ConfigError::Validation(format!(
                    "Duplicate source name: {name}"
                )));
            }
            let tier_raw = yaml_to_string(yaml_get(item, "tier"), "community")
                .trim()
                .to_ascii_lowercase();
            let tier = match tier_raw.as_str() {
                "official" => Tier::Official,
                "community" => Tier::Community,
                _ => {
                    return Err(ConfigError::Validation(format!(
                        "Invalid tier for source '{name}': {tier_raw}"
                    )));
                }
            };
            let mut interval = yaml_to_i64(yaml_get(item, "interval_seconds"), 180)?.max(15) as u64;
            if source_type == "aihot" && interval < 60 {
                interval = 60;
            }
            let label = {
                let raw_lbl = yaml_to_string(yaml_get(item, "label"), "");
                let trimmed = raw_lbl.trim();
                if trimmed.is_empty() {
                    name.clone()
                } else {
                    trimmed.to_string()
                }
            };
            let mut options = Map::new();
            for (k, v) in map {
                if let Some(ks) = k.as_str() {
                    if !known_keys.contains(ks) {
                        options.insert(ks.to_string(), yaml_to_json(v));
                    }
                }
            }
            sources.push(SourceConfig {
                name,
                label,
                source_type,
                tier,
                enabled: yaml_to_bool(yaml_get(item, "enabled"), true),
                interval_seconds: interval,
                url,
                options,
            });
        }
    }

    Ok(Config {
        app,
        behavior,
        qq,
        web,
        sources,
        config_path: abs_path,
    })
}
