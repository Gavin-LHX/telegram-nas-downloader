from __future__ import annotations

import asyncio
import html
import logging
import re
import time
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from telethon import Button, TelegramClient, events
from telethon.tl import functions, types

from .downloader import _format_bytes
from .network import parse_proxy_url, redact_proxy_url

if TYPE_CHECKING:
    from .web.service import DownloaderService


LOG = logging.getLogger(__name__)

# Matches:
# - https://t.me/channel_name/123
# - https://t.me/channel_name/45/123 (topic thread)
# - https://t.me/c/1234567890/123
# - https://t.me/c/1234567890/45/123
_TG_LINK_RE = re.compile(
    r"(?:https?://)?(?:t\.me|telegram\.me)/(?:(c)/(\d+)|([A-Za-z][A-Za-z0-9_]{3,}))/(?:(\d+)/)?(\d+)",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class TelegramMessageRef:
    peer: str | int
    message_id: int
    raw_url: str


def parse_telegram_message_links(text: str) -> list[TelegramMessageRef]:
    if not text:
        return []
    refs: list[TelegramMessageRef] = []
    seen: set[tuple[str | int, int]] = set()
    for match in _TG_LINK_RE.finditer(text):
        is_private = bool(match.group(1))
        private_id = match.group(2)
        username = match.group(3)
        message_id = int(match.group(5))

        if is_private and private_id:
            peer: str | int = int(f"-100{private_id}")
        elif username:
            if username.lower() in {"joinchat", "addstickers", "addemoji", "proxy", "socks", "share", "s"}:
                continue
            peer = f"@{username}"
        else:
            continue

        key = (peer, message_id)
        if key not in seen:
            seen.add(key)
            refs.append(TelegramMessageRef(peer=peer, message_id=message_id, raw_url=match.group(0)))
    return refs


def make_webview_button(text: str, url: str) -> Any:
    """Create a Telegram Mini App inline button compatible across Telethon 1.43 - 1.46+."""
    if hasattr(types, "KeyboardInlineButton") and hasattr(types, "InlineButtonTypeWebView"):
        return types.KeyboardInlineButton(
            text=text,
            type=types.InlineButtonTypeWebView(url=url),
        )
    if hasattr(types, "KeyboardButtonWebView"):
        return types.KeyboardButtonWebView(text=text, url=url)
    return Button.url(text, url)


BOT_COMMANDS = [
    ("start", "打开控制台与快捷操作菜单"),
    ("app", "打开 Telegram Mini App 控制台"),
    ("status", "查看运行状态、实时下载与磁盘空间"),
    ("stats", "查看归档统计与频道排行"),
    ("chats", "查看当前监听的频道/群组"),
    ("backfill", "补抓历史视频，例如 /backfill 500"),
    ("stopbackfill", "停止正在进行的历史补抓"),
    ("pause", "暂停实时监听"),
    ("resume", "恢复实时监听"),
    ("retry", "批量重试全部失败任务"),
    ("recent", "查看最近下载记录"),
    ("id", "查看你的 Telegram User ID"),
]


class TelegramBotController:
    """MTProto Telegram Bot providing remote control, direct downloads (>20MB), push alerts & Mini App entry."""

    def __init__(self, service: DownloaderService) -> None:
        self.service = service
        self.client: TelegramClient | None = None
        self.state: str = "disabled"
        self.error: str | None = None
        self.bot_info: dict[str, Any] | None = None
        self._lock = asyncio.Lock()
        self._notify_tasks: set[asyncio.Task[Any]] = set()
        self._last_failure_notify_at: float = 0.0

    def status_dict(self) -> dict[str, Any]:
        bot_cfg = self.service.config.bot
        effective_ids = sorted(self.service.effective_allowed_user_ids())
        return {
            "enabled": bot_cfg.enabled,
            "has_token": bot_cfg.has_token,
            "state": self.state,
            "error": self.error,
            "bot": self.bot_info,
            "miniapp_url": bot_cfg.resolved_miniapp_url or "",
            "allowed_user_ids": list(bot_cfg.allowed_user_ids),
            "effective_allowed_user_ids": effective_ids,
            "using_owner_default": (not bot_cfg.allowed_user_ids) and bool(effective_ids),
            "notify_on_complete": bot_cfg.notify_on_complete,
            "notify_on_failure": bot_cfg.notify_on_failure,
            "notify_on_backfill": bot_cfg.notify_on_backfill,
            "allow_direct_downloads": bot_cfg.allow_direct_downloads,
        }

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    async def start(self) -> dict[str, Any]:
        async with self._lock:
            await self._stop_locked()

            cfg = self.service.config
            bot_cfg = cfg.bot
            if not bot_cfg.enabled:
                self.state = "disabled"
                self.error = None
                self.bot_info = None
                return self.status_dict()

            if not bot_cfg.has_token:
                self.state = "unconfigured"
                self.error = "已开启 Bot，但尚未填写 Bot Token。"
                self.bot_info = None
                return self.status_dict()

            if not cfg.has_telegram_credentials:
                self.state = "unconfigured"
                self.error = "Bot 运行依赖 Telegram API ID 和 API Hash，请先完成基础凭据配置。"
                self.bot_info = None
                return self.status_dict()

            self.state = "connecting"
            self.error = None
            try:
                bot_cfg.session.parent.mkdir(parents=True, exist_ok=True)
                proxy = parse_proxy_url(cfg.network.proxy_url, rdns=cfg.network.proxy_rdns)
                if proxy:
                    LOG.info("Connecting Telegram Bot via proxy: %s", redact_proxy_url(cfg.network.proxy_url))

                client = TelegramClient(
                    str(bot_cfg.session),
                    cfg.telegram.api_id,
                    cfg.telegram.api_hash,
                    proxy=proxy,
                    entity_cache_limit=200,
                )
                await asyncio.wait_for(client.start(bot_token=bot_cfg.token), timeout=25.0)
                me = await asyncio.wait_for(client.get_me(), timeout=15.0)
                self.client = client
                self.bot_info = {
                    "id": int(getattr(me, "id", 0) or 0),
                    "username": getattr(me, "username", None) or "",
                    "name": getattr(me, "first_name", None) or "Telegram Bot",
                }
                self._register_handlers(client)
                await self._sync_bot_metadata(client)
                self.state = "running"
                self.error = None
                LOG.info(
                    "Telegram Bot started as @%s (id=%s)",
                    self.bot_info["username"] or self.bot_info["name"],
                    self.bot_info["id"],
                )
            except Exception as exc:
                LOG.error("Failed to start Telegram Bot: %s", exc)
                await self._stop_locked()
                self.state = "error"
                self.error = str(exc)

            return self.status_dict()

    async def stop(self) -> None:
        async with self._lock:
            await self._stop_locked()
            self.state = "disabled"
            self.error = None

    async def _stop_locked(self) -> None:
        for task in list(self._notify_tasks):
            if not task.done():
                task.cancel()
        self._notify_tasks.clear()

        if self.client is not None:
            try:
                await self.client.disconnect()
            except Exception:
                LOG.debug("Error disconnecting Telegram Bot client.", exc_info=True)
            self.client = None
        self.bot_info = None

    async def _sync_bot_metadata(self, client: TelegramClient) -> None:
        try:
            commands = [types.BotCommand(command=cmd, description=desc) for cmd, desc in BOT_COMMANDS]
            await client(
                functions.bots.SetBotCommandsRequest(
                    scope=types.BotCommandScopeDefault(),
                    lang_code="",
                    commands=commands,
                )
            )
        except Exception as exc:
            LOG.warning("Failed to register Bot commands: %s", exc)

        miniapp_url = self.service.config.bot.resolved_miniapp_url
        try:
            if miniapp_url and miniapp_url.lower().startswith("https://"):
                button: Any = types.BotMenuButton(text="打开控制台", url=miniapp_url)
            else:
                button = types.BotMenuButtonDefault()
            await client(
                functions.bots.SetBotMenuButtonRequest(
                    user_id=types.InputUserEmpty(),
                    button=button,
                )
            )
        except Exception as exc:
            LOG.warning("Failed to configure Bot menu button: %s", exc)

    # ------------------------------------------------------------------
    # Handlers
    # ------------------------------------------------------------------

    def _register_handlers(self, client: TelegramClient) -> None:
        @client.on(events.NewMessage(incoming=True))
        async def _on_message(event: events.NewMessage.Event) -> None:
            try:
                await self._handle_message(event)
            except Exception:
                LOG.exception("Unhandled error in Telegram Bot message handler.")

        @client.on(events.CallbackQuery())
        async def _on_callback(event: events.CallbackQuery.Event) -> None:
            try:
                await self._handle_callback(event)
            except Exception:
                LOG.exception("Unhandled error in Telegram Bot callback handler.")

    def _is_authorized_sender(self, sender_id: int | None) -> bool:
        if not sender_id:
            return False
        allowed = self.service.effective_allowed_user_ids()
        return int(sender_id) in allowed

    async def _handle_message(self, event: events.NewMessage.Event) -> None:
        sender_id = int(event.sender_id or 0)
        text = (event.raw_text or "").strip()

        # /id is always safe to answer so the owner can easily find their User ID during initial setup.
        if text.startswith("/id"):
            authorized = self._is_authorized_sender(sender_id)
            badge = "✅ 已在授权白名单中" if authorized else "⛔ 尚未授权"
            await event.reply(
                f"你的 Telegram User ID：<code>{sender_id}</code>\n状态：{badge}",
                parse_mode="html",
            )
            return

        if not self._is_authorized_sender(sender_id):
            if event.is_private:
                await event.reply(
                    f"⛔ 未授权访问。\n你的 User ID：<code>{sender_id}</code>\n"
                    "如你是管理员，请在 WebUI 登录个人账号或将该 ID 添加到 <code>bot.allowed_user_ids</code>。",
                    parse_mode="html",
                )
            return

        # Commands
        if text.startswith("/"):
            await self._dispatch_command(event, text)
            return

        bot_cfg = self.service.config.bot
        if not bot_cfg.allow_direct_downloads:
            return

        # 1) Direct or forwarded video message
        if event.message and event.message.media and self.service.is_video_message(event.message):
            await self._handle_direct_video(event)
            return

        # 2) Telegram message links (https://t.me/...)
        links = parse_telegram_message_links(text)
        if links:
            await self._handle_telegram_links(event, links)

    async def _dispatch_command(self, event: events.NewMessage.Event, text: str) -> None:
        parts = text.split()
        raw_cmd = parts[0].split("@", 1)[0].lower()
        args = parts[1:]

        if raw_cmd in {"/start", "/help"}:
            await event.reply(
                self._format_welcome_message(),
                parse_mode="html",
                buttons=self._main_buttons(),
            )
            return

        if raw_cmd == "/app":
            miniapp_url = self.service.config.bot.resolved_miniapp_url
            if miniapp_url and miniapp_url.lower().startswith("https://"):
                await event.reply(
                    "📱 点击下方按钮直接打开 <b>Telegram NAS Downloader Mini App</b>：",
                    parse_mode="html",
                    buttons=[[make_webview_button("🚀 打开 Mini App 控制台", miniapp_url)]],
                )
            else:
                await event.reply(
                    "⚠️ 尚未配置有效的 HTTPS Mini App 地址。\n"
                    "Telegram 要求 Mini App 必须通过 <b>HTTPS</b> 访问（例如通过 Cloudflare Tunnel / Nginx / Caddy 反代）。\n"
                    "请在 WebUI「系统设置 → Telegram Bot & Mini App」或环境变量 <code>TELEGRAM_MINIAPP_URL</code> 中填入 <code>https://你的域名/miniapp</code>。",
                    parse_mode="html",
                )
            return

        if raw_cmd == "/status":
            await event.reply(
                self._format_status_message(),
                parse_mode="html",
                buttons=self._status_buttons(),
            )
            return

        if raw_cmd == "/stats":
            await event.reply(self._format_stats_message(), parse_mode="html")
            return

        if raw_cmd == "/chats":
            await event.reply(self._format_chats_message(), parse_mode="html")
            return

        if raw_cmd == "/backfill":
            limit: int | None = None
            if args:
                try:
                    limit = max(1, int(args[0]))
                except ValueError:
                    await event.reply("用法：<code>/backfill 500</code>（正整数消息条数）", parse_mode="html")
                    return
            try:
                bf = await self.service.start_backfill(limit=limit)
                await event.reply(
                    f"📥 已启动历史补抓（每频道最多 <b>{bf['limit']}</b> 条消息，共 <b>{len(bf['chats'])}</b> 个频道）。",
                    parse_mode="html",
                    buttons=[[Button.inline("⏹ 停止补抓", b"act:stopbackfill")]],
                )
            except Exception as exc:
                await event.reply(f"⚠️ 无法启动补抓：{html.escape(str(exc))}", parse_mode="html")
            return

        if raw_cmd == "/stopbackfill":
            await self.service.stop_backfill()
            await event.reply("⏹ 已发送停止补抓信号。")
            return

        if raw_cmd == "/pause":
            await self.service.stop_listener()
            await event.reply("⏸ 已暂停实时监听。", buttons=self._status_buttons())
            return

        if raw_cmd == "/resume":
            try:
                await self.service.start_listener(run_initial_scan=False)
                await event.reply("▶️ 已恢复实时监听。", buttons=self._status_buttons())
            except Exception as exc:
                await event.reply(f"⚠️ 启动监听失败：{html.escape(str(exc))}", parse_mode="html")
            return

        if raw_cmd == "/retry":
            try:
                res = await self.service.retry_all_failed()
                if res.get("total", 0) == 0:
                    await event.reply("✅ 当前没有失败的下载记录。")
                else:
                    await event.reply(f"🔄 已开始批量重试 <b>{res['total']}</b> 条失败下载。", parse_mode="html")
            except Exception as exc:
                await event.reply(f"⚠️ 重试失败：{html.escape(str(exc))}", parse_mode="html")
            return

        if raw_cmd == "/recent":
            await event.reply(self._format_recent_message(), parse_mode="html")
            return

        await event.reply("未识别的命令，发送 /start 查看可用指令与控制面板。")

    async def _handle_callback(self, event: events.CallbackQuery.Event) -> None:
        sender_id = int(event.sender_id or 0)
        if not self._is_authorized_sender(sender_id):
            await event.answer("⛔ 无权操作", alert=True)
            return

        data = (event.data or b"").decode("utf-8", errors="ignore")
        if data == "act:status":
            await event.answer("状态已刷新")
            await event.edit(
                self._format_status_message(),
                parse_mode="html",
                buttons=self._status_buttons(),
            )
            return

        if data == "act:pause":
            await self.service.stop_listener()
            await event.answer("已暂停监听")
            await event.edit(
                self._format_status_message(),
                parse_mode="html",
                buttons=self._status_buttons(),
            )
            return

        if data == "act:resume":
            try:
                await self.service.start_listener(run_initial_scan=False)
                await event.answer("已恢复监听")
                await event.edit(
                    self._format_status_message(),
                    parse_mode="html",
                    buttons=self._status_buttons(),
                )
            except Exception as exc:
                await event.answer(f"启动失败: {exc}", alert=True)
            return

        if data.startswith("act:backfill:"):
            raw_limit = data.split(":")[-1]
            limit = int(raw_limit) if raw_limit.isdigit() else self.service.config.download.history_limit
            try:
                await self.service.start_backfill(limit=limit)
                await event.answer(f"已启动补抓（每频道 {limit} 条）")
                await event.edit(
                    self._format_status_message(),
                    parse_mode="html",
                    buttons=self._status_buttons(),
                )
            except Exception as exc:
                await event.answer(str(exc)[:180], alert=True)
            return

        if data == "act:stopbackfill":
            await self.service.stop_backfill()
            await event.answer("已请求停止补抓")
            return

        if data == "act:retry_failed":
            try:
                res = await self.service.retry_all_failed()
                msg = res.get("message") or f"已开始重试 {res.get('total', 0)} 条失败记录"
                await event.answer(msg[:180])
            except Exception as exc:
                await event.answer(str(exc)[:180], alert=True)
            return

        if data.startswith("retry:"):
            raw_id = data.split(":", 1)[1]
            if not raw_id.isdigit():
                await event.answer("无效记录 ID", alert=True)
                return
            try:
                await self.service.retry_download(int(raw_id))
                await event.answer("🔄 已加入重新下载队列")
            except Exception as exc:
                await event.answer(str(exc)[:180], alert=True)
            return

        await event.answer("未知操作")

    async def _handle_direct_video(self, event: events.NewMessage.Event) -> None:
        message = event.message
        file_obj = getattr(message, "file", None)
        filename = getattr(file_obj, "name", None) or f"video_{message.id}.mp4"
        size = int(getattr(file_obj, "size", 0) or 0)
        size_text = f" ({_format_bytes(size)})" if size else ""

        status_msg = await event.reply(
            f"⏳ 正在通过 MTProto 下载到 NAS：<code>{html.escape(str(filename))}</code>{size_text}",
            parse_mode="html",
        )
        try:
            result = await self.service.download_bot_message(message)
            outcome = result["outcome"]
            if outcome == "done":
                path_text = html.escape(result.get("file_path") or filename)
                await status_msg.edit(
                    f"✅ <b>已保存到 NAS</b>\n文件：<code>{path_text}</code>\n大小：{_format_bytes(result.get('size') or size)}",
                    parse_mode="html",
                )
            elif outcome in {"already_done", "duplicate"}:
                await status_msg.edit("♻️ NAS 中已存在相同视频，已跳过重复下载。")
            elif outcome == "skipped":
                await status_msg.edit(f"⏭️ 已按规则跳过：{html.escape(result.get('error') or '不符合大小限制')}", parse_mode="html")
            else:
                await status_msg.edit(f"❌ 下载失败：{html.escape(result.get('error') or '请查看日志')}", parse_mode="html")
        except Exception as exc:
            await status_msg.edit(f"❌ 下载出错：{html.escape(str(exc))}", parse_mode="html")

    async def _handle_telegram_links(
        self,
        event: events.NewMessage.Event,
        links: list[TelegramMessageRef],
    ) -> None:
        status_msg = await event.reply(
            f"🔗 识别到 <b>{len(links)}</b> 条 Telegram 消息链接，正在拉取视频到 NAS...",
            parse_mode="html",
        )
        try:
            results = await self.service.download_from_links(links)
        except Exception as exc:
            await status_msg.edit(f"❌ 链接下载失败：{html.escape(str(exc))}", parse_mode="html")
            return

        icon_map = {
            "done": "✅",
            "already_done": "♻️",
            "duplicate": "♻️",
            "skipped": "⏭️",
            "ignored": "ℹ️",
            "failed": "❌",
        }
        lines = ["<b>链接下载结果：</b>"]
        for item in results:
            icon = icon_map.get(item["outcome"], "•")
            detail = item.get("detail") or item["outcome"]
            lines.append(f"{icon} <code>{html.escape(item['url'])}</code> — {html.escape(detail)}")
        await status_msg.edit("\n".join(lines), parse_mode="html")

    # ------------------------------------------------------------------
    # Push Notifications
    # ------------------------------------------------------------------

    def notify_download_event(self, payload: dict[str, Any]) -> None:
        if self.state != "running" or self.client is None:
            return
        bot_cfg = self.service.config.bot
        status = payload.get("status")
        source = payload.get("source", "watcher")

        # Direct bot messages already get an edited reply in chat.
        if source == "bot_direct":
            return

        if status == "done" and bot_cfg.notify_on_complete:
            # Avoid flooding during bulk historical backfill; backfill sends a single summary report.
            if self.service.backfill_state.get("running"):
                return
            filename = html.escape(str(payload.get("filename") or "video"))
            chat_title = html.escape(str(payload.get("chat_title") or ""))
            size_text = _format_bytes(int(payload.get("size") or 0))
            speed_bps = float(payload.get("speed_bps") or 0)
            speed_text = f" · {speed_bps / 1024 / 1024:.2f} MB/s" if speed_bps > 0 else ""
            text = (
                f"✅ <b>新视频已归档到 NAS</b>\n"
                f"频道：{chat_title}\n"
                f"文件：<code>{filename}</code>\n"
                f"大小：{size_text}{speed_text}"
            )
            self._schedule_broadcast(text)
            return

        if status == "failed" and bot_cfg.notify_on_failure:
            now = time.monotonic()
            if now - self._last_failure_notify_at < 3.0:
                return
            self._last_failure_notify_at = now
            filename = html.escape(str(payload.get("filename") or f"#{payload.get('message_id')}"))
            chat_title = html.escape(str(payload.get("chat_title") or ""))
            error_text = html.escape(str(payload.get("error") or "未知错误")[:300])
            text = (
                f"❌ <b>视频下载失败</b>\n"
                f"频道：{chat_title}\n"
                f"文件：<code>{filename}</code>\n"
                f"原因：<code>{error_text}</code>"
            )
            record_id = payload.get("record_id")
            buttons = [[Button.inline("🔄 重试下载", f"retry:{record_id}".encode("utf-8"))]] if record_id else None
            self._schedule_broadcast(text, buttons=buttons)

    def notify_backfill_finished(self, summary: dict[str, Any], *, error: str | None = None) -> None:
        if self.state != "running" or self.client is None:
            return
        if not self.service.config.bot.notify_on_backfill:
            return

        if error:
            text = f"❌ <b>历史补抓任务异常终止</b>\n原因：<code>{html.escape(error[:300])}</code>"
            self._schedule_broadcast(text)
            return

        status_label = "已手动停止" if summary.get("cancelled") else "已完成"
        text = (
            f"📥 <b>历史补抓{status_label}</b>\n"
            f"扫描消息：{summary.get('messages_scanned', 0)} 条\n"
            f"发现视频：{summary.get('videos_found', 0)} 个\n"
            f"新下载：<b>{summary.get('downloaded', 0)}</b> 个\n"
            f"已存在/去重：{(summary.get('already_done', 0) + summary.get('duplicate', 0))} 个\n"
            f"跳过：{summary.get('skipped', 0)} 个 · 失败：<b>{summary.get('failed', 0)}</b> 个"
        )
        rows: list[list[Any]] = []
        if summary.get("failed", 0) > 0:
            rows.append([Button.inline("🔄 重试全部失败", b"act:retry_failed")])
        miniapp_url = self.service.config.bot.resolved_miniapp_url
        if miniapp_url and miniapp_url.lower().startswith("https://"):
            rows.append([make_webview_button("📱 在 Mini App 中查看", miniapp_url)])
        self._schedule_broadcast(text, buttons=rows or None)

    async def send_test_notification(self) -> dict[str, Any]:
        if self.state != "running" or self.client is None:
            raise RuntimeError("Telegram Bot 当前未运行，请先启用并确认 Bot Token 有效。")
        targets = sorted(self.service.effective_allowed_user_ids())
        if not targets:
            raise RuntimeError("未找到授权接收人，请先配置 allowed_user_ids 或登录个人 Telegram 账号。")

        sent = 0
        errors: list[str] = []
        text = (
            "🔔 <b>Telegram NAS Downloader 测试推送</b>\n"
            "Bot 通知链路工作正常！你可以在此直接转发视频或发送 <code>t.me</code> 链接下载到 NAS。"
        )
        for uid in targets:
            try:
                await self.client.send_message(
                    uid,
                    text,
                    parse_mode="html",
                    buttons=self._main_buttons(),
                )
                sent += 1
            except Exception as exc:
                errors.append(f"{uid}: {exc}")

        if sent == 0:
            raise RuntimeError(
                "发送失败（请确认你已先在 Telegram 中打开 Bot 并发送过 /start）：" + "; ".join(errors)
            )
        return {"sent": sent, "total": len(targets), "errors": errors}

    def _schedule_broadcast(self, text: str, *, buttons: Any = None) -> None:
        task = asyncio.create_task(self._broadcast(text, buttons=buttons))
        self._notify_tasks.add(task)
        task.add_done_callback(self._notify_tasks.discard)

    async def _broadcast(self, text: str, *, buttons: Any = None) -> None:
        if self.client is None:
            return
        targets = sorted(self.service.effective_allowed_user_ids())
        for uid in targets:
            try:
                await self.client.send_message(uid, text, parse_mode="html", buttons=buttons)
            except Exception as exc:
                LOG.debug("Failed to send Bot notification to %s: %s", uid, exc)

    # ------------------------------------------------------------------
    # Message Formatters & Keyboards
    # ------------------------------------------------------------------

    def _main_buttons(self) -> list[list[Any]]:
        rows: list[list[Any]] = []
        miniapp_url = self.service.config.bot.resolved_miniapp_url
        if miniapp_url and miniapp_url.lower().startswith("https://"):
            rows.append([make_webview_button("📱 打开 Mini App 控制台", miniapp_url)])

        st = self.service.get_status_summary()
        toggle = (
            Button.inline("⏸ 暂停监听", b"act:pause")
            if st["listener_state"] == "listening"
            else Button.inline("▶️ 启动监听", b"act:resume")
        )
        rows.append([Button.inline("📊 运行状态", b"act:status"), toggle])
        rows.append(
            [
                Button.inline("📥 补抓最近 200 条", b"act:backfill:200"),
                Button.inline("🔄 重试失败", b"act:retry_failed"),
            ]
        )
        return rows

    def _status_buttons(self) -> list[list[Any]]:
        st = self.service.get_status_summary()
        rows: list[list[Any]] = []
        miniapp_url = self.service.config.bot.resolved_miniapp_url
        if miniapp_url and miniapp_url.lower().startswith("https://"):
            rows.append([make_webview_button("📱 打开 Mini App", miniapp_url)])
        toggle = (
            Button.inline("⏸ 暂停监听", b"act:pause")
            if st["listener_state"] == "listening"
            else Button.inline("▶️ 启动监听", b"act:resume")
        )
        row2 = [Button.inline("🔄 刷新", b"act:status"), toggle]
        rows.append(row2)
        if st["backfill"].get("running"):
            rows.append([Button.inline("⏹ 停止历史补抓", b"act:stopbackfill")])
        return rows

    def _format_welcome_message(self) -> str:
        st = self.service.get_status_summary()
        listener_map = {"listening": "🟢 监听中", "stopped": "⏸ 已暂停", "starting": "🟡 启动中", "error": "🔴 异常"}
        direct_tip = (
            "\n• 直接<b>转发视频</b>或发送 <code>https://t.me/...</code> 链接，即可通过 MTProto 直下到 NAS（突破 20MB 限制）"
            if self.service.config.bot.allow_direct_downloads
            else ""
        )
        return (
            "🤖 <b>Telegram NAS Downloader 控制台</b>\n\n"
            f"当前监听状态：{listener_map.get(st['listener_state'], st['listener_state'])}（{st['configured_chats_count']} 个频道）\n"
            f"活跃下载：{st['active_count']} 个\n\n"
            "<b>常用操作：</b>\n"
            "• <code>/status</code> 查看实时进度与 NAS 剩余空间\n"
            "• <code>/backfill 500</code> 补抓最近 500 条历史消息\n"
            "• <code>/pause</code> / <code>/resume</code> 暂停或恢复监听\n"
            "• <code>/retry</code> 重试全部失败任务 · <code>/recent</code> 最近记录"
            f"{direct_tip}"
        )

    def _format_status_message(self) -> str:
        ov = self.service.get_overview()
        st = ov["status"]
        stats = ov["stats"]
        disk = ov["disk"]
        counts = stats["counts"]

        conn_map = {
            "authorized": "🟢 已登录",
            "unauthorized": "🟡 待登录",
            "unconfigured": "⚪ 未配置凭据",
            "connecting": "🟡 连接中",
            "error": "🔴 连接异常",
        }
        listener_map = {
            "listening": "🟢 实时监听中",
            "stopped": "⏸ 已暂停",
            "starting": "🟡 启动中",
            "error": "🔴 监听异常",
        }

        me_label = ""
        if st.get("me"):
            me = st["me"]
            me_label = f" ({html.escape(me['display_name'])})"

        lines = [
            "📊 <b>运行状态总览</b>",
            f"个人账号：{conn_map.get(st['connection_state'], st['connection_state'])}{me_label}",
            f"监听状态：{listener_map.get(st['listener_state'], st['listener_state'])} · {st['configured_chats_count']} 个频道",
            f"归档统计：已完成 <b>{counts.get('done', 0)}</b>（{_format_bytes(stats.get('total_done_bytes', 0))}） · 失败 <b>{counts.get('failed', 0)}</b>",
        ]
        if disk.get("total_bytes"):
            lines.append(
                f"NAS 空间：剩余 <b>{_format_bytes(disk['free_bytes'])}</b> / {_format_bytes(disk['total_bytes'])} ({disk['used_percent']}%)"
            )

        active = st.get("active_downloads") or []
        if active:
            lines.append(f"\n⏬ <b>正在下载（{len(active)}）</b>：")
            for item in active[:5]:
                bar = _text_progress_bar(item["percent"])
                spd = item["speed_bps"] / 1024 / 1024
                lines.append(
                    f"• <code>{html.escape(item['filename'][:36])}</code>\n"
                    f"  {bar} {item['percent']}% · {spd:.1f} MB/s"
                )
        else:
            lines.append("\n⏬ 活跃下载：当前空闲")

        bf = st.get("backfill") or {}
        if bf.get("running"):
            p = bf.get("progress") or {}
            lines.append(
                f"\n📥 <b>补抓进行中</b>：{html.escape(p.get('current_chat') or '-')} "
                f"（已扫 {p.get('messages_scanned', 0)} · 新下 {p.get('downloaded', 0)}）"
            )
        return "\n".join(lines)

    def _format_stats_message(self) -> str:
        stats = self.service.store.get_stats()
        c = stats["counts"]
        lines = [
            "📈 <b>NAS 归档统计</b>",
            f"已完成：<b>{c.get('done', 0)}</b> 个（{_format_bytes(stats['total_done_bytes'])}）",
            f"近 24h 新增：<b>{stats['recent_24h_count']}</b> 个（{_format_bytes(stats['recent_24h_bytes'])}）",
            f"失败：{c.get('failed', 0)} · 去重：{c.get('duplicate', 0)} · 跳过：{c.get('skipped', 0)}",
        ]
        by_chat = stats.get("by_chat") or []
        if by_chat:
            lines.append("\n<b>频道空间排行：</b>")
            for row in by_chat[:8]:
                lines.append(
                    f"• {html.escape(row['chat_title'])}：{row['done_count']} 个（{_format_bytes(row['total_bytes'])}）"
                )
        return "\n".join(lines)

    def _format_chats_message(self) -> str:
        chats = self.service.config.download.chats
        if not chats:
            return "当前尚未配置监听频道，可在 WebUI 或 Mini App 中勾选添加。"
        resolved_map = {str(item["input"]): item["title"] for item in self.service.resolved_chats}
        lines = [f"💬 <b>当前监听列表（{len(chats)}）</b>："]
        for ch in chats:
            title = resolved_map.get(str(ch))
            label = f"{html.escape(title)} (<code>{html.escape(str(ch))}</code>)" if title else f"<code>{html.escape(str(ch))}</code>"
            lines.append(f"• {label}")
        return "\n".join(lines)

    def _format_recent_message(self) -> str:
        items = self.service.store.list_downloads(limit=8, offset=0)["items"]
        if not items:
            return "暂无下载记录。"
        icons = {"done": "✅", "failed": "❌", "downloading": "⏬", "duplicate": "♻️", "skipped": "⏭️"}
        lines = ["🕒 <b>最近下载记录</b>："]
        for it in items:
            icon = icons.get(it["status"], "•")
            name = html.escape(it["filename"] or f"#{it['message_id']}")
            lines.append(f"{icon} <code>{name[:42]}</code> · {_format_bytes(it['size'])} ({html.escape(it['chat_title'])})")
        return "\n".join(lines)


def _text_progress_bar(percent: float, width: int = 10) -> str:
    filled = max(0, min(width, round((percent / 100.0) * width)))
    return "█" * filled + "░" * (width - filled)
