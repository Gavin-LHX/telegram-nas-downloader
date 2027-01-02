use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

const ALL_STATUSES: &[&str] = &["done", "downloading", "failed", "duplicate", "skipped"];
const DONE_STATUSES: &[&str] = &["done", "duplicate", "skipped"];

#[derive(Debug, Clone, Serialize)]
pub struct DownloadRecord {
    pub id: i64,
    pub chat_id: i64,
    pub message_id: i32,
    pub media_key: Option<String>,
    pub chat_title: String,
    pub file_path: Option<String>,
    pub filename: String,
    pub size: u64,
    pub status: String,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub file_exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatBreakdown {
    pub chat_id: i64,
    pub chat_title: String,
    pub done_count: i64,
    pub failed_count: i64,
    pub total_count: i64,
    pub total_bytes: u64,
    pub last_updated: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadStats {
    pub counts: BTreeMap<String, i64>,
    pub total_done_bytes: u64,
    pub recent_24h_count: i64,
    pub recent_24h_bytes: u64,
    pub by_chat: Vec<ChatBreakdown>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadsPage {
    pub items: Vec<DownloadRecord>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordedChat {
    pub chat_id: i64,
    pub chat_title: String,
    pub count: i64,
}

pub struct StateStore {
    pub db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl StateStore {
    pub fn open(db_path: &Path) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA busy_timeout=5000;
            PRAGMA cache_size=-1024;
            PRAGMA temp_store=FILE;
            PRAGMA mmap_size=0;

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
            ",
        )?;
        Ok(Self {
            db_path: db_path.to_path_buf(),
            conn: Mutex::new(conn),
        })
    }

    pub fn shrink_memory(&self) {
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute_batch(
                "PRAGMA wal_checkpoint(PASSIVE);
                 PRAGMA shrink_memory;",
            );
        }
    }

    pub fn message_status(&self, chat_id: i64, message_id: i32) -> Option<String> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT status FROM downloads WHERE chat_id = ?1 AND message_id = ?2",
            params![chat_id, message_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn has_finished_message(&self, chat_id: i64, message_id: i32) -> bool {
        self.message_status(chat_id, message_id)
            .map(|s| DONE_STATUSES.contains(&s.as_str()))
            .unwrap_or(false)
    }

    pub fn find_done_media(&self, media_key: Option<&str>) -> Option<(i64, i32, PathBuf)> {
        let key = media_key?;
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT chat_id, message_id, file_path
             FROM downloads
             WHERE media_key = ?1 AND status = 'done' AND file_path IS NOT NULL
             ORDER BY updated_at DESC
             LIMIT 1",
            params![key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i32>(1)?,
                    PathBuf::from(row.get::<_, String>(2)?),
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn mark_started(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        file_path: Option<&Path>,
        size: u64,
    ) {
        self.upsert(
            chat_id,
            message_id,
            media_key,
            chat_title,
            file_path,
            size,
            "downloading",
            None,
        );
    }

    pub fn mark_done(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        file_path: &Path,
        size: u64,
    ) {
        self.upsert(
            chat_id,
            message_id,
            media_key,
            chat_title,
            Some(file_path),
            size,
            "done",
            None,
        );
    }

    pub fn mark_duplicate(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        existing_file_path: &Path,
        size: u64,
    ) {
        self.upsert(
            chat_id,
            message_id,
            media_key,
            chat_title,
            Some(existing_file_path),
            size,
            "duplicate",
            None,
        );
    }

    pub fn mark_skipped(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        reason: &str,
        size: u64,
    ) {
        self.upsert(
            chat_id,
            message_id,
            media_key,
            chat_title,
            None,
            size,
            "skipped",
            Some(reason),
        );
    }

    pub fn mark_failed(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        file_path: Option<&Path>,
        size: u64,
        error: &str,
    ) {
        let truncated: String = error.chars().take(2000).collect();
        self.upsert(
            chat_id,
            message_id,
            media_key,
            chat_title,
            file_path,
            size,
            "failed",
            Some(&truncated),
        );
    }

    pub fn mark_stale_downloading_failed(&self) -> usize {
        let Ok(conn) = self.conn.lock() else {
            return 0;
        };
        conn.execute(
            "UPDATE downloads
             SET status = 'failed',
                 error = COALESCE(error, 'Interrupted before completion'),
                 updated_at = CURRENT_TIMESTAMP
             WHERE status = 'downloading'",
            [],
        )
        .unwrap_or(0)
    }

    pub fn get_stats(&self) -> DownloadStats {
        let mut counts: BTreeMap<String, i64> = ALL_STATUSES
            .iter()
            .map(|s| ((*s).to_string(), 0i64))
            .collect();
        let Ok(conn) = self.conn.lock() else {
            counts.insert("total".into(), 0);
            return DownloadStats {
                counts,
                total_done_bytes: 0,
                recent_24h_count: 0,
                recent_24h_bytes: 0,
                by_chat: Vec::new(),
            };
        };

        let mut total = 0i64;
        if let Ok(mut stmt) = conn.prepare("SELECT status, COUNT(*) FROM downloads GROUP BY status")
            && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        {
            for row in rows.flatten() {
                total += row.1;
                counts.insert(row.0, row.1);
            }
        }
        counts.insert("total".into(), total);

        let total_done_bytes: u64 = conn
            .query_row(
                "SELECT COALESCE(SUM(size), 0) FROM downloads WHERE status = 'done'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as u64;

        let (recent_24h_count, recent_24h_bytes): (i64, u64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size), 0)
                 FROM downloads
                 WHERE status = 'done' AND updated_at >= datetime('now', '-1 day')",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64)),
            )
            .unwrap_or((0, 0));

        let mut by_chat = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT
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
             LIMIT 20",
        ) && let Ok(rows) = stmt.query_map([], |r| {
            Ok(ChatBreakdown {
                chat_id: r.get(0)?,
                chat_title: r.get::<_, String>(1)?,
                done_count: r.get::<_, i64>(2).unwrap_or(0),
                failed_count: r.get::<_, i64>(3).unwrap_or(0),
                total_count: r.get::<_, i64>(4).unwrap_or(0),
                total_bytes: r.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                last_updated: r.get(6)?,
            })
        }) {
            by_chat.extend(rows.flatten());
        }

        DownloadStats {
            counts,
            total_done_bytes,
            recent_24h_count,
            recent_24h_bytes,
            by_chat,
        }
    }

    pub fn list_downloads(
        &self,
        status: Option<&str>,
        chat_id: Option<i64>,
        search: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> DownloadsPage {
        let safe_limit = limit.clamp(1, 200);
        let safe_offset = offset.max(0);

        let Ok(conn) = self.conn.lock() else {
            return DownloadsPage {
                items: Vec::new(),
                total: 0,
                limit: safe_limit,
                offset: safe_offset,
            };
        };

        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(st) = status
            && ALL_STATUSES.contains(&st)
        {
            clauses.push("status = ?".into());
            values.push(rusqlite::types::Value::Text(st.to_string()));
        }
        if let Some(cid) = chat_id {
            clauses.push("chat_id = ?".into());
            values.push(rusqlite::types::Value::Integer(cid));
        }
        if let Some(q) = search.map(str::trim).filter(|s| !s.is_empty()) {
            let like = format!("%{q}%");
            clauses.push(
                "(chat_title LIKE ? OR file_path LIKE ? OR error LIKE ? OR CAST(message_id AS TEXT) LIKE ?)"
                    .into(),
            );
            for _ in 0..4 {
                values.push(rusqlite::types::Value::Text(like.clone()));
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let total: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM downloads {where_sql}"),
                rusqlite::params_from_iter(values.iter()),
                |r| r.get(0),
            )
            .unwrap_or(0);

        let mut page_values = values;
        page_values.push(rusqlite::types::Value::Integer(safe_limit));
        page_values.push(rusqlite::types::Value::Integer(safe_offset));

        let mut items = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                    size, status, error, created_at, updated_at
             FROM downloads
             {where_sql}
             ORDER BY updated_at DESC, id DESC
             LIMIT ? OFFSET ?"
        )) && let Ok(rows) =
            stmt.query_map(rusqlite::params_from_iter(page_values.iter()), row_to_record)
        {
            items.extend(rows.flatten());
        }

        DownloadsPage {
            items,
            total,
            limit: safe_limit,
            offset: safe_offset,
        }
    }

    pub fn get_download(&self, record_id: i64) -> Option<DownloadRecord> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                    size, status, error, created_at, updated_at
             FROM downloads WHERE id = ?1",
            params![record_id],
            row_to_record,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn get_download_by_message(&self, chat_id: i64, message_id: i32) -> Option<DownloadRecord> {
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                    size, status, error, created_at, updated_at
             FROM downloads WHERE chat_id = ?1 AND message_id = ?2",
            params![chat_id, message_id],
            row_to_record,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn list_failed_downloads(&self, limit: i64) -> Vec<DownloadRecord> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                    size, status, error, created_at, updated_at
             FROM downloads
             WHERE status = 'failed'
             ORDER BY updated_at DESC, id DESC
             LIMIT ?1",
        ) && let Ok(rows) = stmt.query_map(params![limit.max(1)], row_to_record)
        {
            out.extend(rows.flatten());
        }
        out
    }

    pub fn delete_download(&self, record_id: i64) -> Option<DownloadRecord> {
        let conn = self.conn.lock().ok()?;
        let rec = conn
            .query_row(
                "SELECT id, chat_id, message_id, media_key, chat_title, file_path,
                        size, status, error, created_at, updated_at
                 FROM downloads WHERE id = ?1",
                params![record_id],
                row_to_record,
            )
            .optional()
            .ok()
            .flatten()?;
        let _ = conn.execute("DELETE FROM downloads WHERE id = ?1", params![record_id]);
        Some(rec)
    }

    pub fn list_done_file_paths(&self) -> Vec<(i64, String)> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, file_path
             FROM downloads
             WHERE status = 'done' AND file_path IS NOT NULL AND file_path != ''",
        ) && let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        {
            out.extend(rows.flatten());
        }
        out
    }

    pub fn delete_downloads_by_ids(&self, ids: &[i64]) -> usize {
        if ids.is_empty() {
            return 0;
        }
        let Ok(mut conn) = self.conn.lock() else {
            return 0;
        };
        let Ok(tx) = conn.transaction() else {
            return 0;
        };
        let mut deleted = 0usize;
        {
            let Ok(mut stmt) = tx.prepare("DELETE FROM downloads WHERE id = ?1") else {
                return 0;
            };
            for &id in ids {
                if let Ok(n) = stmt.execute(params![id]) {
                    deleted += n;
                }
            }
        }
        if tx.commit().is_ok() { deleted } else { 0 }
    }

    pub fn list_recorded_chats(&self) -> Vec<RecordedChat> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT chat_id, COALESCE(MAX(chat_title), CAST(chat_id AS TEXT)) AS chat_title, COUNT(*) AS cnt
             FROM downloads
             GROUP BY chat_id
             ORDER BY cnt DESC, chat_title ASC",
        ) && let Ok(rows) = stmt.query_map([], |r| {
            Ok(RecordedChat {
                chat_id: r.get(0)?,
                chat_title: r.get(1)?,
                count: r.get(2)?,
            })
        }) {
            out.extend(rows.flatten());
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert(
        &self,
        chat_id: i64,
        message_id: i32,
        media_key: Option<&str>,
        chat_title: &str,
        file_path: Option<&Path>,
        size: u64,
        status: &str,
        error: Option<&str>,
    ) {
        let Ok(conn) = self.conn.lock() else {
            return;
        };
        let file_path_str = file_path.map(|p| p.to_string_lossy().into_owned());
        let _ = conn.execute(
            "INSERT INTO downloads (
                chat_id, message_id, media_key, chat_title, file_path, size, status, error
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(chat_id, message_id) DO UPDATE SET
                media_key = excluded.media_key,
                chat_title = excluded.chat_title,
                file_path = excluded.file_path,
                size = excluded.size,
                status = excluded.status,
                error = excluded.error,
                updated_at = CURRENT_TIMESTAMP",
            params![
                chat_id,
                message_id,
                media_key,
                chat_title,
                file_path_str,
                size as i64,
                status,
                error,
            ],
        );
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let chat_id: i64 = row.get(1)?;
    let chat_title: Option<String> = row.get(4)?;
    let file_path: Option<String> = row.get(5)?;
    let (filename, file_exists) = match &file_path {
        Some(fp) => {
            let p = Path::new(fp);
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name, p.is_file())
        }
        None => (String::new(), false),
    };
    Ok(DownloadRecord {
        id: row.get(0)?,
        chat_id,
        message_id: row.get(2)?,
        media_key: row.get(3)?,
        chat_title: chat_title.unwrap_or_else(|| chat_id.to_string()),
        file_path,
        filename,
        size: row.get::<_, i64>(6)?.max(0) as u64,
        status: row.get(7)?,
        error: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        file_exists,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_list_done_file_paths_and_delete_by_ids() {
        let tmp = TempDir::new().unwrap();
        let store = StateStore::open(&tmp.path().join("state.sqlite3")).unwrap();

        let p1 = tmp.path().join("a.mp4");
        let p2 = tmp.path().join("b.mp4");
        let p3 = tmp.path().join("c.mp4");
        store.mark_done(1, 10, Some("m1"), "ChatA", &p1, 100);
        store.mark_done(1, 11, Some("m2"), "ChatA", &p2, 200);
        store.mark_done(1, 12, Some("m3"), "ChatA", Path::new(""), 50);
        store.mark_failed(1, 13, Some("m4"), "ChatA", Some(&p3), 300, "err");
        store.mark_skipped(1, 14, Some("m5"), "ChatA", "keyword filter", 10);

        let done_paths = store.list_done_file_paths();
        assert_eq!(done_paths.len(), 2);
        let paths: Vec<&str> = done_paths.iter().map(|(_, p)| p.as_str()).collect();
        assert!(paths.contains(&p1.to_str().unwrap()));
        assert!(paths.contains(&p2.to_str().unwrap()));

        assert_eq!(store.delete_downloads_by_ids(&[]), 0);
        let first_id = done_paths[0].0;
        let removed = store.delete_downloads_by_ids(&[first_id, 999999]);
        assert_eq!(removed, 1);

        let remaining = store.list_done_file_paths();
        assert_eq!(remaining.len(), 1);
        assert_ne!(remaining[0].0, first_id);
    }
}
