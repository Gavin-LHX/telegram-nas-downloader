use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const SESSION_COOKIE_NAME: &str = "tgnas_session";
pub const SESSION_HEADER_NAME: &str = "x-auth-token";
pub const SESSION_TTL_SECS: u64 = 7 * 24 * 3600;
const MAX_LOGIN_ATTEMPTS: usize = 10;
const MAX_TRACKED_IPS: usize = 1024;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(300);
const MINIAPP_MAX_AGE_SECS: i64 = 24 * 3600;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct MiniAppVerified {
    pub user: Value,
    pub user_id: i64,
    pub auth_date: i64,
}

pub fn verify_telegram_init_data(
    init_data: &str,
    bot_token: &str,
    max_age_secs: i64,
    now_override: Option<i64>,
) -> Result<MiniAppVerified, String> {
    let raw = init_data.trim();
    let token = bot_token.trim();
    if raw.is_empty() {
        return Err("缺少 Telegram initData 参数。".into());
    }
    if token.is_empty() {
        return Err("服务端尚未配置 Bot Token，无法校验 Mini App 身份。".into());
    }

    let mut data_map: BTreeMap<String, String> = BTreeMap::new();
    let mut received_hash = String::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        if k == "hash" {
            received_hash = v.into_owned();
        } else {
            data_map.insert(k.into_owned(), v.into_owned());
        }
    }
    if received_hash.is_empty() {
        return Err("initData 缺少签名 hash。".into());
    }

    let data_check_string = data_map
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut secret_mac =
        HmacSha256::new_from_slice(b"WebAppData").map_err(|_| "HMAC key error".to_string())?;
    secret_mac.update(token.as_bytes());
    let secret_key = secret_mac.finalize().into_bytes();

    let mut check_mac =
        HmacSha256::new_from_slice(&secret_key).map_err(|_| "HMAC key error".to_string())?;
    check_mac.update(data_check_string.as_bytes());
    let expected_hex = hex::encode(check_mac.finalize().into_bytes());

    let recv_lower = received_hash.to_ascii_lowercase();
    if recv_lower.len() != expected_hex.len()
        || !bool::from(recv_lower.as_bytes().ct_eq(expected_hex.as_bytes()))
    {
        return Err("Mini App 签名校验失败，请从官方 Telegram 客户端重新打开。".into());
    }

    let auth_date: i64 = data_map
        .get("auth_date")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "initData 缺少有效的 auth_date。".to_string())?;
    let now = now_override.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    });
    if max_age_secs > 0 && (now - auth_date).abs() > max_age_secs {
        return Err("Mini App 登录凭证已过期，请关闭并重新打开。".into());
    }

    let user_raw = data_map
        .get("user")
        .ok_or_else(|| "initData 缺少用户信息。".to_string())?;
    let user: Value =
        serde_json::from_str(user_raw).map_err(|_| "initData 用户字段 JSON 无效。".to_string())?;
    let user_id = user
        .get("id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "initData 中缺少有效的 Telegram 用户 ID。".to_string())?;

    Ok(MiniAppVerified {
        user,
        user_id,
        auth_date,
    })
}

pub fn verify_telegram_init_data_default(
    init_data: &str,
    bot_token: &str,
) -> Result<MiniAppVerified, String> {
    verify_telegram_init_data(init_data, bot_token, MINIAPP_MAX_AGE_SECS, None)
}

struct AuthInner {
    password: Option<String>,
    signing_secret: [u8; 32],
    failed_attempts: HashMap<String, VecDeque<Instant>>,
}

pub struct WebAuthManager {
    inner: Mutex<AuthInner>,
}

impl WebAuthManager {
    pub fn new(password: Option<String>) -> Self {
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let cleaned = password
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        Self {
            inner: Mutex::new(AuthInner {
                password: cleaned,
                signing_secret: secret,
                failed_attempts: HashMap::new(),
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.password.is_some())
            .unwrap_or(false)
    }

    pub fn set_password(&self, password: Option<String>) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let cleaned = password
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        if cleaned != g.password {
            g.password = cleaned;
            rand::thread_rng().fill_bytes(&mut g.signing_secret);
        }
    }

    pub fn is_rate_limited(&self, client_ip: &str) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let now = Instant::now();
        let limited = if let Some(entry) = g.failed_attempts.get_mut(client_ip) {
            while let Some(&front) = entry.front() {
                if now.duration_since(front) > ATTEMPT_WINDOW {
                    entry.pop_front();
                } else {
                    break;
                }
            }
            let is_lim = entry.len() >= MAX_LOGIN_ATTEMPTS;
            if entry.is_empty() {
                g.failed_attempts.remove(client_ip);
            }
            is_lim
        } else {
            false
        };
        limited
    }

    pub fn verify_password(&self, candidate: &str, client_ip: &str) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let Some(expected) = g.password.clone() else {
            return true;
        };
        let now = Instant::now();
        if g.failed_attempts.len() > MAX_TRACKED_IPS {
            g.failed_attempts.retain(|_, q| {
                while let Some(&front) = q.front() {
                    if now.duration_since(front) > ATTEMPT_WINDOW {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                !q.is_empty()
            });
            if g.failed_attempts.len() > MAX_TRACKED_IPS {
                g.failed_attempts.clear();
            }
        }
        if let Some(entry) = g.failed_attempts.get_mut(client_ip) {
            while let Some(&front) = entry.front() {
                if now.duration_since(front) > ATTEMPT_WINDOW {
                    entry.pop_front();
                } else {
                    break;
                }
            }
            if entry.len() >= MAX_LOGIN_ATTEMPTS {
                return false;
            }
        }
        let matched = candidate.len() == expected.len()
            && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes()));
        if matched {
            g.failed_attempts.remove(client_ip);
            true
        } else {
            g.failed_attempts
                .entry(client_ip.to_string())
                .or_default()
                .push_back(now);
            false
        }
    }

    pub fn issue_token(&self, subject: &str) -> String {
        let g = self.inner.lock().unwrap();
        let expires = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            + SESSION_TTL_SECS;
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = hex::encode(nonce_bytes);
        let clean_subj: String = subject
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let subj = if clean_subj.is_empty() {
            "web"
        } else {
            &clean_subj
        };
        let payload = format!("{expires}.{subj}.{nonce}");
        let sig = sign_payload(&g.signing_secret, g.password.as_deref().unwrap_or(""), &payload);
        format!("{payload}.{sig}")
    }

    pub fn validate_token(&self, token: Option<&str>) -> bool {
        let Ok(g) = self.inner.lock() else {
            return false;
        };
        if g.password.is_none() {
            return true;
        }
        let Some(tok) = token else {
            return false;
        };
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() != 4 {
            return false;
        }
        let Ok(expires) = parts[0].parse::<u64>() else {
            return false;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if expires < now || parts[1].is_empty() || parts[2].is_empty() || parts[3].is_empty() {
            return false;
        }
        let payload = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
        let expected = sign_payload(&g.signing_secret, g.password.as_deref().unwrap_or(""), &payload);
        parts[3].len() == expected.len() && bool::from(parts[3].as_bytes().ct_eq(expected.as_bytes()))
    }
}

fn sign_payload(secret: &[u8; 32], password: &str, payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret);
    hasher.update(password.as_bytes());
    let key = hasher.finalize();

    let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
