use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value as YamlValue;

pub const DEFAULT_VIDEO_EXTENSIONS: &[&str] = &[
    ".3g2", ".3gp", ".avi", ".flv", ".m4v", ".mkv", ".mov", ".mp4", ".mpeg", ".mpg", ".ts",
    ".webm", ".wmv",
];

const PLACEHOLDER_API_HASHES: &[&str] = &["", "replace_with_your_api_hash", "your_api_hash"];
const PLACEHOLDER_BOT_TOKENS: &[&str] = &["", "replace_with_your_bot_token", "your_bot_token"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatTarget {
    Id(i64),
    Username(String),
}

impl ChatTarget {
    pub fn as_display(&self) -> String {
        match self {
            ChatTarget::Id(id) => id.to_string(),
            ChatTarget::Username(s) => s.clone(),
        }
    }

    pub fn dedupe_key(&self) -> String {
        match self {
            ChatTarget::Id(id) => format!("int:{id}"),
            ChatTarget::Username(s) => format!("str:{}", s.trim().to_ascii_lowercase()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramConfig {
    pub api_id: i32,
    pub api_hash: String,
    pub session: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadConfig {
    pub destination: PathBuf,
    pub chats: Vec<ChatTarget>,
    pub tmp_dir: PathBuf,
    pub history_limit: usize,
    pub scan_on_start: bool,
    pub workers: usize,
    pub overwrite: bool,
    pub dedupe_by_media: bool,
    pub min_bytes: u64,
    pub max_bytes: u64,
    pub layout: String,
    pub video_extensions: BTreeSet<String>,
    pub speed_limit_mbps: f64,
    pub min_free_gb: f64,
    pub include_keywords: Vec<String>,
    pub exclude_keywords: Vec<String>,
    pub generate_nfo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateConfig {
    pub db: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingConfig {
    pub level: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkConfig {
    pub proxy_url: Option<String>,
    pub proxy_rdns: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
    pub auto_start_listener: bool,
    pub xray_config_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotConfig {
    pub enabled: bool,
    pub token: Option<String>,
    pub session: PathBuf,
    pub allowed_user_ids: Vec<i64>,
    pub miniapp_url: Option<String>,
    pub notify_on_complete: bool,
    pub notify_on_failure: bool,
    pub notify_on_backfill: bool,
    pub allow_direct_downloads: bool,
}

impl BotConfig {
    pub fn has_token(&self) -> bool {
        self.token
            .as_deref()
            .map(|t| !PLACEHOLDER_BOT_TOKENS.contains(&t.trim()))
            .unwrap_or(false)
    }

    pub fn resolved_miniapp_url(&self) -> Option<String> {
        let raw = self.miniapp_url.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        if raw.ends_with("/miniapp") || raw.contains("/miniapp?") || raw.contains("/miniapp#") {
            return Some(raw.to_string());
        }
        let trimmed = raw.trim_end_matches('/');
        if let Some((_, rest)) = trimmed.split_once("://")
            && !rest.contains('/')
        {
            return Some(format!("{trimmed}/miniapp"));
        }
        Some(raw.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PostprocessConfig {
    pub emby_url: Option<String>,
    pub emby_api_key: Option<String>,
    pub webhook_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    pub telegram: TelegramConfig,
    pub download: DownloadConfig,
    pub state: StateConfig,
    pub logging: LoggingConfig,
    pub network: NetworkConfig,
    pub web: WebConfig,
    pub bot: BotConfig,
    pub postprocess: PostprocessConfig,
}

impl AppConfig {
    pub fn has_telegram_credentials(&self) -> bool {
        self.telegram.api_id > 0 && !PLACEHOLDER_API_HASHES.contains(&self.telegram.api_hash.trim())
    }
}

#[derive(Debug, Clone)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

fn env_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap())
}

pub fn is_env_placeholder(value: Option<&YamlValue>) -> bool {
    value
        .and_then(|v| v.as_str())
        .map(|s| env_pattern().is_match(s))
        .unwrap_or(false)
}

pub fn is_web_password_from_env() -> bool {
    env_optional("WEBUI_PASSWORD").is_some()
}

pub fn is_bot_token_from_env() -> bool {
    env_optional("TELEGRAM_BOT_TOKEN").is_some()
}

pub fn is_emby_api_key_from_env() -> bool {
    env_optional("EMBY_API_KEY").is_some()
}

pub fn env_optional(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn load_env_file(path: &Path) {
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    for line in content.lines() {
        let stripped = line.trim();
        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }
        let Some((k, v)) = stripped.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() && env::var_os(key).is_none() {
            // Safe during startup/config load before spawning unsynchronized env readers.
            unsafe {
                env::set_var(key, val);
            }
        }
    }
}

pub fn default_raw_config(config_path: &Path) -> YamlValue {
    let abs_parent = resolve_path(config_path)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let is_docker = abs_parent == Path::new("/data");

    let (session, bot_session, destination, tmp_dir, db, xray) = if is_docker {
        (
            "/data/telegram.session",
            "/data/bot.session",
            "/downloads",
            "/downloads/.tmp",
            "/data/state.sqlite3",
            "/data/xray-config.json",
        )
    } else {
        (
            "./data/telegram.session",
            "./data/bot.session",
            "./downloads",
            "./data/tmp",
            "./data/state.sqlite3",
            "./data/xray-config.json",
        )
    };

    let exts: Vec<String> = DEFAULT_VIDEO_EXTENSIONS
        .iter()
        .map(|s| s.to_string())
        .collect();
    let json = serde_json::json!({
        "telegram": {
            "api_id": "${TELEGRAM_API_ID}",
            "api_hash": "${TELEGRAM_API_HASH}",
            "session": session,
        },
        "network": {
            "proxy_url": "",
            "proxy_rdns": true,
        },
        "download": {
            "destination": destination,
            "chats": [],
            "history_limit": 200,
            "scan_on_start": true,
            "workers": 2,
            "tmp_dir": tmp_dir,
            "overwrite": false,
            "dedupe_by_media": true,
            "min_bytes": 0,
            "max_bytes": 0,
            "layout": "{chat_title}/{date:%Y-%m}/{message_id}_{filename}",
            "video_extensions": exts,
            "speed_limit_mbps": 0.0,
            "min_free_gb": 0.0,
            "include_keywords": [],
            "exclude_keywords": [],
            "generate_nfo": false,
        },
        "state": {
            "db": db,
        },
        "logging": {
            "level": "INFO",
        },
        "web": {
            "host": "0.0.0.0",
            "port": 8080,
            "password": "",
            "auto_start_listener": true,
            "xray_config_path": xray,
        },
        "bot": {
            "enabled": false,
            "token": "",
            "session": bot_session,
            "allowed_user_ids": [],
            "miniapp_url": "",
            "notify_on_complete": true,
            "notify_on_failure": true,
            "notify_on_backfill": true,
            "allow_direct_downloads": true,
        },
        "postprocess": {
            "emby_url": "",
            "emby_api_key": "",
            "webhook_url": "",
        }
    });
    serde_yaml_ng::to_value(json).unwrap()
}

pub fn load_raw_config_yaml(config_path: &Path) -> YamlValue {
    if !config_path.exists() {
        return default_raw_config(config_path);
    }
    match fs::read_to_string(config_path)
        .ok()
        .and_then(|txt| serde_yaml_ng::from_str::<YamlValue>(&txt).ok())
    {
        Some(v) if v.is_mapping() => v,
        _ => default_raw_config(config_path),
    }
}

pub fn save_raw_config_yaml(config_path: &Path, data: &YamlValue) -> Result<(), ConfigError> {
    if let Some(parent) = config_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| ConfigError(format!("Failed to create config dir: {e}")))?;
    }
    let rendered = serde_yaml_ng::to_string(data)
        .map_err(|e| ConfigError(format!("Failed to serialize YAML: {e}")))?;
    let file_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.yaml");
    let tmp = config_path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    fs::write(&tmp, rendered)
        .map_err(|e| ConfigError(format!("Failed to write temp config: {e}")))?;
    fs::rename(&tmp, config_path)
        .map_err(|e| ConfigError(format!("Failed to replace config file: {e}")))?;
    Ok(())
}

pub fn load_config(path: &Path, allow_incomplete: bool) -> Result<AppConfig, ConfigError> {
    if let Some(parent) = path.parent() {
        load_env_file(&parent.join(".env"));
    }
    load_env_file(Path::new(".env"));

    let defaults = default_raw_config(path);
    let raw = if path.exists() {
        let content = fs::read_to_string(path)
            .map_err(|e| ConfigError(format!("Failed to read {}: {e}", path.display())))?;
        let parsed: YamlValue = serde_yaml_ng::from_str(&content)
            .map_err(|e| ConfigError(format!("Invalid YAML in {}: {e}", path.display())))?;
        if parsed.is_null() {
            YamlValue::Mapping(Default::default())
        } else if parsed.is_mapping() {
            parsed
        } else {
            return Err(ConfigError(format!(
                "Config file must contain a YAML mapping: {}",
                path.display()
            )));
        }
    } else if allow_incomplete {
        defaults.clone()
    } else {
        return Err(ConfigError(format!(
            "Config file not found: {}",
            path.display()
        )));
    };

    let expanded = expand_env_yaml(raw, allow_incomplete)?;

    let tg_raw = section(&expanded, "telegram");
    let dl_raw = section(&expanded, "download");
    let state_raw = section(&expanded, "state");
    let log_raw = section(&expanded, "logging");
    let net_raw = section(&expanded, "network");
    let web_raw = section(&expanded, "web");
    let bot_raw = section(&expanded, "bot");
    let post_raw = section(&expanded, "postprocess");

    let def_tg = section(&defaults, "telegram");
    let def_dl = section(&defaults, "download");
    let def_state = section(&defaults, "state");
    let def_web = section(&defaults, "web");
    let def_bot = section(&defaults, "bot");

    let (api_id, api_hash) = if allow_incomplete {
        let api_id_opt = yaml_non_empty_str(tg_raw, "api_id").or_else(|| env_optional("TELEGRAM_API_ID"));
        let api_id = match api_id_opt {
            Some(s) => s
                .parse::<i32>()
                .map_err(|_| ConfigError("telegram.api_id must be an integer.".into()))?,
            None => 0,
        };
        let api_hash = yaml_non_empty_str(tg_raw, "api_hash")
            .or_else(|| env_optional("TELEGRAM_API_HASH"))
            .unwrap_or_default();
        (api_id, api_hash)
    } else {
        let api_id = yaml_non_empty_str(tg_raw, "api_id")
            .ok_or_else(|| ConfigError("telegram.api_id is required.".into()))?
            .parse::<i32>()
            .map_err(|_| ConfigError("telegram.api_id must be an integer.".into()))?;
        let api_hash = yaml_non_empty_str(tg_raw, "api_hash")
            .ok_or_else(|| ConfigError("telegram.api_hash is required.".into()))?;
        (api_id, api_hash)
    };

    let session = resolve_path_str(
        &yaml_non_empty_str(tg_raw, "session")
            .unwrap_or_else(|| yaml_str_or(def_tg, "session", "./data/telegram.session")),
    );

    let destination = if allow_incomplete {
        resolve_path_str(
            &yaml_non_empty_str(dl_raw, "destination")
                .unwrap_or_else(|| yaml_str_or(def_dl, "destination", "./downloads")),
        )
    } else {
        let dest_str = yaml_non_empty_str(dl_raw, "destination")
            .ok_or_else(|| ConfigError("download.destination is required.".into()))?;
        resolve_path_str(&dest_str)
    };

    let chats = parse_chats_yaml(dl_raw.and_then(|m| m.get("chats")))?;
    if !allow_incomplete && chats.is_empty() {
        return Err(ConfigError(
            "download.chats must be a non-empty list of @usernames, invite IDs, or numeric chat IDs."
                .into(),
        ));
    }

    let video_extensions = parse_extensions(dl_raw.and_then(|m| m.get("video_extensions")))?;

    let web_host = env_optional("WEBUI_HOST")
        .or_else(|| yaml_non_empty_str(web_raw, "host"))
        .unwrap_or_else(|| "0.0.0.0".into());

    let web_port_raw = env_optional("WEBUI_PORT")
        .or_else(|| yaml_non_empty_str(web_raw, "port"))
        .unwrap_or_else(|| "8080".into());
    let web_port = web_port_raw
        .parse::<u16>()
        .ok()
        .filter(|&p| p >= 1)
        .ok_or_else(|| ConfigError("web.port must be between 1 and 65535.".into()))?;

    let web_password =
        env_optional("WEBUI_PASSWORD").or_else(|| yaml_non_empty_str(web_raw, "password"));

    let xray_config_path = resolve_path_str(
        &yaml_non_empty_str(web_raw, "xray_config_path")
            .unwrap_or_else(|| yaml_str_or(def_web, "xray_config_path", "./data/xray-config.json")),
    );

    let bot_token =
        env_optional("TELEGRAM_BOT_TOKEN").or_else(|| yaml_non_empty_str(bot_raw, "token"));
    let bot_enabled = match bot_raw.and_then(|m| m.get("enabled")).and_then(|v| v.as_bool()) {
        Some(flag) => flag,
        None => bot_token
            .as_deref()
            .map(|t| !PLACEHOLDER_BOT_TOKENS.contains(&t.trim()))
            .unwrap_or(false),
    };

    let mut bot_allowed = parse_i64_list_yaml(bot_raw.and_then(|m| m.get("allowed_user_ids")))?;
    if bot_allowed.is_empty()
        && let Some(env_users) = env_optional("TELEGRAM_BOT_ALLOWED_USERS")
    {
        bot_allowed = parse_i64_list_str(&env_users)?;
    }

    let bot_miniapp_url =
        env_optional("TELEGRAM_MINIAPP_URL").or_else(|| yaml_non_empty_str(bot_raw, "miniapp_url"));

    let proxy_url = yaml_non_empty_str(net_raw, "proxy_url")
        .or_else(|| yaml_non_empty_str(net_raw, "proxy"))
        .or_else(|| env_optional("TELEGRAM_PROXY_URL"));

    let speed_limit_mbps = clamp_non_neg_f64(yaml_f64(dl_raw, "speed_limit_mbps", 0.0));
    let min_free_gb = clamp_non_neg_f64(yaml_f64(dl_raw, "min_free_gb", 0.0));
    let include_keywords = parse_keywords_yaml(dl_raw.and_then(|m| m.get("include_keywords")));
    let exclude_keywords = parse_keywords_yaml(dl_raw.and_then(|m| m.get("exclude_keywords")));
    let generate_nfo = yaml_bool(dl_raw, "generate_nfo", false);

    let postprocess = PostprocessConfig {
        emby_url: yaml_non_empty_str(post_raw, "emby_url"),
        emby_api_key: env_optional("EMBY_API_KEY")
            .or_else(|| yaml_non_empty_str(post_raw, "emby_api_key")),
        webhook_url: yaml_non_empty_str(post_raw, "webhook_url"),
    };

    Ok(AppConfig {
        telegram: TelegramConfig {
            api_id,
            api_hash,
            session,
        },
        download: DownloadConfig {
            destination,
            chats,
            tmp_dir: resolve_path_str(
                &yaml_non_empty_str(dl_raw, "tmp_dir")
                    .unwrap_or_else(|| yaml_str_or(def_dl, "tmp_dir", "./data/tmp")),
            ),
            history_limit: yaml_usize(dl_raw, "history_limit", 200),
            scan_on_start: yaml_bool(dl_raw, "scan_on_start", true),
            workers: yaml_usize(dl_raw, "workers", 2).max(1),
            overwrite: yaml_bool(dl_raw, "overwrite", false),
            dedupe_by_media: yaml_bool(dl_raw, "dedupe_by_media", true),
            min_bytes: yaml_u64(dl_raw, "min_bytes", 0),
            max_bytes: yaml_u64(dl_raw, "max_bytes", 0),
            layout: yaml_non_empty_str(dl_raw, "layout")
                .unwrap_or_else(|| "{chat_title}/{date:%Y-%m}/{message_id}_{filename}".into()),
            video_extensions,
            speed_limit_mbps,
            min_free_gb,
            include_keywords,
            exclude_keywords,
            generate_nfo,
        },
        state: StateConfig {
            db: resolve_path_str(
                &yaml_non_empty_str(state_raw, "db")
                    .unwrap_or_else(|| yaml_str_or(def_state, "db", "./data/state.sqlite3")),
            ),
        },
        logging: LoggingConfig {
            level: yaml_non_empty_str(log_raw, "level")
                .unwrap_or_else(|| "INFO".into())
                .to_ascii_uppercase(),
        },
        network: NetworkConfig {
            proxy_url,
            proxy_rdns: yaml_bool(net_raw, "proxy_rdns", true),
        },
        web: WebConfig {
            host: web_host,
            port: web_port,
            password: web_password,
            auto_start_listener: yaml_bool(web_raw, "auto_start_listener", true),
            xray_config_path,
        },
        bot: BotConfig {
            enabled: bot_enabled,
            token: bot_token,
            session: resolve_path_str(
                &yaml_non_empty_str(bot_raw, "session")
                    .unwrap_or_else(|| yaml_str_or(def_bot, "session", "./data/bot.session")),
            ),
            allowed_user_ids: bot_allowed,
            miniapp_url: bot_miniapp_url,
            notify_on_complete: yaml_bool(bot_raw, "notify_on_complete", true),
            notify_on_failure: yaml_bool(bot_raw, "notify_on_failure", true),
            notify_on_backfill: yaml_bool(bot_raw, "notify_on_backfill", true),
            allow_direct_downloads: yaml_bool(bot_raw, "allow_direct_downloads", true),
        },
        postprocess,
    })
}

pub fn normalize_chat_targets(raw: &[serde_json::Value]) -> Vec<ChatTarget> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in raw {
        let candidate = if let Some(n) = item.as_i64() {
            Some(ChatTarget::Id(n))
        } else if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if let Ok(n) = trimmed.parse::<i64>() {
                Some(ChatTarget::Id(n))
            } else {
                Some(ChatTarget::Username(trimmed.to_string()))
            }
        } else {
            None
        };
        if let Some(target) = candidate {
            let key = target.dedupe_key();
            if seen.insert(key) {
                out.push(target);
            }
        }
    }
    out
}

pub fn parse_i64_list_str(raw: &str) -> Result<Vec<i64>, ConfigError> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in raw.replace('，', ",").split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = trimmed
            .parse::<i64>()
            .map_err(|_| ConfigError(format!("授权用户 ID 无效：{trimmed}（必须为纯数字）")))?;
        if seen.insert(val) {
            out.push(val);
        }
    }
    Ok(out)
}

pub fn render_layout(
    layout: &str,
    chat_id: i64,
    chat_title: &str,
    message_id: i32,
    date: DateTime<Utc>,
    filename: &str,
    ext: &str,
) -> Result<String, ConfigError> {
    let mut out = String::with_capacity(layout.len() + 64);
    let chars: Vec<char> = layout.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                out.push('{');
                i += 2;
                continue;
            }
            let Some(end) = chars[i + 1..].iter().position(|&c| c == '}') else {
                return Err(ConfigError("Unclosed '{' in layout template.".into()));
            };
            let token: String = chars[i + 1..i + 1 + end].iter().collect();
            if token == "chat_id" {
                out.push_str(&chat_id.to_string());
            } else if token == "chat_title" {
                out.push_str(chat_title);
            } else if token == "message_id" {
                out.push_str(&message_id.to_string());
            } else if token == "filename" {
                out.push_str(filename);
            } else if token == "ext" {
                out.push_str(ext);
            } else if token == "date" {
                out.push_str(&date.format("%Y-%m-%d").to_string());
            } else if let Some(fmt) = token.strip_prefix("date:") {
                out.push_str(&date.format(fmt).to_string());
            } else {
                return Err(ConfigError(format!("Unknown layout placeholder: {{{token}}}")));
            }
            i += end + 2;
        } else if chars[i] == '}' {
            if i + 1 < chars.len() && chars[i + 1] == '}' {
                out.push('}');
                i += 2;
                continue;
            }
            return Err(ConfigError("Unmatched '}' in layout template.".into()));
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    Ok(out)
}

pub fn validate_layout(layout: &str) -> Result<(), ConfigError> {
    let sample_date = DateTime::from_timestamp(1780315200, 0).unwrap_or_else(Utc::now);
    let rendered = render_layout(
        layout,
        -1001234567890,
        "ExampleChannel",
        1001,
        sample_date,
        "video.mp4",
        ".mp4",
    )?;
    let path = Path::new(&rendered);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(ConfigError(
            "目录模板（layout）必须是相对路径，且不能包含 '..'。".into(),
        ));
    }
    Ok(())
}

pub fn resolve_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    resolve_path_str(&raw)
}

pub fn resolve_path_str(raw: &str) -> PathBuf {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        env::var("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|_| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    normalize_path(&joined)
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn section<'a>(root: &'a YamlValue, key: &str) -> Option<&'a serde_yaml_ng::Mapping> {
    root.as_mapping()?.get(key)?.as_mapping()
}

fn yaml_non_empty_str(map: Option<&serde_yaml_ng::Mapping>, key: &str) -> Option<String> {
    let val = map?.get(key)?;
    match val {
        YamlValue::Null => None,
        YamlValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        YamlValue::Number(n) => Some(n.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn yaml_str_or(map: Option<&serde_yaml_ng::Mapping>, key: &str, fallback: &str) -> String {
    yaml_non_empty_str(map, key).unwrap_or_else(|| fallback.to_string())
}

fn yaml_bool(map: Option<&serde_yaml_ng::Mapping>, key: &str, default: bool) -> bool {
    map.and_then(|m| m.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

fn yaml_usize(map: Option<&serde_yaml_ng::Mapping>, key: &str, default: usize) -> usize {
    map.and_then(|m| m.get(key))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn yaml_u64(map: Option<&serde_yaml_ng::Mapping>, key: &str, default: u64) -> u64 {
    map.and_then(|m| m.get(key))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .unwrap_or(default)
}

fn yaml_f64(map: Option<&serde_yaml_ng::Mapping>, key: &str, default: f64) -> f64 {
    map.and_then(|m| m.get(key))
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn clamp_non_neg_f64(v: f64) -> f64 {
    if !v.is_finite() || v <= 0.0 {
        0.0
    } else {
        v
    }
}

pub fn parse_keywords_str(raw: &str) -> Vec<String> {
    raw.replace('，', ",")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn parse_keywords_yaml(value: Option<&YamlValue>) -> Vec<String> {
    let Some(val) = value else {
        return Vec::new();
    };
    if let Some(s) = val.as_str() {
        return parse_keywords_str(s);
    }
    let Some(seq) = val.as_sequence() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in seq {
        match item {
            YamlValue::String(s) => {
                let t = s.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            YamlValue::Number(n) => {
                out.push(n.to_string());
            }
            _ => {}
        }
    }
    out
}

fn parse_chats_yaml(value: Option<&YamlValue>) -> Result<Vec<ChatTarget>, ConfigError> {
    let Some(seq) = value.and_then(|v| v.as_sequence()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in seq {
        if let Some(n) = item.as_i64() {
            out.push(ChatTarget::Id(n));
        } else if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(n) = trimmed.parse::<i64>() {
                out.push(ChatTarget::Id(n));
            } else {
                out.push(ChatTarget::Username(trimmed.to_string()));
            }
        }
    }
    Ok(out)
}

fn parse_i64_list_yaml(value: Option<&YamlValue>) -> Result<Vec<i64>, ConfigError> {
    let Some(val) = value else {
        return Ok(Vec::new());
    };
    if let Some(s) = val.as_str() {
        return parse_i64_list_str(s);
    }
    let Some(seq) = val.as_sequence() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in seq {
        let uid = if let Some(n) = item.as_i64() {
            n
        } else if let Some(s) = item.as_str() {
            let t = s.trim();
            if t.is_empty() {
                continue;
            }
            t.parse::<i64>()
                .map_err(|_| ConfigError(format!("bot.allowed_user_ids invalid value: {t}")))?
        } else {
            continue;
        };
        if seen.insert(uid) {
            out.push(uid);
        }
    }
    Ok(out)
}

fn parse_extensions(value: Option<&YamlValue>) -> Result<BTreeSet<String>, ConfigError> {
    let Some(seq) = value.and_then(|v| v.as_sequence()) else {
        return Ok(DEFAULT_VIDEO_EXTENSIONS
            .iter()
            .map(|s| s.to_string())
            .collect());
    };
    let mut set = BTreeSet::new();
    for item in seq {
        let raw = item
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if raw.is_empty() {
            return Err(ConfigError(
                "download.video_extensions contains an empty value.".into(),
            ));
        }
        let norm = if raw.starts_with('.') {
            raw
        } else {
            format!(".{raw}")
        };
        set.insert(norm);
    }
    Ok(set)
}

fn expand_env_yaml(value: YamlValue, allow_missing: bool) -> Result<YamlValue, ConfigError> {
    match value {
        YamlValue::Mapping(map) => {
            let mut new_map = serde_yaml_ng::Mapping::new();
            for (k, v) in map {
                new_map.insert(k, expand_env_yaml(v, allow_missing)?);
            }
            Ok(YamlValue::Mapping(new_map))
        }
        YamlValue::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for item in seq {
                out.push(expand_env_yaml(item, allow_missing)?);
            }
            Ok(YamlValue::Sequence(out))
        }
        YamlValue::String(s) => {
            let mut missing = BTreeSet::new();
            let replaced = env_pattern().replace_all(&s, |caps: &regex::Captures| {
                let name = &caps[1];
                match env::var(name) {
                    Ok(v) => v,
                    Err(_) => {
                        if !allow_missing {
                            missing.insert(name.to_string());
                        }
                        String::new()
                    }
                }
            });
            if !missing.is_empty() {
                let joined = missing.into_iter().collect::<Vec<_>>().join(", ");
                return Err(ConfigError(format!(
                    "Missing environment variable(s): {joined}"
                )));
            }
            Ok(YamlValue::String(replaced.into_owned()))
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_new_download_and_postprocess_defaults_and_parsing() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.yaml");
        fs::write(
            &cfg_path,
            r#"
download:
  speed_limit_mbps: -3.5
  min_free_gb: -10
  include_keywords: " 4K, HDR , , 中文测试，"
  exclude_keywords:
    - "  sample "
    - ""
    - "preview"
  generate_nfo: true
postprocess:
  emby_url: " http://127.0.0.1:8096 "
  emby_api_key: "secret-key-123"
  webhook_url: "http://127.0.0.1:9000/hook"
"#,
        )
        .unwrap();

        let cfg = load_config(&cfg_path, true).unwrap();
        assert_eq!(cfg.download.speed_limit_mbps, 0.0);
        assert_eq!(cfg.download.min_free_gb, 0.0);
        assert_eq!(cfg.download.include_keywords, vec!["4K", "HDR", "中文测试"]);
        assert_eq!(cfg.download.exclude_keywords, vec!["sample", "preview"]);
        assert!(cfg.download.generate_nfo);
        assert_eq!(
            cfg.postprocess.emby_url.as_deref(),
            Some("http://127.0.0.1:8096")
        );
        if !is_emby_api_key_from_env() {
            assert_eq!(
                cfg.postprocess.emby_api_key.as_deref(),
                Some("secret-key-123")
            );
        }
        assert_eq!(
            cfg.postprocess.webhook_url.as_deref(),
            Some("http://127.0.0.1:9000/hook")
        );
    }

    #[test]
    fn test_positive_limits_and_env_expansion() {
        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("config.yaml");
        unsafe {
            env::set_var("TEST_CORE_ENGINE_EMBY_KEY", "from-placeholder-key");
        }
        fs::write(
            &cfg_path,
            r#"
download:
  speed_limit_mbps: 12.5
  min_free_gb: 25
postprocess:
  emby_api_key: "${TEST_CORE_ENGINE_EMBY_KEY}"
"#,
        )
        .unwrap();

        let cfg = load_config(&cfg_path, true).unwrap();
        assert_eq!(cfg.download.speed_limit_mbps, 12.5);
        assert_eq!(cfg.download.min_free_gb, 25.0);
        assert!(cfg.download.include_keywords.is_empty());
        assert!(cfg.download.exclude_keywords.is_empty());
        assert!(!cfg.download.generate_nfo);
        if !is_emby_api_key_from_env() {
            assert_eq!(
                cfg.postprocess.emby_api_key.as_deref(),
                Some("from-placeholder-key")
            );
        }
        unsafe {
            env::remove_var("TEST_CORE_ENGINE_EMBY_KEY");
        }
    }
}
