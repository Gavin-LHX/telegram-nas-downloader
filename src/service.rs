use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use grammers_client::client::{LoginToken, PasswordToken};
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_client::{Client, SignInError};
use grammers_mtsender::{
    ConnectionParams, InvocationError, SenderPool, SenderPoolHandle, UpdatesConfiguration,
};
use grammers_session::Session;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use qrcode::QrCode;
use qrcode::render::svg;
use serde::Serialize;
use serde_json::{Value, json};
use serde_yaml_ng::Value as YamlValue;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{error, info, warn};

use crate::auth::{WebAuthManager, verify_telegram_init_data_default};
use crate::bot::{
    TelegramBotController, TelegramMessageRef, TelegramPeerTarget, parse_telegram_message_links,
};
use crate::config::{
    AppConfig, ChatTarget, DEFAULT_VIDEO_EXTENSIONS, is_bot_token_from_env,
    is_emby_api_key_from_env, is_env_placeholder, is_web_password_from_env, load_config,
    load_raw_config_yaml, normalize_chat_targets, parse_i64_list_str, parse_keywords_str,
    save_raw_config_yaml, validate_layout,
};
use crate::db::StateStore;
use crate::downloader::{
    self, ActiveDownload, ActiveMap, DownloadEventSink, DownloadOutcome, download_message,
    is_video_message, unix_now_f64,
};
use crate::events::{EventHub, LogRingBuffer};
use crate::network::{
    ProxyBridge, ProxyTestResult, parse_proxy_url, redact_proxy_url, test_proxy_connectivity,
};
use crate::postprocess::{send_webhook, trigger_emby_refresh};
use crate::session::RusqliteSession;
use crate::xray::{XrayStatus, build_vless_outbound, read_xray_status, write_xray_config};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct ServiceError {
    pub status_code: u16,
    pub message: String,
}

impl ServiceError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            message: msg.into(),
        }
    }
    pub fn new(status_code: u16, msg: impl Into<String>) -> Self {
        Self {
            status_code,
            message: msg.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UserProfile {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    pub display_name: String,
    pub username: String,
    pub phone_masked: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedChat {
    pub input: ChatTarget,
    #[serde(skip_serializing)]
    pub input_str: String,
    pub id: i64,
    pub title: String,
    pub username: String,
    #[serde(skip_serializing)]
    pub peer_ref: PeerRef,
}

#[derive(Debug, Clone, Serialize)]
pub struct DialogEntry {
    pub id: i64,
    pub name: String,
    pub username: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub unread_count: i32,
    pub participants_count: Option<i32>,
    #[serde(skip_serializing)]
    pub peer_ref: PeerRef,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrState {
    pub status: String,
    pub svg: Option<String>,
    pub expires_at: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskUsage {
    pub path: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessMemory {
    pub rss_bytes: u64,
    pub hwm_bytes: u64,
    pub anon_bytes: u64,
}

pub fn read_process_memory() -> Option<ProcessMemory> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/status").ok()?;
        let parse_kb = |prefix: &str| -> u64 {
            text.lines()
                .find_map(|l| l.strip_prefix(prefix))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        let rss_bytes = parse_kb("VmRSS:");
        let hwm_bytes = parse_kb("VmHWM:");
        let anon_bytes = parse_kb("RssAnon:");
        if rss_bytes == 0 && hwm_bytes == 0 {
            return None;
        }
        Some(ProcessMemory {
            rss_bytes,
            hwm_bytes,
            anon_bytes,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    fn disarm(mut self) -> JoinHandle<()> {
        self.0.take().expect("handle already disarmed")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

struct UserRuntime {
    client: Client,
    pool_handle: SenderPoolHandle,
    session: Arc<RusqliteSession>,
    pool_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
    watcher_task: Option<JoinHandle<()>>,
    _proxy_bridge: ProxyBridge,
}

struct RuntimeMeta {
    connection_state: String,
    connection_error: Option<String>,
    me: Option<UserProfile>,
    listener_state: String,
    listener_error: Option<String>,
    resolved_chats: Vec<ResolvedChat>,
    watched_peer_ids: HashSet<i64>,
    listening_enabled: bool,
    awaiting_2fa: bool,
    qr_state: QrState,
    backfill_state: Value,
    retry_failed_state: Value,
    dialogs_cache: Vec<DialogEntry>,
    dialogs_fetched_at: Option<Instant>,
}

struct PendingLogin {
    login_token: Option<LoginToken>,
    password_token: Option<PasswordToken>,
    phone: Option<String>,
    qr_task: Option<JoinHandle<()>>,
}

pub struct DownloaderService {
    pub config_path: PathBuf,
    config: RwLock<AppConfig>,
    store: RwLock<Arc<StateStore>>,
    auto_start_override: Option<bool>,
    started_at: Instant,
    pub hub: Arc<EventHub>,
    pub log_buffer: Arc<LogRingBuffer>,
    pub auth: Arc<WebAuthManager>,
    pub bot: Arc<TelegramBotController>,
    semaphore: RwLock<Arc<Semaphore>>,
    active_downloads: ActiveMap,
    lifecycle_lock: AsyncMutex<()>,
    user_runtime: AsyncMutex<Option<UserRuntime>>,
    user_client_ref: RwLock<Option<(Client, Arc<RusqliteSession>)>>,
    meta: RwLock<RuntimeMeta>,
    login_state: AsyncMutex<PendingLogin>,
    backfill_cancel: RwLock<Option<Arc<AtomicBool>>>,
    backfill_running: AtomicBool,
    retry_running: AtomicBool,
    hygiene_task: Mutex<Option<JoinHandle<()>>>,
}

impl DownloaderService {
    pub fn new(
        config_path: PathBuf,
        auto_start_override: Option<bool>,
        hub: Arc<EventHub>,
        log_buffer: Arc<LogRingBuffer>,
    ) -> Result<Arc<Self>, crate::config::ConfigError> {
        let cfg = load_config(&config_path, true)?;
        let store = Arc::new(
            StateStore::open(&cfg.state.db)
                .map_err(|e| crate::config::ConfigError(format!("Failed to open state DB: {e}")))?,
        );
        let stale = store.mark_stale_downloading_failed();
        if stale > 0 {
            info!("Marked {} interrupted download(s) as failed on startup.", stale);
        }
        let auth = Arc::new(WebAuthManager::new(cfg.web.password.clone()));
        let sem = Arc::new(Semaphore::new(cfg.download.workers.max(1)));

        Ok(Arc::new(Self {
            config_path,
            config: RwLock::new(cfg),
            store: RwLock::new(store),
            auto_start_override,
            started_at: Instant::now(),
            hub,
            log_buffer,
            auth,
            bot: Arc::new(TelegramBotController::new()),
            semaphore: RwLock::new(sem),
            active_downloads: Arc::new(Mutex::new(HashMap::new())),
            lifecycle_lock: AsyncMutex::new(()),
            user_runtime: AsyncMutex::new(None),
            user_client_ref: RwLock::new(None),
            meta: RwLock::new(RuntimeMeta {
                connection_state: "unconfigured".into(),
                connection_error: None,
                me: None,
                listener_state: "stopped".into(),
                listener_error: None,
                resolved_chats: Vec::new(),
                watched_peer_ids: HashSet::new(),
                listening_enabled: false,
                awaiting_2fa: false,
                qr_state: QrState {
                    status: "idle".into(),
                    svg: None,
                    expires_at: None,
                    error: None,
                },
                backfill_state: json!({
                    "running": false,
                    "started_at": null,
                    "finished_at": null,
                    "limit": 0,
                    "chats": [],
                    "progress": {},
                    "error": null,
                }),
                retry_failed_state: json!({
                    "running": false,
                    "total": 0,
                    "processed": 0,
                    "succeeded": 0,
                    "failed": 0,
                    "error": null,
                }),
                dialogs_cache: Vec::new(),
                dialogs_fetched_at: None,
            }),
            login_state: AsyncMutex::new(PendingLogin {
                login_token: None,
                password_token: None,
                phone: None,
                qr_task: None,
            }),
            backfill_cancel: RwLock::new(None),
            backfill_running: AtomicBool::new(false),
            retry_running: AtomicBool::new(false),
            hygiene_task: Mutex::new(None),
        }))
    }

    pub fn config(&self) -> AppConfig {
        self.config.read().unwrap().clone()
    }

    pub fn store(&self) -> Arc<StateStore> {
        Arc::clone(&self.store.read().unwrap())
    }

    pub fn semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.semaphore.read().unwrap())
    }

    pub fn connection_state(&self) -> String {
        self.meta.read().unwrap().connection_state.clone()
    }

    pub fn listener_state(&self) -> String {
        self.meta.read().unwrap().listener_state.clone()
    }

    pub fn is_backfill_running(&self) -> bool {
        self.backfill_running.load(Ordering::Relaxed)
    }

    pub fn resolved_chats_snapshot(&self) -> Vec<ResolvedChat> {
        self.meta.read().unwrap().resolved_chats.clone()
    }

    pub fn effective_allowed_user_ids(&self) -> HashSet<i64> {
        let cfg = self.config();
        if !cfg.bot.allowed_user_ids.is_empty() {
            return cfg.bot.allowed_user_ids.into_iter().collect();
        }
        if let Some(me) = self.meta.read().unwrap().me.as_ref() {
            let mut set = HashSet::new();
            set.insert(me.id);
            return set;
        }
        HashSet::new()
    }

    pub fn is_video_message(&self, msg: &grammers_client::message::Message) -> bool {
        let cfg = self.config();
        is_video_message(msg, &cfg.download.video_extensions)
    }

    fn should_auto_start(&self) -> bool {
        self.auto_start_override
            .unwrap_or_else(|| self.config().web.auto_start_listener)
    }

    pub fn event_sink(self: &Arc<Self>) -> DownloadEventSink {
        let svc = Arc::clone(self);
        Arc::new(move |event_type: &str, payload: Value| {
            svc.hub.publish_json(event_type, &payload);
            if event_type == "download" {
                svc.hub.publish("stats", &svc.store().get_stats());
                svc.bot.notify_download_event(Arc::clone(&svc), &payload);
            }
        })
    }

    // ------------------------------------------------------------------
    // Startup / Shutdown
    // ------------------------------------------------------------------

    pub fn spawn_background_startup(self: &Arc<Self>) {
        info!("Starting Telegram NAS Downloader WebUI v{} (Rust)", APP_VERSION);
        let svc1 = Arc::clone(self);
        tokio::spawn(async move {
            let auto_start = svc1.should_auto_start();
            let _ = svc1.connect_telegram(auto_start).await;
        });
        let svc2 = Arc::clone(self);
        tokio::spawn(async move {
            let _ = svc2.bot.start(Arc::clone(&svc2)).await;
            svc2.publish_status();
        });
        self.spawn_memory_hygiene();
    }

    pub fn spawn_memory_hygiene(self: &Arc<Self>) {
        let svc3 = Arc::clone(self);
        let hygiene = tokio::spawn(async move {
            let mut ticks: u64 = 0;
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.tick().await; // skip immediate tick
            loop {
                interval.tick().await;
                ticks += 1;
                svc3.run_memory_hygiene(ticks.is_multiple_of(6)).await;
            }
        });
        if let Ok(mut guard) = self.hygiene_task.lock()
            && let Some(prev) = guard.replace(hygiene)
        {
            prev.abort();
        }
    }

    pub async fn run_memory_hygiene(&self, log_summary: bool) {
        self.store().shrink_memory();
        let is_idle = !self.backfill_running.load(Ordering::Relaxed)
            && !self.retry_running.load(Ordering::Relaxed)
            && self
                .active_downloads
                .lock()
                .map(|m| m.is_empty())
                .unwrap_or(false);

        {
            let rt_guard = self.user_runtime.lock().await;
            if let Some(rt) = rt_guard.as_ref() {
                rt.session.shrink_memory();
                if is_idle {
                    let home_dc = rt.session.home_dc_id().unwrap_or(2);
                    for dc in 1..=5 {
                        if dc != home_dc {
                            let _ = rt.pool_handle.disconnect_from_dc(dc);
                        }
                    }
                }
            }
        }
        self.bot.run_memory_hygiene(is_idle).await;

        {
            let mut m = self.meta.write().unwrap();
            if m.dialogs_fetched_at
                .map(|t| t.elapsed() >= Duration::from_secs(60))
                .unwrap_or(false)
                && !m.dialogs_cache.is_empty()
            {
                m.dialogs_cache.clear();
                m.dialogs_cache.shrink_to_fit();
            }
        }

        if log_summary && let Some(mem) = read_process_memory() {
            info!(
                "Memory check: RSS={:.1} MB, HWM={:.1} MB, Anon={:.1} MB (idle={})",
                mem.rss_bytes as f64 / 1024.0 / 1024.0,
                mem.hwm_bytes as f64 / 1024.0 / 1024.0,
                mem.anon_bytes as f64 / 1024.0 / 1024.0,
                is_idle
            );
        }
    }

    pub async fn trigger_memory_gc(&self) -> Value {
        let before = read_process_memory();
        self.run_memory_hygiene(true).await;
        let after = read_process_memory();
        json!({
            "ok": true,
            "before": before,
            "after": after,
        })
    }

    pub async fn shutdown(self: &Arc<Self>) {
        info!("Shutting down Telegram NAS Downloader.");
        if let Ok(mut guard) = self.hygiene_task.lock()
            && let Some(h) = guard.take()
        {
            h.abort();
        }
        self.stop_backfill();
        self.cancel_qr_task().await;
        self.bot.stop().await;
        let _lock = self.lifecycle_lock.lock().await;
        self.teardown_user_runtime().await;
    }

    async fn teardown_user_runtime(&self) {
        if let Ok(mut ref_g) = self.user_client_ref.write() {
            *ref_g = None;
        }
        let mut rt_guard = self.user_runtime.lock().await;
        if let Some(rt) = rt_guard.take() {
            rt.updates_task.abort();
            if let Some(wt) = rt.watcher_task {
                wt.abort();
            }
            rt.client.disconnect();
            rt.pool_task.abort();
            let _ = rt.session;
        }
        let mut m = self.meta.write().unwrap();
        m.listener_state = "stopped".into();
        m.listener_error = None;
        m.listening_enabled = false;
        m.resolved_chats.clear();
        m.watched_peer_ids.clear();
    }

    pub async fn connect_telegram(self: &Arc<Self>, auto_start: bool) -> Value {
        let _lock = self.lifecycle_lock.lock().await;
        self.teardown_user_runtime().await;

        let cfg = self.config();
        if !cfg.has_telegram_credentials() {
            {
                let mut m = self.meta.write().unwrap();
                m.connection_state = "unconfigured".into();
                m.connection_error = None;
                m.me = None;
            }
            self.publish_status();
            return self.get_status_summary();
        }

        {
            let mut m = self.meta.write().unwrap();
            m.connection_state = "connecting".into();
            m.connection_error = None;
        }
        self.publish_status();

        let connect_result: Result<(UserRuntime, bool), String> = async {
            let proxy_bridge = ProxyBridge::start(cfg.network.proxy_url.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            if let Some(ref p) = cfg.network.proxy_url {
                info!("Connecting to Telegram via proxy: {}", redact_proxy_url(Some(p)));
            } else {
                info!("Connecting to Telegram directly (no proxy).");
            }

            let session = Arc::new(
                RusqliteSession::open(&cfg.telegram.session)
                    .map_err(|e| format!("Failed to open Telegram session: {e}"))?,
            );
            let params = ConnectionParams {
                proxy_url: proxy_bridge.effective_socks5_url.clone(),
                updates_channel_capacity: NonZeroUsize::new(32).unwrap(),
                ..Default::default()
            };

            let pool = SenderPool::with_configuration(
                Arc::clone(&session),
                cfg.telegram.api_id,
                params,
            );
            let pool_handle = pool.handle.thin.clone();
            let client = Client::new(pool.handle);
            let updates_rx = pool.updates;
            let runner = pool.runner;
            let pool_guard = AbortOnDrop::new(tokio::spawn(async move {
                runner.run().await;
            }));

            let authorized = tokio::time::timeout(Duration::from_secs(20), client.is_authorized())
                .await
                .map_err(|_| "连接 Telegram 服务器超时，请检查网络或代理设置。".to_string())?
                .map_err(|e| format!("连接 Telegram 失败: {e}"))?;

            let (updates_task, watcher_task) = if authorized {
                let (u, w) = self.spawn_user_updates_loop(&client, updates_rx).await?;
                (u, Some(w))
            } else {
                // Keep updates_rx alive in a drain task until login succeeds, or re-attach on login.
                let mut rx = updates_rx;
                (
                    tokio::spawn(async move {
                        while rx.recv().await.is_some() {}
                    }),
                    None,
                )
            };

            Ok((
                UserRuntime {
                    client,
                    pool_handle,
                    session,
                    pool_task: pool_guard.disarm(),
                    updates_task,
                    watcher_task,
                    _proxy_bridge: proxy_bridge,
                },
                authorized,
            ))
        }
        .await;

        match connect_result {
            Ok((rt, authorized)) => {
                let client = rt.client.clone();
                let session = Arc::clone(&rt.session);
                *self.user_runtime.lock().await = Some(rt);
                *self.user_client_ref.write().unwrap() = Some((client.clone(), session));

                if authorized {
                    if let Err(e) = self.on_authorized_locked(&client, auto_start).await {
                        let mut m = self.meta.write().unwrap();
                        m.connection_state = "error".into();
                        m.connection_error = Some(e);
                    }
                } else {
                    let mut m = self.meta.write().unwrap();
                    m.connection_state = "unauthorized".into();
                    m.me = None;
                    m.listener_state = "stopped".into();
                    info!("Connected to Telegram. Login is required via WebUI or CLI.");
                }
            }
            Err(err) => {
                error!("Failed to connect to Telegram: {}", err);
                self.teardown_user_runtime().await;
                let mut m = self.meta.write().unwrap();
                m.connection_state = "error".into();
                m.connection_error = Some(err);
                m.me = None;
            }
        }

        self.publish_status();
        self.get_status_summary()
    }

    async fn spawn_user_updates_loop(
        self: &Arc<Self>,
        client: &Client,
        updates_rx: tokio::sync::mpsc::Receiver<grammers_session::updates::UpdatesLike>,
    ) -> Result<(JoinHandle<()>, JoinHandle<()>), String> {
        let mut stream = client
            .stream_updates(updates_rx, UpdatesConfiguration { catch_up: false })
            .await
            .map_err(|e| format!("Failed to initialize update stream: {e}"))?;

        // Bounded lightweight queue storing ONLY (chat_id, message_id, peer_ref) — 24 bytes each.
        // Avoids pinning hundreds of full Message + PeerMap objects in RAM during channel bursts
        // and fetches a fresh file_reference when a download worker picks up the item.
        let (queue_tx, mut queue_rx) = tokio::sync::mpsc::channel::<(i64, i32, Option<PeerRef>)>(128);

        let svc_w = Arc::clone(self);
        let cli_w = client.clone();
        let watcher_task = tokio::spawn(async move {
            let mut in_flight = JoinSet::new();
            while let Some((cid, msg_id, peer_hint)) = queue_rx.recv().await {
                while in_flight.try_join_next().is_some() {}
                let max_in_flight = svc_w.config().download.workers.max(1);
                while in_flight.len() >= max_in_flight {
                    if in_flight.join_next().await.is_none() {
                        break;
                    }
                }
                let svc_c = Arc::clone(&svc_w);
                let cli_c = cli_w.clone();
                in_flight.spawn(async move {
                    let peer_ref = match peer_hint {
                        Some(p) => p,
                        None => match svc_c.peer_ref_for_chat_id(&cli_c, cid).await {
                            Ok(p) => p,
                            Err(e) => {
                                warn!("Unable to resolve watched chat {}: {}", cid, e);
                                return;
                            }
                        },
                    };
                    let fresh_msg = match cli_c.get_messages_by_id(peer_ref, &[msg_id]).await {
                        Ok(mut list) => list.pop().flatten(),
                        Err(e) => {
                            warn!("Failed to fetch watched message {}/{}: {}", cid, msg_id, e);
                            return;
                        }
                    };
                    let Some(msg) = fresh_msg else {
                        return;
                    };
                    let cfg = svc_c.config();
                    let store = svc_c.store();
                    let sem = svc_c.semaphore();
                    let sink = svc_c.event_sink();
                    let _ = download_message(
                        &cli_c,
                        &cfg,
                        &store,
                        &sem,
                        &svc_c.active_downloads,
                        Some(&sink),
                        &msg,
                        Some(peer_ref),
                        false,
                        None,
                        "watcher",
                    )
                    .await;
                });
            }
            in_flight.abort_all();
        });

        let svc = Arc::clone(self);
        let updates_task = tokio::spawn(async move {
            loop {
                match stream.next().await {
                    Ok(Update::NewMessage(msg)) => {
                        let cid = msg.peer_id().bot_api_dialog_id().unwrap_or(0);
                        let (enabled, watched, peer_hint) = {
                            let m = svc.meta.read().unwrap();
                            let hint = m
                                .resolved_chats
                                .iter()
                                .find(|c| c.id == cid)
                                .map(|c| c.peer_ref);
                            (m.listening_enabled, m.watched_peer_ids.contains(&cid), hint)
                        };
                        if !enabled || !watched {
                            continue;
                        }
                        if !is_video_message(&msg, &svc.config().download.video_extensions) {
                            continue;
                        }
                        if queue_tx.try_send((cid, msg.id(), peer_hint)).is_err() {
                            warn!(
                                "Live watcher queue full (128 pending videos); skipped {}/{} (use backfill to catch up).",
                                cid,
                                msg.id()
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(InvocationError::Dropped(_)) => break,
                    Err(err) => {
                        warn!("Telegram update stream transient error: {}", err);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        });

        Ok((updates_task, watcher_task))
    }

    async fn on_authorized_locked(
        self: &Arc<Self>,
        client: &Client,
        auto_start: bool,
    ) -> Result<(), String> {
        let me = client
            .get_me()
            .await
            .map_err(|e| format!("获取 Telegram 账号信息失败: {e}"))?;
        let profile = serialize_user(&me);
        info!(
            "Telegram authorized as {} (@{})",
            profile.display_name,
            if profile.username.is_empty() {
                "no_username"
            } else {
                &profile.username
            }
        );
        {
            let mut m = self.meta.write().unwrap();
            m.me = Some(profile);
            m.connection_state = "authorized".into();
            m.connection_error = None;
            m.awaiting_2fa = false;
        }
        {
            let mut ls = self.login_state.lock().await;
            ls.login_token = None;
            ls.password_token = None;
            ls.phone = None;
        }

        let cfg = self.config();
        if auto_start && !cfg.download.chats.is_empty() {
            let _ = self
                .start_listener_locked(client, cfg.download.scan_on_start)
                .await;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Listener Controls & Chat Resolution
    // ------------------------------------------------------------------

    pub async fn start_listener(
        self: &Arc<Self>,
        run_initial_scan: bool,
    ) -> Result<Value, ServiceError> {
        let _lock = self.lifecycle_lock.lock().await;
        let client = self.require_authorized_client()?;
        if self.config().download.chats.is_empty() {
            return Err(ServiceError::bad_request(
                "请先在「频道与群组」中选择至少一个要监听的群组或频道。",
            ));
        }
        self.start_listener_locked(&client, run_initial_scan).await;
        self.publish_status();
        Ok(self.get_status_summary())
    }

    async fn start_listener_locked(self: &Arc<Self>, client: &Client, run_initial_scan: bool) {
        {
            let mut m = self.meta.write().unwrap();
            m.listener_state = "starting".into();
            m.listener_error = None;
        }
        self.publish_status();

        let cfg = self.config();
        match self.resolve_targets(client, &cfg.download.chats).await {
            Ok(resolved) => {
                let ids: HashSet<i64> = resolved.iter().map(|r| r.id).collect();
                for r in &resolved {
                    info!("Watching chat: {} ({})", r.title, r.id);
                }
                {
                    let mut m = self.meta.write().unwrap();
                    m.resolved_chats = resolved;
                    m.watched_peer_ids = ids;
                    m.listening_enabled = true;
                    m.listener_state = "listening".into();
                    m.listener_error = None;
                }
                if run_initial_scan && cfg.download.history_limit > 0 {
                    let _ = self.spawn_backfill(cfg.download.history_limit, None);
                }
            }
            Err(err) => {
                error!("Failed to start listener: {}", err);
                let mut m = self.meta.write().unwrap();
                m.listener_state = "error".into();
                m.listener_error = Some(err);
                m.listening_enabled = false;
            }
        }
    }

    pub async fn stop_listener(self: &Arc<Self>) -> Value {
        let _lock = self.lifecycle_lock.lock().await;
        {
            let mut m = self.meta.write().unwrap();
            m.listening_enabled = false;
            m.listener_state = "stopped".into();
            m.listener_error = None;
            m.resolved_chats.clear();
            m.watched_peer_ids.clear();
        }
        info!("Paused Telegram message listener.");
        self.publish_status();
        self.get_status_summary()
    }

    pub async fn reload_listener(self: &Arc<Self>) -> Result<Value, ServiceError> {
        let _lock = self.lifecycle_lock.lock().await;
        let client = self.require_authorized_client()?;
        if self.config().download.chats.is_empty() {
            let mut m = self.meta.write().unwrap();
            m.listening_enabled = false;
            m.listener_state = "stopped".into();
            m.listener_error = None;
            m.resolved_chats.clear();
            m.watched_peer_ids.clear();
        } else {
            self.start_listener_locked(&client, false).await;
        }
        self.publish_status();
        Ok(self.get_status_summary())
    }

    pub async fn resolve_targets(
        &self,
        client: &Client,
        targets: &[ChatTarget],
    ) -> Result<Vec<ResolvedChat>, String> {
        let mut by_id: HashMap<i64, DialogEntry> = HashMap::new();
        let mut loaded_dialogs = false;

        let mut resolved = Vec::new();
        for target in targets {
            match target {
                ChatTarget::Username(raw) => {
                    let uname = raw.trim().trim_start_matches('@');
                    let peer = client
                        .resolve_username(uname)
                        .await
                        .map_err(|e| format!("解析 @{uname} 失败: {e}"))?
                        .ok_or_else(|| format!("未找到频道或用户: @{uname}"))?;
                    let peer_ref = peer
                        .to_ref()
                        .await
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("无法获取 @{uname} 的访问凭证"))?;
                    let id = peer.id().bot_api_dialog_id().unwrap_or(0);
                    let title = peer
                        .name()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(uname)
                        .to_string();
                    let username = peer
                        .username()
                        .map(|u| format!("@{u}"))
                        .unwrap_or_default();
                    resolved.push(ResolvedChat {
                        input: target.clone(),
                        input_str: target.as_display(),
                        id,
                        title,
                        username,
                        peer_ref,
                    });
                }
                ChatTarget::Id(dialog_id) => {
                    if !loaded_dialogs {
                        let dialogs = self.fetch_dialogs_raw(client, 300).await.unwrap_or_default();
                        for d in dialogs {
                            by_id.insert(d.id, d);
                        }
                        loaded_dialogs = true;
                    }
                    if let Some(d) = by_id.get(dialog_id) {
                        resolved.push(ResolvedChat {
                            input: target.clone(),
                            input_str: target.as_display(),
                            id: d.id,
                            title: d.name.clone(),
                            username: d.username.clone(),
                            peer_ref: d.peer_ref,
                        });
                    } else if let Some(pid) = PeerId::from_bot_api_dialog_id(*dialog_id) {
                        let session = self
                            .user_client_ref
                            .read()
                            .unwrap()
                            .as_ref()
                            .map(|(_, s)| Arc::clone(s));
                        let peer_ref = match session {
                            Some(s) => s
                                .peer_ref(pid)
                                .await
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| pid.to_ambient_ref()),
                            None => pid.to_ambient_ref(),
                        };
                        let peer = client
                            .resolve_peer(peer_ref)
                            .await
                            .map_err(|e| format!("无法访问频道 {dialog_id}: {e}"))?;
                        let pref = peer
                            .to_ref()
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or(peer_ref);
                        resolved.push(ResolvedChat {
                            input: target.clone(),
                            input_str: target.as_display(),
                            id: *dialog_id,
                            title: peer
                                .name()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| dialog_id.to_string()),
                            username: peer
                                .username()
                                .map(|u| format!("@{u}"))
                                .unwrap_or_default(),
                            peer_ref: pref,
                        });
                    } else {
                        return Err(format!("无效的 Telegram 频道 ID: {dialog_id}"));
                    }
                }
            }
        }
        Ok(resolved)
    }

    // ------------------------------------------------------------------
    // Web Login (Phone + Code + 2FA, and QR Code)
    // ------------------------------------------------------------------

    async fn ensure_connected_for_login(self: &Arc<Self>) -> Result<Client, ServiceError> {
        if !self.config().has_telegram_credentials() {
            return Err(ServiceError::bad_request(
                "请先在设置中填写有效的 Telegram API ID 和 API Hash。",
            ));
        }
        if let Some((cli, _)) = self.user_client_ref.read().unwrap().clone() {
            return Ok(cli);
        }
        self.connect_telegram(false).await;
        if let Some((cli, _)) = self.user_client_ref.read().unwrap().clone() {
            return Ok(cli);
        }
        let detail = self
            .meta
            .read()
            .unwrap()
            .connection_error
            .clone()
            .unwrap_or_else(|| "无法连接到 Telegram 服务器，请检查网络或代理设置。".into());
        Err(ServiceError::new(502, detail))
    }

    pub async fn send_login_code(self: &Arc<Self>, phone: &str) -> Result<Value, ServiceError> {
        let cleaned = phone.trim();
        if cleaned.is_empty() {
            return Err(ServiceError::bad_request(
                "请输入完整的国际格式手机号（例如 +8613800138000）。",
            ));
        }
        self.cancel_qr_task().await;
        let client = self.ensure_connected_for_login().await?;
        let api_hash = self.config().telegram.api_hash;

        if client.is_authorized().await.unwrap_or(false) {
            self.connect_telegram(self.should_auto_start()).await;
            return Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }));
        }

        let token = client
            .request_login_code(cleaned, &api_hash)
            .await
            .map_err(|e| match &e {
                InvocationError::Rpc(rpc) if rpc.code == 420 => ServiceError::new(
                    429,
                    format!(
                        "请求过于频繁，Telegram 要求等待 {} 秒后再试。",
                        rpc.value.unwrap_or(60)
                    ),
                ),
                InvocationError::Rpc(rpc) if rpc.name.contains("PHONE_NUMBER_INVALID") => {
                    ServiceError::bad_request("手机号格式无效，请包含国家区号（如 +86...）。")
                }
                _ => ServiceError::new(502, format!("发送验证码失败: {e}")),
            })?;

        let masked = mask_phone(cleaned);
        {
            let mut ls = self.login_state.lock().await;
            ls.login_token = Some(token);
            ls.password_token = None;
            ls.phone = Some(cleaned.to_string());
        }
        self.meta.write().unwrap().awaiting_2fa = false;
        info!("Sent Telegram login code to {}", masked);

        Ok(json!({
            "status": "code_sent",
            "phone": masked,
            "code_type": "TelegramApp",
        }))
    }

    pub async fn verify_login_code(self: &Arc<Self>, code: &str) -> Result<Value, ServiceError> {
        let cleaned = code.trim().replace(['-', ' '], "");
        if cleaned.is_empty() {
            return Err(ServiceError::bad_request("请输入验证码。"));
        }
        let client = self.ensure_connected_for_login().await?;
        let token = {
            let ls = self.login_state.lock().await;
            if ls.login_token.is_none() {
                return Err(ServiceError::bad_request("请先发送验证码。"));
            }
            // Borrow inside lock? `sign_in` takes `&LoginToken` and is async, so hold lock cleanly.
            None::<()>
        };
        let _ = token;

        let sign_res = {
            let ls = self.login_state.lock().await;
            let lt = ls
                .login_token
                .as_ref()
                .ok_or_else(|| ServiceError::bad_request("请先发送验证码。"))?;
            client.sign_in(lt, &cleaned).await
        };

        match sign_res {
            Ok(_) => {
                // Reconnect so the authorized update stream attaches cleanly.
                self.connect_telegram(self.should_auto_start()).await;
                Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }))
            }
            Err(SignInError::PasswordRequired(pw_token)) => {
                self.login_state.lock().await.password_token = Some(pw_token);
                self.meta.write().unwrap().awaiting_2fa = true;
                Ok(json!({ "status": "password_required" }))
            }
            Err(SignInError::InvalidCode) => Err(ServiceError::bad_request("验证码不正确或已过期，请重新输入。")),
            Err(SignInError::SignUpRequired) => {
                Err(ServiceError::bad_request("该手机号尚未注册 Telegram，请先在官方客户端注册。"))
            }
            Err(err) => Err(ServiceError::bad_request(format!("登录验证失败: {err}"))),
        }
    }

    pub async fn verify_login_password(
        self: &Arc<Self>,
        password: &str,
    ) -> Result<Value, ServiceError> {
        if password.is_empty() {
            return Err(ServiceError::bad_request("请输入两步验证（2FA）密码。"));
        }
        let client = self.ensure_connected_for_login().await?;
        let pw_token = {
            let mut ls = self.login_state.lock().await;
            ls.password_token.take()
        };
        let pw_token = match pw_token {
            Some(t) => t,
            None => {
                let raw = client
                    .invoke(&tl::functions::account::GetPassword {})
                    .await
                    .map_err(|e| ServiceError::bad_request(format!("获取 2FA 参数失败: {e}")))?;
                PasswordToken::new(raw.into())
            }
        };

        match client.check_password(pw_token, password.as_bytes()).await {
            Ok(_) => {
                {
                    let mut m = self.meta.write().unwrap();
                    m.awaiting_2fa = false;
                    m.qr_state = QrState {
                        status: "authorized".into(),
                        svg: None,
                        expires_at: None,
                        error: None,
                    };
                }
                self.connect_telegram(self.should_auto_start()).await;
                Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }))
            }
            Err(SignInError::InvalidPassword(retry_token)) => {
                self.login_state.lock().await.password_token = Some(retry_token);
                Err(ServiceError::bad_request("两步验证密码不正确。"))
            }
            Err(err) => Err(ServiceError::bad_request(format!("两步验证失败: {err}"))),
        }
    }

    pub async fn start_qr_login(self: &Arc<Self>) -> Result<Value, ServiceError> {
        self.cancel_qr_task().await;
        let client = self.ensure_connected_for_login().await?;
        if client.is_authorized().await.unwrap_or(false) {
            self.connect_telegram(self.should_auto_start()).await;
            return Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }));
        }

        let cfg = self.config();
        let req = tl::functions::auth::ExportLoginToken {
            api_id: cfg.telegram.api_id,
            api_hash: cfg.telegram.api_hash.clone(),
            except_ids: Vec::new(),
        };

        let resp = client
            .invoke(&req)
            .await
            .map_err(|e| ServiceError::new(502, format!("生成登录二维码失败: {e}")))?;

        match resp {
            tl::enums::auth::LoginToken::Success(_) => {
                self.connect_telegram(self.should_auto_start()).await;
                Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }))
            }
            tl::enums::auth::LoginToken::Token(tok) => {
                let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&tok.token);
                let url = format!("tg://login?token={encoded}");
                let svg_str = render_qr_svg(&url)?;
                let qr = QrState {
                    status: "pending".into(),
                    svg: Some(svg_str),
                    expires_at: Some(tok.expires as f64),
                    error: None,
                };
                self.meta.write().unwrap().qr_state = qr.clone();

                let svc = Arc::clone(self);
                let cli = client.clone();
                let api_id = cfg.telegram.api_id;
                let api_hash = cfg.telegram.api_hash.clone();
                let task = tokio::spawn(async move {
                    poll_qr_login(svc, cli, api_id, api_hash, tok.expires as i64).await;
                });
                self.login_state.lock().await.qr_task = Some(task);
                Ok(serde_json::to_value(qr).unwrap())
            }
            tl::enums::auth::LoginToken::MigrateTo(mig) => {
                self.import_qr_token(&client, mig.dc_id, mig.token).await?;
                self.connect_telegram(self.should_auto_start()).await;
                Ok(json!({ "status": "authorized", "me": self.meta.read().unwrap().me }))
            }
        }
    }

    async fn import_qr_token(
        &self,
        client: &Client,
        dc_id: i32,
        token: Vec<u8>,
    ) -> Result<(), ServiceError> {
        let pair = self.user_client_ref.read().unwrap().clone();
        if let Some((_, session)) = pair {
            let _ = session.set_home_dc_id(dc_id).await;
        }
        client
            .invoke_in_dc(dc_id, &tl::functions::auth::ImportLoginToken { token })
            .await
            .map_err(|e| ServiceError::bad_request(format!("扫码迁移 DC 失败: {e}")))?;
        Ok(())
    }

    pub fn get_qr_status(&self) -> Value {
        let m = self.meta.read().unwrap();
        if m.connection_state == "authorized" {
            return json!({
                "status": "authorized",
                "svg": null,
                "expires_at": null,
                "error": null,
                "me": m.me,
            });
        }
        serde_json::to_value(&m.qr_state).unwrap()
    }

    async fn cancel_qr_task(&self) {
        if let Some(t) = self.login_state.lock().await.qr_task.take() {
            t.abort();
        }
        self.meta.write().unwrap().qr_state = QrState {
            status: "idle".into(),
            svg: None,
            expires_at: None,
            error: None,
        };
    }

    pub async fn logout_telegram(self: &Arc<Self>) -> Value {
        self.cancel_qr_task().await;
        let _lock = self.lifecycle_lock.lock().await;
        let pair = self.user_client_ref.read().unwrap().clone();
        if let Some((client, session)) = pair {
            let _ = client.sign_out().await;
            let _ = session.clear_auth();
        }
        self.teardown_user_runtime().await;
        {
            let mut m = self.meta.write().unwrap();
            m.me = None;
            m.dialogs_cache.clear();
            m.dialogs_fetched_at = None;
            m.connection_state = if self.config().has_telegram_credentials() {
                "unauthorized".into()
            } else {
                "unconfigured".into()
            };
            m.connection_error = None;
        }
        self.publish_status();
        self.get_status_summary()
    }

    // ------------------------------------------------------------------
    // Dialogs & Watched Chats
    // ------------------------------------------------------------------

    async fn fetch_dialogs_raw(
        &self,
        client: &Client,
        limit: usize,
    ) -> Result<Vec<DialogEntry>, String> {
        let mut out = Vec::new();
        let mut iter = client.iter_dialogs();
        while let Some(dialog) = iter
            .next()
            .await
            .map_err(|e| format!("获取会话列表失败: {e}"))?
        {
            let peer = dialog.peer();
            let id = peer.id().bot_api_dialog_id().unwrap_or(0);
            let name = peer
                .name()
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| id.to_string());
            let username = peer
                .username()
                .map(|u| format!("@{u}"))
                .unwrap_or_default();
            let kind = match peer {
                Peer::Channel(_) => "channel",
                Peer::Group(g) => {
                    if g.id().kind() == PeerKind::Channel {
                        "supergroup"
                    } else {
                        "group"
                    }
                }
                Peer::User(u) => {
                    if u.is_bot() {
                        "bot"
                    } else {
                        "user"
                    }
                }
                _ => "other",
            }
            .to_string();
            let unread_count = match &dialog.raw {
                tl::enums::Dialog::Dialog(d) => d.unread_count,
                _ => 0,
            };
            out.push(DialogEntry {
                id,
                name,
                username,
                kind,
                unread_count,
                participants_count: None,
                peer_ref: dialog.peer_ref(),
            });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    pub async fn list_dialogs(
        &self,
        refresh: bool,
        limit: usize,
    ) -> Result<Value, ServiceError> {
        let client = self.require_authorized_client()?;
        let safe_limit = limit.clamp(1, 500);
        if !refresh {
            let m = self.meta.read().unwrap();
            if !m.dialogs_cache.is_empty()
                && m.dialogs_fetched_at
                    .map(|t| t.elapsed() < Duration::from_secs(30))
                    .unwrap_or(false)
            {
                return Ok(self.annotate_dialogs(&m.dialogs_cache));
            }
        }

        let dialogs = self
            .fetch_dialogs_raw(&client, safe_limit)
            .await
            .map_err(ServiceError::bad_request)?;
        let annotated = self.annotate_dialogs(&dialogs);
        {
            let mut m = self.meta.write().unwrap();
            m.dialogs_cache = dialogs;
            m.dialogs_fetched_at = Some(Instant::now());
        }
        Ok(annotated)
    }

    fn annotate_dialogs(&self, dialogs: &[DialogEntry]) -> Value {
        let cfg = self.config();
        let mut watched_ids = HashSet::new();
        let mut watched_unames = HashSet::new();
        for ch in &cfg.download.chats {
            match ch {
                ChatTarget::Id(id) => {
                    watched_ids.insert(*id);
                }
                ChatTarget::Username(s) => {
                    watched_unames.insert(s.trim().to_ascii_lowercase().trim_start_matches('@').to_string());
                }
            }
        }
        let items: Vec<Value> = dialogs
            .iter()
            .map(|d| {
                let uname = d.username.to_ascii_lowercase();
                let uname_bare = uname.trim_start_matches('@');
                let is_watched = watched_ids.contains(&d.id)
                    || (!uname_bare.is_empty() && watched_unames.contains(uname_bare));
                json!({
                    "id": d.id,
                    "name": d.name,
                    "username": d.username,
                    "type": d.kind,
                    "unread_count": d.unread_count,
                    "participants_count": d.participants_count,
                    "is_watched": is_watched,
                })
            })
            .collect();
        json!({
            "items": items,
            "configured_chats": cfg.download.chats,
            "fetched_at": unix_now_f64(),
        })
    }

    pub async fn update_watched_chats(
        self: &Arc<Self>,
        raw_chats: &[Value],
    ) -> Result<Value, ServiceError> {
        let normalized = normalize_chat_targets(raw_chats);
        let mut raw = load_raw_config_yaml(&self.config_path);
        let dl_map = ensure_yaml_section(&mut raw, "download");
        let yaml_chats: Vec<YamlValue> = normalized
            .iter()
            .map(|c| match c {
                ChatTarget::Id(id) => YamlValue::Number((*id).into()),
                ChatTarget::Username(s) => YamlValue::String(s.clone()),
            })
            .collect();
        dl_map.insert(YamlValue::String("chats".into()), YamlValue::Sequence(yaml_chats));
        save_raw_config_yaml(&self.config_path, &raw).map_err(|e| ServiceError::bad_request(e.0))?;

        let new_cfg = load_config(&self.config_path, true)
            .map_err(|e| ServiceError::bad_request(e.0))?;
        *self.config.write().unwrap() = new_cfg;
        info!("Updated watched chats ({} configured).", normalized.len());

        if self.connection_state() == "authorized" {
            if self.listener_state() == "listening" || (self.should_auto_start() && !normalized.is_empty()) {
                let _ = self.reload_listener().await;
            } else if normalized.is_empty() {
                self.stop_listener().await;
            }
        }
        self.publish_status();
        Ok(json!({
            "configured_chats": self.config().download.chats,
            "status": self.get_status_summary(),
        }))
    }

    // ------------------------------------------------------------------
    // Backfill
    // ------------------------------------------------------------------

    pub async fn start_backfill(
        self: &Arc<Self>,
        limit: Option<usize>,
        chats: Option<Vec<ChatTarget>>,
    ) -> Result<Value, ServiceError> {
        let _ = self.require_authorized_client()?;
        if self.backfill_running.load(Ordering::Relaxed) {
            return Err(ServiceError::new(
                409,
                "已有历史补抓任务正在运行，请等待完成或先停止。",
            ));
        }
        let cfg = self.config();
        let target_chats = chats.unwrap_or_else(|| cfg.download.chats.clone());
        if target_chats.is_empty() {
            return Err(ServiceError::bad_request(
                "请先选择至少一个群组/频道再执行历史补抓。",
            ));
        }
        let eff_limit = limit.unwrap_or(cfg.download.history_limit).max(1);
        self.spawn_backfill(eff_limit, Some(target_chats))
    }

    fn spawn_backfill(
        self: &Arc<Self>,
        limit: usize,
        chats_override: Option<Vec<ChatTarget>>,
    ) -> Result<Value, ServiceError> {
        if self
            .backfill_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ServiceError::new(409, "已有历史补抓任务正在运行。"));
        }

        let cfg = self.config();
        let targets = chats_override.unwrap_or_else(|| cfg.download.chats.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        *self.backfill_cancel.write().unwrap() = Some(Arc::clone(&cancel));

        let initial_state = json!({
            "running": true,
            "started_at": unix_now_f64(),
            "finished_at": null,
            "limit": limit,
            "chats": targets,
            "progress": {
                "total_chats": targets.len(),
                "completed_chats": 0,
                "current_chat": "",
                "messages_scanned": 0,
                "videos_found": 0,
                "downloaded": 0,
                "already_done": 0,
                "duplicate": 0,
                "skipped": 0,
                "failed": 0,
                "cancelled": false,
            },
            "error": null,
        });
        self.meta.write().unwrap().backfill_state = initial_state.clone();
        self.publish_status();

        let svc = Arc::clone(self);
        tokio::spawn(async move {
            svc.run_backfill_task(limit, targets, cancel).await;
        });

        Ok(initial_state)
    }

    async fn run_backfill_task(
        self: Arc<Self>,
        limit: usize,
        targets: Vec<ChatTarget>,
        cancel: Arc<AtomicBool>,
    ) {
        let mut summary = json!({
            "total_chats": targets.len(),
            "completed_chats": 0,
            "current_chat": "",
            "messages_scanned": 0,
            "videos_found": 0,
            "downloaded": 0,
            "already_done": 0,
            "duplicate": 0,
            "skipped": 0,
            "failed": 0,
            "cancelled": false,
        });
        let mut err_msg: Option<String> = None;

        let run_res: Result<(), String> = async {
            let client = self
                .require_authorized_client()
                .map_err(|e| e.message)?;
            let resolved = self.resolve_targets(&client, &targets).await?;
            summary["total_chats"] = json!(resolved.len());

            let cfg = self.config();
            let store = self.store();
            let sem = self.semaphore();
            let sink = self.event_sink();

            let mut completed_chats = 0u64;
            let mut scanned = 0u64;
            let mut videos_found = 0u64;
            let mut downloaded = 0u64;
            let mut already_done = 0u64;
            let mut duplicate = 0u64;
            let mut skipped = 0u64;
            let mut failed = 0u64;

            for chat in resolved {
                if cancel.load(Ordering::Relaxed) {
                    summary["cancelled"] = json!(true);
                    break;
                }
                summary["current_chat"] = json!(chat.title);
                self.update_backfill_progress(&summary);

                let mut iter = client.iter_messages(chat.peer_ref).limit(limit);
                let mut last_notify = Instant::now();
                let mut join_set = tokio::task::JoinSet::new();
                let max_in_flight = cfg.download.workers.max(1);

                while let Some(msg) = iter
                    .next()
                    .await
                    .map_err(|e| format!("扫描 {} 历史消息失败: {e}", chat.title))?
                {
                    if cancel.load(Ordering::Relaxed) {
                        summary["cancelled"] = json!(true);
                        break;
                    }
                    scanned += 1;
                    if is_video_message(&msg, &cfg.download.video_extensions) {
                        videos_found += 1;
                        let cli_c = client.clone();
                        let cfg_c = cfg.clone();
                        let store_c = Arc::clone(&store);
                        let sem_c = Arc::clone(&sem);
                        let active_c = Arc::clone(&self.active_downloads);
                        let sink_c = Arc::clone(&sink);
                        let peer_hint = Some(chat.peer_ref);
                        join_set.spawn(async move {
                            download_message(
                                &cli_c,
                                &cfg_c,
                                &store_c,
                                &sem_c,
                                &active_c,
                                Some(&sink_c),
                                &msg,
                                peer_hint,
                                false,
                                None,
                                "backfill",
                            )
                            .await
                        });

                        if join_set.len() >= max_in_flight
                            && let Some(Ok(outcome)) = join_set.join_next().await
                        {
                            bump_outcome(
                                outcome,
                                &mut downloaded,
                                &mut already_done,
                                &mut duplicate,
                                &mut skipped,
                                &mut failed,
                            );
                        }
                    }

                    if last_notify.elapsed() >= Duration::from_millis(600) {
                        last_notify = Instant::now();
                        summary["messages_scanned"] = json!(scanned);
                        summary["videos_found"] = json!(videos_found);
                        summary["downloaded"] = json!(downloaded);
                        summary["already_done"] = json!(already_done);
                        summary["duplicate"] = json!(duplicate);
                        summary["skipped"] = json!(skipped);
                        summary["failed"] = json!(failed);
                        self.update_backfill_progress(&summary);
                    }
                }

                while let Some(res) = join_set.join_next().await {
                    if let Ok(outcome) = res {
                        bump_outcome(
                            outcome,
                            &mut downloaded,
                            &mut already_done,
                            &mut duplicate,
                            &mut skipped,
                            &mut failed,
                        );
                    }
                }

                if cancel.load(Ordering::Relaxed) {
                    summary["cancelled"] = json!(true);
                    break;
                }
                completed_chats += 1;
                summary["completed_chats"] = json!(completed_chats);
                summary["messages_scanned"] = json!(scanned);
                summary["videos_found"] = json!(videos_found);
                summary["downloaded"] = json!(downloaded);
                summary["already_done"] = json!(already_done);
                summary["duplicate"] = json!(duplicate);
                summary["skipped"] = json!(skipped);
                summary["failed"] = json!(failed);
                self.update_backfill_progress(&summary);
            }
            Ok(())
        }
        .await;

        if let Err(e) = run_res {
            error!("Backfill task failed: {}", e);
            err_msg = Some(e);
        }

        {
            let mut m = self.meta.write().unwrap();
            m.backfill_state["running"] = json!(false);
            m.backfill_state["finished_at"] = json!(unix_now_f64());
            m.backfill_state["progress"] = summary.clone();
            m.backfill_state["error"] = json!(err_msg);
        }
        self.backfill_running.store(false, Ordering::SeqCst);
        self.publish_status();
        self.hub.publish("stats", &self.store().get_stats());
        self.bot
            .notify_backfill_finished(Arc::clone(&self), &summary, err_msg.as_deref());
    }

    fn update_backfill_progress(&self, summary: &Value) {
        self.meta.write().unwrap().backfill_state["progress"] = summary.clone();
        self.publish_status();
    }

    pub fn stop_backfill(&self) -> Value {
        if let Some(flag) = self.backfill_cancel.read().unwrap().as_ref() {
            flag.store(true, Ordering::SeqCst);
            info!("Requested backfill cancellation.");
        }
        self.meta.read().unwrap().backfill_state.clone()
    }

    // ------------------------------------------------------------------
    // Downloads, Retry, Bot Direct & Link Downloads
    // ------------------------------------------------------------------

    pub async fn retry_download(self: &Arc<Self>, record_id: i64) -> Result<Value, ServiceError> {
        let client = self.require_authorized_client()?;
        let store = self.store();
        let rec = store
            .get_download(record_id)
            .ok_or_else(|| ServiceError::new(404, "未找到该下载记录。"))?;

        let svc = Arc::clone(self);
        tokio::spawn(async move {
            let _ = svc
                .retry_single_message(&client, rec.chat_id, rec.message_id)
                .await;
        });
        Ok(json!({ "queued": true, "record_id": record_id }))
    }

    async fn retry_single_message(
        self: &Arc<Self>,
        client: &Client,
        chat_id: i64,
        message_id: i32,
    ) -> DownloadOutcome {
        let peer_ref = match self.peer_ref_for_chat_id(client, chat_id).await {
            Ok(p) => p,
            Err(err) => {
                self.store().mark_failed(
                    chat_id,
                    message_id,
                    None,
                    &chat_id.to_string(),
                    None,
                    0,
                    &err,
                );
                self.hub.publish("stats", &self.store().get_stats());
                return DownloadOutcome::Failed;
            }
        };
        let msg = match client.get_messages_by_id(peer_ref, &[message_id]).await {
            Ok(mut list) => list.pop().flatten(),
            Err(err) => {
                self.store().mark_failed(
                    chat_id,
                    message_id,
                    None,
                    &chat_id.to_string(),
                    None,
                    0,
                    &err.to_string(),
                );
                self.hub.publish("stats", &self.store().get_stats());
                return DownloadOutcome::Failed;
            }
        };
        let Some(msg) = msg else {
            self.store().mark_failed(
                chat_id,
                message_id,
                None,
                &chat_id.to_string(),
                None,
                0,
                "Message not found on Telegram.",
            );
            self.hub.publish("stats", &self.store().get_stats());
            return DownloadOutcome::Failed;
        };

        let cfg = self.config();
        let store = self.store();
        let sem = self.semaphore();
        let sink = self.event_sink();
        download_message(
            client,
            &cfg,
            &store,
            &sem,
            &self.active_downloads,
            Some(&sink),
            &msg,
            Some(peer_ref),
            true,
            None,
            "retry",
        )
        .await
    }

    pub async fn retry_all_failed(self: &Arc<Self>) -> Result<Value, ServiceError> {
        let client = self.require_authorized_client()?;
        if self
            .retry_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ServiceError::new(409, "批量重试任务已在运行中。"));
        }

        let failed = self.store().list_failed_downloads(500);
        if failed.is_empty() {
            self.retry_running.store(false, Ordering::SeqCst);
            return Ok(json!({ "running": false, "total": 0, "message": "当前没有失败的下载记录。" }));
        }

        let initial = json!({
            "running": true,
            "total": failed.len(),
            "processed": 0,
            "succeeded": 0,
            "failed": 0,
            "error": null,
        });
        self.meta.write().unwrap().retry_failed_state = initial.clone();
        self.publish_status();

        let svc = Arc::clone(self);
        tokio::spawn(async move {
            let mut processed = 0usize;
            let mut succeeded = 0usize;
            let mut err_count = 0usize;
            for item in failed {
                let outcome = svc
                    .retry_single_message(&client, item.chat_id, item.message_id)
                    .await;
                if outcome == DownloadOutcome::Done {
                    succeeded += 1;
                } else {
                    err_count += 1;
                }
                processed += 1;
                {
                    let mut m = svc.meta.write().unwrap();
                    m.retry_failed_state["processed"] = json!(processed);
                    m.retry_failed_state["succeeded"] = json!(succeeded);
                    m.retry_failed_state["failed"] = json!(err_count);
                }
                svc.publish_status();
            }
            svc.meta.write().unwrap().retry_failed_state["running"] = json!(false);
            svc.retry_running.store(false, Ordering::SeqCst);
            svc.publish_status();
            svc.hub.publish("stats", &svc.store().get_stats());
        });

        Ok(initial)
    }

    pub async fn download_bot_message(
        self: &Arc<Self>,
        msg: &grammers_client::message::Message,
    ) -> Result<Value, ServiceError> {
        let bot_client = self
            .bot
            .client()
            .ok_or_else(|| ServiceError::new(503, "Telegram Bot 客户端未连接。"))?;
        let chat_label = match msg.forward_header() {
            Some(tl::enums::MessageFwdHeader::Header(h)) => match h.from_name {
                Some(name) if !name.trim().is_empty() => format!("Bot转发 - {name}"),
                _ => "Bot转发".into(),
            },
            None => "Bot直传".into(),
        };
        let cfg = self.config();
        let store = self.store();
        let sem = self.semaphore();
        let sink = self.event_sink();
        let outcome = download_message(
            &bot_client,
            &cfg,
            &store,
            &sem,
            &self.active_downloads,
            Some(&sink),
            msg,
            None,
            false,
            Some(&chat_label),
            "bot_direct",
        )
        .await;
        let cid = msg.peer_id().bot_api_dialog_id().unwrap_or(0);
        let rec = store.get_download_by_message(cid, msg.id());
        Ok(json!({
            "outcome": outcome.as_str(),
            "file_path": rec.as_ref().and_then(|r| r.file_path.clone()),
            "size": rec.as_ref().map(|r| r.size).unwrap_or(0),
            "error": rec.as_ref().and_then(|r| r.error.clone()),
        }))
    }

    pub async fn download_from_link_text(
        self: &Arc<Self>,
        text: &str,
    ) -> Result<Vec<Value>, ServiceError> {
        let refs = parse_telegram_message_links(text);
        if refs.is_empty() {
            return Err(ServiceError::bad_request(
                "未识别到有效的 Telegram 消息链接（如 https://t.me/channel/123 或 https://t.me/c/123456/78）。",
            ));
        }
        self.download_from_links(refs).await
    }

    pub async fn download_from_links(
        self: &Arc<Self>,
        links: Vec<TelegramMessageRef>,
    ) -> Result<Vec<Value>, ServiceError> {
        let client = self.require_authorized_client()?;
        let cfg = self.config();
        let store = self.store();
        let sem = self.semaphore();
        let sink = self.event_sink();
        let mut results = Vec::new();

        for r in links.into_iter().take(20) {
            let peer_ref_res = match &r.peer {
                TelegramPeerTarget::Channel(cid) => self.peer_ref_for_chat_id(&client, *cid).await,
                TelegramPeerTarget::Username(u) => {
                    let uname = u.trim_start_matches('@');
                    match client.resolve_username(uname).await {
                        Ok(Some(peer)) => peer
                            .to_ref()
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|opt| opt.ok_or_else(|| "无法获取频道访问凭证".into())),
                        Ok(None) => Err(format!("未找到频道 @{uname}")),
                        Err(e) => Err(e.to_string()),
                    }
                }
            };

            let peer_ref = match peer_ref_res {
                Ok(p) => p,
                Err(e) => {
                    results.push(json!({ "url": r.raw_url, "outcome": "failed", "detail": e }));
                    continue;
                }
            };

            let msg = match client.get_messages_by_id(peer_ref, &[r.message_id]).await {
                Ok(mut list) => list.pop().flatten(),
                Err(e) => {
                    results.push(
                        json!({ "url": r.raw_url, "outcome": "failed", "detail": e.to_string() }),
                    );
                    continue;
                }
            };

            let Some(msg) = msg else {
                results.push(json!({ "url": r.raw_url, "outcome": "failed", "detail": "未找到该消息或无权访问" }));
                continue;
            };
            if !is_video_message(&msg, &cfg.download.video_extensions) {
                results.push(json!({ "url": r.raw_url, "outcome": "ignored", "detail": "该消息不包含视频附件" }));
                continue;
            }
            let outcome = download_message(
                &client,
                &cfg,
                &store,
                &sem,
                &self.active_downloads,
                Some(&sink),
                &msg,
                Some(peer_ref),
                false,
                None,
                "link",
            )
            .await;
            let detail = match outcome {
                DownloadOutcome::Done => "已保存到 NAS",
                DownloadOutcome::AlreadyDone => "此前已下载",
                DownloadOutcome::Duplicate => "已存在相同媒体（去重跳过）",
                DownloadOutcome::Skipped => "不符合大小过滤规则已跳过",
                _ => "下载失败，请查看记录",
            };
            results.push(json!({
                "url": r.raw_url,
                "outcome": outcome.as_str(),
                "detail": detail,
            }));
        }
        Ok(results)
    }

    async fn peer_ref_for_chat_id(&self, client: &Client, chat_id: i64) -> Result<PeerRef, String> {
        if let Some(found) = self
            .meta
            .read()
            .unwrap()
            .resolved_chats
            .iter()
            .find(|c| c.id == chat_id)
        {
            return Ok(found.peer_ref);
        }
        let Some(pid) = PeerId::from_bot_api_dialog_id(chat_id) else {
            return Err(format!("无效的频道 ID: {chat_id}"));
        };
        let pair = self.user_client_ref.read().unwrap().clone();
        if let Some((_, session)) = pair
            && let Ok(Some(pref)) = session.peer_ref(pid).await
        {
            return Ok(pref);
        }
        // Scan dialogs once to populate session peer cache.
        if let Ok(dialogs) = self.fetch_dialogs_raw(client, 300).await
            && let Some(found) = dialogs.into_iter().find(|d| d.id == chat_id)
        {
            return Ok(found.peer_ref);
        }
        Ok(pid.to_ambient_ref())
    }

    pub fn cancel_active_download(&self, task_id: &str) -> Result<Value, ServiceError> {
        let cleaned = task_id.trim();
        if cleaned.is_empty() || !downloader::cancel_active_download(&self.active_downloads, cleaned)
        {
            return Err(ServiceError::new(
                404,
                format!("未找到活跃下载任务：{task_id}"),
            ));
        }
        info!("Requested cancellation for active download task: {}", cleaned);
        Ok(json!({
            "ok": true,
            "task_id": cleaned,
        }))
    }

    pub async fn cleanup_orphans_and_tmp(&self) -> Value {
        let cfg = self.config();
        let store = self.store();
        let (has_active, active_prefixes, active_targets) = {
            let guard = self
                .active_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let has_active = !guard.is_empty();
            let mut prefixes = Vec::with_capacity(guard.len());
            let mut targets = HashSet::with_capacity(guard.len());
            for dl in guard.values() {
                prefixes.push(format!("{}_{}_", dl.chat_id, dl.message_id));
                targets.insert(dl.target_path.clone());
            }
            (has_active, prefixes, targets)
        };

        let tmp_dir = cfg.download.tmp_dir.clone();
        let store_for_task = Arc::clone(&store);
        let (removed_records, removed_tmp_files, freed_bytes) =
            tokio::task::spawn_blocking(move || {
                let done_paths = store_for_task.list_done_file_paths();
                let orphan_ids: Vec<i64> = done_paths
                    .into_iter()
                    .filter_map(|(id, path)| {
                        if !Path::new(&path).exists() {
                            Some(id)
                        } else {
                            None
                        }
                    })
                    .collect();
                let removed_records = store_for_task.delete_downloads_by_ids(&orphan_ids);

                let mut removed_tmp_files = 0usize;
                let mut freed_bytes = 0u64;
                let now = SystemTime::now();

                if let Ok(entries) = std::fs::read_dir(&tmp_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let Ok(meta) = std::fs::symlink_metadata(&path) else {
                            continue;
                        };
                        if !meta.is_file() {
                            continue;
                        }
                        let path_str = path.to_string_lossy();
                        if active_targets.contains(path_str.as_ref()) {
                            continue;
                        }
                        let fname = entry.file_name().to_string_lossy().into_owned();
                        if active_prefixes.iter().any(|p| fname.starts_with(p)) {
                            continue;
                        }
                        if has_active && fname.ends_with(".part") {
                            let is_recent = meta
                                .modified()
                                .ok()
                                .and_then(|t| now.duration_since(t).ok())
                                .map(|age| age < Duration::from_secs(120))
                                .unwrap_or(true);
                            if is_recent {
                                continue;
                            }
                        }
                        let len = meta.len();
                        if std::fs::remove_file(&path).is_ok() {
                            removed_tmp_files += 1;
                            freed_bytes = freed_bytes.saturating_add(len);
                        }
                    }
                }

                (removed_records, removed_tmp_files, freed_bytes)
            })
            .await
            .unwrap_or((0, 0, 0));

        if removed_records > 0 || removed_tmp_files > 0 {
            info!(
                "Cleanup finished: removed {} orphan DB record(s), {} tmp file(s), freed {} bytes.",
                removed_records, removed_tmp_files, freed_bytes
            );
        }
        self.hub.publish("stats", &store.get_stats());
        json!({
            "ok": true,
            "removed_records": removed_records,
            "removed_tmp_files": removed_tmp_files,
            "freed_bytes": freed_bytes,
        })
    }

    pub async fn test_emby_refresh(
        &self,
        emby_url_override: Option<&str>,
        api_key_override: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let cfg = self.config();
        let url = emby_url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cfg.postprocess
                    .emby_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| ServiceError::bad_request("请先填写 Emby / Jellyfin 服务地址。"))?;
        let api_key = api_key_override
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains("••••"))
            .or_else(|| {
                cfg.postprocess
                    .emby_api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| ServiceError::bad_request("请先填写 Emby / Jellyfin API Key。"))?;
        let msg = trigger_emby_refresh(url, api_key)
            .await
            .map_err(ServiceError::bad_request)?;
        Ok(json!({
            "ok": true,
            "message": msg,
        }))
    }

    pub async fn test_webhook(
        &self,
        webhook_url_override: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let cfg = self.config();
        let url = webhook_url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cfg.postprocess
                    .webhook_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| ServiceError::bad_request("请先填写 Webhook 地址。"))?;
        let payload = json!({
            "test": true,
            "version": APP_VERSION,
            "message": "Telegram NAS Downloader Webhook 连通性测试",
        });
        let msg = send_webhook(url, "test", &payload)
            .await
            .map_err(ServiceError::bad_request)?;
        Ok(json!({
            "ok": true,
            "message": msg,
        }))
    }

    pub fn delete_download(
        &self,
        record_id: i64,
        delete_file: bool,
    ) -> Result<Value, ServiceError> {
        let store = self.store();
        let rec = store
            .get_download(record_id)
            .ok_or_else(|| ServiceError::new(404, "未找到该下载记录。"))?;
        let mut file_deleted = false;
        if delete_file
            && let Some(fp) = rec.file_path.as_deref()
            && let Some(safe) = self.resolve_safe_destination_file(fp)
            && safe.is_file()
        {
            let _ = std::fs::remove_file(&safe);
            file_deleted = true;
        }
        store.delete_download(record_id);
        self.hub.publish("stats", &store.get_stats());
        Ok(json!({
            "deleted": true,
            "record_id": record_id,
            "file_deleted": file_deleted,
        }))
    }

    pub fn resolve_download_file(&self, record_id: i64) -> Result<PathBuf, ServiceError> {
        let rec = self
            .store()
            .get_download(record_id)
            .ok_or_else(|| ServiceError::new(404, "未找到对应的本地文件。"))?;
        let fp = rec
            .file_path
            .as_deref()
            .ok_or_else(|| ServiceError::new(404, "未找到对应的本地文件。"))?;
        let safe = self
            .resolve_safe_destination_file(fp)
            .ok_or_else(|| ServiceError::new(404, "文件不存在或已被移出下载目录。"))?;
        if !safe.is_file() {
            return Err(ServiceError::new(404, "文件不存在或已被移出下载目录。"));
        }
        Ok(safe)
    }

    fn resolve_safe_destination_file(&self, file_path: &str) -> Option<PathBuf> {
        let resolved = std::fs::canonicalize(file_path).ok()?;
        let dest = std::fs::canonicalize(&self.config().download.destination).ok()?;
        if resolved.starts_with(&dest) {
            Some(resolved)
        } else {
            None
        }
    }

    // ------------------------------------------------------------------
    // Mini App Auth & Bot Controls
    // ------------------------------------------------------------------

    pub fn authenticate_miniapp(&self, init_data: &str) -> Result<Value, ServiceError> {
        let cfg = self.config();
        let Some(token) = cfg.bot.token.as_deref().filter(|_| cfg.bot.has_token()) else {
            return Err(ServiceError::bad_request(
                "服务端尚未配置 Bot Token，无法使用 Mini App 登录。",
            ));
        };
        let verified = verify_telegram_init_data_default(init_data, token)
            .map_err(|e| ServiceError::new(401, e))?;
        let allowed = self.effective_allowed_user_ids();
        if !allowed.contains(&verified.user_id) {
            return Err(ServiceError::new(
                403,
                format!(
                    "你的 Telegram 账号 ({}) 不在授权白名单中。请先在 WebUI 登录个人账号或将该 ID 添加到 bot.allowed_user_ids。",
                    verified.user_id
                ),
            ));
        }
        let session_token = self.auth.issue_token(&format!("tg_{}", verified.user_id));
        Ok(json!({
            "ok": true,
            "authenticated": true,
            "token": session_token,
            "user": verified.user,
            "user_id": verified.user_id,
        }))
    }

    pub async fn reconnect_bot(self: &Arc<Self>) -> Value {
        let st = self.bot.start(Arc::clone(self)).await;
        self.publish_status();
        serde_json::to_value(st).unwrap()
    }

    pub async fn send_test_bot_notification(&self) -> Result<Value, ServiceError> {
        self.bot
            .send_test_notification(self)
            .await
            .map_err(ServiceError::bad_request)
    }

    // ------------------------------------------------------------------
    // Config, Proxy & Xray APIs
    // ------------------------------------------------------------------

    pub fn get_config_for_api(&self) -> Value {
        let cfg = self.config();
        let raw = load_raw_config_yaml(&self.config_path);
        let raw_tg = raw.get("telegram");
        let raw_net = raw.get("network");
        let raw_dl = raw.get("download");
        let raw_state = raw.get("state");
        let raw_web = raw.get("web");
        let raw_bot = raw.get("bot");
        let raw_pp = raw.get("postprocess");

        let api_hash_masked = if cfg.has_telegram_credentials() {
            mask_secret(&cfg.telegram.api_hash, 4)
        } else {
            String::new()
        };
        let bot_token_masked = if cfg.bot.has_token() {
            mask_secret(cfg.bot.token.as_deref().unwrap_or(""), 6)
        } else {
            String::new()
        };
        let emby_api_key_set = cfg
            .postprocess
            .emby_api_key
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let emby_api_key_from_env = is_emby_api_key_from_env()
            || is_env_placeholder(raw_pp.and_then(|v| v.get("emby_api_key")));

        let proxy_url = cfg.network.proxy_url.as_deref().unwrap_or("");
        let mut effective_users: Vec<i64> = self.effective_allowed_user_ids().into_iter().collect();
        effective_users.sort_unstable();

        json!({
            "config_path": self.config_path.to_string_lossy(),
            "config_exists": self.config_path.exists(),
            "telegram": {
                "api_id": if cfg.telegram.api_id > 0 { json!(cfg.telegram.api_id) } else { json!("") },
                "has_api_hash": cfg.has_telegram_credentials(),
                "api_hash_masked": api_hash_masked,
                "api_id_from_env": is_env_placeholder(raw_tg.and_then(|v| v.get("api_id"))),
                "api_hash_from_env": is_env_placeholder(raw_tg.and_then(|v| v.get("api_hash"))),
                "session": raw_str(raw_tg, "session", &cfg.telegram.session.to_string_lossy()),
            },
            "network": {
                "proxy_url": redact_proxy_url(cfg.network.proxy_url.as_deref()),
                "has_proxy": !proxy_url.is_empty(),
                "proxy_has_credentials": proxy_url.contains('@'),
                "proxy_rdns": cfg.network.proxy_rdns,
                "raw_proxy_configured": raw_net.and_then(|v| v.get("proxy_url")).and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false),
            },
            "download": {
                "destination": raw_str(raw_dl, "destination", &cfg.download.destination.to_string_lossy()),
                "destination_resolved": cfg.download.destination.to_string_lossy(),
                "tmp_dir": raw_str(raw_dl, "tmp_dir", &cfg.download.tmp_dir.to_string_lossy()),
                "chats": cfg.download.chats,
                "history_limit": cfg.download.history_limit,
                "scan_on_start": cfg.download.scan_on_start,
                "workers": cfg.download.workers,
                "overwrite": cfg.download.overwrite,
                "dedupe_by_media": cfg.download.dedupe_by_media,
                "min_bytes": cfg.download.min_bytes,
                "max_bytes": cfg.download.max_bytes,
                "layout": cfg.download.layout,
                "video_extensions": cfg.download.video_extensions.iter().cloned().collect::<Vec<_>>(),
                "speed_limit_mbps": cfg.download.speed_limit_mbps,
                "min_free_gb": cfg.download.min_free_gb,
                "include_keywords": cfg.download.include_keywords,
                "exclude_keywords": cfg.download.exclude_keywords,
                "generate_nfo": cfg.download.generate_nfo,
            },
            "state": {
                "db": raw_str(raw_state, "db", &cfg.state.db.to_string_lossy()),
            },
            "logging": {
                "level": cfg.logging.level,
            },
            "web": {
                "host": cfg.web.host,
                "port": cfg.web.port,
                "auth_enabled": self.auth.enabled(),
                "password_from_env": is_web_password_from_env(),
                "auto_start_listener": cfg.web.auto_start_listener,
                "xray_config_path": raw_str(raw_web, "xray_config_path", &cfg.web.xray_config_path.to_string_lossy()),
            },
            "bot": {
                "enabled": cfg.bot.enabled,
                "has_token": cfg.bot.has_token(),
                "token_masked": bot_token_masked,
                "token_from_env": is_bot_token_from_env(),
                "session": raw_str(raw_bot, "session", &cfg.bot.session.to_string_lossy()),
                "allowed_user_ids": cfg.bot.allowed_user_ids,
                "effective_allowed_user_ids": effective_users,
                "miniapp_url": cfg.bot.miniapp_url.clone().unwrap_or_default(),
                "resolved_miniapp_url": cfg.bot.resolved_miniapp_url().unwrap_or_default(),
                "notify_on_complete": cfg.bot.notify_on_complete,
                "notify_on_failure": cfg.bot.notify_on_failure,
                "notify_on_backfill": cfg.bot.notify_on_backfill,
                "allow_direct_downloads": cfg.bot.allow_direct_downloads,
            },
            "postprocess": {
                "emby_url": cfg.postprocess.emby_url.clone().unwrap_or_default(),
                "emby_api_key_set": emby_api_key_set,
                "emby_api_key_from_env": emby_api_key_from_env,
                "webhook_url": cfg.postprocess.webhook_url.clone().unwrap_or_default(),
            }
        })
    }

    fn apply_config_patch(
        old_cfg: &AppConfig,
        raw: &mut YamlValue,
        payload: &Value,
    ) -> Result<(), ServiceError> {
        if let Some(tg_in) = payload.get("telegram").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "telegram");
            if let Some(val) = tg_in.get("api_id")
                && !val.is_null()
            {
                let s = value_to_trimmed_string(val);
                if s.is_empty() {
                    sec.insert(YamlValue::String("api_id".into()), YamlValue::String(String::new()));
                } else if s != old_cfg.telegram.api_id.to_string()
                    || !is_env_placeholder(sec.get("api_id"))
                {
                    let parsed = s
                        .parse::<i32>()
                        .map_err(|_| ServiceError::bad_request("telegram.api_id 必须是整数。"))?;
                    sec.insert(YamlValue::String("api_id".into()), YamlValue::Number(parsed.into()));
                }
            }
            if let Some(val) = tg_in.get("api_hash").and_then(|v| v.as_str()) {
                let s = val.trim();
                if !s.is_empty() && !s.contains("••••") {
                    sec.insert(YamlValue::String("api_hash".into()), YamlValue::String(s.into()));
                }
            }
            if let Some(val) = tg_in.get("session").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("session".into()), YamlValue::String(val.into()));
            }
        }

        if let Some(net_in) = payload.get("network").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "network");
            if let Some(val) = net_in.get("proxy_url").and_then(|v| v.as_str()) {
                let s = val.trim();
                if !s.contains("***@") {
                    if !s.is_empty() {
                        parse_proxy_url(Some(s)).map_err(|e| ServiceError::bad_request(e.0))?;
                    }
                    sec.insert(YamlValue::String("proxy_url".into()), YamlValue::String(s.into()));
                }
            }
            if let Some(b) = net_in.get("proxy_rdns").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("proxy_rdns".into()), YamlValue::Bool(b));
            }
        }

        if let Some(dl_in) = payload.get("download").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "download");
            if let Some(s) = dl_in.get("destination").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("destination".into()), YamlValue::String(s.into()));
            }
            if let Some(s) = dl_in.get("tmp_dir").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("tmp_dir".into()), YamlValue::String(s.into()));
            }
            if let Some(arr) = dl_in.get("chats").and_then(|v| v.as_array()) {
                let norm = normalize_chat_targets(arr);
                let yv: Vec<YamlValue> = norm
                    .into_iter()
                    .map(|c| match c {
                        ChatTarget::Id(n) => YamlValue::Number(n.into()),
                        ChatTarget::Username(s) => YamlValue::String(s),
                    })
                    .collect();
                sec.insert(YamlValue::String("chats".into()), YamlValue::Sequence(yv));
            }
            if let Some(n) = dl_in.get("history_limit").and_then(|v| v.as_u64()) {
                sec.insert(YamlValue::String("history_limit".into()), YamlValue::Number(n.into()));
            }
            if let Some(b) = dl_in.get("scan_on_start").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("scan_on_start".into()), YamlValue::Bool(b));
            }
            if let Some(w) = dl_in.get("workers").and_then(|v| v.as_u64()) {
                if !(1..=16).contains(&w) {
                    return Err(ServiceError::bad_request("并发下载数（workers）必须在 1 到 16 之间。"));
                }
                sec.insert(YamlValue::String("workers".into()), YamlValue::Number(w.into()));
            }
            if let Some(b) = dl_in.get("overwrite").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("overwrite".into()), YamlValue::Bool(b));
            }
            if let Some(b) = dl_in.get("dedupe_by_media").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("dedupe_by_media".into()), YamlValue::Bool(b));
            }
            if let Some(n) = dl_in.get("min_bytes").and_then(|v| v.as_u64()) {
                sec.insert(YamlValue::String("min_bytes".into()), YamlValue::Number(n.into()));
            }
            if let Some(n) = dl_in.get("max_bytes").and_then(|v| v.as_u64()) {
                sec.insert(YamlValue::String("max_bytes".into()), YamlValue::Number(n.into()));
            }
            if let Some(l) = dl_in.get("layout").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                validate_layout(l).map_err(|e| ServiceError::bad_request(e.0))?;
                sec.insert(YamlValue::String("layout".into()), YamlValue::String(l.into()));
            }
            if let Some(arr) = dl_in.get("video_extensions").and_then(|v| v.as_array()) {
                let mut exts: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .map(|s| if s.starts_with('.') { s } else { format!(".{s}") })
                    .collect();
                exts.sort();
                exts.dedup();
                if exts.is_empty() {
                    exts = DEFAULT_VIDEO_EXTENSIONS.iter().map(|s| (*s).to_string()).collect();
                }
                sec.insert(
                    YamlValue::String("video_extensions".into()),
                    YamlValue::Sequence(exts.into_iter().map(YamlValue::String).collect()),
                );
            }
            if let Some(val) = dl_in.get("speed_limit_mbps")
                && !val.is_null()
            {
                let v = value_to_f64(val)
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| ServiceError::bad_request("下载限速（speed_limit_mbps）必须为非负数字。"))?;
                sec.insert(
                    YamlValue::String("speed_limit_mbps".into()),
                    YamlValue::from(v),
                );
            }
            if let Some(val) = dl_in.get("min_free_gb")
                && !val.is_null()
            {
                let v = value_to_f64(val)
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or_else(|| ServiceError::bad_request("磁盘最低保留空间（min_free_gb）必须为非负数字。"))?;
                sec.insert(YamlValue::String("min_free_gb".into()), YamlValue::from(v));
            }
            if let Some(kw) = dl_in.get("include_keywords")
                && !kw.is_null()
            {
                let parsed = parse_keywords_json(kw);
                sec.insert(
                    YamlValue::String("include_keywords".into()),
                    YamlValue::Sequence(parsed.into_iter().map(YamlValue::String).collect()),
                );
            }
            if let Some(kw) = dl_in.get("exclude_keywords")
                && !kw.is_null()
            {
                let parsed = parse_keywords_json(kw);
                sec.insert(
                    YamlValue::String("exclude_keywords".into()),
                    YamlValue::Sequence(parsed.into_iter().map(YamlValue::String).collect()),
                );
            }
            if let Some(b) = dl_in.get("generate_nfo").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("generate_nfo".into()), YamlValue::Bool(b));
            }
        }

        if let Some(s) = payload
            .get("state")
            .and_then(|v| v.get("db"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ensure_yaml_section(raw, "state")
                .insert(YamlValue::String("db".into()), YamlValue::String(s.into()));
        }

        if let Some(lvl) = payload
            .get("logging")
            .and_then(|v| v.get("level"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
        {
            if !matches!(lvl.as_str(), "DEBUG" | "INFO" | "WARNING" | "ERROR" | "CRITICAL") {
                return Err(ServiceError::bad_request("日志级别无效。"));
            }
            ensure_yaml_section(raw, "logging")
                .insert(YamlValue::String("level".into()), YamlValue::String(lvl));
        }

        if let Some(web_in) = payload.get("web").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "web");
            if let Some(h) = web_in.get("host").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("host".into()), YamlValue::String(h.into()));
            }
            if let Some(p) = web_in.get("port").and_then(|v| v.as_u64()) {
                if !(1..=65535).contains(&p) {
                    return Err(ServiceError::bad_request("WebUI 端口必须在 1 到 65535 之间。"));
                }
                sec.insert(YamlValue::String("port".into()), YamlValue::Number(p.into()));
            }
            if let Some(b) = web_in.get("auto_start_listener").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("auto_start_listener".into()), YamlValue::Bool(b));
            }
            if let Some(xp) = web_in.get("xray_config_path").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("xray_config_path".into()), YamlValue::String(xp.into()));
            }
            if let Some(act) = web_in.get("password_action").and_then(|v| v.as_str()) {
                if is_web_password_from_env() {
                    return Err(ServiceError::bad_request(
                        "当前密码由环境变量 WEBUI_PASSWORD 控制，请修改环境变量或 .env。",
                    ));
                }
                if act == "clear" {
                    sec.insert(YamlValue::String("password".into()), YamlValue::String(String::new()));
                } else if act == "set" {
                    let pwd = web_in
                        .get("password")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if pwd.len() < 4 {
                        return Err(ServiceError::bad_request("WebUI 密码长度至少为 4 位。"));
                    }
                    sec.insert(YamlValue::String("password".into()), YamlValue::String(pwd.into()));
                }
            }
        }

        if let Some(bot_in) = payload.get("bot").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "bot");
            if let Some(b) = bot_in.get("enabled").and_then(|v| v.as_bool()) {
                sec.insert(YamlValue::String("enabled".into()), YamlValue::Bool(b));
            }
            if bot_in.get("token_action").and_then(|v| v.as_str()) == Some("clear") {
                if is_bot_token_from_env() {
                    return Err(ServiceError::bad_request(
                        "当前 Bot Token 由环境变量 TELEGRAM_BOT_TOKEN 控制。",
                    ));
                }
                sec.insert(YamlValue::String("token".into()), YamlValue::String(String::new()));
            } else if let Some(tok) = bot_in.get("token").and_then(|v| v.as_str()) {
                let s = tok.trim();
                if !s.is_empty() && !s.contains("••••") {
                    sec.insert(YamlValue::String("token".into()), YamlValue::String(s.into()));
                }
            }
            if let Some(s) = bot_in.get("session").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                sec.insert(YamlValue::String("session".into()), YamlValue::String(s.into()));
            }
            if let Some(uids) = bot_in.get("allowed_user_ids") {
                let parsed = if let Some(s) = uids.as_str() {
                    parse_i64_list_str(s).map_err(|e| ServiceError::bad_request(e.0))?
                } else if let Some(arr) = uids.as_array() {
                    let mut out = Vec::new();
                    for item in arr {
                        let n = item
                            .as_i64()
                            .or_else(|| item.as_str().and_then(|s| s.trim().parse().ok()))
                            .ok_or_else(|| ServiceError::bad_request("授权用户 ID 必须为纯数字。"))?;
                        if !out.contains(&n) {
                            out.push(n);
                        }
                    }
                    out
                } else {
                    Vec::new()
                };
                sec.insert(
                    YamlValue::String("allowed_user_ids".into()),
                    YamlValue::Sequence(parsed.into_iter().map(|n| YamlValue::Number(n.into())).collect()),
                );
            }
            if let Some(url) = bot_in.get("miniapp_url").and_then(|v| v.as_str()) {
                let s = url.trim();
                if !s.is_empty() && !(s.starts_with("https://") || s.starts_with("http://")) {
                    return Err(ServiceError::bad_request(
                        "Mini App 地址需以 https:// 开头（Telegram 要求使用 HTTPS）。",
                    ));
                }
                sec.insert(YamlValue::String("miniapp_url".into()), YamlValue::String(s.into()));
            }
            for flag in [
                "notify_on_complete",
                "notify_on_failure",
                "notify_on_backfill",
                "allow_direct_downloads",
            ] {
                if let Some(b) = bot_in.get(flag).and_then(|v| v.as_bool()) {
                    sec.insert(YamlValue::String(flag.into()), YamlValue::Bool(b));
                }
            }
        }

        if let Some(pp_in) = payload.get("postprocess").and_then(|v| v.as_object()) {
            let sec = ensure_yaml_section(raw, "postprocess");
            if let Some(url) = pp_in.get("emby_url").and_then(|v| v.as_str()) {
                sec.insert(
                    YamlValue::String("emby_url".into()),
                    YamlValue::String(url.trim().into()),
                );
            }
            if pp_in
                .get("clear_emby_api_key")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                if is_emby_api_key_from_env() {
                    return Err(ServiceError::bad_request(
                        "当前 Emby API Key 由环境变量 EMBY_API_KEY 控制。",
                    ));
                }
                sec.remove("emby_api_key");
            } else if let Some(key) = pp_in.get("emby_api_key").and_then(|v| v.as_str()) {
                let s = key.trim();
                if !s.is_empty() && !s.contains("••••") {
                    sec.insert(
                        YamlValue::String("emby_api_key".into()),
                        YamlValue::String(s.into()),
                    );
                }
            }
            if let Some(url) = pp_in.get("webhook_url").and_then(|v| v.as_str()) {
                sec.insert(
                    YamlValue::String("webhook_url".into()),
                    YamlValue::String(url.trim().into()),
                );
            }
        }

        Ok(())
    }

    fn commit_raw_config_yaml(
        &self,
        old_cfg: &AppConfig,
        raw: &YamlValue,
    ) -> Result<AppConfig, ServiceError> {
        let backup = std::fs::read_to_string(&self.config_path).ok();
        let validation = (|| -> Result<AppConfig, String> {
            save_raw_config_yaml(&self.config_path, raw).map_err(|e| e.0)?;
            let loaded = load_config(&self.config_path, true).map_err(|e| e.0)?;
            if let Some(ref p) = loaded.network.proxy_url {
                parse_proxy_url(Some(p)).map_err(|e| e.0)?;
            }
            Ok(loaded)
        })();

        let new_cfg = match validation {
            Ok(c) => c,
            Err(err) => {
                if let Some(prev) = backup {
                    let _ = std::fs::write(&self.config_path, prev);
                } else {
                    let _ = std::fs::remove_file(&self.config_path);
                }
                return Err(ServiceError::bad_request(format!("配置校验失败: {err}")));
            }
        };

        if new_cfg.state.db != old_cfg.state.db {
            let new_store = Arc::new(
                StateStore::open(&new_cfg.state.db)
                    .map_err(|e| ServiceError::bad_request(format!("无法打开新状态库: {e}")))?,
            );
            *self.store.write().unwrap() = new_store;
        }
        if new_cfg.download.workers != old_cfg.download.workers {
            *self.semaphore.write().unwrap() = Arc::new(Semaphore::new(new_cfg.download.workers.max(1)));
        }
        self.auth.set_password(new_cfg.web.password.clone());
        *self.config.write().unwrap() = new_cfg.clone();
        Ok(new_cfg)
    }

    pub async fn update_config(
        self: &Arc<Self>,
        payload: &Value,
    ) -> Result<Value, ServiceError> {
        let old_cfg = self.config();
        let mut raw = load_raw_config_yaml(&self.config_path);
        Self::apply_config_patch(&old_cfg, &mut raw, payload)?;
        let new_cfg = self.commit_raw_config_yaml(&old_cfg, &raw)?;

        let needs_reconnect = new_cfg.telegram != old_cfg.telegram || new_cfg.network != old_cfg.network;
        let needs_bot_restart = needs_reconnect
            || new_cfg.bot.enabled != old_cfg.bot.enabled
            || new_cfg.bot.token != old_cfg.bot.token
            || new_cfg.bot.session != old_cfg.bot.session
            || new_cfg.bot.miniapp_url != old_cfg.bot.miniapp_url;

        if needs_reconnect {
            let was_listening = self.listener_state() == "listening";
            self.connect_telegram(was_listening || self.should_auto_start())
                .await;
        } else if self.connection_state() == "authorized" && self.listener_state() == "listening" {
            let _ = self.reload_listener().await;
        }

        if needs_bot_restart {
            let _ = self.bot.start(Arc::clone(self)).await;
        }

        self.publish_status();
        Ok(json!({
            "config": self.get_config_for_api(),
            "reconnected": needs_reconnect,
            "bot_restarted": needs_bot_restart,
            "status": self.get_status_summary(),
        }))
    }

    pub async fn set_speed_limit(&self, mbps: f64) -> Result<Value, ServiceError> {
        if !mbps.is_finite() || mbps < 0.0 {
            return Err(ServiceError::bad_request(
                "下载限速必须为非负数字（0 表示不限速）。",
            ));
        }
        let old_cfg = self.config();
        let mut raw = load_raw_config_yaml(&self.config_path);
        let patch = json!({
            "download": {
                "speed_limit_mbps": mbps,
            }
        });
        Self::apply_config_patch(&old_cfg, &mut raw, &patch)?;
        let new_cfg = self.commit_raw_config_yaml(&old_cfg, &raw)?;
        info!(
            "Updated download speed limit to {:.2} MB/s.",
            new_cfg.download.speed_limit_mbps
        );
        self.publish_status();
        Ok(json!({
            "ok": true,
            "speed_limit_mbps": new_cfg.download.speed_limit_mbps,
            "config": self.get_config_for_api(),
            "status": self.get_status_summary(),
        }))
    }

    pub async fn test_proxy(&self, proxy_url: Option<&str>) -> Result<ProxyTestResult, ServiceError> {
        let cfg_proxy = self.config().network.proxy_url;
        let effective = match proxy_url {
            Some(s) if s.contains("***@") => cfg_proxy.as_deref(),
            Some(s) => Some(s),
            None => cfg_proxy.as_deref(),
        };
        test_proxy_connectivity(effective)
            .await
            .map_err(|e| ServiceError::bad_request(e.0))
    }

    pub fn get_xray_status(&self) -> XrayStatus {
        read_xray_status(&self.config().web.xray_config_path)
    }

    pub async fn generate_xray_config(
        self: &Arc<Self>,
        vless_link: &str,
        listen: &str,
        socks_port: u16,
        http_port: u16,
        loglevel: &str,
        apply_proxy_url: Option<&str>,
    ) -> Result<Value, ServiceError> {
        let link = vless_link.trim();
        if link.is_empty() {
            return Err(ServiceError::bad_request("请输入 VLESS 链接。"));
        }
        build_vless_outbound(link).map_err(|e| ServiceError::bad_request(e.0))?;
        let out = self.config().web.xray_config_path;
        write_xray_config(
            link,
            &out,
            if listen.trim().is_empty() { "0.0.0.0" } else { listen.trim() },
            socks_port,
            http_port,
            if loglevel.trim().is_empty() { "warning" } else { loglevel.trim() },
        )
        .map_err(|e| ServiceError::bad_request(e.0))?;
        info!("Generated Xray config at {}", out.display());

        if let Some(proxy) = apply_proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self
                .update_config(&json!({ "network": { "proxy_url": proxy } }))
                .await?;
        }
        Ok(json!({
            "xray": self.get_xray_status(),
            "applied_proxy": apply_proxy_url.unwrap_or(""),
        }))
    }

    // ------------------------------------------------------------------
    // Snapshots & Disk Usage
    // ------------------------------------------------------------------

    pub fn get_status_summary(&self) -> Value {
        let cfg = self.config();
        let active: Vec<ActiveDownload> = self
            .active_downloads
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        let total_speed: f64 = active.iter().map(|a| a.speed_bps).sum();
        let disk = self.get_disk_usage();
        let min_free_gb = cfg.download.min_free_gb;
        let disk_low_space = min_free_gb > 0.0
            && min_free_gb.is_finite()
            && disk.error.is_none()
            && (disk.free_bytes as f64) < (min_free_gb * 1024.0 * 1024.0 * 1024.0);
        let m = self.meta.read().unwrap();

        json!({
            "version": APP_VERSION,
            "uptime_seconds": self.started_at.elapsed().as_secs(),
            "connection_state": m.connection_state,
            "connection_error": m.connection_error,
            "has_credentials": cfg.has_telegram_credentials(),
            "awaiting_2fa": m.awaiting_2fa,
            "me": m.me,
            "listener_state": m.listener_state,
            "listener_error": m.listener_error,
            "configured_chats_count": cfg.download.chats.len(),
            "resolved_chats": m.resolved_chats,
            "active_downloads": active,
            "active_count": active.len(),
            "total_speed_bps": (total_speed * 10.0).round() / 10.0,
            "speed_limit_mbps": cfg.download.speed_limit_mbps,
            "min_free_gb": min_free_gb,
            "disk_low_space": disk_low_space,
            "backfill": m.backfill_state,
            "retry_failed": m.retry_failed_state,
            "proxy_redacted": redact_proxy_url(cfg.network.proxy_url.as_deref()),
            "workers": cfg.download.workers,
            "qr_status": m.qr_state.status,
            "bot": self.bot.status_dict(self),
            "memory": read_process_memory(),
        })
    }

    pub fn get_disk_usage(&self) -> DiskUsage {
        let target = self.config().download.destination;
        let mut probe = target.clone();
        while !probe.exists() {
            match probe.parent() {
                Some(p) if p != probe => probe = p.to_path_buf(),
                _ => break,
            }
        }
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            if let Ok(c_path) = CString::new(probe.as_os_str().as_bytes()) {
                let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
                if rc == 0 {
                    let block = stat.f_frsize as u64;
                    let total = stat.f_blocks as u64 * block;
                    let free = stat.f_bavail as u64 * block;
                    let used = total.saturating_sub(stat.f_bfree as u64 * block);
                    let used_percent = if total > 0 {
                        ((used as f64 / total as f64) * 1000.0).round() / 10.0
                    } else {
                        0.0
                    };
                    return DiskUsage {
                        path: target.to_string_lossy().into_owned(),
                        total_bytes: total,
                        used_bytes: used,
                        free_bytes: free,
                        used_percent,
                        error: None,
                    };
                }
            }
        }
        DiskUsage {
            path: target.to_string_lossy().into_owned(),
            total_bytes: 0,
            used_bytes: 0,
            free_bytes: 0,
            used_percent: 0.0,
            error: Some("Unable to query disk usage".into()),
        }
    }

    pub fn get_overview(&self) -> Value {
        let store = self.store();
        let recent = store.list_downloads(None, None, None, 8, 0).items;
        json!({
            "status": self.get_status_summary(),
            "stats": store.get_stats(),
            "disk": self.get_disk_usage(),
            "recent_downloads": recent,
        })
    }

    pub fn publish_status(&self) {
        self.hub.publish_json("status", &self.get_status_summary());
    }

    fn require_authorized_client(&self) -> Result<Client, ServiceError> {
        if self.connection_state() != "authorized" {
            return Err(ServiceError::bad_request(
                "Telegram 尚未登录，请先在「Telegram 账号」页面完成登录。",
            ));
        }
        self.user_client_ref
            .read()
            .unwrap()
            .as_ref()
            .map(|(c, _)| c.clone())
            .ok_or_else(|| ServiceError::bad_request("Telegram 客户端未就绪。"))
    }
}

async fn poll_qr_login(
    service: Arc<DownloaderService>,
    client: Client,
    api_id: i32,
    api_hash: String,
    expires: i64,
) {
    let deadline = Instant::now() + Duration::from_secs(35);
    let req = tl::functions::auth::ExportLoginToken {
        api_id,
        api_hash,
        except_ids: Vec::new(),
    };
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1800)).await;
        if unix_now_f64() as i64 >= expires {
            break;
        }
        match client.invoke(&req).await {
            Ok(tl::enums::auth::LoginToken::Success(_)) => {
                service.meta.write().unwrap().qr_state = QrState {
                    status: "authorized".into(),
                    svg: None,
                    expires_at: None,
                    error: None,
                };
                service.connect_telegram(service.should_auto_start()).await;
                return;
            }
            Ok(tl::enums::auth::LoginToken::MigrateTo(mig)) => {
                if let Err(e) = service.import_qr_token(&client, mig.dc_id, mig.token).await {
                    service.meta.write().unwrap().qr_state = QrState {
                        status: "error".into(),
                        svg: None,
                        expires_at: None,
                        error: Some(e.message),
                    };
                    service.publish_status();
                    return;
                }
                service.meta.write().unwrap().qr_state = QrState {
                    status: "authorized".into(),
                    svg: None,
                    expires_at: None,
                    error: None,
                };
                service.connect_telegram(service.should_auto_start()).await;
                return;
            }
            Ok(tl::enums::auth::LoginToken::Token(_)) => {
                continue;
            }
            Err(err) if err.is("SESSION_PASSWORD_NEEDED") => {
                {
                    let mut m = service.meta.write().unwrap();
                    m.awaiting_2fa = true;
                    m.qr_state = QrState {
                        status: "password_required".into(),
                        svg: None,
                        expires_at: None,
                        error: None,
                    };
                }
                service.publish_status();
                return;
            }
            Err(err) => {
                service.meta.write().unwrap().qr_state = QrState {
                    status: "error".into(),
                    svg: None,
                    expires_at: None,
                    error: Some(err.to_string()),
                };
                service.publish_status();
                return;
            }
        }
    }
    service.meta.write().unwrap().qr_state = QrState {
        status: "expired".into(),
        svg: None,
        expires_at: None,
        error: Some("二维码已过期，请点击刷新。".into()),
    };
    service.publish_status();
}

pub fn render_qr_svg(url: &str) -> Result<String, ServiceError> {
    let code = QrCode::new(url.as_bytes())
        .map_err(|e| ServiceError::bad_request(format!("QR code encode failed: {e}")))?;
    let svg_str = code
        .render::<svg::Color>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#0f172a"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build();
    Ok(svg_str)
}

fn serialize_user(user: &grammers_client::peer::User) -> UserProfile {
    let first = user.first_name().unwrap_or("").to_string();
    let last = user.last_name().unwrap_or("").to_string();
    let username = user.username().unwrap_or("").to_string();
    let id = user.id().bare_id_unchecked();
    let display_name = match (first.trim().is_empty(), last.trim().is_empty()) {
        (false, false) => format!("{first} {last}"),
        (false, true) => first.clone(),
        (true, false) => last.clone(),
        (true, true) => {
            if !username.is_empty() {
                username.clone()
            } else {
                id.to_string()
            }
        }
    };
    let phone_raw = user.phone().unwrap_or("");
    let phone_norm = if !phone_raw.is_empty() && !phone_raw.starts_with('+') {
        format!("+{phone_raw}")
    } else {
        phone_raw.to_string()
    };
    UserProfile {
        id,
        first_name: first,
        last_name: last,
        display_name,
        username,
        phone_masked: mask_phone(&phone_norm),
    }
}

fn mask_phone(phone: &str) -> String {
    let chars: Vec<char> = phone.trim().chars().collect();
    if chars.len() <= 6 {
        return phone.trim().to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 3..].iter().collect();
    format!("{head}****{tail}")
}

fn mask_secret(s: &str, head_len: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= head_len + 6 {
        let head: String = chars[..head_len].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}••••{tail}")
    } else {
        "••••".into()
    }
}

fn ensure_yaml_section<'a>(
    root: &'a mut YamlValue,
    name: &str,
) -> &'a mut serde_yaml_ng::Mapping {
    if !root.is_mapping() {
        *root = YamlValue::Mapping(Default::default());
    }
    let map = root.as_mapping_mut().unwrap();
    let key = YamlValue::String(name.to_string());
    if !map.get(&key).map(|v| v.is_mapping()).unwrap_or(false) {
        map.insert(key.clone(), YamlValue::Mapping(Default::default()));
    }
    map.get_mut(&key).unwrap().as_mapping_mut().unwrap()
}

fn raw_str(sec: Option<&YamlValue>, key: &str, fallback: &str) -> String {
    sec.and_then(|v| v.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

fn value_to_trimmed_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn value_to_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    }
}

fn parse_keywords_json(val: &Value) -> Vec<String> {
    if let Some(s) = val.as_str() {
        return parse_keywords_str(s);
    }
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        } else if let Some(n) = item.as_number() {
            out.push(n.to_string());
        }
    }
    out
}

fn bump_outcome(
    outcome: DownloadOutcome,
    downloaded: &mut u64,
    already_done: &mut u64,
    duplicate: &mut u64,
    skipped: &mut u64,
    failed: &mut u64,
) {
    match outcome {
        DownloadOutcome::Done => *downloaded += 1,
        DownloadOutcome::AlreadyDone => *already_done += 1,
        DownloadOutcome::Duplicate => *duplicate += 1,
        DownloadOutcome::Skipped => *skipped += 1,
        DownloadOutcome::Failed => *failed += 1,
        DownloadOutcome::Ignored => {}
    }
}
