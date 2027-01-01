from __future__ import annotations

import hashlib
import hmac
import json
import secrets
import time
from collections import defaultdict, deque
from typing import Any
from urllib.parse import parse_qsl


SESSION_COOKIE_NAME = "tgnas_session"
SESSION_HEADER_NAME = "x-auth-token"
SESSION_TTL_SECONDS = 7 * 24 * 3600
MAX_LOGIN_ATTEMPTS = 10
ATTEMPT_WINDOW_SECONDS = 300
MINIAPP_MAX_AGE_SECONDS = 24 * 3600


class MiniAppAuthError(ValueError):
    pass


def verify_telegram_init_data(
    init_data: str,
    bot_token: str,
    *,
    max_age_seconds: int = MINIAPP_MAX_AGE_SECONDS,
    now: float | None = None,
) -> dict[str, Any]:
    """Verify Telegram Mini App initData signature per official Telegram WebApp spec."""
    raw = (init_data or "").strip()
    token = (bot_token or "").strip()
    if not raw:
        raise MiniAppAuthError("缺少 Telegram initData 参数。")
    if not token:
        raise MiniAppAuthError("服务端尚未配置 Bot Token，无法校验 Mini App 身份。")

    pairs = parse_qsl(raw, keep_blank_values=True)
    if not pairs:
        raise MiniAppAuthError("initData 格式无效。")

    data_map: dict[str, str] = {}
    received_hash = ""
    for key, value in pairs:
        if key == "hash":
            received_hash = value
        else:
            data_map[key] = value

    if not received_hash:
        raise MiniAppAuthError("initData 缺少签名 hash。")

    data_check_string = "\n".join(f"{k}={data_map[k]}" for k in sorted(data_map.keys()))
    secret_key = hmac.new(b"WebAppData", token.encode("utf-8"), hashlib.sha256).digest()
    expected_hash = hmac.new(
        secret_key,
        data_check_string.encode("utf-8"),
        hashlib.sha256,
    ).hexdigest()

    if not secrets.compare_digest(received_hash.lower(), expected_hash.lower()):
        raise MiniAppAuthError("Mini App 签名校验失败，请从官方 Telegram 客户端重新打开。")

    auth_date_raw = data_map.get("auth_date", "")
    if not auth_date_raw.isdigit():
        raise MiniAppAuthError("initData 缺少有效的 auth_date。")
    auth_date = int(auth_date_raw)
    current_ts = int(now if now is not None else time.time())
    if max_age_seconds > 0 and abs(current_ts - auth_date) > max_age_seconds:
        raise MiniAppAuthError("Mini App 登录凭证已过期，请关闭并重新打开。")

    user_raw = data_map.get("user")
    if not user_raw:
        raise MiniAppAuthError("initData 缺少用户信息。")
    try:
        user = json.loads(user_raw)
    except json.JSONDecodeError as exc:
        raise MiniAppAuthError("initData 用户字段 JSON 无效。") from exc

    if not isinstance(user, dict) or not user.get("id"):
        raise MiniAppAuthError("initData 中缺少有效的 Telegram 用户 ID。")

    return {
        "user": user,
        "user_id": int(user["id"]),
        "auth_date": auth_date,
        "query_id": data_map.get("query_id"),
        "start_param": data_map.get("start_param"),
    }


class WebAuthManager:
    """Optional password protection + Telegram Mini App signed session tokens."""

    def __init__(self, password: str | None = None) -> None:
        self._password: str | None = (password or "").strip() or None
        self._signing_secret = secrets.token_bytes(32)
        self._failed_attempts: dict[str, deque[float]] = defaultdict(deque)

    @property
    def enabled(self) -> bool:
        return bool(self._password)

    def set_password(self, password: str | None) -> None:
        new_password = (password or "").strip() or None
        if new_password != self._password:
            self._password = new_password
            # Rotate signing key when password changes to invalidate previous sessions.
            self._signing_secret = secrets.token_bytes(32)

    def is_rate_limited(self, client_ip: str) -> bool:
        now = time.monotonic()
        attempts = self._failed_attempts[client_ip]
        while attempts and now - attempts[0] > ATTEMPT_WINDOW_SECONDS:
            attempts.popleft()
        return len(attempts) >= MAX_LOGIN_ATTEMPTS

    def verify_password(self, candidate: str, *, client_ip: str = "unknown") -> bool:
        if not self._password:
            return True
        if self.is_rate_limited(client_ip):
            return False
        matched = secrets.compare_digest(candidate, self._password)
        if matched:
            self._failed_attempts.pop(client_ip, None)
            return True
        self._failed_attempts[client_ip].append(time.monotonic())
        return False

    def issue_token(self, *, subject: str = "web") -> str:
        expires_at = int(time.time()) + SESSION_TTL_SECONDS
        nonce = secrets.token_hex(12)
        clean_subject = "".join(ch for ch in subject if ch.isalnum() or ch in {"_", "-"}) or "web"
        payload = f"{expires_at}.{clean_subject}.{nonce}"
        signature = self._sign(payload)
        return f"{payload}.{signature}"

    def validate_token(self, token: str | None) -> bool:
        if not self.enabled:
            return True
        return self.verify_signed_token(token)

    def verify_signed_token(self, token: str | None) -> bool:
        if not token:
            return False
        parts = token.split(".")
        if len(parts) != 4:
            return False
        expires_raw, subject, nonce, signature = parts
        if not expires_raw.isdigit() or not subject or not nonce or not signature:
            return False
        if int(expires_raw) < int(time.time()):
            return False
        expected = self._sign(f"{expires_raw}.{subject}.{nonce}")
        return secrets.compare_digest(signature, expected)

    def _sign(self, payload: str) -> str:
        key = hashlib.sha256(self._signing_secret + (self._password or "").encode("utf-8")).digest()
        return hmac.new(key, payload.encode("utf-8"), hashlib.sha256).hexdigest()
