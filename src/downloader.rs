use std::collections::{BTreeSet, HashMap};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use grammers_client::Client;
use grammers_client::media::Media;
use grammers_client::message::Message;
use grammers_mtsender::InvocationError;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use serde::Serialize;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::config::{AppConfig, normalize_path, render_layout};
use crate::db::StateStore;

const DOWNLOAD_CHUNK_SIZE: i32 = 256 * 1024;
const FADVISE_INTERVAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILE_REF_REFRESHES: usize = 6;
const MAX_TRANSIENT_RETRIES: usize = 4;
const MAX_FLOOD_RETRIES: usize = 3;

fn advise_file_dontneed(file: &std::fs::File, offset: u64, len: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if len > 0 {
            let _ = unsafe {
                libc::posix_fadvise(
                    file.as_raw_fd(),
                    offset as libc::off_t,
                    len as libc::off_t,
                    libc::POSIX_FADV_DONTNEED,
                )
            };
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, len);
    }
}

pub fn is_file_reference_error(err: &InvocationError) -> bool {
    match err {
        InvocationError::Rpc(rpc) => {
            rpc.name.starts_with("FILE_REFERENCE_") || rpc.name == "FILEREF_UPGRADE_NEEDED"
        }
        _ => false,
    }
}

pub fn is_transient_download_error(err: &InvocationError) -> bool {
    match err {
        InvocationError::Io(_) | InvocationError::Dropped(_) => true,
        InvocationError::Rpc(rpc) => {
            rpc.code >= 500
                || matches!(
                    rpc.name.as_str(),
                    "TIMEOUT"
                        | "RPC_CALL_FAIL"
                        | "WORKER_BUSY_TOO_LONG_RETRY"
                        | "FILE_PARTS_INVALID"
                )
        }
        _ => false,
    }
}

async fn refresh_message_media(
    client: &Client,
    message: &Message,
    peer_ref_hint: Option<PeerRef>,
) -> Result<Media, String> {
    let peer_ref = match peer_ref_hint {
        Some(p) => p,
        None => match message.peer_ref().await {
            Ok(Some(p)) => p,
            Ok(None) => message.peer_id().to_ambient_ref(),
            Err(_) => message.peer_id().to_ambient_ref(),
        },
    };
    let fresh = client
        .get_messages_by_id(peer_ref, &[message.id()])
        .await
        .map_err(|e| format!("get_messages_by_id failed: {e}"))?
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(|| "Original message no longer available on Telegram".to_string())?;
    fresh
        .media()
        .ok_or_else(|| "Refreshed message no longer contains media".to_string())
}

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Clone, Serialize)]
pub struct ActiveDownload {
    pub key: String,
    pub task_id: String,
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i32,
    pub filename: String,
    pub target_path: String,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
    pub percent: f64,
    pub eta_seconds: Option<f64>,
    pub started_at: f64,
    pub updated_at: f64,
    #[serde(skip)]
    pub cancel_flag: Arc<AtomicBool>,
}

pub fn cancel_active_download(
    active: &Arc<Mutex<HashMap<String, ActiveDownload>>>,
    task_id: &str,
) -> bool {
    let Ok(map) = active.lock() else {
        return false;
    };
    if let Some(entry) = map.get(task_id) {
        entry.cancel_flag.store(true, Ordering::Relaxed);
        return true;
    }
    if let Some(entry) = map
        .values()
        .find(|entry| entry.task_id == task_id || entry.key == task_id)
    {
        entry.cancel_flag.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

pub fn matches_keyword_filters(
    caption: &str,
    filename: &str,
    include: &[String],
    exclude: &[String],
) -> bool {
    let has_include = include.iter().any(|k| !k.trim().is_empty());
    let has_exclude = exclude.iter().any(|k| !k.trim().is_empty());
    if !has_include && !has_exclude {
        return true;
    }
    let caption_lower = caption.to_lowercase();
    let filename_lower = filename.to_lowercase();
    let matches_any = |keywords: &[String]| {
        keywords.iter().any(|kw| {
            let needle = kw.trim().to_lowercase();
            !needle.is_empty()
                && (caption_lower.contains(&needle) || filename_lower.contains(&needle))
        })
    };
    if has_exclude && matches_any(exclude) {
        return false;
    }
    if has_include && !matches_any(include) {
        return false;
    }
    true
}

pub fn check_min_free_space(dir: &Path, min_free_gb: f64) -> Result<(), String> {
    if !min_free_gb.is_finite() || min_free_gb <= 0.0 {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let mut probe = dir.to_path_buf();
        while !probe.exists() {
            match probe.parent() {
                Some(p) if p != probe && !p.as_os_str().is_empty() => probe = p.to_path_buf(),
                _ => {
                    probe = PathBuf::from(".");
                    break;
                }
            }
        }
        let c_path = CString::new(probe.as_os_str().as_bytes())
            .map_err(|_| format!("无法检查磁盘剩余空间：路径无效 ({})", dir.display()))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "无法检查磁盘剩余空间 ({}): {}",
                probe.display(),
                err
            ));
        }
        let block = if stat.f_frsize > 0 {
            stat.f_frsize as u128
        } else {
            stat.f_bsize as u128
        };
        let free_bytes = (stat.f_bavail as u128).saturating_mul(block);
        let free_gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        if free_gb < min_free_gb {
            return Err(format!(
                "磁盘剩余空间不足：当前可用 {:.2} GB，低于最低保留阈值 {:.2} GB",
                free_gb, min_free_gb
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadEventPayload {
    pub status: String,
    pub record_id: Option<i64>,
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i32,
    pub filename: String,
    pub file_path: Option<String>,
    pub size: u64,
    pub speed_bps: f64,
    pub error: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadOutcome {
    Ignored,
    AlreadyDone,
    Skipped,
    Duplicate,
    Done,
    Failed,
}

impl DownloadOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::AlreadyDone => "already_done",
            Self::Skipped => "skipped",
            Self::Duplicate => "duplicate",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

pub type ActiveMap = Arc<Mutex<HashMap<String, ActiveDownload>>>;
pub type DownloadEventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i32,
    pub media_key: Option<String>,
    pub filename: String,
    pub extension: String,
    pub size: u64,
}

pub fn is_video_message(message: &Message, video_extensions: &BTreeSet<String>) -> bool {
    let Some(media) = message.media() else {
        return false;
    };
    let Media::Document(doc) = media else {
        return false;
    };
    if let Some(mime) = doc.mime_type()
        && mime.to_ascii_lowercase().starts_with("video/")
    {
        return true;
    }
    let ext = document_extension(&doc);
    if video_extensions.contains(&ext) {
        return true;
    }
    if let Some(tl::enums::Document::Document(raw_doc)) = &doc.raw.document {
        for attr in &raw_doc.attributes {
            if matches!(attr, tl::enums::DocumentAttribute::Video(_)) {
                return true;
            }
        }
    }
    false
}

fn document_extension(doc: &grammers_client::media::Document) -> String {
    if let Some(name) = doc.name()
        && let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str())
    {
        let clean = ext.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            return format!(".{clean}");
        }
    }
    if let Some(mime) = doc.mime_type() {
        let lower = mime.to_ascii_lowercase();
        if let Some(mapped) = match lower.as_str() {
            "video/mp4" => Some(".mp4"),
            "video/x-matroska" => Some(".mkv"),
            "video/webm" => Some(".webm"),
            "video/quicktime" => Some(".mov"),
            "video/x-msvideo" => Some(".avi"),
            "video/x-flv" => Some(".flv"),
            "video/mpeg" => Some(".mpeg"),
            "video/3gpp" => Some(".3gp"),
            "video/mp2t" => Some(".ts"),
            _ => None,
        } {
            return mapped.to_string();
        }
    }
    ".mp4".to_string()
}

fn extract_media_info(
    message: &Message,
    chat_title_override: Option<&str>,
) -> Option<(Media, MediaInfo)> {
    let media = message.media()?;
    let Media::Document(ref doc) = media else {
        return None;
    };
    let chat_id = message.peer_id().bot_api_dialog_id().unwrap_or(0);
    let chat_title = chat_title_override
        .map(ToString::to_string)
        .or_else(|| {
            message.peer().and_then(|p| {
                p.name()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| p.username())
                    .map(ToString::to_string)
            })
        })
        .unwrap_or_else(|| chat_id.to_string());

    let extension = document_extension(doc);
    let raw_name = doc.name().unwrap_or("").trim();
    let filename = if raw_name.is_empty() {
        format!("{}{}", message.id(), extension)
    } else if Path::new(raw_name).extension().is_none() {
        format!("{raw_name}{extension}")
    } else {
        raw_name.to_string()
    };

    let media_key = Some(format!("document:{}", doc.id()));
    let size = doc.size().unwrap_or(0) as u64;

    Some((
        media,
        MediaInfo {
            chat_id,
            chat_title,
            message_id: message.id(),
            media_key,
            filename,
            extension,
            size,
        },
    ))
}

#[allow(clippy::too_many_arguments)]
pub async fn download_message(
    client: &Client,
    config: &AppConfig,
    store: &StateStore,
    semaphore: &Arc<Semaphore>,
    active: &ActiveMap,
    sink: Option<&DownloadEventSink>,
    message: &Message,
    peer_ref_hint: Option<PeerRef>,
    force: bool,
    chat_title_override: Option<&str>,
    source: &str,
) -> DownloadOutcome {
    if !is_video_message(message, &config.download.video_extensions) {
        return DownloadOutcome::Ignored;
    }

    let Some((media, info)) = extract_media_info(message, chat_title_override) else {
        return DownloadOutcome::Ignored;
    };

    if !force && store.has_finished_message(info.chat_id, info.message_id) {
        debug!("Already processed {}/{}.", info.chat_id, info.message_id);
        return DownloadOutcome::AlreadyDone;
    }

    if !force {
        if let Some(reason) = size_skip_reason(config, &info) {
            store.mark_skipped(
                info.chat_id,
                info.message_id,
                info.media_key.as_deref(),
                &info.chat_title,
                &reason,
                info.size,
            );
            info!("Skipped {}/{}: {}", info.chat_id, info.message_id, reason);
            emit_download(
                sink,
                DownloadEventPayload {
                    status: "skipped".into(),
                    record_id: None,
                    chat_id: info.chat_id,
                    chat_title: info.chat_title,
                    message_id: info.message_id,
                    filename: info.filename,
                    file_path: None,
                    size: info.size,
                    speed_bps: 0.0,
                    error: Some(reason),
                    source: source.into(),
                },
            );
            return DownloadOutcome::Skipped;
        }

        if !matches_keyword_filters(
            message.text(),
            &info.filename,
            &config.download.include_keywords,
            &config.download.exclude_keywords,
        ) {
            let reason = "keyword filter";
            store.mark_skipped(
                info.chat_id,
                info.message_id,
                info.media_key.as_deref(),
                &info.chat_title,
                reason,
                info.size,
            );
            info!("Skipped {}/{}: {}", info.chat_id, info.message_id, reason);
            emit_download(
                sink,
                DownloadEventPayload {
                    status: "skipped".into(),
                    record_id: None,
                    chat_id: info.chat_id,
                    chat_title: info.chat_title,
                    message_id: info.message_id,
                    filename: info.filename,
                    file_path: None,
                    size: info.size,
                    speed_bps: 0.0,
                    error: Some(reason.into()),
                    source: source.into(),
                },
            );
            return DownloadOutcome::Skipped;
        }

        if config.download.dedupe_by_media
            && let Some((_, _, existing_path)) = store.find_done_media(info.media_key.as_deref())
            && existing_path.exists()
        {
            store.mark_duplicate(
                info.chat_id,
                info.message_id,
                info.media_key.as_deref(),
                &info.chat_title,
                &existing_path,
                info.size,
            );
            info!(
                "Skipped duplicate media {}/{}; existing file is {}.",
                info.chat_id,
                info.message_id,
                existing_path.display()
            );
            emit_download(
                sink,
                DownloadEventPayload {
                    status: "duplicate".into(),
                    record_id: None,
                    chat_id: info.chat_id,
                    chat_title: info.chat_title,
                    message_id: info.message_id,
                    filename: info.filename,
                    file_path: Some(existing_path.to_string_lossy().into_owned()),
                    size: info.size,
                    speed_bps: 0.0,
                    error: None,
                    source: source.into(),
                },
            );
            return DownloadOutcome::Duplicate;
        }
    }

    let msg_date = DateTime::from_timestamp(message.date().as_second(), 0).unwrap_or_else(Utc::now);
    let target_path = match resolve_target_path(config, msg_date, &info) {
        Ok(p) => p,
        Err(err) => {
            store.mark_failed(
                info.chat_id,
                info.message_id,
                info.media_key.as_deref(),
                &info.chat_title,
                None,
                info.size,
                &err,
            );
            error!(
                "Invalid target path for {}/{}: {}",
                info.chat_id, info.message_id, err
            );
            return DownloadOutcome::Failed;
        }
    };

    if target_path.exists() && !(config.download.overwrite || force) {
        let size = std::fs::metadata(&target_path)
            .map(|m| m.len())
            .unwrap_or(info.size);
        store.mark_done(
            info.chat_id,
            info.message_id,
            info.media_key.as_deref(),
            &info.chat_title,
            &target_path,
            size,
        );
        info!("File already exists, marked done: {}", target_path.display());
        let record_id = store
            .get_download_by_message(info.chat_id, info.message_id)
            .map(|r| r.id);
        emit_download(
            sink,
            DownloadEventPayload {
                status: "done".into(),
                record_id,
                chat_id: info.chat_id,
                chat_title: info.chat_title,
                message_id: info.message_id,
                filename: info.filename,
                file_path: Some(target_path.to_string_lossy().into_owned()),
                size,
                speed_bps: 0.0,
                error: None,
                source: source.into(),
            },
        );
        return DownloadOutcome::Done;
    }

    let Ok(_permit) = semaphore.clone().acquire_owned().await else {
        return DownloadOutcome::Failed;
    };

    let space_dir = target_path
        .parent()
        .unwrap_or(&config.download.destination);
    if let Err(err) = check_min_free_space(space_dir, config.download.min_free_gb) {
        warn!(
            "Aborted download {}/{} due to low disk space: {}",
            info.chat_id, info.message_id, err
        );
        return fail_download(store, sink, &info, Some(&target_path), err, source);
    }

    download_to_path(
        client,
        config,
        store,
        active,
        sink,
        message,
        peer_ref_hint,
        &media,
        &info,
        msg_date,
        &target_path,
        force,
        source,
    )
    .await
}

enum DownloadLoopError {
    Cancelled,
    Invocation(InvocationError),
}

impl From<InvocationError> for DownloadLoopError {
    fn from(err: InvocationError) -> Self {
        Self::Invocation(err)
    }
}

async fn sleep_interruptible(duration: Duration, cancel_flag: &AtomicBool) -> bool {
    let mut remaining = duration;
    let step = Duration::from_millis(200);
    while !remaining.is_zero() {
        if cancel_flag.load(Ordering::Relaxed) {
            return true;
        }
        let chunk = remaining.min(step);
        tokio::time::sleep(chunk).await;
        remaining = remaining.saturating_sub(chunk);
    }
    cancel_flag.load(Ordering::Relaxed)
}

#[allow(clippy::too_many_arguments)]
async fn download_to_path(
    client: &Client,
    config: &AppConfig,
    store: &StateStore,
    active: &ActiveMap,
    sink: Option<&DownloadEventSink>,
    message: &Message,
    peer_ref_hint: Option<PeerRef>,
    media: &Media,
    info: &MediaInfo,
    msg_date: DateTime<Utc>,
    target_path: &Path,
    force_overwrite: bool,
    source: &str,
) -> DownloadOutcome {
    if let Some(parent) = target_path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        return fail_download(
            store,
            sink,
            info,
            Some(target_path),
            format!("Failed to create target directory: {e}"),
            source,
        );
    }
    if let Err(e) = tokio::fs::create_dir_all(&config.download.tmp_dir).await {
        return fail_download(
            store,
            sink,
            info,
            Some(target_path),
            format!("Failed to create tmp directory: {e}"),
            source,
        );
    }

    let temp_path = config.download.tmp_dir.join(format!(
        "{}_{}_{}.part",
        info.chat_id,
        info.message_id,
        Uuid::new_v4().simple()
    ));

    store.mark_started(
        info.chat_id,
        info.message_id,
        info.media_key.as_deref(),
        &info.chat_title,
        Some(target_path),
        info.size,
    );

    let key = format!("{}:{}", info.chat_id, info.message_id);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let wall_now = unix_now_f64();
    let started_at = Instant::now();
    let mut last_log_at = Instant::now() - Duration::from_secs(60);
    let mut last_emit_at = Instant::now() - Duration::from_secs(5);

    {
        let mut map = active.lock().unwrap();
        map.insert(
            key.clone(),
            ActiveDownload {
                key: key.clone(),
                task_id: key.clone(),
                chat_id: info.chat_id,
                chat_title: info.chat_title.clone(),
                message_id: info.message_id,
                filename: info.filename.clone(),
                target_path: target_path.to_string_lossy().into_owned(),
                received_bytes: 0,
                total_bytes: info.size,
                speed_bps: 0.0,
                percent: 0.0,
                eta_seconds: None,
                started_at: wall_now,
                updated_at: wall_now,
                cancel_flag: Arc::clone(&cancel_flag),
            },
        );
    }
    emit_progress(sink, active);

    let download_result: Result<u64, DownloadLoopError> = async {
        let temp_create_path = temp_path.clone();
        let mut file_opt = Some(
            tokio::task::spawn_blocking(move || std::fs::File::create(&temp_create_path))
                .await
                .map_err(|e| InvocationError::Io(std::io::Error::other(e)))?
                .map_err(InvocationError::Io)?,
        );
        let mut current_media = media.clone();
        let mut received: u64 = 0;
        let mut last_advised: u64 = 0;
        let mut ref_refreshes: usize = 0;
        let mut transient_retries: usize = 0;
        let mut flood_retries: usize = 0;
        let limit_mbps = config.download.speed_limit_mbps;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                drop(file_opt);
                return Err(DownloadLoopError::Cancelled);
            }

            // Telegram upload.getFile with precise=false requires offset % limit == 0.
            let chunk_u64 = DOWNLOAD_CHUNK_SIZE as u64;
            let resume_chunks_u64 = received / chunk_u64;
            let aligned = resume_chunks_u64 * chunk_u64;
            if aligned != received {
                let mut f = file_opt
                    .take()
                    .ok_or_else(|| InvocationError::Io(std::io::Error::other("missing file handle")))?;
                let f = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
                    f.set_len(aligned)?;
                    f.seek(SeekFrom::Start(aligned))?;
                    Ok(f)
                })
                .await
                .map_err(|e| InvocationError::Io(std::io::Error::other(e)))?
                .map_err(InvocationError::Io)?;
                file_opt = Some(f);
                received = aligned;
                last_advised = last_advised.min(aligned);
            }
            let skip_chunks = i32::try_from(resume_chunks_u64).unwrap_or(0);
            let mut iter = client
                .iter_download(&current_media)
                .chunk_size(DOWNLOAD_CHUNK_SIZE);
            if skip_chunks > 0 {
                iter = iter.skip_chunks(skip_chunks);
            }

            let mut step_err: Option<InvocationError> = None;
            loop {
                if cancel_flag.load(Ordering::Relaxed) {
                    drop(file_opt);
                    return Err(DownloadLoopError::Cancelled);
                }
                match iter.next().await {
                    Ok(Some(chunk)) => {
                        if cancel_flag.load(Ordering::Relaxed) {
                            drop(file_opt);
                            return Err(DownloadLoopError::Cancelled);
                        }
                        let chunk_len = chunk.len() as u64;
                        let next_received = received + chunk_len;
                        let should_advise =
                            next_received.saturating_sub(last_advised) >= FADVISE_INTERVAL_BYTES;
                        let advise_start = last_advised;
                        let mut f = file_opt.take().ok_or_else(|| {
                            InvocationError::Io(std::io::Error::other("missing file handle"))
                        })?;
                        let f = tokio::task::spawn_blocking(
                            move || -> std::io::Result<std::fs::File> {
                                f.write_all(&chunk)?;
                                if should_advise {
                                    let _ = f.sync_data();
                                    advise_file_dontneed(
                                        &f,
                                        advise_start,
                                        next_received.saturating_sub(advise_start),
                                    );
                                }
                                Ok(f)
                            },
                        )
                        .await
                        .map_err(|e| InvocationError::Io(std::io::Error::other(e)))?
                        .map_err(InvocationError::Io)?;
                        file_opt = Some(f);
                        received = next_received;
                        if should_advise {
                            last_advised = received;
                        }
                        transient_retries = 0;

                        if limit_mbps > 0.0 && limit_mbps.is_finite() {
                            let expected_elapsed =
                                received as f64 / (limit_mbps * 1024.0 * 1024.0);
                            let delay_secs = expected_elapsed - started_at.elapsed().as_secs_f64();
                            if delay_secs.is_finite()
                                && delay_secs >= 0.001
                                && sleep_interruptible(
                                    Duration::from_secs_f64(delay_secs.min(60.0)),
                                    &cancel_flag,
                                )
                                .await
                            {
                                drop(file_opt);
                                return Err(DownloadLoopError::Cancelled);
                            }
                        }

                        let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
                        let speed_bps = received as f64 / elapsed;
                        let total = info.size.max(received);
                        let percent = if total > 0 {
                            ((received as f64 / total as f64) * 1000.0).round() / 10.0
                        } else {
                            0.0
                        };
                        let eta_seconds = if speed_bps > 0.0 && total > received {
                            Some((((total - received) as f64 / speed_bps) * 10.0).round() / 10.0)
                        } else {
                            None
                        };

                        if let Ok(mut map) = active.lock()
                            && let Some(entry) = map.get_mut(&key)
                        {
                            entry.received_bytes = received;
                            entry.total_bytes = total;
                            entry.speed_bps = (speed_bps * 10.0).round() / 10.0;
                            entry.percent = percent.min(100.0);
                            entry.eta_seconds = eta_seconds;
                            entry.updated_at = unix_now_f64();
                        }

                        if last_emit_at.elapsed() >= Duration::from_millis(350) || received >= total
                        {
                            last_emit_at = Instant::now();
                            emit_progress(sink, active);
                        }
                        if last_log_at.elapsed() >= Duration::from_secs(30) {
                            last_log_at = Instant::now();
                            info!(
                                "Downloading {}/{}: {} / {}",
                                info.chat_id,
                                info.message_id,
                                format_bytes(received),
                                if info.size > 0 {
                                    format_bytes(info.size)
                                } else {
                                    "unknown".into()
                                }
                            );
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        step_err = Some(e);
                        break;
                    }
                }
            }

            let Some(err) = step_err else {
                if let Some(mut f) = file_opt.take() {
                    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                        f.flush()?;
                        let _ = f.sync_data();
                        advise_file_dontneed(&f, 0, received);
                        Ok(())
                    })
                    .await
                    .map_err(|e| InvocationError::Io(std::io::Error::other(e)))?
                    .map_err(InvocationError::Io)?;
                }
                return Ok(received);
            };

            if cancel_flag.load(Ordering::Relaxed) {
                drop(file_opt);
                return Err(DownloadLoopError::Cancelled);
            }

            if is_file_reference_error(&err) && ref_refreshes < MAX_FILE_REF_REFRESHES {
                ref_refreshes += 1;
                warn!(
                    "File reference expired for {}/{} at {} ({}/{}); refreshing original message...",
                    info.chat_id,
                    info.message_id,
                    format_bytes(received),
                    ref_refreshes,
                    MAX_FILE_REF_REFRESHES
                );
                match refresh_message_media(client, message, peer_ref_hint).await {
                    Ok(fresh_media) => {
                        current_media = fresh_media;
                        continue;
                    }
                    Err(refresh_err) => {
                        warn!(
                            "Unable to refresh file reference for {}/{}: {}",
                            info.chat_id, info.message_id, refresh_err
                        );
                        return Err(DownloadLoopError::Invocation(err));
                    }
                }
            }

            if let InvocationError::Rpc(ref rpc) = err
                && rpc.code == 420
                && flood_retries < MAX_FLOOD_RETRIES
            {
                let wait_secs = rpc.value.unwrap_or(15) as u64;
                if wait_secs <= 120 {
                    flood_retries += 1;
                    warn!(
                        "Flood wait {}s while downloading {}/{} at {}; pausing and resuming ({}/{})...",
                        wait_secs,
                        info.chat_id,
                        info.message_id,
                        format_bytes(received),
                        flood_retries,
                        MAX_FLOOD_RETRIES
                    );
                    if sleep_interruptible(Duration::from_secs(wait_secs + 1), &cancel_flag).await {
                        drop(file_opt);
                        return Err(DownloadLoopError::Cancelled);
                    }
                    if wait_secs >= 25
                        && let Ok(fresh_media) =
                            refresh_message_media(client, message, peer_ref_hint).await
                    {
                        current_media = fresh_media;
                    }
                    continue;
                }
            }

            if is_transient_download_error(&err) && transient_retries < MAX_TRANSIENT_RETRIES {
                transient_retries += 1;
                let backoff = (transient_retries as u64 * 2).min(10);
                warn!(
                    "Transient download error for {}/{} at {} ({}/{}, retry in {}s): {}",
                    info.chat_id,
                    info.message_id,
                    format_bytes(received),
                    transient_retries,
                    MAX_TRANSIENT_RETRIES,
                    backoff,
                    err
                );
                if sleep_interruptible(Duration::from_secs(backoff), &cancel_flag).await {
                    drop(file_opt);
                    return Err(DownloadLoopError::Cancelled);
                }
                continue;
            }

            return Err(DownloadLoopError::Invocation(err));
        }
    }
    .await;

    // Remove active entry before emitting final state
    if let Ok(mut map) = active.lock() {
        map.remove(&key);
    }
    emit_progress(sink, active);

    match download_result {
        Ok(_) => {
            if target_path.exists() && (config.download.overwrite || force_overwrite) {
                let _ = tokio::fs::remove_file(target_path).await;
            }
            if let Err(e) = move_downloaded_file(&temp_path, target_path).await {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return fail_download(
                    store,
                    sink,
                    info,
                    Some(target_path),
                    format!("Failed to move downloaded file: {e}"),
                    source,
                );
            }
            let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
            let size = std::fs::metadata(target_path)
                .map(|m| m.len())
                .unwrap_or(info.size);
            let speed_bps = size as f64 / elapsed;
            store.mark_done(
                info.chat_id,
                info.message_id,
                info.media_key.as_deref(),
                &info.chat_title,
                target_path,
                size,
            );
            info!(
                "Saved {} ({}, {:.2} MB/s)",
                target_path.display(),
                format_bytes(size),
                speed_bps / 1024.0 / 1024.0
            );
            let record_id = store
                .get_download_by_message(info.chat_id, info.message_id)
                .map(|r| r.id);
            emit_download(
                sink,
                DownloadEventPayload {
                    status: "done".into(),
                    record_id,
                    chat_id: info.chat_id,
                    chat_title: info.chat_title.clone(),
                    message_id: info.message_id,
                    filename: info.filename.clone(),
                    file_path: Some(target_path.to_string_lossy().into_owned()),
                    size,
                    speed_bps: (speed_bps * 10.0).round() / 10.0,
                    error: None,
                    source: source.into(),
                },
            );
            let need_postprocess = config.download.generate_nfo
                || (config.postprocess.emby_url.is_some()
                    && config.postprocess.emby_api_key.is_some())
                || config.postprocess.webhook_url.is_some();
            if need_postprocess {
                let meta = crate::postprocess::CompletedVideoMeta {
                    chat_id: info.chat_id,
                    chat_title: info.chat_title.clone(),
                    message_id: info.message_id,
                    caption: message.text().to_string(),
                    file_path: target_path.to_path_buf(),
                    size_bytes: size,
                    date_utc: msg_date,
                };
                tokio::spawn(crate::postprocess::run_postprocess(config.clone(), meta));
            }
            DownloadOutcome::Done
        }
        Err(DownloadLoopError::Cancelled) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            warn!(
                "Download cancelled by user for {}/{}",
                info.chat_id, info.message_id
            );
            fail_download(
                store,
                sink,
                info,
                Some(target_path),
                "已手动取消下载".into(),
                source,
            )
        }
        Err(DownloadLoopError::Invocation(InvocationError::Rpc(rpc))) if rpc.code == 420 => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            let wait_secs = rpc.value.unwrap_or(30) as u64;
            let err_msg = format!("Telegram flood wait: retry after {wait_secs} seconds");
            warn!("Telegram asked to wait {wait_secs} seconds; sleeping before continuing.");
            let outcome = fail_download(store, sink, info, Some(target_path), err_msg, source);
            tokio::time::sleep(Duration::from_secs(wait_secs.min(300))).await;
            outcome
        }
        Err(DownloadLoopError::Invocation(err)) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            error!(
                "Failed to download {}/{}: {}",
                info.chat_id, info.message_id, err
            );
            fail_download(store, sink, info, Some(target_path), err.to_string(), source)
        }
    }
}

fn fail_download(
    store: &StateStore,
    sink: Option<&DownloadEventSink>,
    info: &MediaInfo,
    target_path: Option<&Path>,
    error: String,
    source: &str,
) -> DownloadOutcome {
    store.mark_failed(
        info.chat_id,
        info.message_id,
        info.media_key.as_deref(),
        &info.chat_title,
        target_path,
        info.size,
        &error,
    );
    let record_id = store
        .get_download_by_message(info.chat_id, info.message_id)
        .map(|r| r.id);
    emit_download(
        sink,
        DownloadEventPayload {
            status: "failed".into(),
            record_id,
            chat_id: info.chat_id,
            chat_title: info.chat_title.clone(),
            message_id: info.message_id,
            filename: info.filename.clone(),
            file_path: target_path.map(|p| p.to_string_lossy().into_owned()),
            size: info.size,
            speed_bps: 0.0,
            error: Some(error),
            source: source.into(),
        },
    );
    DownloadOutcome::Failed
}

fn emit_progress(sink: Option<&DownloadEventSink>, active: &ActiveMap) {
    let Some(cb) = sink else {
        return;
    };
    let snapshot: Vec<ActiveDownload> = active
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    cb("progress", serde_json::json!({ "active": snapshot }));
}

fn emit_download(sink: Option<&DownloadEventSink>, payload: DownloadEventPayload) {
    let Some(cb) = sink else {
        return;
    };
    if let Ok(val) = serde_json::to_value(payload) {
        cb("download", val);
    }
}

fn size_skip_reason(config: &AppConfig, info: &MediaInfo) -> Option<String> {
    if config.download.min_bytes > 0 && info.size > 0 && info.size < config.download.min_bytes {
        return Some(format!(
            "smaller than min_bytes ({} < {})",
            info.size, config.download.min_bytes
        ));
    }
    if config.download.max_bytes > 0 && info.size > 0 && info.size > config.download.max_bytes {
        return Some(format!(
            "larger than max_bytes ({} > {})",
            info.size, config.download.max_bytes
        ));
    }
    None
}

fn resolve_target_path(
    config: &AppConfig,
    date: DateTime<Utc>,
    info: &MediaInfo,
) -> Result<PathBuf, String> {
    let safe_chat = safe_path_segment(&info.chat_title, "untitled");
    let safe_file = safe_path_segment(&info.filename, "untitled");
    let relative = render_layout(
        &config.download.layout,
        info.chat_id,
        &safe_chat,
        info.message_id,
        date,
        &safe_file,
        &info.extension,
    )
    .map_err(|e| e.to_string())?;
    let dest = normalize_path(&config.download.destination);
    let target = normalize_path(&dest.join(relative));
    if !target.starts_with(&dest) {
        return Err(format!(
            "Resolved target path escapes destination: {}",
            target.display()
        ));
    }
    Ok(target)
}

pub fn safe_path_segment(value: &str, fallback: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    let mut prev_space = false;
    for ch in value.chars() {
        let bad = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || (ch as u32) < 0x20;
        let mapped = if bad { '_' } else { ch };
        if mapped.is_whitespace() {
            if !prev_space {
                sanitized.push(' ');
                prev_space = true;
            }
        } else {
            sanitized.push(mapped);
            prev_space = false;
        }
    }
    let trimmed = sanitized.trim_matches(|c| c == ' ' || c == '.');
    let mut out = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    };
    if RESERVED_WINDOWS_NAMES.contains(&out.to_ascii_uppercase().as_str()) {
        out = format!("_{out}");
    }
    out.chars().take(160).collect()
}

pub async fn move_downloaded_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            warn!(
                "Temporary path and target path are on different filesystems; copying {} to {}.",
                src.display(),
                dst.display()
            );
            tokio::fs::copy(src, dst).await?;
            tokio::fs::remove_file(src).await?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn format_bytes(value: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = value as f64;
    for (idx, unit) in UNITS.iter().enumerate() {
        if size < 1024.0 || idx == UNITS.len() - 1 {
            return if idx == 0 {
                format!("{value} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.0;
    }
    format!("{value} B")
}

pub fn unix_now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_matches_keyword_filters() {
        let empty: Vec<String> = vec![];
        assert!(matches_keyword_filters("hello", "video.mp4", &empty, &empty));

        let inc = vec!["4K".to_string(), "纪录片".to_string()];
        let exc = vec!["预告".to_string(), "sample".to_string()];

        assert!(matches_keyword_filters("Awesome 4k HDR", "clip.mp4", &inc, &empty));
        assert!(matches_keyword_filters("", "我的纪录片_01.mkv", &inc, &empty));
        assert!(!matches_keyword_filters("1080p clip", "clip.mp4", &inc, &empty));

        assert!(!matches_keyword_filters("4K 预告片", "movie.mp4", &inc, &exc));
        assert!(!matches_keyword_filters("4K full", "SAMPLE_cut.mp4", &inc, &exc));
        assert!(matches_keyword_filters("4K full", "movie.mp4", &inc, &exc));

        assert!(matches_keyword_filters(
            "anything",
            "video.mp4",
            &["".to_string(), "   ".to_string()],
            &["  ".to_string()],
        ));
    }

    #[test]
    fn test_check_min_free_space() {
        let tmp = TempDir::new().unwrap();
        assert!(check_min_free_space(tmp.path(), 0.0).is_ok());
        assert!(check_min_free_space(tmp.path(), -5.0).is_ok());
        assert!(check_min_free_space(&tmp.path().join("nonexistent/child"), 0.000001).is_ok());
        let err = check_min_free_space(tmp.path(), 1_000_000_000.0).unwrap_err();
        assert!(err.contains("磁盘剩余空间不足"));
    }

    #[test]
    fn test_cancel_active_download_and_serialization() {
        let active: ActiveMap = Arc::new(Mutex::new(HashMap::new()));
        assert!(!cancel_active_download(&active, "missing:1"));

        let flag = Arc::new(AtomicBool::new(false));
        let item = ActiveDownload {
            key: "-1001:42".into(),
            task_id: "-1001:42".into(),
            chat_id: -1001,
            chat_title: "Demo".into(),
            message_id: 42,
            filename: "video.mp4".into(),
            target_path: "/downloads/video.mp4".into(),
            received_bytes: 100,
            total_bytes: 1000,
            speed_bps: 50.0,
            percent: 10.0,
            eta_seconds: Some(18.0),
            started_at: 1.0,
            updated_at: 2.0,
            cancel_flag: Arc::clone(&flag),
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["key"], "-1001:42");
        assert_eq!(json["task_id"], "-1001:42");
        assert!(json.get("cancel_flag").is_none());

        active.lock().unwrap().insert("-1001:42".into(), item);
        assert!(cancel_active_download(&active, "-1001:42"));
        assert!(flag.load(Ordering::Relaxed));
    }
}
