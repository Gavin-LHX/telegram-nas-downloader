from __future__ import annotations

import asyncio
import datetime as dt
import gc
import io
import json
import logging
import shutil
import time
from pathlib import Path
from typing import Any

from telethon import TelegramClient
from telethon.errors import (
    FloodWaitError,
    PasswordHashInvalidError,
    PhoneCodeExpiredError,
    PhoneCodeInvalidError,
    PhoneNumberInvalidError,
    SessionPasswordNeededError,
)
from telethon.tl.types import Channel, Chat, User

from .. import __version__
from ..bot import TelegramBotController, TelegramMessageRef, parse_telegram_message_links
from ..config import (
    AppConfig,
    ConfigError,
    DEFAULT_VIDEO_EXTENSIONS,
    is_bot_token_from_env,
    is_env_placeholder,
    is_web_password_from_env,
    load_config,
    load_raw_config_dict,
    save_raw_config_dict,
)
from ..db import StateStore
from ..downloader import TelegramNasDownloader
from ..network import parse_proxy_url, redact_proxy_url
from ..xray import build_vless_outbound, write_xray_config
from .auth import MiniAppAuthError, WebAuthManager, verify_telegram_init_data
from .events import EventHub, RingBufferLogHandler


LOG = logging.getLogger(__name__)


class ServiceError(RuntimeError):
    def __init__(self, message: str, *, status_code: int = 400) -> None:
        super().__init__(message)
        self.status_code = status_code


class DownloaderService:
    """Orchestrates Telethon client, downloader listener, backfill jobs, and WebUI state."""

    def __init__(
        self,
        config_path: Path,
        *,
        auto_start_listener: bool | None = None,
    ) -> None:
        self.config_path = Path(config_path)
        self.config: AppConfig = load_config(self.config_path, allow_incomplete=True)
        self.auto_start_override = auto_start_listener
        self.started_at = time.time()

        self.hub = EventHub(max_queue_size=64)
        self.log_handler = RingBufferLogHandler(self.hub, capacity=200)
        self.auth = WebAuthManager(self.config.web.password)

        self.store = StateStore(self.config.state.db)
        stale = self.store.mark_stale_downloading_failed()
        if stale:
            LOG.info("Marked %s interrupted download(s) as failed on startup.", stale)

        self.client: TelegramClient | None = None
        self.downloader: TelegramNasDownloader | None = None
        self._bot_downloader: TelegramNasDownloader | None = None
        self.bot = TelegramBotController(self)

        self._lifecycle_lock = asyncio.Lock()
        self._connect_task: asyncio.Task[None] | None = None
        self._bot_task: asyncio.Task[None] | None = None
        self._backfill_task: asyncio.Task[None] | None = None
        self._backfill_cancel: asyncio.Event | None = None
        self._retry_failed_task: asyncio.Task[None] | None = None
        self._qr_task: asyncio.Task[None] | None = None

        # Connection & auth state
        self.connection_state: str = "unconfigured"
        self.connection_error: str | None = None
        self.me: dict[str, Any] | None = None

        # Interactive login state
        self._pending_phone: str | None = None
        self._pending_phone_code_hash: str | None = None
        self._awaiting_2fa: bool = False
        self._qr_state: dict[str, Any] = {
            "status": "idle",
            "svg": None,
            "expires_at": None,
            "error": None,
        }

        # Listener state
        self.listener_state: str = "stopped"
        self.listener_error: str | None = None
        self.resolved_chats: list[dict[str, Any]] = []

        # Dialogs cache
        self._dialogs_cache: list[dict[str, Any]] = []
        self._dialogs_fetched_at: float | None = None

        # Backfill state
        self.backfill_state: dict[str, Any] = {
            "running": False,
            "started_at": None,
            "finished_at": None,
            "limit": 0,
            "chats": [],
            "progress": {},
            "error": None,
        }

        # Batch retry state
        self.retry_failed_state: dict[str, Any] = {
            "running": False,
            "total": 0,
            "processed": 0,
            "succeeded": 0,
            "failed": 0,
            "error": None,
        }

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    async def startup(self) -> None:
        self.hub.attach_loop(asyncio.get_running_loop())
        self._install_log_handler()
        LOG.info("Starting Telegram NAS Downloader WebUI v%s", __version__)
        # Connect in background so the HTTP server responds immediately even if proxy/Telegram is unreachable.
        self._connect_task = asyncio.create_task(self._initial_connect())
        self._bot_task = asyncio.create_task(self._initial_start_bot())

    async def shutdown(self) -> None:
        LOG.info("Shutting down Telegram NAS Downloader WebUI.")
        await self._cancel_qr_task()
        if self._backfill_cancel:
            self._backfill_cancel.set()
        for task in (self._connect_task, self._bot_task, self._backfill_task, self._retry_failed_task):
            if task and not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
                except Exception:
                    pass

        await self.bot.stop()
        if self._bot_downloader is not None:
            try:
                await self._bot_downloader.wait_for_background_tasks()
            except Exception:
                pass
            self._bot_downloader = None

        async with self._lifecycle_lock:
            await self._teardown_client()

        self._remove_log_handler()
        self.store.close()

    def _install_log_handler(self) -> None:
        root_logger = logging.getLogger()
        if self.log_handler not in root_logger.handlers:
            root_logger.addHandler(self.log_handler)
        root_logger.setLevel(getattr(logging, self.config.logging.level.upper(), logging.INFO))

    def _remove_log_handler(self) -> None:
        root_logger = logging.getLogger()
        if self.log_handler in root_logger.handlers:
            root_logger.removeHandler(self.log_handler)

    async def _initial_connect(self) -> None:
        try:
            await self.connect_telegram(auto_start=self._should_auto_start())
        except asyncio.CancelledError:
            raise
        except Exception:
            LOG.exception("Initial Telegram connection failed.")

    async def _initial_start_bot(self) -> None:
        try:
            await self.bot.start()
            self._publish_status()
        except asyncio.CancelledError:
            raise
        except Exception:
            LOG.exception("Initial Telegram Bot startup failed.")

    def _should_auto_start(self) -> bool:
        if self.auto_start_override is not None:
            return self.auto_start_override
        return self.config.web.auto_start_listener

    async def connect_telegram(self, *, auto_start: bool = False) -> dict[str, Any]:
        async with self._lifecycle_lock:
            await self._teardown_client()

            if not self.config.has_telegram_credentials:
                self.connection_state = "unconfigured"
                self.connection_error = None
                self.me = None
                self._publish_status()
                return self.get_status_summary()

            self.connection_state = "connecting"
            self.connection_error = None
            self._publish_status()

            try:
                self.config.telegram.session.parent.mkdir(parents=True, exist_ok=True)
                proxy = parse_proxy_url(
                    self.config.network.proxy_url,
                    rdns=self.config.network.proxy_rdns,
                )
                if proxy:
                    LOG.info(
                        "Connecting to Telegram via proxy: %s",
                        redact_proxy_url(self.config.network.proxy_url),
                    )
                else:
                    LOG.info("Connecting to Telegram directly (no proxy).")

                client = TelegramClient(
                    str(self.config.telegram.session),
                    self.config.telegram.api_id,
                    self.config.telegram.api_hash,
                    proxy=proxy,
                    entity_cache_limit=500,
                )
                await asyncio.wait_for(client.connect(), timeout=20.0)
                self.client = client
                authorized = await asyncio.wait_for(client.is_user_authorized(), timeout=15.0)
                if authorized:
                    await self._on_authorized_locked(auto_start=auto_start)
                else:
                    self.connection_state = "unauthorized"
                    self.me = None
                    self.listener_state = "stopped"
                    LOG.info("Connected to Telegram. Login is required via WebUI or CLI.")
            except Exception as exc:
                LOG.error("Failed to connect to Telegram: %s", exc)
                await self._teardown_client()
                self.connection_state = "error"
                self.connection_error = str(exc)
                self.me = None

            self._publish_status()
            return self.get_status_summary()

    async def _on_authorized_locked(self, *, auto_start: bool) -> None:
        assert self.client is not None
        user = await self.client.get_me()
        self.me = self._serialize_user(user)
        self.connection_state = "authorized"
        self.connection_error = None
        self._pending_phone = None
        self._pending_phone_code_hash = None
        self._awaiting_2fa = False
        self.downloader = TelegramNasDownloader(
            self.config,
            self.client,
            self.store,
            event_callback=self._on_downloader_event,
        )
        LOG.info(
            "Telegram authorized as %s (@%s)",
            self.me["display_name"],
            self.me["username"] or "no_username",
        )
        if auto_start and self.config.download.chats:
            await self._start_listener_locked(run_initial_scan=self.config.download.scan_on_start)

    async def _teardown_client(self) -> None:
        if self.downloader is not None:
            self.downloader.stop_listening()
            try:
                await self.downloader.wait_for_background_tasks()
            except Exception:
                pass
            self.downloader = None

        if self.client is not None:
            try:
                await self.client.disconnect()
            except Exception:
                LOG.debug("Error disconnecting Telegram client.", exc_info=True)
            self.client = None

        self.listener_state = "stopped"
        self.listener_error = None
        self.resolved_chats = []
        gc.collect()

    def _on_downloader_event(self, event_type: str, payload: dict[str, Any]) -> None:
        if event_type == "progress":
            self.hub.publish("progress", {"active": self._combined_active_downloads()})
            return
        self.hub.publish(event_type, payload)
        if event_type == "download":
            self.hub.publish("stats", self.store.get_stats())
            self.bot.notify_download_event(payload)

    def _combined_active_downloads(self) -> list[dict[str, Any]]:
        merged: dict[str, dict[str, Any]] = {}
        for engine in (self.downloader, self._bot_downloader):
            if engine is not None:
                for item in engine.active_downloads_snapshot():
                    merged[item["key"]] = item
        return list(merged.values())

    def effective_allowed_user_ids(self) -> set[int]:
        if self.config.bot.allowed_user_ids:
            return set(self.config.bot.allowed_user_ids)
        if self.me and self.me.get("id"):
            return {int(self.me["id"])}
        return set()

    def is_video_message(self, message: Any) -> bool:
        engine = self.downloader or self._bot_downloader
        if engine is not None:
            return engine.is_video_message(message)
        if not message or not getattr(message, "media", None):
            return False
        file_obj = getattr(message, "file", None)
        mime = str(getattr(file_obj, "mime_type", "") or "").lower()
        if mime.startswith("video/"):
            return True
        ext = str(getattr(file_obj, "ext", "") or "").lower()
        if not ext and getattr(file_obj, "name", None):
            ext = Path(str(file_obj.name)).suffix.lower()
        if ext and (ext if ext.startswith(".") else f".{ext}") in self.config.download.video_extensions:
            return True
        return bool(getattr(message, "video", None))

    # ------------------------------------------------------------------
    # Bot & Mini App Integration
    # ------------------------------------------------------------------

    def authenticate_miniapp(self, init_data: str) -> dict[str, Any]:
        bot_cfg = self.config.bot
        if not bot_cfg.has_token or not bot_cfg.token:
            raise ServiceError("服务端尚未配置 Bot Token，无法使用 Mini App 登录。", status_code=400)
        try:
            verified = verify_telegram_init_data(init_data, bot_cfg.token)
        except MiniAppAuthError as exc:
            raise ServiceError(str(exc), status_code=401) from exc

        user_id = verified["user_id"]
        allowed = self.effective_allowed_user_ids()
        if user_id not in allowed:
            raise ServiceError(
                f"你的 Telegram 账号 ({user_id}) 不在授权白名单中。请先在 WebUI 登录个人账号或将该 ID 添加到 bot.allowed_user_ids。",
                status_code=403,
            )

        token = self.auth.issue_token(subject=f"tg_{user_id}")
        return {
            "ok": True,
            "authenticated": True,
            "token": token,
            "user": verified["user"],
            "user_id": user_id,
        }

    async def reconnect_bot(self) -> dict[str, Any]:
        status = await self.bot.start()
        self._publish_status()
        return status

    async def send_test_bot_notification(self) -> dict[str, Any]:
        try:
            return await self.bot.send_test_notification()
        except Exception as exc:
            raise ServiceError(str(exc), status_code=400) from exc

    async def download_bot_message(self, message: Any) -> dict[str, Any]:
        if self.bot.client is None:
            raise ServiceError("Telegram Bot 客户端未连接。", status_code=503)
        if self._bot_downloader is None or self._bot_downloader.client is not self.bot.client:
            self._bot_downloader = TelegramNasDownloader(
                self.config,
                self.bot.client,
                self.store,
                event_callback=self._on_downloader_event,
            )
        else:
            self._bot_downloader.config = self.config
            self._bot_downloader.store = self.store

        chat_label = "Bot直传"
        fwd = getattr(message, "fwd_from", None)
        if fwd is not None:
            from_name = getattr(fwd, "from_name", None)
            chat_label = f"Bot转发 - {from_name}" if from_name else "Bot转发"

        outcome = await self._bot_downloader.download_message(
            message,
            force=False,
            chat_title_override=chat_label,
            source="bot_direct",
        )
        record = self.store.get_download_by_message(int(message.chat_id or 0), int(message.id))
        return {
            "outcome": outcome,
            "file_path": record.get("file_path") if record else None,
            "size": record.get("size", 0) if record else 0,
            "error": record.get("error") if record else None,
        }

    async def download_from_links(
        self,
        links_or_text: str | list[TelegramMessageRef],
    ) -> list[dict[str, Any]]:
        self._require_authorized()
        assert self.client is not None and self.downloader is not None

        refs = (
            parse_telegram_message_links(links_or_text)
            if isinstance(links_or_text, str)
            else list(links_or_text)
        )
        if not refs:
            raise ServiceError("未识别到有效的 Telegram 消息链接（如 https://t.me/channel/123 或 https://t.me/c/123456/78）。")

        results: list[dict[str, Any]] = []
        for ref in refs[:20]:
            try:
                msg = await self.client.get_messages(ref.peer, ids=ref.message_id)
                if not msg:
                    results.append({"url": ref.raw_url, "outcome": "failed", "detail": "未找到该消息或无权访问"})
                    continue
                if not self.downloader.is_video_message(msg):
                    results.append({"url": ref.raw_url, "outcome": "ignored", "detail": "该消息不包含视频附件"})
                    continue
                outcome = await self.downloader.download_message(msg, force=False, source="link")
                detail_map = {
                    "done": "已保存到 NAS",
                    "already_done": "此前已下载",
                    "duplicate": "已存在相同媒体（去重跳过）",
                    "skipped": "不符合大小过滤规则已跳过",
                    "failed": "下载失败，请查看记录",
                }
                results.append({"url": ref.raw_url, "outcome": outcome, "detail": detail_map.get(outcome, outcome)})
            except Exception as exc:
                LOG.warning("Failed to download from link %s: %s", ref.raw_url, exc)
                results.append({"url": ref.raw_url, "outcome": "failed", "detail": str(exc)})
        return results

    # ------------------------------------------------------------------
    # Listener controls
    # ------------------------------------------------------------------

    async def start_listener(self, *, run_initial_scan: bool = False) -> dict[str, Any]:
        async with self._lifecycle_lock:
            self._require_authorized()
            if not self.config.download.chats:
                raise ServiceError("请先在「频道与群组」中选择至少一个要监听的群组或频道。")
            await self._start_listener_locked(run_initial_scan=run_initial_scan)
            self._publish_status()
            return self.get_status_summary()

    async def _start_listener_locked(self, *, run_initial_scan: bool) -> None:
        assert self.client is not None
        if self.downloader is None:
            self.downloader = TelegramNasDownloader(
                self.config,
                self.client,
                self.store,
                event_callback=self._on_downloader_event,
            )
        else:
            self.downloader.stop_listening()
            self.downloader.config = self.config
            self.downloader.semaphore = asyncio.Semaphore(self.config.download.workers)

        self.listener_state = "starting"
        self.listener_error = None
        self._publish_status()

        try:
            self.resolved_chats = await self.downloader.start_listening()
            self.listener_state = "listening"
            self.listener_error = None
        except Exception as exc:
            self.listener_state = "error"
            self.listener_error = str(exc)
            LOG.error("Failed to start listener: %s", exc)
            return

        if run_initial_scan and self.config.download.history_limit > 0:
            self._launch_backfill_task(limit=self.config.download.history_limit, chats=None)

    async def stop_listener(self) -> dict[str, Any]:
        async with self._lifecycle_lock:
            if self.downloader is not None:
                self.downloader.stop_listening()
            self.listener_state = "stopped"
            self.listener_error = None
            self.resolved_chats = []
            LOG.info("Paused Telegram message listener.")
            self._publish_status()
            return self.get_status_summary()

    async def reload_listener(self) -> dict[str, Any]:
        async with self._lifecycle_lock:
            self._require_authorized()
            if not self.config.download.chats:
                if self.downloader:
                    self.downloader.stop_listening()
                self.listener_state = "stopped"
                self.listener_error = None
                self.resolved_chats = []
            else:
                await self._start_listener_locked(run_initial_scan=False)
            self._publish_status()
            return self.get_status_summary()

    # ------------------------------------------------------------------
    # Telegram Web Login (Phone + Code + 2FA, and QR Code)
    # ------------------------------------------------------------------

    async def _ensure_connected_for_login(self) -> TelegramClient:
        if not self.config.has_telegram_credentials:
            raise ServiceError("请先在设置中填写有效的 Telegram API ID 和 API Hash。")
        if self.client is None or not self.client.is_connected():
            await self.connect_telegram(auto_start=False)
        if self.client is None or not self.client.is_connected():
            detail = self.connection_error or "无法连接到 Telegram 服务器，请检查网络或代理设置。"
            raise ServiceError(detail, status_code=502)
        return self.client

    async def send_login_code(self, phone: str) -> dict[str, Any]:
        cleaned = phone.strip()
        if not cleaned:
            raise ServiceError("请输入完整的国际格式手机号（例如 +8613800138000）。")

        async with self._lifecycle_lock:
            await self._cancel_qr_task()
            client = await self._ensure_connected_for_login()
            if await client.is_user_authorized():
                await self._on_authorized_locked(auto_start=self._should_auto_start())
                self._publish_status()
                return {"status": "authorized", "me": self.me}

            try:
                sent = await client.send_code_request(cleaned)
            except PhoneNumberInvalidError as exc:
                raise ServiceError("手机号格式无效，请包含国家区号（如 +86...）。") from exc
            except FloodWaitError as exc:
                raise ServiceError(
                    f"请求过于频繁，Telegram 要求等待 {exc.seconds} 秒后再试。",
                    status_code=429,
                ) from exc
            except Exception as exc:
                raise ServiceError(f"发送验证码失败: {exc}", status_code=502) from exc

            self._pending_phone = cleaned
            self._pending_phone_code_hash = sent.phone_code_hash
            self._awaiting_2fa = False
            LOG.info("Sent Telegram login code to %s", self._mask_phone(cleaned))
            return {
                "status": "code_sent",
                "phone": self._mask_phone(cleaned),
                "code_type": type(sent.type).__name__,
            }

    async def verify_login_code(self, code: str) -> dict[str, Any]:
        cleaned_code = code.strip().replace("-", "").replace(" ", "")
        if not cleaned_code:
            raise ServiceError("请输入验证码。")

        async with self._lifecycle_lock:
            if not self._pending_phone or not self._pending_phone_code_hash:
                raise ServiceError("请先发送验证码。")
            client = await self._ensure_connected_for_login()
            try:
                await client.sign_in(
                    phone=self._pending_phone,
                    code=cleaned_code,
                    phone_code_hash=self._pending_phone_code_hash,
                )
            except SessionPasswordNeededError:
                self._awaiting_2fa = True
                return {"status": "password_required"}
            except PhoneCodeInvalidError as exc:
                raise ServiceError("验证码不正确，请重新输入。") from exc
            except PhoneCodeExpiredError as exc:
                self._pending_phone_code_hash = None
                raise ServiceError("验证码已过期，请重新获取。") from exc
            except FloodWaitError as exc:
                raise ServiceError(
                    f"尝试次数过多，请等待 {exc.seconds} 秒后再试。",
                    status_code=429,
                ) from exc
            except Exception as exc:
                raise ServiceError(f"登录验证失败: {exc}") from exc

            await self._on_authorized_locked(auto_start=self._should_auto_start())
            self._publish_status()
            return {"status": "authorized", "me": self.me}

    async def verify_login_password(self, password: str) -> dict[str, Any]:
        if not password:
            raise ServiceError("请输入两步验证（2FA）密码。")

        async with self._lifecycle_lock:
            client = await self._ensure_connected_for_login()
            try:
                await client.sign_in(password=password)
            except PasswordHashInvalidError as exc:
                raise ServiceError("两步验证密码不正确。") from exc
            except FloodWaitError as exc:
                raise ServiceError(
                    f"尝试次数过多，请等待 {exc.seconds} 秒后再试。",
                    status_code=429,
                ) from exc
            except Exception as exc:
                raise ServiceError(f"两步验证失败: {exc}") from exc

            self._qr_state = {"status": "authorized", "svg": None, "expires_at": None, "error": None}
            await self._on_authorized_locked(auto_start=self._should_auto_start())
            self._publish_status()
            return {"status": "authorized", "me": self.me}

    async def start_qr_login(self) -> dict[str, Any]:
        async with self._lifecycle_lock:
            await self._cancel_qr_task()
            client = await self._ensure_connected_for_login()
            if await client.is_user_authorized():
                await self._on_authorized_locked(auto_start=self._should_auto_start())
                self._publish_status()
                return {"status": "authorized", "me": self.me}

            try:
                qr_login = await client.qr_login()
            except Exception as exc:
                raise ServiceError(f"生成登录二维码失败: {exc}", status_code=502) from exc

            svg = self._render_qr_svg(qr_login.url)
            expires_at = (
                qr_login.expires.timestamp()
                if getattr(qr_login, "expires", None)
                else time.time() + 30
            )
            self._qr_state = {
                "status": "pending",
                "svg": svg,
                "expires_at": expires_at,
                "error": None,
            }
            self._qr_task = asyncio.create_task(self._wait_qr_login(qr_login))
            return dict(self._qr_state)

    def get_qr_status(self) -> dict[str, Any]:
        if self.connection_state == "authorized":
            return {"status": "authorized", "svg": None, "expires_at": None, "error": None, "me": self.me}
        return dict(self._qr_state)

    async def _wait_qr_login(self, qr_login: Any) -> None:
        try:
            await qr_login.wait(timeout=35)
        except asyncio.CancelledError:
            raise
        except asyncio.TimeoutError:
            self._qr_state = {
                "status": "expired",
                "svg": None,
                "expires_at": None,
                "error": "二维码已过期，请点击刷新。",
            }
            self._publish_status()
            return
        except SessionPasswordNeededError:
            self._awaiting_2fa = True
            self._qr_state = {
                "status": "password_required",
                "svg": None,
                "expires_at": None,
                "error": None,
            }
            self._publish_status()
            return
        except Exception as exc:
            self._qr_state = {
                "status": "error",
                "svg": None,
                "expires_at": None,
                "error": str(exc),
            }
            self._publish_status()
            return

        async with self._lifecycle_lock:
            self._qr_state = {"status": "authorized", "svg": None, "expires_at": None, "error": None}
            if self.client is not None:
                await self._on_authorized_locked(auto_start=self._should_auto_start())
            self._publish_status()

    async def _cancel_qr_task(self) -> None:
        if self._qr_task and not self._qr_task.done():
            self._qr_task.cancel()
            try:
                await self._qr_task
            except asyncio.CancelledError:
                pass
            except Exception:
                pass
        self._qr_task = None
        self._qr_state = {"status": "idle", "svg": None, "expires_at": None, "error": None}

    async def logout_telegram(self) -> dict[str, Any]:
        async with self._lifecycle_lock:
            await self._cancel_qr_task()
            if self.downloader is not None:
                self.downloader.stop_listening()
                await self.downloader.wait_for_background_tasks()
                self.downloader = None

            if self.client is not None:
                try:
                    await self.client.log_out()
                except Exception as exc:
                    LOG.warning("Telegram log_out returned error (session will be cleared): %s", exc)
                try:
                    await self.client.disconnect()
                except Exception:
                    pass
                self.client = None

            # Reconnect cleanly in unauthorized state so user can sign in again right away.
            self.me = None
            self.listener_state = "stopped"
            self.listener_error = None
            self.resolved_chats = []
            self._dialogs_cache = []
            self._dialogs_fetched_at = None
            self.connection_state = "unauthorized" if self.config.has_telegram_credentials else "unconfigured"
            self.connection_error = None
            self._publish_status()
            return self.get_status_summary()

    # ------------------------------------------------------------------
    # Dialogs & Watched Chats
    # ------------------------------------------------------------------

    async def list_dialogs(self, *, refresh: bool = False, limit: int = 200) -> dict[str, Any]:
        self._require_authorized()
        assert self.client is not None

        if not refresh and self._dialogs_cache and self._dialogs_fetched_at:
            if time.time() - self._dialogs_fetched_at < 30:
                return self._annotate_dialogs(self._dialogs_cache)
            self._dialogs_cache = []
            self._dialogs_fetched_at = None

        dialogs: list[dict[str, Any]] = []
        safe_limit = max(1, min(500, int(limit)))
        async for dialog in self.client.iter_dialogs(limit=safe_limit):
            entity = dialog.entity
            username = getattr(entity, "username", None)
            if isinstance(entity, Channel):
                kind = "supergroup" if getattr(entity, "megagroup", False) else "channel"
            elif isinstance(entity, Chat):
                kind = "group"
            elif isinstance(entity, User):
                kind = "bot" if getattr(entity, "bot", False) else "user"
            else:
                kind = "other"

            dialogs.append(
                {
                    "id": int(dialog.id),
                    "name": dialog.name or str(dialog.id),
                    "username": f"@{username}" if username else "",
                    "type": kind,
                    "unread_count": int(getattr(dialog, "unread_count", 0) or 0),
                    "participants_count": getattr(entity, "participants_count", None),
                }
            )

        self._dialogs_cache = dialogs
        self._dialogs_fetched_at = time.time()
        return self._annotate_dialogs(dialogs)

    def _annotate_dialogs(self, dialogs: list[dict[str, Any]]) -> dict[str, Any]:
        watched_ids: set[int] = set()
        watched_usernames: set[str] = set()
        for item in self.config.download.chats:
            if isinstance(item, int):
                watched_ids.add(item)
            elif isinstance(item, str):
                text = item.strip()
                if text.lstrip("-").isdigit():
                    watched_ids.add(int(text))
                else:
                    watched_usernames.add(text.lower().lstrip("@"))

        annotated = []
        for dialog in dialogs:
            uname = dialog["username"].lower().lstrip("@")
            is_watched = (dialog["id"] in watched_ids) or (bool(uname) and uname in watched_usernames)
            annotated.append({**dialog, "is_watched": is_watched})

        return {
            "items": annotated,
            "configured_chats": list(self.config.download.chats),
            "fetched_at": self._dialogs_fetched_at,
        }

    async def update_watched_chats(self, chats: list[str | int]) -> dict[str, Any]:
        normalized = self._normalize_chat_list(chats)
        raw = load_raw_config_dict(self.config_path)
        raw.setdefault("download", {})
        raw["download"]["chats"] = normalized
        save_raw_config_dict(self.config_path, raw)

        self.config = load_config(self.config_path, allow_incomplete=True)
        LOG.info("Updated watched chats (%s configured).", len(normalized))

        if self.connection_state == "authorized":
            if self.listener_state == "listening" or (self._should_auto_start() and normalized):
                await self.reload_listener()
            elif not normalized and self.downloader:
                await self.stop_listener()
        self._publish_status()
        return {
            "configured_chats": list(self.config.download.chats),
            "status": self.get_status_summary(),
        }

    # ------------------------------------------------------------------
    # Backfill
    # ------------------------------------------------------------------

    async def start_backfill(
        self,
        *,
        limit: int | None = None,
        chats: list[str | int] | None = None,
    ) -> dict[str, Any]:
        self._require_authorized()
        if self._backfill_task and not self._backfill_task.done():
            raise ServiceError("已有历史补抓任务正在运行，请等待完成或先停止。", status_code=409)

        target_chats = self._normalize_chat_list(chats) if chats is not None else list(self.config.download.chats)
        if not target_chats:
            raise ServiceError("请先选择至少一个群组/频道再执行历史补抓。")

        effective_limit = self.config.download.history_limit if limit is None else max(1, int(limit))
        self._launch_backfill_task(limit=effective_limit, chats=target_chats)
        return dict(self.backfill_state)

    def _launch_backfill_task(self, *, limit: int, chats: list[str | int] | None) -> None:
        if self._backfill_task and not self._backfill_task.done():
            return
        self._backfill_cancel = asyncio.Event()
        self.backfill_state = {
            "running": True,
            "started_at": time.time(),
            "finished_at": None,
            "limit": limit,
            "chats": list(chats) if chats is not None else list(self.config.download.chats),
            "progress": {
                "total_chats": len(chats) if chats is not None else len(self.config.download.chats),
                "completed_chats": 0,
                "current_chat": "",
                "messages_scanned": 0,
                "videos_found": 0,
                "downloaded": 0,
                "already_done": 0,
                "duplicate": 0,
                "skipped": 0,
                "failed": 0,
                "cancelled": False,
            },
            "error": None,
        }
        self._publish_status()
        self._backfill_task = asyncio.create_task(self._run_backfill(limit=limit, chats=chats))

    async def _run_backfill(self, *, limit: int, chats: list[str | int] | None) -> None:
        assert self.downloader is not None
        assert self._backfill_cancel is not None

        def _on_progress(progress: dict[str, Any]) -> None:
            self.backfill_state["progress"] = progress
            self._publish_status()

        summary_result: dict[str, Any] | None = None
        err_result: str | None = None
        try:
            summary = await self.downloader.scan_history(
                limit=limit,
                chats=chats,
                cancel_event=self._backfill_cancel,
                progress_callback=_on_progress,
            )
            summary_result = summary
            self.backfill_state["progress"] = summary
            LOG.info(
                "Backfill finished: scanned=%s, videos=%s, downloaded=%s, failed=%s, cancelled=%s",
                summary.get("messages_scanned", 0),
                summary.get("videos_found", 0),
                summary.get("downloaded", 0),
                summary.get("failed", 0),
                summary.get("cancelled", False),
            )
        except asyncio.CancelledError:
            self.backfill_state["progress"]["cancelled"] = True
            raise
        except Exception as exc:
            err_result = str(exc)
            self.backfill_state["error"] = err_result
            LOG.exception("Backfill task failed.")
        finally:
            self.backfill_state["running"] = False
            self.backfill_state["finished_at"] = time.time()
            self._publish_status()
            self.hub.publish("stats", self.store.get_stats())
            if summary_result is not None or err_result is not None:
                self.bot.notify_backfill_finished(summary_result or {}, error=err_result)

    async def stop_backfill(self) -> dict[str, Any]:
        if not self._backfill_task or self._backfill_task.done():
            return dict(self.backfill_state)
        if self._backfill_cancel:
            self._backfill_cancel.set()
            LOG.info("Requested backfill cancellation.")
        return dict(self.backfill_state)

    # ------------------------------------------------------------------
    # Downloads management
    # ------------------------------------------------------------------

    async def retry_download(self, record_id: int) -> dict[str, Any]:
        self._require_authorized()
        assert self.downloader is not None
        record = self.store.get_download(record_id)
        if not record:
            raise ServiceError("未找到该下载记录。", status_code=404)

        task = asyncio.create_task(
            self._run_single_retry(record["chat_id"], record["message_id"])
        )
        self.downloader.tasks.add(task)
        task.add_done_callback(self.downloader._finish_task)
        return {"queued": True, "record_id": record_id}

    async def _run_single_retry(self, chat_id: int, message_id: int) -> None:
        assert self.downloader is not None
        try:
            await self.downloader.retry_message(chat_id, message_id)
        except Exception as exc:
            LOG.error("Retry failed for %s/%s: %s", chat_id, message_id, exc)
            self.store.mark_failed(
                chat_id=chat_id,
                message_id=message_id,
                media_key=None,
                chat_title=str(chat_id),
                file_path=None,
                size=0,
                error=str(exc),
            )
            self.hub.publish("download", {"status": "failed", "chat_id": chat_id, "message_id": message_id})
            self.hub.publish("stats", self.store.get_stats())

    async def retry_all_failed(self) -> dict[str, Any]:
        self._require_authorized()
        if self._retry_failed_task and not self._retry_failed_task.done():
            raise ServiceError("批量重试任务已在运行中。", status_code=409)

        failed_records = self.store.list_failed_downloads(limit=500)
        if not failed_records:
            return {"running": False, "total": 0, "message": "当前没有失败的下载记录。"}

        self.retry_failed_state = {
            "running": True,
            "total": len(failed_records),
            "processed": 0,
            "succeeded": 0,
            "failed": 0,
            "error": None,
        }
        self._publish_status()
        self._retry_failed_task = asyncio.create_task(self._run_retry_failed(failed_records))
        return dict(self.retry_failed_state)

    async def _run_retry_failed(self, records: list[dict[str, Any]]) -> None:
        assert self.downloader is not None
        try:
            for item in records:
                try:
                    outcome = await self.downloader.retry_message(item["chat_id"], item["message_id"])
                    if outcome == "done":
                        self.retry_failed_state["succeeded"] += 1
                    else:
                        self.retry_failed_state["failed"] += 1
                except Exception as exc:
                    LOG.error("Batch retry error for %s/%s: %s", item["chat_id"], item["message_id"], exc)
                    self.retry_failed_state["failed"] += 1
                finally:
                    self.retry_failed_state["processed"] += 1
                    self._publish_status()
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            self.retry_failed_state["error"] = str(exc)
        finally:
            self.retry_failed_state["running"] = False
            self._publish_status()
            self.hub.publish("stats", self.store.get_stats())

    def delete_download(self, record_id: int, *, delete_file: bool = False) -> dict[str, Any]:
        record = self.store.get_download(record_id)
        if not record:
            raise ServiceError("未找到该下载记录。", status_code=404)

        file_deleted = False
        if delete_file and record.get("file_path"):
            path = self._resolve_safe_destination_file(record["file_path"])
            if path and path.is_file():
                path.unlink(missing_ok=True)
                file_deleted = True

        self.store.delete_download(record_id)
        self.hub.publish("stats", self.store.get_stats())
        return {"deleted": True, "record_id": record_id, "file_deleted": file_deleted}

    def resolve_download_file(self, record_id: int) -> Path:
        record = self.store.get_download(record_id)
        if not record or not record.get("file_path"):
            raise ServiceError("未找到对应的本地文件。", status_code=404)
        path = self._resolve_safe_destination_file(record["file_path"])
        if not path or not path.is_file():
            raise ServiceError("文件不存在或已被移出下载目录。", status_code=404)
        return path

    def _resolve_safe_destination_file(self, file_path: str) -> Path | None:
        try:
            resolved = Path(file_path).resolve()
            dest = self.config.download.destination.resolve()
            resolved.relative_to(dest)
            return resolved
        except (ValueError, OSError):
            return None

    # ------------------------------------------------------------------
    # Config, Proxy & Xray
    # ------------------------------------------------------------------

    def get_config_for_api(self) -> dict[str, Any]:
        raw = load_raw_config_dict(self.config_path)
        raw_tg = raw.get("telegram") or {}
        raw_net = raw.get("network") or {}
        raw_dl = raw.get("download") or {}
        raw_state = raw.get("state") or {}
        raw_web = raw.get("web") or {}
        raw_bot = raw.get("bot") or {}

        api_hash = self.config.telegram.api_hash
        masked_hash = ""
        if self.config.has_telegram_credentials:
            masked_hash = f"{api_hash[:4]}••••{api_hash[-4:]}" if len(api_hash) >= 10 else "••••"

        bot_token = self.config.bot.token or ""
        masked_bot_token = ""
        if self.config.bot.has_token:
            masked_bot_token = f"{bot_token[:6]}••••{bot_token[-4:]}" if len(bot_token) >= 12 else "••••"

        proxy_url = self.config.network.proxy_url or ""
        return {
            "config_path": str(self.config_path),
            "config_exists": self.config_path.exists(),
            "telegram": {
                "api_id": self.config.telegram.api_id or "",
                "has_api_hash": self.config.has_telegram_credentials,
                "api_hash_masked": masked_hash,
                "api_id_from_env": is_env_placeholder(raw_tg.get("api_id")),
                "api_hash_from_env": is_env_placeholder(raw_tg.get("api_hash")),
                "session": str(raw_tg.get("session", self.config.telegram.session)),
            },
            "network": {
                "proxy_url": redact_proxy_url(proxy_url) if proxy_url else "",
                "has_proxy": bool(proxy_url),
                "proxy_has_credentials": "@" in proxy_url,
                "proxy_rdns": self.config.network.proxy_rdns,
                "raw_proxy_configured": bool(raw_net.get("proxy_url")),
            },
            "download": {
                "destination": str(raw_dl.get("destination", self.config.download.destination)),
                "destination_resolved": str(self.config.download.destination),
                "tmp_dir": str(raw_dl.get("tmp_dir", self.config.download.tmp_dir)),
                "chats": list(self.config.download.chats),
                "history_limit": self.config.download.history_limit,
                "scan_on_start": self.config.download.scan_on_start,
                "workers": self.config.download.workers,
                "overwrite": self.config.download.overwrite,
                "dedupe_by_media": self.config.download.dedupe_by_media,
                "min_bytes": self.config.download.min_bytes,
                "max_bytes": self.config.download.max_bytes,
                "layout": self.config.download.layout,
                "video_extensions": sorted(self.config.download.video_extensions),
            },
            "state": {
                "db": str(raw_state.get("db", self.config.state.db)),
            },
            "logging": {
                "level": self.config.logging.level,
            },
            "web": {
                "host": self.config.web.host,
                "port": self.config.web.port,
                "auth_enabled": self.auth.enabled,
                "password_from_env": is_web_password_from_env(),
                "auto_start_listener": self.config.web.auto_start_listener,
                "xray_config_path": str(
                    raw_web.get("xray_config_path", self.config.web.xray_config_path)
                ),
            },
            "bot": {
                "enabled": self.config.bot.enabled,
                "has_token": self.config.bot.has_token,
                "token_masked": masked_bot_token,
                "token_from_env": is_bot_token_from_env(),
                "session": str(raw_bot.get("session", self.config.bot.session)),
                "allowed_user_ids": list(self.config.bot.allowed_user_ids),
                "effective_allowed_user_ids": sorted(self.effective_allowed_user_ids()),
                "miniapp_url": self.config.bot.miniapp_url or "",
                "resolved_miniapp_url": self.config.bot.resolved_miniapp_url or "",
                "notify_on_complete": self.config.bot.notify_on_complete,
                "notify_on_failure": self.config.bot.notify_on_failure,
                "notify_on_backfill": self.config.bot.notify_on_backfill,
                "allow_direct_downloads": self.config.bot.allow_direct_downloads,
            },
        }

    async def update_config(self, payload: dict[str, Any]) -> dict[str, Any]:
        old_config = self.config
        raw = load_raw_config_dict(self.config_path)

        tg_in = payload.get("telegram")
        if isinstance(tg_in, dict):
            raw_tg = raw.setdefault("telegram", {})
            if "api_id" in tg_in and tg_in["api_id"] is not None:
                api_id_str = str(tg_in["api_id"]).strip()
                if api_id_str == "":
                    raw_tg["api_id"] = ""
                elif api_id_str != str(old_config.telegram.api_id) or not is_env_placeholder(
                    raw_tg.get("api_id")
                ):
                    try:
                        raw_tg["api_id"] = int(api_id_str)
                    except ValueError as exc:
                        raise ServiceError("telegram.api_id 必须是整数。") from exc
            if "api_hash" in tg_in and tg_in["api_hash"] is not None:
                hash_str = str(tg_in["api_hash"]).strip()
                if hash_str and "••••" not in hash_str:
                    raw_tg["api_hash"] = hash_str
            if "session" in tg_in and str(tg_in["session"]).strip():
                raw_tg["session"] = str(tg_in["session"]).strip()

        net_in = payload.get("network")
        if isinstance(net_in, dict):
            raw_net = raw.setdefault("network", {})
            if "proxy_url" in net_in and net_in["proxy_url"] is not None:
                proxy_val = str(net_in["proxy_url"]).strip()
                # Preserve existing proxy credentials if user left redacted value untouched.
                if "***@" not in proxy_val:
                    if proxy_val:
                        try:
                            parse_proxy_url(proxy_val, rdns=bool(net_in.get("proxy_rdns", True)))
                        except ConfigError as exc:
                            raise ServiceError(str(exc)) from exc
                    raw_net["proxy_url"] = proxy_val
            if "proxy_rdns" in net_in:
                raw_net["proxy_rdns"] = bool(net_in["proxy_rdns"])

        dl_in = payload.get("download")
        if isinstance(dl_in, dict):
            raw_dl = raw.setdefault("download", {})
            if "destination" in dl_in and str(dl_in["destination"]).strip():
                raw_dl["destination"] = str(dl_in["destination"]).strip()
            if "tmp_dir" in dl_in and str(dl_in["tmp_dir"]).strip():
                raw_dl["tmp_dir"] = str(dl_in["tmp_dir"]).strip()
            if "chats" in dl_in and isinstance(dl_in["chats"], list):
                raw_dl["chats"] = self._normalize_chat_list(dl_in["chats"])
            if "history_limit" in dl_in:
                raw_dl["history_limit"] = max(0, int(dl_in["history_limit"]))
            if "scan_on_start" in dl_in:
                raw_dl["scan_on_start"] = bool(dl_in["scan_on_start"])
            if "workers" in dl_in:
                workers = int(dl_in["workers"])
                if not (1 <= workers <= 16):
                    raise ServiceError("并发下载数（workers）必须在 1 到 16 之间。")
                raw_dl["workers"] = workers
            if "overwrite" in dl_in:
                raw_dl["overwrite"] = bool(dl_in["overwrite"])
            if "dedupe_by_media" in dl_in:
                raw_dl["dedupe_by_media"] = bool(dl_in["dedupe_by_media"])
            if "min_bytes" in dl_in:
                raw_dl["min_bytes"] = max(0, int(dl_in["min_bytes"]))
            if "max_bytes" in dl_in:
                raw_dl["max_bytes"] = max(0, int(dl_in["max_bytes"]))
            if "layout" in dl_in and str(dl_in["layout"]).strip():
                layout = str(dl_in["layout"]).strip()
                self._validate_layout(layout)
                raw_dl["layout"] = layout
            if "video_extensions" in dl_in and isinstance(dl_in["video_extensions"], list):
                exts = sorted(
                    {
                        ext if ext.startswith(".") else f".{ext}"
                        for item in dl_in["video_extensions"]
                        if (ext := str(item).strip().lower())
                    }
                )
                raw_dl["video_extensions"] = exts or sorted(DEFAULT_VIDEO_EXTENSIONS)

        state_in = payload.get("state")
        if isinstance(state_in, dict) and str(state_in.get("db", "")).strip():
            raw.setdefault("state", {})["db"] = str(state_in["db"]).strip()

        log_in = payload.get("logging")
        if isinstance(log_in, dict) and str(log_in.get("level", "")).strip():
            level = str(log_in["level"]).strip().upper()
            if level not in {"DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"}:
                raise ServiceError("日志级别无效。")
            raw.setdefault("logging", {})["level"] = level

        web_in = payload.get("web")
        if isinstance(web_in, dict):
            raw_web = raw.setdefault("web", {})
            if "host" in web_in and str(web_in["host"]).strip():
                raw_web["host"] = str(web_in["host"]).strip()
            if "port" in web_in:
                port = int(web_in["port"])
                if not (1 <= port <= 65535):
                    raise ServiceError("WebUI 端口必须在 1 到 65535 之间。")
                raw_web["port"] = port
            if "auto_start_listener" in web_in:
                raw_web["auto_start_listener"] = bool(web_in["auto_start_listener"])
            if "xray_config_path" in web_in and str(web_in["xray_config_path"]).strip():
                raw_web["xray_config_path"] = str(web_in["xray_config_path"]).strip()
            password_action = web_in.get("password_action")
            if password_action == "clear":
                if is_web_password_from_env():
                    raise ServiceError("当前密码由环境变量 WEBUI_PASSWORD 控制，请修改环境变量或 .env。")
                raw_web["password"] = ""
            elif password_action == "set":
                if is_web_password_from_env():
                    raise ServiceError("当前密码由环境变量 WEBUI_PASSWORD 控制，请修改环境变量或 .env。")
                new_pwd = str(web_in.get("password") or "").strip()
                if len(new_pwd) < 4:
                    raise ServiceError("WebUI 密码长度至少为 4 位。")
                raw_web["password"] = new_pwd

        bot_in = payload.get("bot")
        if isinstance(bot_in, dict):
            raw_bot = raw.setdefault("bot", {})
            if "enabled" in bot_in:
                raw_bot["enabled"] = bool(bot_in["enabled"])
            if bot_in.get("token_action") == "clear":
                if is_bot_token_from_env():
                    raise ServiceError("当前 Bot Token 由环境变量 TELEGRAM_BOT_TOKEN 控制。")
                raw_bot["token"] = ""
            elif "token" in bot_in and bot_in["token"] is not None:
                tok = str(bot_in["token"]).strip()
                if tok and "••••" not in tok:
                    raw_bot["token"] = tok
            if "session" in bot_in and str(bot_in["session"]).strip():
                raw_bot["session"] = str(bot_in["session"]).strip()
            if "allowed_user_ids" in bot_in:
                raw_ids = bot_in["allowed_user_ids"]
                if isinstance(raw_ids, str):
                    items = [x.strip() for x in raw_ids.replace("，", ",").split(",") if x.strip()]
                elif isinstance(raw_ids, list):
                    items = raw_ids
                else:
                    items = []
                parsed_ids: list[int] = []
                for item in items:
                    try:
                        uid = int(str(item).strip())
                    except ValueError as exc:
                        raise ServiceError(f"授权用户 ID 无效：{item}（必须为纯数字）") from exc
                    if uid not in parsed_ids:
                        parsed_ids.append(uid)
                raw_bot["allowed_user_ids"] = parsed_ids
            if "miniapp_url" in bot_in and bot_in["miniapp_url"] is not None:
                m_url = str(bot_in["miniapp_url"]).strip()
                if m_url and not (m_url.startswith("https://") or m_url.startswith("http://")):
                    raise ServiceError("Mini App 地址需以 https:// 开头（Telegram 要求使用 HTTPS）。")
                raw_bot["miniapp_url"] = m_url
            for flag in ("notify_on_complete", "notify_on_failure", "notify_on_backfill", "allow_direct_downloads"):
                if flag in bot_in:
                    raw_bot[flag] = bool(bot_in[flag])

        # Write & validate
        backup = self.config_path.read_text(encoding="utf-8") if self.config_path.exists() else None
        try:
            save_raw_config_dict(self.config_path, raw)
            new_config = load_config(self.config_path, allow_incomplete=True)
            if new_config.network.proxy_url:
                parse_proxy_url(new_config.network.proxy_url, rdns=new_config.network.proxy_rdns)
        except Exception as exc:
            if backup is not None:
                self.config_path.write_text(backup, encoding="utf-8")
            elif self.config_path.exists():
                self.config_path.unlink(missing_ok=True)
            raise ServiceError(f"配置校验失败: {exc}") from exc

        self.config = new_config
        logging.getLogger().setLevel(getattr(logging, self.config.logging.level, logging.INFO))
        self.auth.set_password(self.config.web.password)

        if self.config.state.db != old_config.state.db:
            old_store = self.store
            self.store = StateStore(self.config.state.db)
            if self.downloader is not None:
                self.downloader.store = self.store
            old_store.close()

        needs_reconnect = (
            self.config.telegram != old_config.telegram
            or self.config.network != old_config.network
        )
        needs_bot_restart = needs_reconnect or (
            self.config.bot.enabled != old_config.bot.enabled
            or self.config.bot.token != old_config.bot.token
            or self.config.bot.session != old_config.bot.session
            or self.config.bot.miniapp_url != old_config.bot.miniapp_url
        )
        if needs_reconnect:
            was_listening = self.listener_state == "listening"
            await self.connect_telegram(auto_start=was_listening or self._should_auto_start())
        elif self.connection_state == "authorized":
            if self.downloader is not None:
                self.downloader.config = self.config
                self.downloader.semaphore = asyncio.Semaphore(self.config.download.workers)
            if self.listener_state == "listening":
                await self.reload_listener()

        if self._bot_downloader is not None:
            self._bot_downloader.config = self.config
            self._bot_downloader.store = self.store
            self._bot_downloader.semaphore = asyncio.Semaphore(self.config.download.workers)

        if needs_bot_restart:
            await self.bot.start()

        self._publish_status()
        return {
            "config": self.get_config_for_api(),
            "reconnected": needs_reconnect,
            "bot_restarted": needs_bot_restart,
            "status": self.get_status_summary(),
        }

    async def test_proxy(self, proxy_url: str | None = None) -> dict[str, Any]:
        target_url = (proxy_url or "").strip()
        if "***@" in target_url:
            target_url = self.config.network.proxy_url or ""
        if not target_url and proxy_url is None:
            target_url = self.config.network.proxy_url or ""

        if target_url:
            try:
                parsed = parse_proxy_url(target_url, rdns=self.config.network.proxy_rdns)
            except ConfigError as exc:
                raise ServiceError(str(exc)) from exc
            assert parsed is not None
            host = str(parsed["addr"])
            port = int(parsed["port"])
            label = f"代理 {redact_proxy_url(target_url)}"
        else:
            host = "149.154.167.50"
            port = 443
            label = "Telegram 直连 (149.154.167.50:443)"

        started = time.monotonic()
        try:
            reader, writer = await asyncio.wait_for(asyncio.open_connection(host, port), timeout=5.0)
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass
            latency_ms = round((time.monotonic() - started) * 1000, 1)
            return {
                "ok": True,
                "target": label,
                "latency_ms": latency_ms,
                "message": f"TCP 连通成功（{latency_ms} ms）",
            }
        except Exception as exc:
            return {
                "ok": False,
                "target": label,
                "latency_ms": None,
                "message": f"连接失败: {exc}",
            }

    def get_xray_status(self) -> dict[str, Any]:
        path = self.config.web.xray_config_path
        if not path.exists():
            return {"exists": False, "path": str(path)}
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            outbounds = data.get("outbounds") or []
            proxy_out = next((o for o in outbounds if o.get("tag") == "proxy"), {})
            vnext = ((proxy_out.get("settings") or {}).get("vnext") or [{}])[0]
            stream = proxy_out.get("streamSettings") or {}
            inbounds = {
                item.get("protocol"): item.get("port")
                for item in (data.get("inbounds") or [])
                if isinstance(item, dict)
            }
            return {
                "exists": True,
                "path": str(path),
                "protocol": proxy_out.get("protocol", ""),
                "address": vnext.get("address", ""),
                "port": vnext.get("port", ""),
                "network": stream.get("network", ""),
                "security": stream.get("security", ""),
                "socks_port": inbounds.get("socks"),
                "http_port": inbounds.get("http"),
                "updated_at": time.strftime(
                    "%Y-%m-%d %H:%M:%S", time.localtime(path.stat().st_mtime)
                ),
            }
        except Exception as exc:
            return {"exists": True, "path": str(path), "error": str(exc)}

    async def generate_xray_config(
        self,
        *,
        vless_link: str,
        listen: str = "0.0.0.0",
        socks_port: int = 10808,
        http_port: int = 10809,
        loglevel: str = "warning",
        apply_proxy_url: str | None = None,
    ) -> dict[str, Any]:
        link = vless_link.strip()
        if not link:
            raise ServiceError("请输入 VLESS 链接。")

        output = self.config.web.xray_config_path
        try:
            build_vless_outbound(link)
            write_xray_config(
                vless_link=link,
                output=output,
                listen=listen.strip() or "0.0.0.0",
                socks_port=int(socks_port),
                http_port=int(http_port),
                loglevel=loglevel.strip() or "warning",
            )
        except ConfigError as exc:
            raise ServiceError(str(exc)) from exc
        except Exception as exc:
            raise ServiceError(f"生成 Xray 配置失败: {exc}") from exc

        LOG.info("Generated Xray config at %s", output)
        if apply_proxy_url:
            await self.update_config({"network": {"proxy_url": apply_proxy_url}})

        return {
            "xray": self.get_xray_status(),
            "applied_proxy": apply_proxy_url or "",
        }

    # ------------------------------------------------------------------
    # Overview / Status snapshots
    # ------------------------------------------------------------------

    def get_status_summary(self) -> dict[str, Any]:
        active = self._combined_active_downloads()
        total_speed = round(sum(item["speed_bps"] for item in active), 1)
        return {
            "version": __version__,
            "uptime_seconds": int(time.time() - self.started_at),
            "connection_state": self.connection_state,
            "connection_error": self.connection_error,
            "has_credentials": self.config.has_telegram_credentials,
            "awaiting_2fa": self._awaiting_2fa,
            "me": self.me,
            "listener_state": self.listener_state,
            "listener_error": self.listener_error,
            "configured_chats_count": len(self.config.download.chats),
            "resolved_chats": list(self.resolved_chats),
            "active_downloads": active,
            "active_count": len(active),
            "total_speed_bps": total_speed,
            "backfill": dict(self.backfill_state),
            "retry_failed": dict(self.retry_failed_state),
            "proxy_redacted": redact_proxy_url(self.config.network.proxy_url),
            "workers": self.config.download.workers,
            "qr_status": self._qr_state["status"],
            "bot": self.bot.status_dict(),
        }

    def get_disk_usage(self) -> dict[str, Any]:
        target = self.config.download.destination
        probe = target
        while not probe.exists() and probe.parent != probe:
            probe = probe.parent
        try:
            usage = shutil.disk_usage(probe)
            used_percent = round((usage.used / usage.total) * 100.0, 1) if usage.total else 0.0
            return {
                "path": str(target),
                "total_bytes": usage.total,
                "used_bytes": usage.used,
                "free_bytes": usage.free,
                "used_percent": used_percent,
            }
        except OSError as exc:
            return {
                "path": str(target),
                "total_bytes": 0,
                "used_bytes": 0,
                "free_bytes": 0,
                "used_percent": 0.0,
                "error": str(exc),
            }

    def get_overview(self) -> dict[str, Any]:
        return {
            "status": self.get_status_summary(),
            "stats": self.store.get_stats(),
            "disk": self.get_disk_usage(),
            "recent_downloads": self.store.list_downloads(limit=8, offset=0)["items"],
        }

    def _publish_status(self) -> None:
        self.hub.publish("status", self.get_status_summary())

    # ------------------------------------------------------------------
    # Helpers
    # ------------------------------------------------------------------

    def _require_authorized(self) -> None:
        if self.connection_state != "authorized" or self.client is None:
            raise ServiceError("Telegram 尚未登录，请先在「Telegram 账号」页面完成登录。", status_code=400)

    @staticmethod
    def _normalize_chat_list(chats: list[str | int]) -> list[str | int]:
        result: list[str | int] = []
        seen: set[str] = set()
        for raw in chats:
            if isinstance(raw, int):
                key = f"int:{raw}"
                if key not in seen:
                    seen.add(key)
                    result.append(raw)
                continue
            text = str(raw).strip()
            if not text:
                continue
            if text.lstrip("-").isdigit():
                val = int(text)
                key = f"int:{val}"
                if key not in seen:
                    seen.add(key)
                    result.append(val)
            else:
                key = f"str:{text.lower()}"
                if key not in seen:
                    seen.add(key)
                    result.append(text)
        return result

    @staticmethod
    def _validate_layout(layout: str) -> None:
        try:
            rendered = layout.format(
                chat_id=-1001234567890,
                chat_title="ExampleChannel",
                message_id=1001,
                date=dt.datetime(2026, 6, 1, 12, 0, 0),
                filename="video.mp4",
                ext=".mp4",
            )
        except Exception as exc:
            raise ServiceError(f"目录模板（layout）格式无效: {exc}") from exc
        if ".." in Path(rendered).parts or Path(rendered).is_absolute():
            raise ServiceError("目录模板（layout）必须是相对路径，且不能包含 '..'。")

    @staticmethod
    def _serialize_user(user: Any) -> dict[str, Any]:
        first = getattr(user, "first_name", "") or ""
        last = getattr(user, "last_name", "") or ""
        display = f"{first} {last}".strip() or getattr(user, "username", None) or str(getattr(user, "id", ""))
        phone = getattr(user, "phone", None) or ""
        return {
            "id": int(getattr(user, "id", 0) or 0),
            "first_name": first,
            "last_name": last,
            "display_name": display,
            "username": getattr(user, "username", None) or "",
            "phone_masked": DownloaderService._mask_phone(f"+{phone}" if phone and not phone.startswith("+") else phone),
        }

    @staticmethod
    def _mask_phone(phone: str) -> str:
        text = phone.strip()
        if len(text) <= 6:
            return text
        return f"{text[:4]}****{text[-3:]}"

    @staticmethod
    def _render_qr_svg(url: str) -> str:
        import segno

        qr = segno.make(url, error="m")
        buf = io.BytesIO()
        qr.save(buf, kind="svg", scale=6, border=2, dark="#0f172a", light="#ffffff", xmldecl=False)
        return buf.getvalue().decode("utf-8")
