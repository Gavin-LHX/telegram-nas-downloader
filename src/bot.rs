use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use grammers_client::Client;
use grammers_client::message::{Button, InputMessage, ReplyMarkup};
use grammers_client::update::{CallbackQuery, Update};
use grammers_mtsender::{
    ConnectionParams, InvocationError, SenderPool, SenderPoolHandle, UpdatesConfiguration,
};
use grammers_session::Session;
use grammers_session::types::PeerId;
use grammers_tl_types as tl;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::downloader::format_bytes;
use crate::network::{ProxyBridge, redact_proxy_url};
use crate::service::DownloaderService;
use crate::session::RusqliteSession;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TelegramPeerTarget {
    Channel(i64),
    Username(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramMessageRef {
    pub peer: TelegramPeerTarget,
    pub message_id: i32,
    pub raw_url: String,
}

fn tg_link_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://)?(?:t\.me|telegram\.me)/(?:(c)/(\d+)|([A-Za-z][A-Za-z0-9_]{3,}))/(?:(\d+)/)?(\d+)",
        )
        .unwrap()
    })
}

pub fn parse_telegram_message_links(text: &str) -> Vec<TelegramMessageRef> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen: HashSet<(TelegramPeerTarget, i32)> = HashSet::new();
    for caps in tg_link_regex().captures_iter(text) {
        let Some(msg_id) = caps.get(5).and_then(|m| m.as_str().parse::<i32>().ok()) else {
            continue;
        };
        let peer = if let Some(priv_id) = caps.get(2) {
            let Ok(bare) = priv_id.as_str().parse::<i64>() else {
                continue;
            };
            TelegramPeerTarget::Channel(-(1_000_000_000_000 + bare))
        } else if let Some(uname) = caps.get(3) {
            let lower = uname.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "joinchat" | "addstickers" | "addemoji" | "proxy" | "socks" | "share" | "s"
            ) {
                continue;
            }
            TelegramPeerTarget::Username(format!("@{}", uname.as_str()))
        } else {
            continue;
        };

        if seen.insert((peer.clone(), msg_id)) {
            out.push(TelegramMessageRef {
                peer,
                message_id: msg_id,
                raw_url: caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string(),
            });
        }
    }
    out
}

pub fn make_webview_button(text: &str, url: &str) -> Button {
    Button::webview(text, url)
}

const BOT_COMMANDS: &[(&str, &str)] = &[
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
    ("mem", "查看内存占用并触发缓存回收"),
    ("cleanup", "清理失效记录与临时残留文件"),
    ("speed", "查看或设置下载限速 (MB/s，0 为不限速)"),
    ("id", "查看你的 Telegram User ID"),
];

#[derive(Debug, Clone, Serialize)]
pub struct BotInfo {
    pub id: i64,
    pub username: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BotStatus {
    pub enabled: bool,
    pub has_token: bool,
    pub state: String,
    pub error: Option<String>,
    pub bot: Option<BotInfo>,
    pub miniapp_url: String,
    pub allowed_user_ids: Vec<i64>,
    pub effective_allowed_user_ids: Vec<i64>,
    pub using_owner_default: bool,
    pub notify_on_complete: bool,
    pub notify_on_failure: bool,
    pub notify_on_backfill: bool,
    pub allow_direct_downloads: bool,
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

struct BotRuntime {
    client: Client,
    pool_handle: SenderPoolHandle,
    session: Arc<RusqliteSession>,
    pool_task: JoinHandle<()>,
    updates_task: JoinHandle<()>,
    _proxy_bridge: ProxyBridge,
}

struct BotInnerState {
    state: String,
    error: Option<String>,
    bot_info: Option<BotInfo>,
    last_failure_notify: Option<Instant>,
}

pub struct TelegramBotController {
    lifecycle: AsyncMutex<Option<BotRuntime>>,
    meta: RwLock<BotInnerState>,
    client_handle: RwLock<Option<(Client, Arc<RusqliteSession>)>>,
}

impl Default for TelegramBotController {
    fn default() -> Self {
        Self::new()
    }
}

impl TelegramBotController {
    pub fn new() -> Self {
        Self {
            lifecycle: AsyncMutex::new(None),
            meta: RwLock::new(BotInnerState {
                state: "disabled".into(),
                error: None,
                bot_info: None,
                last_failure_notify: None,
            }),
            client_handle: RwLock::new(None),
        }
    }

    pub fn current_state(&self) -> String {
        self.meta
            .read()
            .map(|m| m.state.clone())
            .unwrap_or_else(|_| "disabled".into())
    }

    pub fn client(&self) -> Option<Client> {
        self.client_handle
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|(c, _)| c.clone()))
    }

    pub fn status_dict(&self, service: &DownloaderService) -> BotStatus {
        let cfg = service.config();
        let bot_cfg = &cfg.bot;
        let effective: Vec<i64> = {
            let mut v: Vec<i64> = service.effective_allowed_user_ids().into_iter().collect();
            v.sort_unstable();
            v
        };
        let meta = self.meta.read().unwrap();
        BotStatus {
            enabled: bot_cfg.enabled,
            has_token: bot_cfg.has_token(),
            state: meta.state.clone(),
            error: meta.error.clone(),
            bot: meta.bot_info.clone(),
            miniapp_url: bot_cfg.resolved_miniapp_url().unwrap_or_default(),
            allowed_user_ids: bot_cfg.allowed_user_ids.clone(),
            effective_allowed_user_ids: effective.clone(),
            using_owner_default: bot_cfg.allowed_user_ids.is_empty() && !effective.is_empty(),
            notify_on_complete: bot_cfg.notify_on_complete,
            notify_on_failure: bot_cfg.notify_on_failure,
            notify_on_backfill: bot_cfg.notify_on_backfill,
            allow_direct_downloads: bot_cfg.allow_direct_downloads,
        }
    }

    pub async fn start(&self, service: Arc<DownloaderService>) -> BotStatus {
        let mut guard = self.lifecycle.lock().await;
        self.stop_inner(&mut guard).await;

        let cfg = service.config();
        let bot_cfg = &cfg.bot;
        if !bot_cfg.enabled {
            self.set_meta("disabled", None, None);
            return self.status_dict(&service);
        }
        if !bot_cfg.has_token() {
            self.set_meta("unconfigured", Some("已开启 Bot，但尚未填写 Bot Token。".into()), None);
            return self.status_dict(&service);
        }
        if !cfg.has_telegram_credentials() {
            self.set_meta(
                "unconfigured",
                Some("Bot 运行依赖 Telegram API ID 和 API Hash，请先完成基础凭据配置。".into()),
                None,
            );
            return self.status_dict(&service);
        }

        self.set_meta("connecting", None, None);
        let token = bot_cfg.token.clone().unwrap_or_default();

        let connect_res: Result<BotRuntime, String> = async {
            let proxy_bridge = ProxyBridge::start(cfg.network.proxy_url.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            if let Some(ref p) = cfg.network.proxy_url {
                info!("Connecting Telegram Bot via proxy: {}", redact_proxy_url(Some(p)));
            }
            let session = Arc::new(
                RusqliteSession::open(&bot_cfg.session).map_err(|e| format!("Bot session error: {e}"))?,
            );
            let params = ConnectionParams {
                proxy_url: proxy_bridge.effective_socks5_url.clone(),
                updates_channel_capacity: NonZeroUsize::new(32).unwrap(),
                ..Default::default()
            };

            let pool = SenderPool::with_configuration(Arc::clone(&session), cfg.telegram.api_id, params);
            let pool_handle = pool.handle.thin.clone();
            let client = Client::new(pool.handle);
            let updates_rx = pool.updates;
            let runner = pool.runner;
            let pool_guard = AbortOnDrop::new(tokio::spawn(async move {
                runner.run().await;
            }));

            let authorized = tokio::time::timeout(Duration::from_secs(20), client.is_authorized())
                .await
                .map_err(|_| "Bot 连接 Telegram 超时。".to_string())?
                .map_err(|e| format!("Bot 授权检查失败: {e}"))?;

            let me = if authorized {
                tokio::time::timeout(Duration::from_secs(15), client.get_me())
                    .await
                    .map_err(|_| "获取 Bot 信息超时。".to_string())?
                    .map_err(|e| format!("获取 Bot 信息失败: {e}"))?
            } else {
                tokio::time::timeout(
                    Duration::from_secs(25),
                    client.bot_sign_in(&token, &cfg.telegram.api_hash),
                )
                .await
                .map_err(|_| "Bot Token 登录超时。".to_string())?
                .map_err(|e| format!("Bot Token 登录失败: {e}"))?
            };

            let bot_info = BotInfo {
                id: me.id().bare_id_unchecked(),
                username: me.username().unwrap_or("").to_string(),
                name: me.first_name().unwrap_or("Telegram Bot").to_string(),
            };
            info!(
                "Telegram Bot started as @{} (id={})",
                if bot_info.username.is_empty() {
                    &bot_info.name
                } else {
                    &bot_info.username
                },
                bot_info.id
            );

            sync_bot_metadata(&client, bot_cfg.resolved_miniapp_url().as_deref()).await;

            let mut update_stream = client
                .stream_updates(updates_rx, UpdatesConfiguration { catch_up: false })
                .await
                .map_err(|e| format!("Bot 启动更新流失败: {e}"))?;

            let svc_clone = Arc::clone(&service);
            let bot_client_clone = client.clone();
            let bot_concurrency = Arc::new(Semaphore::new(4));
            let updates_task = tokio::spawn(async move {
                loop {
                    match update_stream.next().await {
                        Ok(update) => {
                            let Ok(permit) = bot_concurrency.clone().acquire_owned().await else {
                                break;
                            };
                            let svc = Arc::clone(&svc_clone);
                            let cli = bot_client_clone.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_bot_update(svc, cli, update).await;
                            });
                        }
                        Err(InvocationError::Dropped(_)) => break,
                        Err(err) => {
                            warn!("Bot update stream transient error: {}", err);
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            });

            self.set_meta("running", None, Some(bot_info));
            if let Ok(mut ch) = self.client_handle.write() {
                *ch = Some((client.clone(), Arc::clone(&session)));
            }

            Ok(BotRuntime {
                client,
                pool_handle,
                session,
                pool_task: pool_guard.disarm(),
                updates_task,
                _proxy_bridge: proxy_bridge,
            })
        }
        .await;

        match connect_res {
            Ok(rt) => {
                *guard = Some(rt);
            }
            Err(err) => {
                error!("Failed to start Telegram Bot: {}", err);
                self.set_meta("error", Some(err), None);
            }
        }
        self.status_dict(&service)
    }

    pub async fn run_memory_hygiene(&self, disconnect_media_dcs: bool) {
        let guard = self.lifecycle.lock().await;
        if let Some(rt) = guard.as_ref() {
            rt.session.shrink_memory();
            if disconnect_media_dcs {
                let home_dc = rt.session.home_dc_id().unwrap_or(2);
                for dc in 1..=5 {
                    if dc != home_dc {
                        let _ = rt.pool_handle.disconnect_from_dc(dc);
                    }
                }
            }
        }
    }

    pub async fn stop(&self) {
        let mut guard = self.lifecycle.lock().await;
        self.stop_inner(&mut guard).await;
        self.set_meta("disabled", None, None);
    }

    async fn stop_inner(&self, guard: &mut Option<BotRuntime>) {
        if let Ok(mut ch) = self.client_handle.write() {
            *ch = None;
        }
        if let Some(rt) = guard.take() {
            rt.updates_task.abort();
            rt.client.disconnect();
            rt.pool_task.abort();
            let _ = rt.session;
        }
    }

    fn set_meta(&self, state: &str, error: Option<String>, bot_info: Option<BotInfo>) {
        if let Ok(mut m) = self.meta.write() {
            m.state = state.to_string();
            m.error = error;
            m.bot_info = bot_info;
        }
    }

    // ------------------------------------------------------------------
    // Push Notifications
    // ------------------------------------------------------------------

    pub fn notify_download_event(&self, service: Arc<DownloaderService>, payload: &Value) {
        if self.current_state() != "running" {
            return;
        }
        let cfg = service.config();
        let bot_cfg = &cfg.bot;
        let status = payload.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let source = payload.get("source").and_then(|v| v.as_str()).unwrap_or("watcher");
        if source == "bot_direct" {
            return;
        }

        if status == "done" && bot_cfg.notify_on_complete {
            if service.is_backfill_running() {
                return;
            }
            let filename = escape_html(
                payload
                    .get("filename")
                    .and_then(|v| v.as_str())
                    .unwrap_or("video"),
            );
            let chat_title = escape_html(
                payload
                    .get("chat_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            );
            let size = payload.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let speed = payload
                .get("speed_bps")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let speed_text = if speed > 0.0 {
                format!(" · {:.2} MB/s", speed / 1024.0 / 1024.0)
            } else {
                String::new()
            };
            let text = format!(
                "✅ <b>新视频已归档到 NAS</b>\n频道：{chat_title}\n文件：<code>{filename}</code>\n大小：{}{speed_text}",
                format_bytes(size)
            );
            self.spawn_broadcast(service, text, None);
            return;
        }

        if status == "failed" && bot_cfg.notify_on_failure {
            {
                let Ok(mut m) = self.meta.write() else {
                    return;
                };
                if let Some(last) = m.last_failure_notify
                    && last.elapsed() < Duration::from_secs(3)
                {
                    return;
                }
                m.last_failure_notify = Some(Instant::now());
            }
            let filename = escape_html(
                payload
                    .get("filename")
                    .and_then(|v| v.as_str())
                    .unwrap_or("video"),
            );
            let chat_title = escape_html(
                payload
                    .get("chat_title")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            );
            let err_str: String = payload
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("未知错误")
                .chars()
                .take(300)
                .collect();
            let text = format!(
                "❌ <b>视频下载失败</b>\n频道：{chat_title}\n文件：<code>{filename}</code>\n原因：<code>{}</code>",
                escape_html(&err_str)
            );
            let buttons = payload.get("record_id").and_then(|v| v.as_i64()).map(|rid| {
                ReplyMarkup::from_buttons(&[vec![Button::data(
                    "🔄 重试下载",
                    format!("retry:{rid}").into_bytes(),
                )]])
            });
            self.spawn_broadcast(service, text, buttons);
        }
    }

    pub fn notify_backfill_finished(
        &self,
        service: Arc<DownloaderService>,
        summary: &Value,
        error: Option<&str>,
    ) {
        if self.current_state() != "running" || !service.config().bot.notify_on_backfill {
            return;
        }
        if let Some(err) = error {
            let short: String = err.chars().take(300).collect();
            let text = format!(
                "❌ <b>历史补抓任务异常终止</b>\n原因：<code>{}</code>",
                escape_html(&short)
            );
            self.spawn_broadcast(service, text, None);
            return;
        }

        let cancelled = summary
            .get("cancelled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let status_label = if cancelled { "已手动停止" } else { "已完成" };
        let scanned = summary.get("messages_scanned").and_then(|v| v.as_u64()).unwrap_or(0);
        let videos = summary.get("videos_found").and_then(|v| v.as_u64()).unwrap_or(0);
        let downloaded = summary.get("downloaded").and_then(|v| v.as_u64()).unwrap_or(0);
        let already = summary.get("already_done").and_then(|v| v.as_u64()).unwrap_or(0);
        let dup = summary.get("duplicate").and_then(|v| v.as_u64()).unwrap_or(0);
        let skipped = summary.get("skipped").and_then(|v| v.as_u64()).unwrap_or(0);
        let failed = summary.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);

        let text = format!(
            "📥 <b>历史补抓{status_label}</b>\n扫描消息：{scanned} 条\n发现视频：{videos} 个\n新下载：<b>{downloaded}</b> 个\n已存在/去重：{} 个\n跳过：{skipped} 个 · 失败：<b>{failed}</b> 个",
            already + dup
        );
        let mut rows: Vec<Vec<Button>> = Vec::new();
        if failed > 0 {
            rows.push(vec![Button::data("🔄 重试全部失败", b"act:retry_failed".to_vec())]);
        }
        if let Some(url) = service.config().bot.resolved_miniapp_url()
            && url.to_ascii_lowercase().starts_with("https://")
        {
            rows.push(vec![make_webview_button("📱 在 Mini App 中查看", &url)]);
        }
        let markup = if rows.is_empty() {
            None
        } else {
            Some(ReplyMarkup::from_buttons(&rows))
        };
        self.spawn_broadcast(service, text, markup);
    }

    pub async fn send_test_notification(
        &self,
        service: &DownloaderService,
    ) -> Result<Value, String> {
        let Some((client, session)) = self.client_handle.read().ok().and_then(|g| g.clone()) else {
            return Err("Telegram Bot 当前未运行，请先启用并确认 Bot Token 有效。".into());
        };
        let mut targets: Vec<i64> = service.effective_allowed_user_ids().into_iter().collect();
        targets.sort_unstable();
        if targets.is_empty() {
            return Err("未找到授权接收人，请先配置 allowed_user_ids 或登录个人 Telegram 账号。".into());
        }

        let text = "🔔 <b>Telegram NAS Downloader 测试推送</b>\nBot 通知链路工作正常！你可以在此直接转发视频或发送 <code>t.me</code> 链接下载到 NAS。";
        let mut sent = 0usize;
        let mut errors = Vec::new();
        for uid in &targets {
            let Some(peer_id) = PeerId::user(*uid) else {
                continue;
            };
            let peer_ref = session
                .peer_ref(peer_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| peer_id.to_ambient_ref());
            let msg = InputMessage::new()
                .html(text)
                .reply_markup(build_main_buttons(service));
            match client.send_message(peer_ref, msg).await {
                Ok(_) => sent += 1,
                Err(e) => errors.push(format!("{uid}: {e}")),
            }
        }
        if sent == 0 {
            return Err(format!(
                "发送失败（请确认你已先在 Telegram 中打开 Bot 并发送过 /start）：{}",
                errors.join("; ")
            ));
        }
        Ok(serde_json::json!({
            "sent": sent,
            "total": targets.len(),
            "errors": errors,
        }))
    }

    fn spawn_broadcast(
        &self,
        service: Arc<DownloaderService>,
        html_text: String,
        markup: Option<ReplyMarkup>,
    ) {
        let Some((client, session)) = self.client_handle.read().ok().and_then(|g| g.clone()) else {
            return;
        };
        let markup_raw = markup.map(|m| m.raw);
        tokio::spawn(async move {
            let targets: Vec<i64> = service.effective_allowed_user_ids().into_iter().collect();
            for uid in targets {
                let Some(peer_id) = PeerId::user(uid) else {
                    continue;
                };
                let peer_ref = session
                    .peer_ref(peer_id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| peer_id.to_ambient_ref());
                let mut input = InputMessage::new().html(&html_text);
                if let Some(ref rm) = markup_raw {
                    input = input.reply_markup(ReplyMarkup { raw: rm.clone() });
                }
                if let Err(e) = client.send_message(peer_ref, input).await {
                    debug!("Failed to send Bot notification to {}: {}", uid, e);
                }
            }
        });
    }
}

async fn sync_bot_metadata(client: &Client, miniapp_url: Option<&str>) {
    let commands: Vec<tl::enums::BotCommand> = BOT_COMMANDS
        .iter()
        .map(|(cmd, desc)| {
            tl::types::BotCommand {
                ephemeral: false,
                command: (*cmd).to_string(),
                description: (*desc).to_string(),
            }
            .into()
        })
        .collect();
    if let Err(e) = client
        .invoke(&tl::functions::bots::SetBotCommands {
            scope: tl::enums::BotCommandScope::Default,
            lang_code: String::new(),
            commands,
        })
        .await
    {
        warn!("Failed to register Bot commands: {}", e);
    }

    let button = match miniapp_url {
        Some(url) if url.to_ascii_lowercase().starts_with("https://") => {
            tl::enums::BotMenuButton::Button(tl::types::BotMenuButton {
                text: "打开控制台".into(),
                url: url.to_string(),
            })
        }
        _ => tl::enums::BotMenuButton::Default,
    };
    if let Err(e) = client
        .invoke(&tl::functions::bots::SetBotMenuButton {
            user_id: tl::enums::InputUser::Empty,
            button,
        })
        .await
    {
        warn!("Failed to configure Bot menu button: {}", e);
    }
}

async fn handle_bot_update(service: Arc<DownloaderService>, _client: Client, update: Update) {
    match update {
        Update::NewMessage(msg) if !msg.outgoing() => {
            handle_bot_message(service, msg).await;
        }
        Update::CallbackQuery(query) => {
            handle_bot_callback(service, query).await;
        }
        _ => {}
    }
}

async fn handle_bot_message(
    service: Arc<DownloaderService>,
    msg: grammers_client::update::Message,
) {
    let sender_id = msg
        .sender_id()
        .and_then(|p| p.bot_api_dialog_id())
        .unwrap_or(0);
    let text = msg.text().trim();
    let is_private = msg.peer_id().kind() == grammers_session::types::PeerKind::User;

    if text.starts_with("/id") {
        let ok = service.effective_allowed_user_ids().contains(&sender_id);
        let badge = if ok { "✅ 已在授权白名单中" } else { "⛔ 尚未授权" };
        let _ = msg
            .reply(InputMessage::new().html(format!(
                "你的 Telegram User ID：<code>{sender_id}</code>\n状态：{badge}"
            )))
            .await;
        return;
    }

    if !service.effective_allowed_user_ids().contains(&sender_id) {
        if is_private {
            let _ = msg
                .reply(InputMessage::new().html(format!(
                    "⛔ 未授权访问。\n你的 User ID：<code>{sender_id}</code>\n如你是管理员，请在 WebUI 登录个人账号或将该 ID 添加到 <code>bot.allowed_user_ids</code>。"
                )))
                .await;
        }
        return;
    }

    if text.starts_with('/') {
        dispatch_command(&service, &msg, text).await;
        return;
    }

    if !service.config().bot.allow_direct_downloads {
        return;
    }

    if service.is_video_message(&msg) {
        let filename = match msg.media() {
            Some(grammers_client::media::Media::Document(doc)) => {
                doc.name().unwrap_or("").to_string()
            }
            _ => String::new(),
        };
        let display_name = if filename.is_empty() {
            format!("video_{}.mp4", msg.id())
        } else {
            filename
        };
        let size = match msg.media() {
            Some(grammers_client::media::Media::Document(doc)) => doc.size().unwrap_or(0) as u64,
            _ => 0,
        };
        let size_text = if size > 0 {
            format!(" ({})", format_bytes(size))
        } else {
            String::new()
        };
        let status_msg = msg
            .reply(InputMessage::new().html(format!(
                "⏳ 正在通过 MTProto 下载到 NAS：<code>{}</code>{size_text}",
                escape_html(&display_name)
            )))
            .await;

        let res = service.download_bot_message(&msg).await;
        if let Ok(sm) = status_msg {
            let body = match res {
                Ok(v) => {
                    let outcome = v.get("outcome").and_then(|x| x.as_str()).unwrap_or("failed");
                    match outcome {
                        "done" => {
                            let fp = v
                                .get("file_path")
                                .and_then(|x| x.as_str())
                                .unwrap_or(&display_name);
                            let sz = v.get("size").and_then(|x| x.as_u64()).unwrap_or(size);
                            format!(
                                "✅ <b>已保存到 NAS</b>\n文件：<code>{}</code>\n大小：{}",
                                escape_html(fp),
                                format_bytes(sz)
                            )
                        }
                        "already_done" | "duplicate" => {
                            "♻️ NAS 中已存在相同视频，已跳过重复下载。".into()
                        }
                        "skipped" => format!(
                            "⏭️ 已按规则跳过：{}",
                            escape_html(v.get("error").and_then(|x| x.as_str()).unwrap_or("不符合大小限制"))
                        ),
                        _ => format!(
                            "❌ 下载失败：{}",
                            escape_html(v.get("error").and_then(|x| x.as_str()).unwrap_or("请查看日志"))
                        ),
                    }
                }
                Err(e) => format!("❌ 下载出错：{}", escape_html(&e.message)),
            };
            let _ = sm.edit(InputMessage::new().html(body)).await;
        }
        return;
    }

    let links = parse_telegram_message_links(text);
    if !links.is_empty() {
        let status_msg = msg
            .reply(InputMessage::new().html(format!(
                "🔗 识别到 <b>{}</b> 条 Telegram 消息链接，正在拉取视频到 NAS...",
                links.len()
            )))
            .await;
        let res = service.download_from_links(links).await;
        if let Ok(sm) = status_msg {
            let body = match res {
                Ok(items) => {
                    let mut lines = vec!["<b>链接下载结果：</b>".to_string()];
                    for it in items {
                        let outcome = it.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
                        let icon = match outcome {
                            "done" => "✅",
                            "already_done" | "duplicate" => "♻️",
                            "skipped" => "⏭️",
                            "ignored" => "ℹ️",
                            _ => "❌",
                        };
                        let url = it.get("url").and_then(|v| v.as_str()).unwrap_or("");
                        let detail = it.get("detail").and_then(|v| v.as_str()).unwrap_or(outcome);
                        lines.push(format!(
                            "{icon} <code>{}</code> — {}",
                            escape_html(url),
                            escape_html(detail)
                        ));
                    }
                    lines.join("\n")
                }
                Err(e) => format!("❌ 链接下载失败：{}", escape_html(&e.message)),
            };
            let _ = sm.edit(InputMessage::new().html(body)).await;
        }
    }
}

async fn dispatch_command(
    service: &Arc<DownloaderService>,
    msg: &grammers_client::update::Message,
    text: &str,
) {
    let mut parts = text.split_whitespace();
    let raw_cmd = parts
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let arg = parts.next();

    match raw_cmd.as_str() {
        "/start" | "/help" => {
            let _ = msg
                .reply(
                    InputMessage::new()
                        .html(format_welcome_message(service))
                        .reply_markup(build_main_buttons(service)),
                )
                .await;
        }
        "/app" => {
            if let Some(url) = service.config().bot.resolved_miniapp_url()
                && url.to_ascii_lowercase().starts_with("https://")
            {
                let _ = msg
                    .reply(
                        InputMessage::new()
                            .html("📱 点击下方按钮直接打开 <b>Telegram NAS Downloader Mini App</b>：")
                            .reply_markup(ReplyMarkup::from_buttons(&[vec![make_webview_button(
                                "🚀 打开 Mini App 控制台",
                                &url,
                            )]])),
                    )
                    .await;
            } else {
                let _ = msg
                    .reply(InputMessage::new().html(
                        "⚠️ 尚未配置有效的 HTTPS Mini App 地址。\nTelegram 要求 Mini App 必须通过 <b>HTTPS</b> 访问（如 Cloudflare Tunnel / Nginx / Caddy 反代）。\n请在 WebUI「系统设置 → Telegram Bot & Mini App」或环境变量 <code>TELEGRAM_MINIAPP_URL</code> 中填入 <code>https://你的域名/miniapp</code>。",
                    ))
                    .await;
            }
        }
        "/status" => {
            let _ = msg
                .reply(
                    InputMessage::new()
                        .html(format_status_message(service))
                        .reply_markup(build_status_buttons(service)),
                )
                .await;
        }
        "/stats" => {
            let _ = msg
                .reply(InputMessage::new().html(format_stats_message(service)))
                .await;
        }
        "/chats" => {
            let _ = msg
                .reply(InputMessage::new().html(format_chats_message(service)))
                .await;
        }
        "/backfill" => {
            let limit = match arg {
                Some(raw) => match raw.parse::<usize>() {
                    Ok(v) if v >= 1 => Some(v),
                    _ => {
                        let _ = msg
                            .reply(InputMessage::new().html("用法：<code>/backfill 500</code>（正整数消息条数）"))
                            .await;
                        return;
                    }
                },
                None => None,
            };
            match service.start_backfill(limit, None).await {
                Ok(bf) => {
                    let lim = bf.get("limit").and_then(|v| v.as_u64()).unwrap_or(0);
                    let cnt = bf
                        .get("chats")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let _ = msg
                        .reply(
                            InputMessage::new()
                                .html(format!(
                                    "📥 已启动历史补抓（每频道最多 <b>{lim}</b> 条消息，共 <b>{cnt}</b> 个频道）。"
                                ))
                                .reply_markup(ReplyMarkup::from_buttons(&[vec![Button::data(
                                    "⏹ 停止补抓",
                                    b"act:stopbackfill".to_vec(),
                                )]])),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = msg
                        .reply(InputMessage::new().html(format!(
                            "⚠️ 无法启动补抓：{}",
                            escape_html(&e.message)
                        )))
                        .await;
                }
            }
        }
        "/stopbackfill" => {
            service.stop_backfill();
            let _ = msg.reply("⏹ 已发送停止补抓信号。").await;
        }
        "/pause" => {
            service.stop_listener().await;
            let _ = msg
                .reply(
                    InputMessage::new()
                        .text("⏸ 已暂停实时监听。")
                        .reply_markup(build_status_buttons(service)),
                )
                .await;
        }
        "/resume" => match service.start_listener(false).await {
            Ok(_) => {
                let _ = msg
                    .reply(
                        InputMessage::new()
                            .text("▶️ 已恢复实时监听。")
                            .reply_markup(build_status_buttons(service)),
                    )
                    .await;
            }
            Err(e) => {
                let _ = msg
                    .reply(InputMessage::new().html(format!(
                        "⚠️ 启动监听失败：{}",
                        escape_html(&e.message)
                    )))
                    .await;
            }
        },
        "/retry" => match service.retry_all_failed().await {
            Ok(res) => {
                let total = res.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
                let text = if total == 0 {
                    "✅ 当前没有失败的下载记录。".into()
                } else {
                    format!("🔄 已开始批量重试 <b>{total}</b> 条失败下载。")
                };
                let _ = msg.reply(InputMessage::new().html(text)).await;
            }
            Err(e) => {
                let _ = msg
                    .reply(InputMessage::new().html(format!(
                        "⚠️ 重试失败：{}",
                        escape_html(&e.message)
                    )))
                    .await;
            }
        },
        "/recent" => {
            let _ = msg
                .reply(InputMessage::new().html(format_recent_message(service)))
                .await;
        }
        "/mem" => {
            let gc = service.trigger_memory_gc().await;
            let _ = msg
                .reply(InputMessage::new().html(format_memory_gc_message(&gc)))
                .await;
        }
        "/cleanup" => {
            let res = service.cleanup_orphans_and_tmp().await;
            let removed_records = res
                .get("removed_records")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let removed_tmp = res
                .get("removed_tmp_files")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let freed_bytes = res
                .get("freed_bytes")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let freed_mb = freed_bytes as f64 / 1024.0 / 1024.0;
            let text = format!(
                "🧹 <b>残留清理完成</b>\n失效数据库记录：<b>{removed_records}</b> 条\n临时残留文件：<b>{removed_tmp}</b> 个\n释放空间：<b>{freed_mb:.2} MB</b>（{}）",
                format_bytes(freed_bytes)
            );
            let _ = msg.reply(InputMessage::new().html(text)).await;
        }
        "/speed" => {
            let Some(raw) = arg else {
                let current = service.config().download.speed_limit_mbps;
                let status_text = if current > 0.0 {
                    format!("<b>{current:.2} MB/s</b>")
                } else {
                    "<b>不限速</b>".to_string()
                };
                let _ = msg
                    .reply(InputMessage::new().html(format!(
                        "⚡ 当前下载限速：{status_text}\n用法：<code>/speed 5</code>（设为 5 MB/s）或 <code>/speed 0</code>（取消限速）"
                    )))
                    .await;
                return;
            };
            match raw.parse::<f64>() {
                Ok(mbps) if mbps.is_finite() && mbps >= 0.0 => {
                    match service.set_speed_limit(mbps).await {
                        Ok(res) => {
                            let applied = res
                                .get("speed_limit_mbps")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(mbps);
                            let body = if applied > 0.0 {
                                format!("⚡ 下载限速已更新为 <b>{applied:.2} MB/s</b>，已保存配置。")
                            } else {
                                "⚡ 已取消下载限速（不限速），已保存配置。".to_string()
                            };
                            let _ = msg.reply(InputMessage::new().html(body)).await;
                        }
                        Err(e) => {
                            let _ = msg
                                .reply(InputMessage::new().html(format!(
                                    "⚠️ 更新下载限速失败：{}",
                                    escape_html(&e.message)
                                )))
                                .await;
                        }
                    }
                }
                _ => {
                    let _ = msg
                        .reply(InputMessage::new().html(
                            "用法：<code>/speed 5</code>（单位 MB/s，非负数字；<code>/speed 0</code> 表示不限速）",
                        ))
                        .await;
                }
            }
        }
        _ => {
            let _ = msg
                .reply("未识别的命令，发送 /start 查看可用指令与控制面板。")
                .await;
        }
    }
}

async fn handle_bot_callback(service: Arc<DownloaderService>, query: CallbackQuery) {
    let sender_id = query.sender_id().bot_api_dialog_id().unwrap_or(0);
    if !service.effective_allowed_user_ids().contains(&sender_id) {
        let _ = query.answer().alert("⛔ 无权操作").send().await;
        return;
    }
    let data = String::from_utf8_lossy(query.data()).to_string();

    if data == "act:status" {
        let _ = query
            .answer()
            .text("状态已刷新")
            .edit(
                InputMessage::new()
                    .html(format_status_message(&service))
                    .reply_markup(build_status_buttons(&service)),
            )
            .await;
    } else if data == "act:pause" {
        service.stop_listener().await;
        let _ = query
            .answer()
            .text("已暂停监听")
            .edit(
                InputMessage::new()
                    .html(format_status_message(&service))
                    .reply_markup(build_status_buttons(&service)),
            )
            .await;
    } else if data == "act:resume" {
        match service.start_listener(false).await {
            Ok(_) => {
                let _ = query
                    .answer()
                    .text("已恢复监听")
                    .edit(
                        InputMessage::new()
                            .html(format_status_message(&service))
                            .reply_markup(build_status_buttons(&service)),
                    )
                    .await;
            }
            Err(e) => {
                let _ = query
                    .answer()
                    .alert(format!("启动失败: {}", e.message))
                    .send()
                    .await;
            }
        }
    } else if let Some(raw_limit) = data.strip_prefix("act:backfill:") {
        let limit = raw_limit
            .parse::<usize>()
            .unwrap_or_else(|_| service.config().download.history_limit.max(1));
        match service.start_backfill(Some(limit), None).await {
            Ok(_) => {
                let _ = query
                    .answer()
                    .text(format!("已启动补抓（每频道 {limit} 条）"))
                    .edit(
                        InputMessage::new()
                            .html(format_status_message(&service))
                            .reply_markup(build_status_buttons(&service)),
                    )
                    .await;
            }
            Err(e) => {
                let _ = query
                    .answer()
                    .alert(e.message.chars().take(180).collect::<String>())
                    .send()
                    .await;
            }
        }
    } else if data == "act:stopbackfill" {
        service.stop_backfill();
        let _ = query.answer().text("已请求停止补抓").send().await;
    } else if data == "act:retry_failed" {
        match service.retry_all_failed().await {
            Ok(res) => {
                let msg = res
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "已开始重试 {} 条失败记录",
                            res.get("total").and_then(|v| v.as_u64()).unwrap_or(0)
                        )
                    });
                let _ = query.answer().text(msg).send().await;
            }
            Err(e) => {
                let _ = query
                    .answer()
                    .alert(e.message.chars().take(180).collect::<String>())
                    .send()
                    .await;
            }
        }
    } else if let Some(raw_id) = data.strip_prefix("retry:") {
        if let Ok(rid) = raw_id.parse::<i64>() {
            match service.retry_download(rid).await {
                Ok(_) => {
                    let _ = query.answer().text("🔄 已加入重新下载队列").send().await;
                }
                Err(e) => {
                    let _ = query
                        .answer()
                        .alert(e.message.chars().take(180).collect::<String>())
                        .send()
                        .await;
                }
            }
        } else {
            let _ = query.answer().alert("无效记录 ID").send().await;
        }
    } else {
        let _ = query.answer().text("未知操作").send().await;
    }
}

fn build_main_buttons(service: &DownloaderService) -> ReplyMarkup {
    let mut rows: Vec<Vec<Button>> = Vec::new();
    if let Some(url) = service.config().bot.resolved_miniapp_url()
        && url.to_ascii_lowercase().starts_with("https://")
    {
        rows.push(vec![make_webview_button("📱 打开 Mini App 控制台", &url)]);
    }
    let st = service.get_status_summary();
    let toggle = if st.get("listener_state").and_then(|v| v.as_str()) == Some("listening") {
        Button::data("⏸ 暂停监听", b"act:pause".to_vec())
    } else {
        Button::data("▶️ 启动监听", b"act:resume".to_vec())
    };
    rows.push(vec![Button::data("📊 运行状态", b"act:status".to_vec()), toggle]);
    rows.push(vec![
        Button::data("📥 补抓最近 200 条", b"act:backfill:200".to_vec()),
        Button::data("🔄 重试失败", b"act:retry_failed".to_vec()),
    ]);
    ReplyMarkup::from_buttons(&rows)
}

fn build_status_buttons(service: &DownloaderService) -> ReplyMarkup {
    let mut rows: Vec<Vec<Button>> = Vec::new();
    if let Some(url) = service.config().bot.resolved_miniapp_url()
        && url.to_ascii_lowercase().starts_with("https://")
    {
        rows.push(vec![make_webview_button("📱 打开 Mini App", &url)]);
    }
    let st = service.get_status_summary();
    let toggle = if st.get("listener_state").and_then(|v| v.as_str()) == Some("listening") {
        Button::data("⏸ 暂停监听", b"act:pause".to_vec())
    } else {
        Button::data("▶️ 启动监听", b"act:resume".to_vec())
    };
    rows.push(vec![Button::data("🔄 刷新", b"act:status".to_vec()), toggle]);
    if service.is_backfill_running() {
        rows.push(vec![Button::data("⏹ 停止历史补抓", b"act:stopbackfill".to_vec())]);
    }
    ReplyMarkup::from_buttons(&rows)
}

fn format_welcome_message(service: &DownloaderService) -> String {
    let st = service.get_status_summary();
    let lstate = st.get("listener_state").and_then(|v| v.as_str()).unwrap_or("stopped");
    let listener_label = match lstate {
        "listening" => "🟢 监听中",
        "stopped" => "⏸ 已暂停",
        "starting" => "🟡 启动中",
        "error" => "🔴 异常",
        other => other,
    };
    let chats = st.get("configured_chats_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let active = st.get("active_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let direct_tip = if service.config().bot.allow_direct_downloads {
        "\n• 直接<b>转发视频</b>或发送 <code>https://t.me/...</code> 链接，即可通过 MTProto 直下到 NAS（突破 20MB 限制）"
    } else {
        ""
    };
    format!(
        "🤖 <b>Telegram NAS Downloader (Rust)</b>\n\n当前监听状态：{listener_label}（{chats} 个频道）\n活跃下载：{active} 个\n\n<b>常用操作：</b>\n• <code>/status</code> 查看实时进度与 NAS 剩余空间\n• <code>/backfill 500</code> 补抓最近 500 条历史消息\n• <code>/pause</code> / <code>/resume</code> 暂停或恢复监听\n• <code>/retry</code> 重试全部失败任务 · <code>/recent</code> 最近记录\n• <code>/mem</code> 查看进程内存（RSS/HWM/Anon）并回收缓存\n• <code>/cleanup</code> 清理失效记录与临时残留文件\n• <code>/speed [MB/s]</code> 查看或设置下载限速（0 为不限速）{direct_tip}"
    )
}

fn format_memory_gc_message(gc: &Value) -> String {
    let mb = |obj: &Value, key: &str| -> String {
        obj.get(key)
            .and_then(|v| v.as_u64())
            .map(|b| format!("{:.1} MB", b as f64 / 1024.0 / 1024.0))
            .unwrap_or_else(|| "-".into())
    };
    let before = gc.get("before").filter(|v| v.is_object());
    let after = gc.get("after").filter(|v| v.is_object());
    match (before, after) {
        (Some(b), Some(a)) => format!(
            "🧠 <b>内存状态与回收完成</b>\nRSS：<b>{}</b>（回收前 {}）\n私有堆 Anon：<b>{}</b>（回收前 {}）\n峰值 HWM：<b>{}</b>",
            mb(a, "rss_bytes"),
            mb(b, "rss_bytes"),
            mb(a, "anon_bytes"),
            mb(b, "anon_bytes"),
            mb(a, "hwm_bytes")
        ),
        (_, Some(a)) => format!(
            "🧠 <b>内存状态与回收完成</b>\nRSS：<b>{}</b>\n私有堆 Anon：<b>{}</b>\n峰值 HWM：<b>{}</b>",
            mb(a, "rss_bytes"),
            mb(a, "anon_bytes"),
            mb(a, "hwm_bytes")
        ),
        _ => "🧠 已执行内存回收与 SQLite 缓存收缩（当前系统不支持读取 /proc 内存指标）。".into(),
    }
}

fn format_status_message(service: &DownloaderService) -> String {
    let ov = service.get_overview();
    let st = &ov["status"];
    let stats = &ov["stats"];
    let disk = &ov["disk"];

    let conn = st["connection_state"].as_str().unwrap_or("unconfigured");
    let conn_label = match conn {
        "authorized" => "🟢 已登录",
        "unauthorized" => "🟡 待登录",
        "unconfigured" => "⚪ 未配置凭据",
        "connecting" => "🟡 连接中",
        _ => "🔴 连接异常",
    };
    let lstate = st["listener_state"].as_str().unwrap_or("stopped");
    let listener_label = match lstate {
        "listening" => "🟢 实时监听中",
        "stopped" => "⏸ 已暂停",
        "starting" => "🟡 启动中",
        _ => "🔴 监听异常",
    };
    let me_label = st["me"]["display_name"]
        .as_str()
        .map(|s| format!(" ({})", escape_html(s)))
        .unwrap_or_default();

    let done = stats["counts"]["done"].as_i64().unwrap_or(0);
    let failed = stats["counts"]["failed"].as_i64().unwrap_or(0);
    let done_bytes = stats["total_done_bytes"].as_u64().unwrap_or(0);
    let chats_cnt = st["configured_chats_count"].as_u64().unwrap_or(0);

    let mut lines = vec![
        "📊 <b>运行状态总览</b>".to_string(),
        format!("个人账号：{conn_label}{me_label}"),
        format!("监听状态：{listener_label} · {chats_cnt} 个频道"),
        format!(
            "归档统计：已完成 <b>{done}</b>（{}） · 失败 <b>{failed}</b>",
            format_bytes(done_bytes)
        ),
    ];

    if let Some(total) = disk["total_bytes"].as_u64().filter(|&v| v > 0) {
        let free = disk["free_bytes"].as_u64().unwrap_or(0);
        let pct = disk["used_percent"].as_f64().unwrap_or(0.0);
        lines.push(format!(
            "NAS 空间：剩余 <b>{}</b> / {} ({pct:.1}%)",
            format_bytes(free),
            format_bytes(total)
        ));
    }

    if let Some(arr) = st["active_downloads"].as_array()
        && !arr.is_empty()
    {
        lines.push(format!("\n⏬ <b>正在下载（{}）</b>：", arr.len()));
        for it in arr.iter().take(5) {
            let pct = it["percent"].as_f64().unwrap_or(0.0);
            let spd = it["speed_bps"].as_f64().unwrap_or(0.0) / 1024.0 / 1024.0;
            let name: String = it["filename"]
                .as_str()
                .unwrap_or("video")
                .chars()
                .take(36)
                .collect();
            lines.push(format!(
                "• <code>{}</code>\n  {} {pct:.1}% · {spd:.1} MB/s",
                escape_html(&name),
                text_progress_bar(pct, 10)
            ));
        }
    } else {
        lines.push("\n⏬ 活跃下载：当前空闲".into());
    }

    if st["backfill"]["running"].as_bool().unwrap_or(false) {
        let p = &st["backfill"]["progress"];
        let cur = p["current_chat"].as_str().unwrap_or("-");
        let scanned = p["messages_scanned"].as_u64().unwrap_or(0);
        let dl = p["downloaded"].as_u64().unwrap_or(0);
        lines.push(format!(
            "\n📥 <b>补抓进行中</b>：{}（已扫 {scanned} · 新下 {dl}）",
            escape_html(cur)
        ));
    }

    lines.join("\n")
}

fn format_stats_message(service: &DownloaderService) -> String {
    let stats = service.store().get_stats();
    let done = stats.counts.get("done").copied().unwrap_or(0);
    let failed = stats.counts.get("failed").copied().unwrap_or(0);
    let dup = stats.counts.get("duplicate").copied().unwrap_or(0);
    let skip = stats.counts.get("skipped").copied().unwrap_or(0);

    let mut lines = vec![
        "📈 <b>NAS 归档统计</b>".to_string(),
        format!("已完成：<b>{done}</b> 个（{}）", format_bytes(stats.total_done_bytes)),
        format!(
            "近 24h 新增：<b>{}</b> 个（{}）",
            stats.recent_24h_count,
            format_bytes(stats.recent_24h_bytes)
        ),
        format!("失败：{failed} · 去重：{dup} · 跳过：{skip}"),
    ];
    if !stats.by_chat.is_empty() {
        lines.push("\n<b>频道空间排行：</b>".into());
        for row in stats.by_chat.iter().take(8) {
            lines.push(format!(
                "• {}：{} 个（{}）",
                escape_html(&row.chat_title),
                row.done_count,
                format_bytes(row.total_bytes)
            ));
        }
    }
    lines.join("\n")
}

fn format_chats_message(service: &DownloaderService) -> String {
    let cfg = service.config();
    if cfg.download.chats.is_empty() {
        return "当前尚未配置监听频道，可在 WebUI 或 Mini App 中勾选添加。".into();
    }
    let resolved = service.resolved_chats_snapshot();
    let mut lines = vec![format!("💬 <b>当前监听列表（{}）</b>：", cfg.download.chats.len())];
    for ch in &cfg.download.chats {
        let key = ch.as_display();
        if let Some(found) = resolved.iter().find(|r| r.input_str == key) {
            lines.push(format!(
                "• {} (<code>{}</code>)",
                escape_html(&found.title),
                escape_html(&key)
            ));
        } else {
            lines.push(format!("• <code>{}</code>", escape_html(&key)));
        }
    }
    lines.join("\n")
}

fn format_recent_message(service: &DownloaderService) -> String {
    let page = service.store().list_downloads(None, None, None, 8, 0);
    if page.items.is_empty() {
        return "暂无下载记录。".into();
    }
    let mut lines = vec!["🕒 <b>最近下载记录</b>：".to_string()];
    for it in page.items {
        let icon = match it.status.as_str() {
            "done" => "✅",
            "failed" => "❌",
            "downloading" => "⏬",
            "duplicate" => "♻️",
            "skipped" => "⏭️",
            _ => "•",
        };
        let name: String = if it.filename.is_empty() {
            format!("#{}", it.message_id)
        } else {
            it.filename.chars().take(42).collect()
        };
        lines.push(format!(
            "{icon} <code>{}</code> · {} ({})",
            escape_html(&name),
            format_bytes(it.size),
            escape_html(&it.chat_title)
        ));
    }
    lines.join("\n")
}

fn text_progress_bar(percent: f64, width: usize) -> String {
    let filled = ((percent / 100.0) * width as f64).round().clamp(0.0, width as f64) as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
