from __future__ import annotations

import copy
import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import yaml


DEFAULT_VIDEO_EXTENSIONS = {
    ".3g2",
    ".3gp",
    ".avi",
    ".flv",
    ".m4v",
    ".mkv",
    ".mov",
    ".mp4",
    ".mpeg",
    ".mpg",
    ".ts",
    ".webm",
    ".wmv",
}

PLACEHOLDER_API_HASHES = {"replace_with_your_api_hash", "your_api_hash", ""}
PLACEHOLDER_BOT_TOKENS = {"replace_with_your_bot_token", "your_bot_token", ""}
_ENV_PATTERN = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")


@dataclass(frozen=True)
class TelegramConfig:
    api_id: int
    api_hash: str
    session: Path


@dataclass(frozen=True)
class DownloadConfig:
    destination: Path
    chats: list[str | int]
    tmp_dir: Path = Path("./data/tmp")
    history_limit: int = 200
    scan_on_start: bool = True
    workers: int = 2
    overwrite: bool = False
    dedupe_by_media: bool = True
    min_bytes: int = 0
    max_bytes: int = 0
    layout: str = "{chat_title}/{date:%Y-%m}/{message_id}_{filename}"
    video_extensions: set[str] = field(default_factory=lambda: set(DEFAULT_VIDEO_EXTENSIONS))


@dataclass(frozen=True)
class StateConfig:
    db: Path = Path("./data/state.sqlite3")


@dataclass(frozen=True)
class LoggingConfig:
    level: str = "INFO"


@dataclass(frozen=True)
class NetworkConfig:
    proxy_url: str | None = None
    proxy_rdns: bool = True


@dataclass(frozen=True)
class WebConfig:
    host: str = "0.0.0.0"
    port: int = 8080
    password: str | None = None
    auto_start_listener: bool = True
    xray_config_path: Path = Path("./data/xray-config.json")


@dataclass(frozen=True)
class BotConfig:
    enabled: bool = False
    token: str | None = None
    session: Path = Path("./data/bot.session")
    allowed_user_ids: list[int] = field(default_factory=list)
    miniapp_url: str | None = None
    notify_on_complete: bool = True
    notify_on_failure: bool = True
    notify_on_backfill: bool = True
    allow_direct_downloads: bool = True

    @property
    def has_token(self) -> bool:
        return bool(self.token and self.token.strip() not in PLACEHOLDER_BOT_TOKENS)

    @property
    def resolved_miniapp_url(self) -> str | None:
        raw = (self.miniapp_url or "").strip()
        if not raw:
            return None
        if raw.endswith("/miniapp") or "/miniapp?" in raw or "/miniapp#" in raw:
            return raw
        trimmed = raw.rstrip("/")
        # If the user supplied only the base domain (e.g. https://nas.example.com), append /miniapp.
        parts = trimmed.split("://", 1)
        if len(parts) == 2 and "/" not in parts[1]:
            return f"{trimmed}/miniapp"
        return raw


@dataclass(frozen=True)
class AppConfig:
    telegram: TelegramConfig
    download: DownloadConfig
    state: StateConfig = field(default_factory=StateConfig)
    logging: LoggingConfig = field(default_factory=LoggingConfig)
    network: NetworkConfig = field(default_factory=NetworkConfig)
    web: WebConfig = field(default_factory=WebConfig)
    bot: BotConfig = field(default_factory=BotConfig)

    @property
    def has_telegram_credentials(self) -> bool:
        return (
            self.telegram.api_id > 0
            and self.telegram.api_hash.strip() not in PLACEHOLDER_API_HASHES
        )

    @property
    def is_ready_to_watch(self) -> bool:
        return self.has_telegram_credentials and bool(self.download.chats)


class ConfigError(ValueError):
    pass


def default_raw_config(config_path: Path) -> dict[str, Any]:
    resolved_parent = config_path.expanduser().resolve().parent
    is_docker_layout = str(resolved_parent) == "/data"
    if is_docker_layout:
        session = "/data/telegram.session"
        bot_session = "/data/bot.session"
        destination = "/downloads"
        tmp_dir = "/downloads/.tmp"
        db_path = "/data/state.sqlite3"
        xray_path = "/data/xray-config.json"
    else:
        session = "./data/telegram.session"
        bot_session = "./data/bot.session"
        destination = "./downloads"
        tmp_dir = "./data/tmp"
        db_path = "./data/state.sqlite3"
        xray_path = "./data/xray-config.json"

    return {
        "telegram": {
            "api_id": "${TELEGRAM_API_ID}",
            "api_hash": "${TELEGRAM_API_HASH}",
            "session": session,
        },
        "network": {
            "proxy_url": "",
            "proxy_rdns": True,
        },
        "download": {
            "destination": destination,
            "chats": [],
            "history_limit": 200,
            "scan_on_start": True,
            "workers": 2,
            "tmp_dir": tmp_dir,
            "overwrite": False,
            "dedupe_by_media": True,
            "min_bytes": 0,
            "max_bytes": 0,
            "layout": "{chat_title}/{date:%Y-%m}/{message_id}_{filename}",
            "video_extensions": sorted(DEFAULT_VIDEO_EXTENSIONS),
        },
        "state": {
            "db": db_path,
        },
        "logging": {
            "level": "INFO",
        },
        "web": {
            "host": "0.0.0.0",
            "port": 8080,
            "password": "",
            "auto_start_listener": True,
            "xray_config_path": xray_path,
        },
        "bot": {
            "enabled": False,
            "token": "",
            "session": bot_session,
            "allowed_user_ids": [],
            "miniapp_url": "",
            "notify_on_complete": True,
            "notify_on_failure": True,
            "notify_on_backfill": True,
            "allow_direct_downloads": True,
        },
    }


def load_raw_config_dict(config_path: Path) -> dict[str, Any]:
    if not config_path.exists():
        return default_raw_config(config_path)
    loaded = yaml.safe_load(config_path.read_text(encoding="utf-8"))
    if not isinstance(loaded, dict):
        return default_raw_config(config_path)
    return copy.deepcopy(loaded)


def save_raw_config_dict(config_path: Path, data: dict[str, Any]) -> None:
    config_path.parent.mkdir(parents=True, exist_ok=True)
    rendered = yaml.safe_dump(
        data,
        sort_keys=False,
        allow_unicode=True,
        default_flow_style=False,
    )
    temp_path = config_path.with_name(f".{config_path.name}.tmp.{os.getpid()}")
    temp_path.write_text(rendered, encoding="utf-8")
    os.replace(temp_path, config_path)


def is_env_placeholder(value: Any) -> bool:
    return isinstance(value, str) and bool(_ENV_PATTERN.search(value))


def is_web_password_from_env() -> bool:
    return bool(_optional_str(os.environ.get("WEBUI_PASSWORD")))


def is_bot_token_from_env() -> bool:
    return bool(_optional_str(os.environ.get("TELEGRAM_BOT_TOKEN")))


def load_config(path: str | Path, *, allow_incomplete: bool = False) -> AppConfig:
    config_path = Path(path)
    load_env_file(config_path.with_name(".env"))
    load_env_file(Path(".env"))

    defaults = default_raw_config(config_path)
    if config_path.exists():
        raw = yaml.safe_load(config_path.read_text(encoding="utf-8")) or {}
        if not isinstance(raw, dict):
            raise ConfigError(f"Config file must contain a YAML mapping: {config_path}")
    elif allow_incomplete:
        raw = copy.deepcopy(defaults)
    else:
        raise ConfigError(f"Config file not found: {config_path}")

    raw = _expand_env(raw, allow_missing=allow_incomplete)

    telegram_raw = raw.get("telegram") or {}
    download_raw = raw.get("download") or {}
    state_raw = raw.get("state") or {}
    logging_raw = raw.get("logging") or {}
    network_raw = raw.get("network") or {}
    web_raw = raw.get("web") or {}
    bot_raw = raw.get("bot") or {}

    if allow_incomplete:
        api_id = _optional_int(
            telegram_raw.get("api_id") or os.environ.get("TELEGRAM_API_ID"),
            "telegram.api_id",
        )
        api_hash = str(
            telegram_raw.get("api_hash") or os.environ.get("TELEGRAM_API_HASH") or ""
        ).strip()
    else:
        api_id = _required_int(telegram_raw, "api_id", "telegram.api_id")
        api_hash = _required_str(telegram_raw, "api_hash", "telegram.api_hash")

    session = _path(telegram_raw.get("session", defaults["telegram"]["session"]))

    if allow_incomplete:
        destination = _path(download_raw.get("destination") or defaults["download"]["destination"])
        chats_value = download_raw.get("chats")
        chats = list(chats_value) if isinstance(chats_value, list) else []
    else:
        destination = _path(_required_str(download_raw, "destination", "download.destination"))
        chats = download_raw.get("chats")
        if not isinstance(chats, list) or not chats:
            raise ConfigError(
                "download.chats must be a non-empty list of @usernames, invite IDs, or numeric chat IDs."
            )

    extensions = {
        _normalize_extension(value)
        for value in download_raw.get("video_extensions", sorted(DEFAULT_VIDEO_EXTENSIONS))
    }

    web_host = (
        _optional_str(os.environ.get("WEBUI_HOST"))
        or _optional_str(web_raw.get("host"))
        or "0.0.0.0"
    )
    web_port_raw = _optional_str(os.environ.get("WEBUI_PORT")) or web_raw.get("port", 8080)
    web_port = _valid_port(web_port_raw, "web.port")
    web_password = _optional_str(os.environ.get("WEBUI_PASSWORD")) or _optional_str(
        web_raw.get("password")
    )
    xray_config_path = _path(
        web_raw.get("xray_config_path", defaults["web"]["xray_config_path"])
    )

    bot_token = _optional_str(os.environ.get("TELEGRAM_BOT_TOKEN")) or _optional_str(
        bot_raw.get("token")
    )
    if "enabled" in bot_raw:
        bot_enabled = bool(bot_raw.get("enabled"))
    else:
        bot_enabled = bool(bot_token and bot_token not in PLACEHOLDER_BOT_TOKENS)

    bot_allowed_raw = bot_raw.get("allowed_user_ids")
    if bot_allowed_raw is None or (isinstance(bot_allowed_raw, list) and not bot_allowed_raw):
        env_users = _optional_str(os.environ.get("TELEGRAM_BOT_ALLOWED_USERS"))
        bot_allowed_ids = _parse_int_list(env_users) if env_users else []
    else:
        bot_allowed_ids = _parse_int_list(bot_allowed_raw)

    bot_miniapp_url = _optional_str(os.environ.get("TELEGRAM_MINIAPP_URL")) or _optional_str(
        bot_raw.get("miniapp_url")
    )

    return AppConfig(
        telegram=TelegramConfig(api_id=api_id, api_hash=api_hash, session=session),
        download=DownloadConfig(
            destination=destination,
            chats=chats,
            tmp_dir=_path(download_raw.get("tmp_dir", defaults["download"]["tmp_dir"])),
            history_limit=max(0, int(download_raw.get("history_limit", 200))),
            scan_on_start=bool(download_raw.get("scan_on_start", True)),
            workers=max(1, int(download_raw.get("workers", 2))),
            overwrite=bool(download_raw.get("overwrite", False)),
            dedupe_by_media=bool(download_raw.get("dedupe_by_media", True)),
            min_bytes=max(0, int(download_raw.get("min_bytes", 0))),
            max_bytes=max(0, int(download_raw.get("max_bytes", 0))),
            layout=str(
                download_raw.get("layout", "{chat_title}/{date:%Y-%m}/{message_id}_{filename}")
            ),
            video_extensions=extensions,
        ),
        state=StateConfig(db=_path(state_raw.get("db", defaults["state"]["db"]))),
        logging=LoggingConfig(level=str(logging_raw.get("level", "INFO")).upper()),
        network=NetworkConfig(
            proxy_url=_optional_str(
                network_raw.get("proxy_url")
                or network_raw.get("proxy")
                or os.environ.get("TELEGRAM_PROXY_URL")
            ),
            proxy_rdns=bool(network_raw.get("proxy_rdns", True)),
        ),
        web=WebConfig(
            host=web_host,
            port=web_port,
            password=web_password,
            auto_start_listener=bool(web_raw.get("auto_start_listener", True)),
            xray_config_path=xray_config_path,
        ),
        bot=BotConfig(
            enabled=bot_enabled,
            token=bot_token,
            session=_path(bot_raw.get("session", defaults["bot"]["session"])),
            allowed_user_ids=bot_allowed_ids,
            miniapp_url=bot_miniapp_url,
            notify_on_complete=bool(bot_raw.get("notify_on_complete", True)),
            notify_on_failure=bool(bot_raw.get("notify_on_failure", True)),
            notify_on_backfill=bool(bot_raw.get("notify_on_backfill", True)),
            allow_direct_downloads=bool(bot_raw.get("allow_direct_downloads", True)),
        ),
    )


def _required_str(raw: dict[str, Any], key: str, label: str) -> str:
    value = raw.get(key)
    if value is None or str(value).strip() == "":
        raise ConfigError(f"{label} is required.")
    return str(value)


def _required_int(raw: dict[str, Any], key: str, label: str) -> int:
    value = raw.get(key)
    if value is None:
        raise ConfigError(f"{label} is required.")
    try:
        return int(value)
    except (TypeError, ValueError) as exc:
        raise ConfigError(f"{label} must be an integer.") from exc


def _optional_int(value: Any, label: str) -> int:
    if value is None or str(value).strip() == "":
        return 0
    try:
        return int(value)
    except (TypeError, ValueError) as exc:
        raise ConfigError(f"{label} must be an integer.") from exc


def _parse_int_list(value: Any) -> list[int]:
    if value is None:
        return []
    raw_items: list[Any]
    if isinstance(value, str):
        raw_items = [part.strip() for part in re.split(r"[,;\s]+", value) if part.strip()]
    elif isinstance(value, (list, tuple, set)):
        raw_items = list(value)
    else:
        raw_items = [value]

    result: list[int] = []
    seen: set[int] = set()
    for item in raw_items:
        text = str(item).strip()
        if not text:
            continue
        try:
            uid = int(text)
        except ValueError as exc:
            raise ConfigError(f"bot.allowed_user_ids contains invalid user ID: {item}") from exc
        if uid not in seen:
            seen.add(uid)
            result.append(uid)
    return result


def _valid_port(value: Any, label: str) -> int:
    try:
        port = int(value)
    except (TypeError, ValueError) as exc:
        raise ConfigError(f"{label} must be an integer.") from exc
    if not (1 <= port <= 65535):
        raise ConfigError(f"{label} must be between 1 and 65535.")
    return port


def _optional_str(value: Any) -> str | None:
    if value is None:
        return None
    text = str(value).strip()
    return text or None


def _path(value: Any) -> Path:
    return Path(os.path.expanduser(str(value))).resolve()


def _normalize_extension(value: Any) -> str:
    extension = str(value).strip().lower()
    if not extension:
        raise ConfigError("download.video_extensions contains an empty value.")
    return extension if extension.startswith(".") else f".{extension}"


def _expand_env(value: Any, *, allow_missing: bool = False) -> Any:
    if isinstance(value, dict):
        return {key: _expand_env(item, allow_missing=allow_missing) for key, item in value.items()}
    if isinstance(value, list):
        return [_expand_env(item, allow_missing=allow_missing) for item in value]
    if isinstance(value, str):
        if allow_missing:
            return _ENV_PATTERN.sub(lambda match: os.environ.get(match.group(1), ""), value)
        return _expand_required_env(os.path.expandvars(value))
    return value


def _expand_required_env(value: str) -> str:
    missing = [name for name in _ENV_PATTERN.findall(value) if name not in os.environ]
    if missing:
        names = ", ".join(sorted(set(missing)))
        raise ConfigError(f"Missing environment variable(s): {names}")
    return value


def load_env_file(path: Path) -> None:
    if not path.exists():
        return
    for line in path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or "=" not in stripped:
            continue
        key, value = stripped.split("=", 1)
        key = key.strip()
        value = value.strip().strip('"').strip("'")
        if key and key not in os.environ:
            os.environ[key] = value
