use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::net::AddrParseError;
use std::path::Path;
use std::sync::Mutex;

use grammers_session::types::{
    ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdateState,
    UpdatesState,
};
use grammers_session::{BoxFuture, Session, SessionData};
use rusqlite::{Connection, OptionalExtension, params};

#[repr(u8)]
enum PeerSubtype {
    UserSelf = 1,
    UserBot = 2,
    UserSelfBot = 3,
    Megagroup = 4,
    Broadcast = 8,
    Gigagroup = 12,
    Community = 16,
}

#[derive(Debug)]
pub enum SessionError {
    Poisoned,
    Sql(rusqlite::Error),
    Addr(AddrParseError),
    InvalidAuthKey(usize),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Poisoned => write!(f, "session mutex poisoned"),
            Self::Sql(e) => write!(f, "sqlite session error: {e}"),
            Self::Addr(e) => write!(f, "invalid dc address: {e}"),
            Self::InvalidAuthKey(n) => write!(f, "invalid auth_key length: {n}"),
        }
    }
}

impl std::error::Error for SessionError {}

impl From<rusqlite::Error> for SessionError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sql(e)
    }
}

impl From<AddrParseError> for SessionError {
    fn from(e: AddrParseError) -> Self {
        Self::Addr(e)
    }
}

struct SessionCache {
    home_dc: i32,
    dc_options: HashMap<i32, DcOption>,
}

/// Low-memory SQLite-backed `grammers_session::Session` using our single bundled `rusqlite`.
pub struct RusqliteSession {
    conn: Mutex<Connection>,
    cache: Mutex<SessionCache>,
    defaults: SessionData,
}

impl RusqliteSession {
    pub fn open(path: &Path) -> Result<Self, SessionError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA busy_timeout=5000;
            PRAGMA cache_size=-512;
            PRAGMA temp_store=FILE;
            PRAGMA mmap_size=0;

            CREATE TABLE IF NOT EXISTS gr_dc_home (
                dc_id INTEGER PRIMARY KEY
            );
            CREATE TABLE IF NOT EXISTS gr_dc_option (
                dc_id INTEGER PRIMARY KEY,
                ipv4 TEXT NOT NULL,
                ipv6 TEXT NOT NULL,
                auth_key BLOB
            );
            CREATE TABLE IF NOT EXISTS gr_peer_info (
                peer_id INTEGER PRIMARY KEY,
                hash INTEGER,
                subtype INTEGER
            );
            CREATE TABLE IF NOT EXISTS gr_update_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                pts INTEGER NOT NULL,
                qts INTEGER NOT NULL,
                date INTEGER NOT NULL,
                seq INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS gr_channel_state (
                peer_id INTEGER PRIMARY KEY,
                pts INTEGER NOT NULL
            );
            ",
        )?;

        let defaults = SessionData::default();
        let home_dc = conn
            .query_row("SELECT dc_id FROM gr_dc_home LIMIT 1", [], |r| {
                r.get::<_, i32>(0)
            })
            .optional()?
            .unwrap_or(defaults.home_dc);

        let mut dc_options = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT dc_id, ipv4, ipv6, auth_key FROM gr_dc_option")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, ipv4_s, ipv6_s, key_opt) = row?;
                let auth_key = match key_opt {
                    None => None,
                    Some(v) => Some(
                        v.try_into()
                            .map_err(|bad: Vec<u8>| SessionError::InvalidAuthKey(bad.len()))?,
                    ),
                };
                dc_options.insert(
                    id,
                    DcOption {
                        id,
                        ipv4: ipv4_s.parse()?,
                        ipv6: ipv6_s.parse()?,
                        auth_key,
                    },
                );
            }
        }

        Ok(Self {
            conn: Mutex::new(conn),
            cache: Mutex::new(SessionCache {
                home_dc,
                dc_options,
            }),
            defaults,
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

    pub fn clear_auth(&self) -> Result<(), SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
        conn.execute_batch(
            "DELETE FROM gr_dc_option;
             DELETE FROM gr_peer_info;
             DELETE FROM gr_update_state;
             DELETE FROM gr_channel_state;",
        )?;
        let mut cache = self.cache.lock().map_err(|_| SessionError::Poisoned)?;
        cache.dc_options.clear();
        Ok(())
    }

    fn peer_sync(&self, peer: PeerId) -> Result<Option<PeerInfo>, SessionError> {
        let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<PeerInfo> {
            let pid: i64 = row.get(0)?;
            let hash: Option<i64> = row.get(1)?;
            let subtype: Option<u8> = row.get::<_, Option<i64>>(2)?.map(|s| s as u8);
            Ok(match peer.kind() {
                PeerKind::User => PeerInfo::User {
                    id: PeerId::user_unchecked(pid).bare_id_unchecked(),
                    auth: hash.map(PeerAuth::from_hash),
                    bot: subtype.map(|s| s & (PeerSubtype::UserBot as u8) != 0),
                    is_self: subtype.map(|s| s & (PeerSubtype::UserSelf as u8) != 0),
                },
                PeerKind::Chat => PeerInfo::Chat {
                    id: peer.bare_id_unchecked(),
                },
                PeerKind::Channel => PeerInfo::Channel {
                    id: peer.bare_id_unchecked(),
                    auth: hash.map(PeerAuth::from_hash),
                    kind: subtype.and_then(|s| {
                        if (s & (PeerSubtype::Gigagroup as u8)) == (PeerSubtype::Gigagroup as u8) {
                            Some(ChannelKind::Gigagroup)
                        } else if s & (PeerSubtype::Broadcast as u8) != 0 {
                            Some(ChannelKind::Broadcast)
                        } else if s & (PeerSubtype::Megagroup as u8) != 0 {
                            Some(ChannelKind::Megagroup)
                        } else if s & (PeerSubtype::Community as u8) != 0 {
                            Some(ChannelKind::Community)
                        } else {
                            None
                        }
                    }),
                },
            })
        };

        let found = if let Some(dialog_id) = peer.bot_api_dialog_id() {
            conn.query_row(
                "SELECT peer_id, hash, subtype FROM gr_peer_info WHERE peer_id = ?1 LIMIT 1",
                params![dialog_id],
                map_row,
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT peer_id, hash, subtype FROM gr_peer_info WHERE (subtype & ?1) != 0 LIMIT 1",
                params![PeerSubtype::UserSelf as i64],
                map_row,
            )
            .optional()?
        };
        Ok(found)
    }

    fn cache_peer_sync(&self, peer: PeerInfo) -> Result<(), SessionError> {
        let merged = if let Some(mut existing) = self.peer_sync(peer.id())? {
            existing.extend_info(&peer);
            existing
        } else {
            peer
        };
        let subtype: Option<i64> = match merged {
            PeerInfo::User { bot, is_self, .. } => {
                match (bot.unwrap_or(false), is_self.unwrap_or(false)) {
                    (true, true) => Some(PeerSubtype::UserSelfBot as i64),
                    (true, false) => Some(PeerSubtype::UserBot as i64),
                    (false, true) => Some(PeerSubtype::UserSelf as i64),
                    (false, false) => None,
                }
            }
            PeerInfo::Chat { .. } => None,
            PeerInfo::Channel { kind, .. } => kind.map(|k| match k {
                ChannelKind::Megagroup => PeerSubtype::Megagroup as i64,
                ChannelKind::Broadcast => PeerSubtype::Broadcast as i64,
                ChannelKind::Gigagroup => PeerSubtype::Gigagroup as i64,
                ChannelKind::Community => PeerSubtype::Community as i64,
            }),
        };

        let peer_id = merged.id().bot_api_dialog_id_unchecked();
        let hash = merged.auth().map(|a| a.hash());
        let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
        conn.execute(
            "INSERT OR REPLACE INTO gr_peer_info (peer_id, hash, subtype) VALUES (?1, ?2, ?3)",
            params![peer_id, hash, subtype],
        )?;
        Ok(())
    }
}

impl Session for RusqliteSession {
    type Error = SessionError;

    fn home_dc_id(&self) -> Result<i32, Self::Error> {
        Ok(self.cache.lock().map_err(|_| SessionError::Poisoned)?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), Self::Error>> {
        let res = (|| -> Result<(), SessionError> {
            self.cache.lock().map_err(|_| SessionError::Poisoned)?.home_dc = dc_id;
            let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
            conn.execute("DELETE FROM gr_dc_home", [])?;
            conn.execute("INSERT INTO gr_dc_home (dc_id) VALUES (?1)", params![dc_id])?;
            Ok(())
        })();
        Box::pin(async move { res })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, Self::Error> {
        let cache = self.cache.lock().map_err(|_| SessionError::Poisoned)?;
        Ok(cache
            .dc_options
            .get(&dc_id)
            .cloned()
            .or_else(|| self.defaults.dc_options.get(&dc_id).cloned()))
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), Self::Error>> {
        let opt = dc_option.clone();
        let res = (|| -> Result<(), SessionError> {
            self.cache
                .lock()
                .map_err(|_| SessionError::Poisoned)?
                .dc_options
                .insert(opt.id, opt.clone());
            let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
            conn.execute(
                "INSERT OR REPLACE INTO gr_dc_option (dc_id, ipv4, ipv6, auth_key) VALUES (?1, ?2, ?3, ?4)",
                params![
                    opt.id,
                    opt.ipv4.to_string(),
                    opt.ipv6.to_string(),
                    opt.auth_key.map(|k| k.to_vec()),
                ],
            )?;
            Ok(())
        })();
        Box::pin(async move { res })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, Self::Error>> {
        let res = self.peer_sync(peer);
        Box::pin(async move { res })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), Self::Error>> {
        let res = self.cache_peer_sync(peer);
        Box::pin(async move { res })
    }

    fn cache_peers(&self, peers: Vec<PeerInfo>) -> BoxFuture<'_, Result<(), Self::Error>> {
        let res = (|| -> Result<(), SessionError> {
            if peers.is_empty() {
                return Ok(());
            }
            let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<(), SessionError> {
                let mut select_stmt = conn.prepare_cached(
                    "SELECT peer_id, hash, subtype FROM gr_peer_info WHERE peer_id = ?1 LIMIT 1",
                )?;
                let mut upsert_stmt = conn.prepare_cached(
                    "INSERT OR REPLACE INTO gr_peer_info (peer_id, hash, subtype) VALUES (?1, ?2, ?3)",
                )?;
                for peer in peers {
                    let pid = peer.id();
                    let dialog_id = pid.bot_api_dialog_id_unchecked();
                    let existing: Option<PeerInfo> = select_stmt
                        .query_row(params![dialog_id], |row| {
                            let raw_pid: i64 = row.get(0)?;
                            let hash: Option<i64> = row.get(1)?;
                            let subtype: Option<u8> =
                                row.get::<_, Option<i64>>(2)?.map(|s| s as u8);
                            Ok(match pid.kind() {
                                PeerKind::User => PeerInfo::User {
                                    id: PeerId::user_unchecked(raw_pid).bare_id_unchecked(),
                                    auth: hash.map(PeerAuth::from_hash),
                                    bot: subtype.map(|s| s & (PeerSubtype::UserBot as u8) != 0),
                                    is_self: subtype
                                        .map(|s| s & (PeerSubtype::UserSelf as u8) != 0),
                                },
                                PeerKind::Chat => PeerInfo::Chat {
                                    id: pid.bare_id_unchecked(),
                                },
                                PeerKind::Channel => PeerInfo::Channel {
                                    id: pid.bare_id_unchecked(),
                                    auth: hash.map(PeerAuth::from_hash),
                                    kind: subtype.and_then(|s| {
                                        if (s & (PeerSubtype::Gigagroup as u8))
                                            == (PeerSubtype::Gigagroup as u8)
                                        {
                                            Some(ChannelKind::Gigagroup)
                                        } else if s & (PeerSubtype::Broadcast as u8) != 0 {
                                            Some(ChannelKind::Broadcast)
                                        } else if s & (PeerSubtype::Megagroup as u8) != 0 {
                                            Some(ChannelKind::Megagroup)
                                        } else if s & (PeerSubtype::Community as u8) != 0 {
                                            Some(ChannelKind::Community)
                                        } else {
                                            None
                                        }
                                    }),
                                },
                            })
                        })
                        .optional()?;
                    let merged = if let Some(mut ex) = existing {
                        ex.extend_info(&peer);
                        ex
                    } else {
                        peer
                    };
                    let subtype: Option<i64> = match merged {
                        PeerInfo::User { bot, is_self, .. } => {
                            match (bot.unwrap_or(false), is_self.unwrap_or(false)) {
                                (true, true) => Some(PeerSubtype::UserSelfBot as i64),
                                (true, false) => Some(PeerSubtype::UserBot as i64),
                                (false, true) => Some(PeerSubtype::UserSelf as i64),
                                (false, false) => None,
                            }
                        }
                        PeerInfo::Chat { .. } => None,
                        PeerInfo::Channel { kind, .. } => kind.map(|k| match k {
                            ChannelKind::Megagroup => PeerSubtype::Megagroup as i64,
                            ChannelKind::Broadcast => PeerSubtype::Broadcast as i64,
                            ChannelKind::Gigagroup => PeerSubtype::Gigagroup as i64,
                            ChannelKind::Community => PeerSubtype::Community as i64,
                        }),
                    };
                    let hash = merged.auth().map(|a| a.hash());
                    upsert_stmt.execute(params![dialog_id, hash, subtype])?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    conn.execute_batch("COMMIT")?;
                    Ok(())
                }
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(e)
                }
            }
        })();
        Box::pin(async move { res })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, Self::Error>> {
        let res = (|| -> Result<UpdatesState, SessionError> {
            let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
            let mut state = conn
                .query_row(
                    "SELECT pts, qts, date, seq FROM gr_update_state WHERE id = 1",
                    [],
                    |r| {
                        Ok(UpdatesState {
                            pts: r.get(0)?,
                            qts: r.get(1)?,
                            date: r.get(2)?,
                            seq: r.get(3)?,
                            channels: Vec::new(),
                        })
                    },
                )
                .optional()?
                .unwrap_or_default();

            let mut stmt = conn.prepare("SELECT peer_id, pts FROM gr_channel_state")?;
            let rows = stmt.query_map([], |r| {
                Ok(ChannelState {
                    id: r.get(0)?,
                    pts: r.get(1)?,
                })
            })?;
            for row in rows {
                state.channels.push(row?);
            }
            Ok(state)
        })();
        Box::pin(async move { res })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), Self::Error>> {
        let res = (|| -> Result<(), SessionError> {
            let conn = self.conn.lock().map_err(|_| SessionError::Poisoned)?;
            match update {
                UpdateState::All(all) => {
                    conn.execute(
                        "INSERT OR REPLACE INTO gr_update_state (id, pts, qts, date, seq) VALUES (1, ?1, ?2, ?3, ?4)",
                        params![all.pts, all.qts, all.date, all.seq],
                    )?;
                    conn.execute("DELETE FROM gr_channel_state", [])?;
                    for ch in all.channels {
                        conn.execute(
                            "INSERT OR REPLACE INTO gr_channel_state (peer_id, pts) VALUES (?1, ?2)",
                            params![ch.id, ch.pts],
                        )?;
                    }
                }
                UpdateState::Primary { pts, date, seq } => {
                    conn.execute(
                        "INSERT INTO gr_update_state (id, pts, qts, date, seq) VALUES (1, ?1, 0, ?2, ?3)
                         ON CONFLICT(id) DO UPDATE SET pts = excluded.pts, date = excluded.date, seq = excluded.seq",
                        params![pts, date, seq],
                    )?;
                }
                UpdateState::Secondary { qts } => {
                    conn.execute(
                        "INSERT INTO gr_update_state (id, pts, qts, date, seq) VALUES (1, 0, ?1, 0, 0)
                         ON CONFLICT(id) DO UPDATE SET qts = excluded.qts",
                        params![qts],
                    )?;
                }
                UpdateState::Channel { id, pts } => {
                    conn.execute(
                        "INSERT OR REPLACE INTO gr_channel_state (peer_id, pts) VALUES (?1, ?2)",
                        params![id, pts],
                    )?;
                }
            }
            Ok(())
        })();
        Box::pin(async move { res })
    }
}
