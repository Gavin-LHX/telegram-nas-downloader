from __future__ import annotations

import asyncio
import errno
import logging
import os
import re
import shutil
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable
from uuid import uuid4

from telethon import TelegramClient, events
from telethon.errors import FloodWaitError
from telethon.tl.custom.message import Message
from telethon.utils import get_peer_id

from .config import AppConfig
from .db import StateStore


LOG = logging.getLogger(__name__)


INVALID_PATH_CHARS = re.compile(r'[<>:"/\\|?*\x00-\x1f]')
MULTISPACE = re.compile(r"\s+")
RESERVED_WINDOWS_NAMES = {
    "CON",
    "PRN",
    "AUX",
    "NUL",
    *(f"COM{index}" for index in range(1, 10)),
    *(f"LPT{index}" for index in range(1, 10)),
}


@dataclass(frozen=True)
class MediaInfo:
    chat_id: int
    chat_title: str
    message_id: int
    media_key: str | None
    filename: str
    extension: str
    size: int


@dataclass
class ActiveDownload:
    key: str
    chat_id: int
    chat_title: str
    message_id: int
    filename: str
    target_path: str
    received_bytes: int
    total_bytes: int
    speed_bps: float
    started_at: float
    updated_at: float

    def to_dict(self) -> dict[str, Any]:
        percent = (
            round(min(100.0, (self.received_bytes / self.total_bytes) * 100.0), 1)
            if self.total_bytes > 0
            else 0.0
        )
        eta_seconds: float | None = None
        if self.speed_bps > 0 and self.total_bytes > self.received_bytes:
            eta_seconds = round((self.total_bytes - self.received_bytes) / self.speed_bps, 1)
        return {
            "key": self.key,
            "chat_id": self.chat_id,
            "chat_title": self.chat_title,
            "message_id": self.message_id,
            "filename": self.filename,
            "target_path": self.target_path,
            "received_bytes": self.received_bytes,
            "total_bytes": self.total_bytes,
            "speed_bps": round(self.speed_bps, 1),
            "percent": percent,
            "eta_seconds": eta_seconds,
            "started_at": self.started_at,
            "updated_at": self.updated_at,
        }


EventCallback = Callable[[str, dict[str, Any]], None]


class TelegramNasDownloader:
    def __init__(
        self,
        config: AppConfig,
        client: TelegramClient,
        store: StateStore,
        *,
        event_callback: EventCallback | None = None,
    ) -> None:
        self.config = config
        self.client = client
        self.store = store
        self.event_callback = event_callback
        self.semaphore = asyncio.Semaphore(config.download.workers)
        self.tasks: set[asyncio.Task[Any]] = set()
        self.chat_entities: list[object] = []
        self.resolved_chats: list[dict[str, Any]] = []
        self.active_downloads: dict[str, ActiveDownload] = {}
        self._event_handler: Callable[..., Any] | None = None
        self._event_builder: events.NewMessage | None = None

    def active_downloads_snapshot(self) -> list[dict[str, Any]]:
        return [item.to_dict() for item in self.active_downloads.values()]

    async def resolve_chats(self, chats: list[str | int] | None = None) -> list[dict[str, Any]]:
        targets = self.config.download.chats if chats is None else chats
        entities: list[object] = []
        resolved: list[dict[str, Any]] = []

        for chat in targets:
            entity = await self.client.get_entity(chat)
            entities.append(entity)
            title = (
                getattr(entity, "title", None)
                or getattr(entity, "username", None)
                or getattr(entity, "first_name", None)
                or str(chat)
            )
            try:
                peer_id = int(get_peer_id(entity))
            except Exception:
                peer_id = int(getattr(entity, "id", 0) or 0)
            username = getattr(entity, "username", None)
            resolved.append(
                {
                    "input": chat,
                    "id": peer_id,
                    "title": str(title),
                    "username": f"@{username}" if username else "",
                }
            )
            LOG.info("Watching chat: %s", title)

        if chats is None:
            self.chat_entities = entities
            self.resolved_chats = resolved
        return resolved

    async def scan_history(
        self,
        limit: int | None = None,
        *,
        chats: list[str | int] | None = None,
        cancel_event: asyncio.Event | None = None,
        progress_callback: Callable[[dict[str, Any]], None] | None = None,
    ) -> dict[str, Any]:
        if chats is not None:
            entities: list[tuple[object, str]] = []
            for chat in chats:
                entity = await self.client.get_entity(chat)
                title = (
                    getattr(entity, "title", None)
                    or getattr(entity, "username", None)
                    or getattr(entity, "first_name", None)
                    or str(chat)
                )
                entities.append((entity, str(title)))
        else:
            if not self.chat_entities:
                await self.resolve_chats()
            entities = [
                (
                    entity,
                    str(
                        getattr(entity, "title", None)
                        or getattr(entity, "username", None)
                        or getattr(entity, "first_name", None)
                        or idx
                    ),
                )
                for idx, entity in enumerate(self.chat_entities)
            ]

        message_limit = self.config.download.history_limit if limit is None else limit
        summary: dict[str, Any] = {
            "total_chats": len(entities),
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
        }
        if message_limit <= 0:
            LOG.info("History scan skipped because limit is 0.")
            return summary

        LOG.info("Scanning up to %s historical messages per chat.", message_limit)
        max_in_flight = max(1, self.config.download.workers)

        def _notify() -> None:
            if progress_callback:
                try:
                    progress_callback(dict(summary))
                except Exception:
                    LOG.debug("Backfill progress callback failed.", exc_info=True)

        async def _consume_done(done_tasks: set[asyncio.Task[str]]) -> None:
            for task in done_tasks:
                try:
                    outcome = task.result()
                except Exception:
                    LOG.exception("Backfill download task failed.")
                    summary["failed"] += 1
                    continue
                if outcome in {"done", "already_done", "duplicate", "skipped", "failed"}:
                    key = "downloaded" if outcome == "done" else outcome
                    summary[key] += 1

        for entity, chat_title in entities:
            if cancel_event and cancel_event.is_set():
                summary["cancelled"] = True
                break

            summary["current_chat"] = chat_title
            _notify()
            in_flight: set[asyncio.Task[str]] = set()
            last_notify = time.monotonic()

            async for message in self.client.iter_messages(entity, limit=message_limit):
                if cancel_event and cancel_event.is_set():
                    summary["cancelled"] = True
                    break

                summary["messages_scanned"] += 1
                if message and message.media and self._looks_like_video(message):
                    summary["videos_found"] += 1
                    task = asyncio.create_task(self.download_message(message))
                    in_flight.add(task)
                    if len(in_flight) >= max_in_flight:
                        done, in_flight = await asyncio.wait(
                            in_flight, return_when=asyncio.FIRST_COMPLETED
                        )
                        await _consume_done(done)
                        _notify()
                        last_notify = time.monotonic()

                now = time.monotonic()
                if now - last_notify >= 0.6:
                    _notify()
                    last_notify = now

            if in_flight:
                done, _ = await asyncio.wait(in_flight)
                await _consume_done(done)

            if summary["cancelled"]:
                break
            summary["completed_chats"] += 1
            _notify()

        _notify()
        return summary

    async def start_listening(self) -> list[dict[str, Any]]:
        self.stop_listening()
        resolved = await self.resolve_chats()
        if not self.chat_entities:
            return resolved

        async def _handler(event: events.NewMessage.Event) -> None:
            task = asyncio.create_task(self.download_message(event.message))
            self.tasks.add(task)
            task.add_done_callback(self._finish_task)

        builder = events.NewMessage(chats=self.chat_entities)
        self.client.add_event_handler(_handler, builder)
        self._event_handler = _handler
        self._event_builder = builder
        LOG.info("Listening for new Telegram video messages across %s chat(s).", len(self.chat_entities))
        return resolved

    def stop_listening(self) -> None:
        if self._event_handler is not None:
            try:
                self.client.remove_event_handler(self._event_handler, self._event_builder)
            except Exception:
                LOG.debug("Error while removing event handler.", exc_info=True)
            self._event_handler = None
            self._event_builder = None

    async def run_forever(self) -> None:
        await self.resolve_chats()
        if self.config.download.scan_on_start:
            await self.scan_history()

        await self.start_listening()
        LOG.info("Listening for new Telegram video messages. Press Ctrl+C to stop.")
        await self.client.run_until_disconnected()

    async def wait_for_background_tasks(self) -> None:
        if self.tasks:
            await asyncio.gather(*self.tasks, return_exceptions=True)

    async def retry_message(self, chat_id: int, message_id: int) -> str:
        message = await self.client.get_messages(chat_id, ids=message_id)
        if not message:
            raise RuntimeError(f"Message {chat_id}/{message_id} was not found on Telegram.")
        return await self.download_message(message, force=True)

    async def download_message(
        self,
        message: Message,
        *,
        force: bool = False,
        chat_title_override: str | None = None,
        source: str = "watcher",
    ) -> str:
        if not message or not message.media:
            return "ignored"
        if not self._looks_like_video(message):
            return "ignored"

        info = await self._media_info(message, chat_title_override=chat_title_override)
        if not force and self.store.has_finished_message(info.chat_id, info.message_id):
            LOG.debug("Already processed %s/%s.", info.chat_id, info.message_id)
            return "already_done"

        skip_reason = self._size_skip_reason(info)
        if skip_reason and not force:
            self.store.mark_skipped(
                chat_id=info.chat_id,
                message_id=info.message_id,
                media_key=info.media_key,
                chat_title=info.chat_title,
                reason=skip_reason,
                size=info.size,
            )
            LOG.info("Skipped %s/%s: %s", info.chat_id, info.message_id, skip_reason)
            self._emit(
                "download",
                {
                    "status": "skipped",
                    "chat_id": info.chat_id,
                    "chat_title": info.chat_title,
                    "message_id": info.message_id,
                    "filename": info.filename,
                    "size": info.size,
                    "error": skip_reason,
                    "source": source,
                },
            )
            return "skipped"

        if self.config.download.dedupe_by_media and not force:
            existing = self.store.find_done_media(info.media_key)
            if existing and Path(existing["file_path"]).exists():
                self.store.mark_duplicate(
                    chat_id=info.chat_id,
                    message_id=info.message_id,
                    media_key=info.media_key,
                    chat_title=info.chat_title,
                    existing_file_path=Path(existing["file_path"]),
                    size=info.size,
                )
                LOG.info(
                    "Skipped duplicate media %s/%s; existing file is %s.",
                    info.chat_id,
                    info.message_id,
                    existing["file_path"],
                )
                self._emit(
                    "download",
                    {
                        "status": "duplicate",
                        "chat_id": info.chat_id,
                        "chat_title": info.chat_title,
                        "message_id": info.message_id,
                        "filename": info.filename,
                        "file_path": str(existing["file_path"]),
                        "size": info.size,
                        "source": source,
                    },
                )
                return "duplicate"

        target_path = self._target_path(message, info)
        if target_path.exists() and not (self.config.download.overwrite or force):
            size = target_path.stat().st_size
            self.store.mark_done(
                chat_id=info.chat_id,
                message_id=info.message_id,
                media_key=info.media_key,
                chat_title=info.chat_title,
                file_path=target_path,
                size=size,
            )
            LOG.info("File already exists, marked done: %s", target_path)
            self._emit(
                "download",
                {
                    "status": "done",
                    "chat_id": info.chat_id,
                    "chat_title": info.chat_title,
                    "message_id": info.message_id,
                    "filename": info.filename,
                    "file_path": str(target_path),
                    "size": size,
                    "source": source,
                },
            )
            return "done"

        async with self.semaphore:
            return await self._download_to_path(
                message,
                info,
                target_path,
                force_overwrite=force,
                source=source,
            )

    async def _download_to_path(
        self,
        message: Message,
        info: MediaInfo,
        target_path: Path,
        *,
        force_overwrite: bool = False,
        source: str = "watcher",
    ) -> str:
        target_path.parent.mkdir(parents=True, exist_ok=True)
        self.config.download.tmp_dir.mkdir(parents=True, exist_ok=True)
        temp_path = self.config.download.tmp_dir / f"{info.chat_id}_{info.message_id}_{uuid4().hex}.download"

        self.store.mark_started(
            chat_id=info.chat_id,
            message_id=info.message_id,
            media_key=info.media_key,
            chat_title=info.chat_title,
            file_path=target_path,
            size=info.size,
        )

        started_at = time.monotonic()
        wall_started = time.time()
        last_log_at = 0.0
        last_emit_at = 0.0
        active_key = f"{info.chat_id}:{info.message_id}"
        active = ActiveDownload(
            key=active_key,
            chat_id=info.chat_id,
            chat_title=info.chat_title,
            message_id=info.message_id,
            filename=info.filename,
            target_path=str(target_path),
            received_bytes=0,
            total_bytes=info.size,
            speed_bps=0.0,
            started_at=wall_started,
            updated_at=wall_started,
        )
        self.active_downloads[active_key] = active
        self._emit("progress", {"active": self.active_downloads_snapshot()})

        def progress(received: int, total: int) -> None:
            nonlocal last_log_at, last_emit_at
            now = time.monotonic()
            elapsed = max(0.001, now - started_at)
            active.received_bytes = int(received)
            if total:
                active.total_bytes = int(total)
            active.speed_bps = received / elapsed
            active.updated_at = time.time()

            if now - last_emit_at >= 0.35 or (total and received >= total):
                last_emit_at = now
                self._emit("progress", {"active": self.active_downloads_snapshot()})

            if now - last_log_at < 30 and received != total:
                return
            last_log_at = now
            total_text = _format_bytes(total) if total else "unknown"
            LOG.info(
                "Downloading %s/%s: %s / %s",
                info.chat_id,
                info.message_id,
                _format_bytes(received),
                total_text,
            )

        try:
            downloaded = await message.download_media(file=str(temp_path), progress_callback=progress)
            downloaded_path = Path(downloaded) if downloaded else temp_path
            if not downloaded_path.exists():
                raise RuntimeError("Telegram returned no downloaded file.")

            if target_path.exists() and (self.config.download.overwrite or force_overwrite):
                target_path.unlink()
            move_downloaded_file(downloaded_path, target_path)

            elapsed = max(0.001, time.monotonic() - started_at)
            size = target_path.stat().st_size
            speed_bps = size / elapsed
            self.store.mark_done(
                chat_id=info.chat_id,
                message_id=info.message_id,
                media_key=info.media_key,
                chat_title=info.chat_title,
                file_path=target_path,
                size=size,
            )
            LOG.info("Saved %s (%s, %.2f MB/s)", target_path, _format_bytes(size), speed_bps / 1024 / 1024)
            record = self.store.get_download_by_message(info.chat_id, info.message_id)
            self._emit(
                "download",
                {
                    "status": "done",
                    "record_id": record["id"] if record else None,
                    "chat_id": info.chat_id,
                    "chat_title": info.chat_title,
                    "message_id": info.message_id,
                    "filename": info.filename,
                    "file_path": str(target_path),
                    "size": size,
                    "speed_bps": round(speed_bps, 1),
                    "source": source,
                },
            )
            return "done"
        except FloodWaitError as exc:
            err_msg = f"Telegram flood wait: retry after {exc.seconds} seconds"
            self.store.mark_failed(
                chat_id=info.chat_id,
                message_id=info.message_id,
                media_key=info.media_key,
                chat_title=info.chat_title,
                file_path=target_path,
                size=info.size,
                error=err_msg,
            )
            LOG.warning("Telegram asked to wait %s seconds; sleeping before continuing.", exc.seconds)
            record = self.store.get_download_by_message(info.chat_id, info.message_id)
            self._emit(
                "download",
                {
                    "status": "failed",
                    "record_id": record["id"] if record else None,
                    "chat_id": info.chat_id,
                    "chat_title": info.chat_title,
                    "message_id": info.message_id,
                    "filename": info.filename,
                    "size": info.size,
                    "error": err_msg,
                    "source": source,
                },
            )
            await asyncio.sleep(exc.seconds)
            return "failed"
        except Exception as exc:
            self.store.mark_failed(
                chat_id=info.chat_id,
                message_id=info.message_id,
                media_key=info.media_key,
                chat_title=info.chat_title,
                file_path=target_path,
                size=info.size,
                error=str(exc),
            )
            LOG.exception("Failed to download %s/%s.", info.chat_id, info.message_id)
            record = self.store.get_download_by_message(info.chat_id, info.message_id)
            self._emit(
                "download",
                {
                    "status": "failed",
                    "record_id": record["id"] if record else None,
                    "chat_id": info.chat_id,
                    "chat_title": info.chat_title,
                    "message_id": info.message_id,
                    "filename": info.filename,
                    "size": info.size,
                    "error": str(exc),
                    "source": source,
                },
            )
            return "failed"
        finally:
            self.active_downloads.pop(active_key, None)
            self._emit("progress", {"active": self.active_downloads_snapshot()})
            if temp_path.exists():
                temp_path.unlink(missing_ok=True)

    async def _media_info(
        self,
        message: Message,
        *,
        chat_title_override: str | None = None,
    ) -> MediaInfo:
        if chat_title_override:
            chat_title = chat_title_override
        else:
            chat = await message.get_chat()
            chat_title = (
                getattr(chat, "title", None)
                or getattr(chat, "username", None)
                or getattr(chat, "first_name", None)
                or str(message.chat_id)
            )
        extension = self._extension(message)
        filename = self._filename(message, extension)
        return MediaInfo(
            chat_id=int(message.chat_id or 0),
            chat_title=str(chat_title),
            message_id=int(message.id),
            media_key=self._media_key(message),
            filename=filename,
            extension=extension,
            size=int(getattr(message.file, "size", 0) or 0),
        )

    def is_video_message(self, message: Message) -> bool:
        if not message or not getattr(message, "media", None):
            return False
        return self._looks_like_video(message)

    def _target_path(self, message: Message, info: MediaInfo) -> Path:
        safe_chat_title = safe_path_segment(info.chat_title)
        safe_filename = safe_path_segment(info.filename)
        relative = self.config.download.layout.format(
            chat_id=info.chat_id,
            chat_title=safe_chat_title,
            message_id=info.message_id,
            date=message.date,
            filename=safe_filename,
            ext=info.extension,
        )
        target = (self.config.download.destination / relative).resolve()
        destination = self.config.download.destination.resolve()
        try:
            target.relative_to(destination)
        except ValueError as exc:
            raise ValueError(f"Resolved target path escapes destination: {target}") from exc
        return target

    def _looks_like_video(self, message: Message) -> bool:
        file = getattr(message, "file", None)
        mime_type = str(getattr(file, "mime_type", "") or "").lower()
        if mime_type.startswith("video/"):
            return True

        extension = self._extension(message)
        if extension in self.config.download.video_extensions:
            return True

        return bool(getattr(message, "video", None))

    def _extension(self, message: Message) -> str:
        file = getattr(message, "file", None)
        raw = str(getattr(file, "ext", "") or "")
        if not raw:
            name = str(getattr(file, "name", "") or "")
            raw = Path(name).suffix
        extension = raw.lower().strip()
        if not extension:
            return ".mp4"
        return extension if extension.startswith(".") else f".{extension}"

    def _filename(self, message: Message, extension: str) -> str:
        file = getattr(message, "file", None)
        name = str(getattr(file, "name", "") or "").strip()
        if not name:
            return f"{message.id}{extension}"
        if not Path(name).suffix:
            return f"{name}{extension}"
        return name

    def _media_key(self, message: Message) -> str | None:
        media = getattr(message, "media", None)
        document = getattr(media, "document", None)
        if document is not None:
            return f"document:{document.id}"
        photo = getattr(media, "photo", None)
        if photo is not None:
            return f"photo:{photo.id}"
        return None

    def _size_skip_reason(self, info: MediaInfo) -> str | None:
        if self.config.download.min_bytes and info.size and info.size < self.config.download.min_bytes:
            return f"smaller than min_bytes ({info.size} < {self.config.download.min_bytes})"
        if self.config.download.max_bytes and info.size and info.size > self.config.download.max_bytes:
            return f"larger than max_bytes ({info.size} > {self.config.download.max_bytes})"
        return None

    def _finish_task(self, task: asyncio.Task[Any]) -> None:
        self.tasks.discard(task)
        try:
            task.result()
        except Exception:
            LOG.exception("Background download task failed.")

    def _emit(self, event_type: str, payload: dict[str, Any]) -> None:
        if not self.event_callback:
            return
        try:
            self.event_callback(event_type, payload)
        except Exception:
            LOG.debug("Event callback failed for %s.", event_type, exc_info=True)


def safe_path_segment(value: str, fallback: str = "untitled") -> str:
    sanitized = INVALID_PATH_CHARS.sub("_", value)
    sanitized = MULTISPACE.sub(" ", sanitized).strip(" .")
    if not sanitized:
        sanitized = fallback
    if sanitized.upper() in RESERVED_WINDOWS_NAMES:
        sanitized = f"_{sanitized}"
    return sanitized[:160]


def move_downloaded_file(downloaded_path: Path, target_path: Path) -> None:
    try:
        os.replace(downloaded_path, target_path)
    except OSError as exc:
        if exc.errno != errno.EXDEV:
            raise
        LOG.warning(
            "Temporary path and target path are on different filesystems; copying %s to %s.",
            downloaded_path,
            target_path,
        )
        shutil.move(str(downloaded_path), str(target_path))


def _format_bytes(value: int) -> str:
    size = float(value)
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if size < 1024 or unit == "TB":
            return f"{size:.1f} {unit}" if unit != "B" else f"{int(size)} B"
        size /= 1024
    return f"{value} B"
