from __future__ import annotations

import asyncio
import json
import logging
import threading
import time
from collections import deque
from typing import Any


class EventHub:
    """Thread-safe async pub/sub hub for Server-Sent Events (SSE)."""

    def __init__(self, *, max_queue_size: int = 200) -> None:
        self._loop: asyncio.AbstractEventLoop | None = None
        self._subscribers: set[asyncio.Queue[tuple[str, dict[str, Any]]]] = set()
        self._lock = threading.RLock()
        self._max_queue_size = max_queue_size

    def attach_loop(self, loop: asyncio.AbstractEventLoop) -> None:
        with self._lock:
            self._loop = loop

    def subscribe(self) -> asyncio.Queue[tuple[str, dict[str, Any]]]:
        queue: asyncio.Queue[tuple[str, dict[str, Any]]] = asyncio.Queue(maxsize=self._max_queue_size)
        with self._lock:
            self._subscribers.add(queue)
        return queue

    def unsubscribe(self, queue: asyncio.Queue[tuple[str, dict[str, Any]]]) -> None:
        with self._lock:
            self._subscribers.discard(queue)

    def publish(self, event_type: str, payload: dict[str, Any]) -> None:
        with self._lock:
            loop = self._loop
            subscribers = list(self._subscribers)

        if not subscribers:
            return

        def _deliver() -> None:
            for queue in subscribers:
                try:
                    if queue.full():
                        try:
                            queue.get_nowait()
                        except asyncio.QueueEmpty:
                            pass
                    queue.put_nowait((event_type, payload))
                except Exception:
                    pass

        if loop and loop.is_running():
            try:
                current = asyncio.get_running_loop()
            except RuntimeError:
                current = None
            if current is loop:
                _deliver()
            else:
                loop.call_soon_threadsafe(_deliver)
        else:
            _deliver()

    @staticmethod
    def encode_sse(event_type: str, payload: dict[str, Any]) -> str:
        data = json.dumps(payload, ensure_ascii=False, default=str)
        return f"event: {event_type}\ndata: {data}\n\n"


class RingBufferLogHandler(logging.Handler):
    """Captures recent log records in memory and forwards them to EventHub."""

    def __init__(self, hub: EventHub, *, capacity: int = 500) -> None:
        super().__init__()
        self._hub = hub
        self._buffer: deque[dict[str, Any]] = deque(maxlen=capacity)
        self._lock = threading.RLock()
        self._seq = 0
        self.setFormatter(logging.Formatter("%(message)s"))

    def emit(self, record: logging.LogRecord) -> None:
        try:
            message = self.format(record)
            with self._lock:
                self._seq += 1
                entry = {
                    "id": self._seq,
                    "timestamp": time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(record.created)),
                    "epoch": round(record.created, 3),
                    "level": record.levelname,
                    "logger": record.name,
                    "message": message,
                }
                self._buffer.append(entry)
            self._hub.publish("log", entry)
        except Exception:
            self.handleError(record)

    def recent(self, *, limit: int = 200, level: str | None = None) -> list[dict[str, Any]]:
        level_upper = level.upper().strip() if level else ""
        min_level = getattr(logging, level_upper, 0) if level_upper and level_upper != "ALL" else 0
        with self._lock:
            items = list(self._buffer)
        if min_level:
            items = [item for item in items if getattr(logging, item["level"], 0) >= min_level]
        safe_limit = max(1, min(500, int(limit)))
        return items[-safe_limit:]
