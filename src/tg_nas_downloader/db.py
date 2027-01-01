from __future__ import annotations

import sqlite3
import threading
from pathlib import Path
from typing import Any


DONE_STATUSES = {"done", "duplicate", "skipped"}
ALL_STATUSES = {"done", "downloading", "failed", "duplicate", "skipped"}


class StateStore:
    def __init__(self, db_path: Path) -> None:
        self.db_path = db_path
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.RLock()
        self.conn = sqlite3.connect(self.db_path, check_same_thread=False)
        self.conn.row_factory = sqlite3.Row
        self._init_schema()

    def close(self) -> None:
        with self._lock:
            self.conn.close()

    def message_status(self, chat_id: int, message_id: int) -> str | None:
        with self._lock:
            row = self.conn.execute(
                "SELECT status FROM downloads WHERE chat_id = ? AND message_id = ?",
                (chat_id, message_id),
            ).fetchone()
            return str(row["status"]) if row else None

    def has_finished_message(self, chat_id: int, message_id: int) -> bool:
        status = self.message_status(chat_id, message_id)
        return status in DONE_STATUSES

    def find_done_media(self, media_key: str | None) -> sqlite3.Row | None:
        if not media_key:
            return None
        with self._lock:
            return self.conn.execute(
                """
                SELECT chat_id, message_id, file_path
                FROM downloads
                WHERE media_key = ? AND status = 'done' AND file_path IS NOT NULL
                ORDER BY updated_at DESC
                LIMIT 1
                """,
                (media_key,),
            ).fetchone()

    def mark_started(
        self,
        *,
        chat_id: int,
        message_id: int,
        media_key: str | None,
        chat_title: str,
        file_path: Path | None,
        size: int,
    ) -> None:
        self._upsert(
            chat_id=chat_id,
            message_id=message_id,
            media_key=media_key,
            chat_title=chat_title,
            file_path=file_path,
            size=size,
            status="downloading",
            error=None,
        )

    def mark_done(
        self,
        *,
        chat_id: int,
        message_id: int,
        media_key: str | None,
        chat_title: str,
        file_path: Path,
        size: int,
    ) -> None:
        self._upsert(
            chat_id=chat_id,
            message_id=message_id,
            media_key=media_key,
            chat_title=chat_title,
            file_path=file_path,
            size=size,
            status="done",
            error=None,
        )

    def mark_duplicate(
        self,
        *,
        chat_id: int,
        message_id: int,
        media_key: str | None,
        chat_title: str,
        existing_file_path: Path,
        size: int,
    ) -> None:
        self._upsert(
            chat_id=chat_id,
            message_id=message_id,
            media_key=media_key,
            chat_title=chat_title,
            file_path=existing_file_path,
            size=size,
            status="duplicate",
            error=None,
        )

    def mark_skipped(
        self,
        *,
        chat_id: int,
        message_id: int,
        media_key: str | None,
        chat_title: str,
        reason: str,
        size: int,
    ) -> None:
        self._upsert(
            chat_id=chat_id,
            message_id=message_id,
            media_key=media_key,
            chat_title=chat_title,
            file_path=None,
            size=size,
            status="skipped",
            error=reason,
        )

    def mark_failed(
        self,
        *,
        chat_id: int,
        message_id: int,
        media_key: str | None,
        chat_title: str,
        file_path: Path | None,
        size: int,
        error: str,
    ) -> None:
        self._upsert(
            chat_id=chat_id,
            message_id=message_id,
            media_key=media_key,
            chat_title=chat_title,
            file_path=file_path,
            size=size,
            status="failed",
            error=error[:2000],
        )

    def mark_stale_downloading_failed(self) -> int:
        with self._lock:
            cursor = self.conn.execute(
                """
                UPDATE downloads
                SET status = 'failed',
                    error = COALESCE(error, 'Interrupted before completion'),
                    updated_at = CURRENT_TIMESTAMP
                WHERE status = 'downloading'
                """
            )
            self.conn.commit()
            return int(cursor.rowcount)

    def get_stats(self) -> dict[str, Any]:
        with self._lock:
            counts = {status: 0 for status in ALL_STATUSES}
            total = 0
            for row in self.conn.execute(
                "SELECT status, COUNT(*) AS cnt FROM downloads GROUP BY status"
            ).fetchall():
                status = str(row["status"])
                cnt = int(row["cnt"])
                counts[status] = cnt
                total += cnt
            counts["total"] = total

            bytes_row = self.conn.execute(
                "SELECT COALESCE(SUM(size), 0) AS total_bytes FROM downloads WHERE status = 'done'"
            ).fetchone()
            total_done_bytes = int(bytes_row["total_bytes"]) if bytes_row else 0

            recent_row = self.conn.execute(
                """
                SELECT COUNT(*) AS cnt, COALESCE(SUM(size), 0) AS total_bytes
                FROM downloads
                WHERE status = 'done' AND updated_at >= datetime('now', '-1 day')
                """
            ).fetchone()
            recent_24h_count = int(recent_row["cnt"]) if recent_row else 0
            recent_24h_bytes = int(recent_row["total_bytes"]) if recent_row else 0

            chat_rows = self.conn.execute(
                """
                SELECT
                    chat_id,
                    COALESCE(MAX(chat_title), CAST(chat_id AS TEXT)) AS chat_title,
                    SUM(CASE WHEN status = 'done' THEN 1 ELSE 0 END) AS done_count,
                    SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END) AS failed_count,
                    COUNT(*) AS total_count,
                    COALESCE(SUM(CASE WHEN status = 'done' THEN size ELSE 0 END), 0) AS total_bytes,
                    MAX(updated_at) AS last_updated
                FROM downloads
                GROUP BY chat_id
                ORDER BY total_bytes DESC, done_count DESC
                LIMIT 20
                """
            ).fetchall()

            by_chat = [
                {
                    "chat_id": int(row["chat_id"]),
                    "chat_title": str(row["chat_title"] or row["chat_id"]),
                    "done_count": int(row["done_count"] or 0),
                    "failed_count": int(row["failed_count"] or 0),
                    "total_count": int(row["total_count"] or 0),
                    "total_bytes": int(row["total_bytes"] or 0),
                    "last_updated": row["last_updated"],
                }
                for row in chat_rows
            ]

            return {
                "counts": counts,
                "total_done_bytes": total_done_bytes,
                "recent_24h_count": recent_24h_count,
                "recent_24h_bytes": recent_24h_bytes,
                "by_chat": by_chat,
            }

    def list_downloads(
        self,
        *,
        status: str | None = None,
        chat_id: int | None = None,
        search: str | None = None,
        limit: int = 50,
        offset: int = 0,
    ) -> dict[str, Any]:
        clauses: list[str] = []
        params: list[Any] = []

        if status and status in ALL_STATUSES:
            clauses.append("status = ?")
            params.append(status)
        if chat_id is not None:
            clauses.append("chat_id = ?")
            params.append(chat_id)
        if search and search.strip():
            like = f"%{search.strip()}%"
            clauses.append(
                "(chat_title LIKE ? OR file_path LIKE ? OR error LIKE ? OR CAST(message_id AS TEXT) LIKE ?)"
            )
            params.extend([like, like, like, like])

        where = f"WHERE {' AND '.join(clauses)}" if clauses else ""
        safe_limit = max(1, min(200, int(limit)))
        safe_offset = max(0, int(offset))

        with self._lock:
            total_row = self.conn.execute(
                f"SELECT COUNT(*) AS cnt FROM downloads {where}",
                params,
            ).fetchone()
            total = int(total_row["cnt"]) if total_row else 0

            rows = self.conn.execute(
                f"""
                SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                       size, status, error, created_at, updated_at
                FROM downloads
                {where}
                ORDER BY updated_at DESC, id DESC
                LIMIT ? OFFSET ?
                """,
                [*params, safe_limit, safe_offset],
            ).fetchall()

        return {
            "items": [self._row_to_dict(row) for row in rows],
            "total": total,
            "limit": safe_limit,
            "offset": safe_offset,
        }

    def get_download(self, record_id: int) -> dict[str, Any] | None:
        with self._lock:
            row = self.conn.execute(
                """
                SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                       size, status, error, created_at, updated_at
                FROM downloads
                WHERE id = ?
                """,
                (record_id,),
            ).fetchone()
        return self._row_to_dict(row) if row else None

    def get_download_by_message(self, chat_id: int, message_id: int) -> dict[str, Any] | None:
        with self._lock:
            row = self.conn.execute(
                """
                SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                       size, status, error, created_at, updated_at
                FROM downloads
                WHERE chat_id = ? AND message_id = ?
                """,
                (chat_id, message_id),
            ).fetchone()
        return self._row_to_dict(row) if row else None

    def list_failed_downloads(self, limit: int = 500) -> list[dict[str, Any]]:
        with self._lock:
            rows = self.conn.execute(
                """
                SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                       size, status, error, created_at, updated_at
                FROM downloads
                WHERE status = 'failed'
                ORDER BY updated_at DESC, id DESC
                LIMIT ?
                """,
                (max(1, limit),),
            ).fetchall()
        return [self._row_to_dict(row) for row in rows]

    def delete_download(self, record_id: int) -> dict[str, Any] | None:
        with self._lock:
            row = self.conn.execute(
                """
                SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                       size, status, error, created_at, updated_at
                FROM downloads
                WHERE id = ?
                """,
                (record_id,),
            ).fetchone()
            if not row:
                return None
            record = self._row_to_dict(row)
            self.conn.execute("DELETE FROM downloads WHERE id = ?", (record_id,))
            self.conn.commit()
            return record

    def list_recorded_chats(self) -> list[dict[str, Any]]:
        with self._lock:
            rows = self.conn.execute(
                """
                SELECT chat_id, COALESCE(MAX(chat_title), CAST(chat_id AS TEXT)) AS chat_title,
                       COUNT(*) AS count
                FROM downloads
                GROUP BY chat_id
                ORDER BY count DESC, chat_title ASC
                """
            ).fetchall()
        return [
            {
                "chat_id": int(row["chat_id"]),
                "chat_title": str(row["chat_title"]),
                "count": int(row["count"]),
            }
            for row in rows
        ]

    def _row_to_dict(self, row: sqlite3.Row) -> dict[str, Any]:
        file_path = row["file_path"]
        exists = False
        filename = ""
        if file_path:
            path_obj = Path(file_path)
            filename = path_obj.name
            try:
                exists = path_obj.is_file()
            except OSError:
                exists = False
        return {
            "id": int(row["id"]),
            "chat_id": int(row["chat_id"]),
            "message_id": int(row["message_id"]),
            "media_key": row["media_key"],
            "chat_title": row["chat_title"] or str(row["chat_id"]),
            "file_path": file_path,
            "filename": filename,
            "size": int(row["size"] or 0),
            "status": str(row["status"]),
            "error": row["error"],
            "created_at": row["created_at"],
            "updated_at": row["updated_at"],
            "file_exists": exists,
        }

    def _init_schema(self) -> None:
        with self._lock:
            self.conn.execute("PRAGMA journal_mode=WAL;")
            self.conn.execute("PRAGMA synchronous=NORMAL;")
            self.conn.execute("PRAGMA busy_timeout=5000;")
            self.conn.execute("PRAGMA cache_size=-1024;")
            self.conn.execute("PRAGMA temp_store=FILE;")
            self.conn.execute("PRAGMA mmap_size=0;")
            self.conn.executescript(
                """
                CREATE TABLE IF NOT EXISTS downloads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    chat_id INTEGER NOT NULL,
                    message_id INTEGER NOT NULL,
                    media_key TEXT,
                    chat_title TEXT,
                    file_path TEXT,
                    size INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    error TEXT,
                    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(chat_id, message_id)
                );

                CREATE INDEX IF NOT EXISTS idx_downloads_media_key
                ON downloads(media_key);

                CREATE INDEX IF NOT EXISTS idx_downloads_status
                ON downloads(status);
                """
            )
            self.conn.commit()

    def _upsert(self, **values: Any) -> None:
        file_path = values["file_path"]
        file_path_text = str(file_path) if file_path is not None else None
        with self._lock:
            self.conn.execute(
                """
                INSERT INTO downloads (
                    chat_id, message_id, media_key, chat_title, file_path, size, status, error
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(chat_id, message_id) DO UPDATE SET
                    media_key = excluded.media_key,
                    chat_title = excluded.chat_title,
                    file_path = excluded.file_path,
                    size = excluded.size,
                    status = excluded.status,
                    error = excluded.error,
                    updated_at = CURRENT_TIMESTAMP
                """,
                (
                    values["chat_id"],
                    values["message_id"],
                    values["media_key"],
                    values["chat_title"],
                    file_path_text,
                    values["size"],
                    values["status"],
                    values["error"],
                ),
            )
            self.conn.commit()
