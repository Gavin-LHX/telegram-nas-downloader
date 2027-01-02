use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post, put};
use axum::{Router, body::Body};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_stream::wrappers::BroadcastStream;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::auth::{SESSION_COOKIE_NAME, SESSION_HEADER_NAME, SESSION_TTL_SECS};
use crate::config::{is_web_password_from_env, normalize_chat_targets};
use crate::service::{DownloaderService, ServiceError};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_CSS: &str = include_str!("../assets/app.css");
const APP_JS: &str = include_str!("../assets/app.js");
const MINIAPP_HTML: &str = include_str!("../assets/miniapp.html");
const MINIAPP_CSS: &str = include_str!("../assets/miniapp.css");
const MINIAPP_JS: &str = include_str!("../assets/miniapp.js");

pub fn build_router(service: Arc<DownloaderService>) -> Router {
    Router::new()
        // Public health & auth
        .route("/api/health", get(health))
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/login", post(auth_login))
        .route("/api/miniapp/auth", post(miniapp_auth))
        .route("/api/auth/logout", post(auth_logout))
        // Overview, logs & SSE
        .route("/api/overview", get(overview))
        .route("/api/logs", get(logs))
        .route("/api/events", get(events_stream))
        // Listener & Telegram account
        .route("/api/listener/start", post(listener_start))
        .route("/api/listener/stop", post(listener_stop))
        .route("/api/listener/reload", post(listener_reload))
        .route("/api/telegram/reconnect", post(telegram_reconnect))
        .route("/api/telegram/auth/send-code", post(telegram_send_code))
        .route("/api/telegram/auth/verify-code", post(telegram_verify_code))
        .route("/api/telegram/auth/verify-password", post(telegram_verify_password))
        .route("/api/telegram/auth/qr/start", post(telegram_qr_start))
        .route("/api/telegram/auth/qr/status", get(telegram_qr_status))
        .route("/api/telegram/auth/logout", post(telegram_logout))
        // Dialogs, chats & backfill
        .route("/api/telegram/dialogs", get(telegram_dialogs))
        .route("/api/chats", put(update_chats))
        .route("/api/backfill/start", post(backfill_start))
        .route("/api/backfill/stop", post(backfill_stop))
        // Downloads & Bot
        .route("/api/downloads", get(list_downloads))
        .route("/api/downloads/chats", get(list_download_chats))
        .route("/api/downloads/retry-failed", post(retry_all_failed))
        .route("/api/downloads/from-link", post(download_from_link))
        .route("/api/downloads/cleanup", post(cleanup_downloads))
        .route(
            "/api/downloads/active/{task_id}/cancel",
            post(cancel_active_download),
        )
        .route("/api/downloads/{record_id}/retry", post(retry_download))
        .route("/api/downloads/{record_id}", delete(delete_download))
        .route("/api/downloads/{record_id}/file", get(serve_download_file))
        .route("/api/bot/reconnect", post(bot_reconnect))
        .route("/api/bot/test-notify", post(bot_test_notify))
        // System maintenance, postprocess, config, proxy & xray
        .route("/api/system/gc", post(system_gc))
        .route("/api/postprocess/test-emby", post(postprocess_test_emby))
        .route(
            "/api/postprocess/test-webhook",
            post(postprocess_test_webhook),
        )
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/network/test-proxy", post(network_test_proxy))
        .route("/api/xray/status", get(xray_status))
        .route("/api/xray/generate", post(xray_generate))
        // Embedded static frontend
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/miniapp", get(|| async { Html(MINIAPP_HTML) }))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/assets/{*filename}", get(static_asset))
        .with_state(service)
}

type ApiResult = Result<Response, Response>;

fn err_response(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": msg.into() }))).into_response()
}

fn map_service_err(err: ServiceError) -> Response {
    let status = StatusCode::from_u16(err.status_code).unwrap_or(StatusCode::BAD_REQUEST);
    err_response(status, err.message)
}

fn extract_token(headers: &HeaderMap, query_auth_token: Option<&str>) -> Option<String> {
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=')
                && k.trim() == SESSION_COOKIE_NAME
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
        }
    }
    if let Some(h) = headers
        .get(SESSION_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(h.to_string());
    }
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(rest) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer "))
        && !rest.trim().is_empty()
    {
        return Some(rest.trim().to_string());
    }
    query_auth_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn require_auth(
    svc: &DownloaderService,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    if !svc.auth.enabled() {
        return Ok(());
    }
    let tok = extract_token(headers, query_token);
    if !svc.auth.validate_token(tok.as_deref()) {
        return Err(err_response(StatusCode::UNAUTHORIZED, "需要登录后才能访问。"));
    }
    Ok(())
}

fn make_session_cookie(headers: &HeaderMap, token: &str) -> HeaderValue {
    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let secure = if is_https { "; Secure" } else { "" };
    let val = format!(
        "{SESSION_COOKIE_NAME}={token}; Max-Age={SESSION_TTL_SECS}; Path=/; HttpOnly; SameSite=Lax{secure}"
    );
    HeaderValue::from_str(&val).unwrap()
}

fn client_ip(headers: &HeaderMap, addr: Option<ConnectInfo<SocketAddr>>) -> String {
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return xff.to_string();
    }
    addr.map(|ConnectInfo(a)| a.ip().to_string())
        .unwrap_or_else(|| "unknown".into())
}

// ------------------------------------------------------------------
// Public Health & Auth Endpoints
// ------------------------------------------------------------------

async fn health(State(svc): State<Arc<DownloaderService>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "connection_state": svc.connection_state(),
        "listener_state": svc.listener_state(),
        "bot_state": svc.bot.current_state(),
    }))
}

#[derive(Deserialize, Default)]
struct AuthQuery {
    auth_token: Option<String>,
}

async fn auth_status(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> Json<Value> {
    let tok = extract_token(&headers, q.auth_token.as_deref());
    let cfg = svc.config();
    Json(json!({
        "auth_enabled": svc.auth.enabled(),
        "authenticated": svc.auth.validate_token(tok.as_deref()),
        "password_from_env": is_web_password_from_env(),
        "bot_has_token": cfg.bot.has_token(),
        "bot_enabled": cfg.bot.enabled,
    }))
}

async fn auth_login(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    addr: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    Json(payload): Json<Value>,
) -> ApiResult {
    let ip = client_ip(&headers, addr.map(|axum::Extension(ci)| ci));
    if svc.auth.is_rate_limited(&ip) {
        return Err(err_response(
            StatusCode::TOO_MANY_REQUESTS,
            "密码错误次数过多，请 5 分钟后再试。",
        ));
    }
    let password = payload.get("password").and_then(|v| v.as_str()).unwrap_or("");
    if !svc.auth.verify_password(password, &ip) {
        return Err(err_response(StatusCode::UNAUTHORIZED, "访问密码错误。"));
    }

    let mut resp = Json(json!({ "ok": true, "authenticated": true, "token": "" })).into_response();
    if svc.auth.enabled() {
        let token = svc.auth.issue_token("web");
        resp = Json(json!({ "ok": true, "authenticated": true, "token": token })).into_response();
        resp.headers_mut()
            .insert(header::SET_COOKIE, make_session_cookie(&headers, &token));
    }
    Ok(resp)
}

async fn miniapp_auth(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> ApiResult {
    let init_data = payload
        .get("init_data")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let res = svc.authenticate_miniapp(init_data).map_err(map_service_err)?;
    let token = res["token"].as_str().unwrap_or("");
    let mut resp = Json(res.clone()).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, make_session_cookie(&headers, token));
    Ok(resp)
}

async fn auth_logout() -> Response {
    let mut resp = Json(json!({ "ok": true })).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE_NAME}=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax"
        ))
        .unwrap(),
    );
    resp
}

// ------------------------------------------------------------------
// Overview, Logs & SSE
// ------------------------------------------------------------------

async fn overview(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.get_overview()).into_response())
}

#[derive(Deserialize)]
struct LogsQuery {
    limit: Option<usize>,
    level: Option<String>,
    auth_token: Option<String>,
}

async fn logs(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<LogsQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let items = svc
        .log_buffer
        .recent(q.limit.unwrap_or(200), q.level.as_deref());
    Ok(Json(json!({ "items": items })).into_response())
}

async fn events_stream(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let snapshot_str = serde_json::to_string(&svc.get_overview()).unwrap_or_else(|_| "{}".into());
    let initial = stream::once(async move {
        Ok::<Event, Infallible>(Event::default().event("snapshot").data(snapshot_str))
    });
    let rx = svc.hub.subscribe();
    let live = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            Ok(ev) => Some(Ok::<Event, Infallible>(
                Event::default().event(ev.event_type).data(ev.data),
            )),
            Err(_) => None,
        }
    });
    let sse = Sse::new(initial.chain(live)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("heartbeat"),
    );
    let mut resp = sse.into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

// ------------------------------------------------------------------
// Listener & Telegram Account
// ------------------------------------------------------------------

#[derive(Deserialize)]
struct ScanQuery {
    scan: Option<bool>,
    auth_token: Option<String>,
}

async fn listener_start(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<ScanQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .start_listener(q.scan.unwrap_or(false))
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn listener_stop(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.stop_listener().await).into_response())
}

async fn listener_reload(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc.reload_listener().await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn telegram_reconnect(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let auto = svc.config().web.auto_start_listener;
    Ok(Json(svc.connect_telegram(auto).await).into_response())
}

async fn telegram_send_code(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let phone = payload.get("phone").and_then(|v| v.as_str()).unwrap_or("");
    let res = svc.send_login_code(phone).await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn telegram_verify_code(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let code = payload.get("code").and_then(|v| v.as_str()).unwrap_or("");
    let res = svc.verify_login_code(code).await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn telegram_verify_password(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let pwd = payload
        .get("password")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let res = svc
        .verify_login_password(pwd)
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn telegram_qr_start(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc.start_qr_login().await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn telegram_qr_status(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.get_qr_status()).into_response())
}

async fn telegram_logout(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.logout_telegram().await).into_response())
}

// ------------------------------------------------------------------
// Dialogs, Chats & Backfill
// ------------------------------------------------------------------

#[derive(Deserialize)]
struct DialogsQuery {
    refresh: Option<bool>,
    limit: Option<usize>,
    auth_token: Option<String>,
}

async fn telegram_dialogs(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<DialogsQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .list_dialogs(q.refresh.unwrap_or(false), q.limit.unwrap_or(200))
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn update_chats(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let chats = payload
        .get("chats")
        .and_then(|v| v.as_array())
        .ok_or_else(|| err_response(StatusCode::BAD_REQUEST, "chats 必须为数组。"))?;
    let res = svc
        .update_watched_chats(chats)
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn backfill_start(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, 500_000));
    let chats = payload
        .get("chats")
        .and_then(|v| v.as_array())
        .map(|arr| normalize_chat_targets(arr));
    let res = svc
        .start_backfill(limit, chats)
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn backfill_stop(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.stop_backfill()).into_response())
}

// ------------------------------------------------------------------
// Downloads & Bot
// ------------------------------------------------------------------

#[derive(Deserialize)]
struct DownloadsQuery {
    status: Option<String>,
    chat_id: Option<String>,
    search: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    auth_token: Option<String>,
}

async fn list_downloads(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<DownloadsQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let chat_id = q
        .chat_id
        .as_deref()
        .and_then(|s| s.trim().parse::<i64>().ok());
    let page = svc.store().list_downloads(
        q.status.as_deref().filter(|s| !s.is_empty()),
        chat_id,
        q.search.as_deref(),
        q.limit.unwrap_or(50),
        q.offset.unwrap_or(0),
    );
    Ok(Json(page).into_response())
}

async fn list_download_chats(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(json!({ "items": svc.store().list_recorded_chats() })).into_response())
}

async fn retry_all_failed(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc.retry_all_failed().await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn download_from_link(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let items = svc
        .download_from_link_text(text)
        .await
        .map_err(map_service_err)?;
    Ok(Json(json!({ "items": items })).into_response())
}

async fn retry_download(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    AxumPath(record_id): AxumPath<i64>,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc.retry_download(record_id).await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

#[derive(Deserialize)]
struct DeleteQuery {
    delete_file: Option<bool>,
    auth_token: Option<String>,
}

async fn delete_download(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    AxumPath(record_id): AxumPath<i64>,
    Query(q): Query<DeleteQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .delete_download(record_id, q.delete_file.unwrap_or(false))
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

#[derive(Deserialize)]
struct FileQuery {
    download: Option<bool>,
    auth_token: Option<String>,
}

async fn serve_download_file(
    State(svc): State<Arc<DownloaderService>>,
    AxumPath(record_id): AxumPath<i64>,
    Query(q): Query<FileQuery>,
    req: Request<Body>,
) -> ApiResult {
    require_auth(&svc, req.headers(), q.auth_token.as_deref())?;
    let path = svc
        .resolve_download_file(record_id)
        .map_err(map_service_err)?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video.mp4".into());
    let mime = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    let mut resp = match ServeFile::new_with_mime(
        &path,
        &mime
            .parse()
            .unwrap_or(mime_guess::mime::APPLICATION_OCTET_STREAM),
    )
    .oneshot(req)
    .await
    {
        Ok(r) => r.into_response(),
        Err(never) => match never {},
    };

    if q.download.unwrap_or(false) {
        let safe_name = filename.replace('"', "_");
        if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\"")) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
        }
    }
    Ok(resp)
}

async fn bot_reconnect(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.reconnect_bot().await).into_response())
}

async fn bot_test_notify(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .send_test_bot_notification()
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

// ------------------------------------------------------------------
// System Maintenance & Postprocess
// ------------------------------------------------------------------

async fn system_gc(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.trigger_memory_gc().await).into_response())
}

async fn cancel_active_download(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    AxumPath(task_id): AxumPath<String>,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .cancel_active_download(&task_id)
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn cleanup_downloads(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.cleanup_orphans_and_tmp().await).into_response())
}

async fn postprocess_test_emby(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    payload: Option<Json<Value>>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let body = payload.map(|Json(v)| v);
    let emby_url = body
        .as_ref()
        .and_then(|v| v.get("emby_url"))
        .and_then(|v| v.as_str());
    let api_key = body.as_ref().and_then(|v| {
        v.get("emby_api_key")
            .or_else(|| v.get("api_key"))
            .and_then(|x| x.as_str())
    });
    let res = svc
        .test_emby_refresh(emby_url, api_key)
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn postprocess_test_webhook(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    payload: Option<Json<Value>>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let body = payload.map(|Json(v)| v);
    let webhook_url = body
        .as_ref()
        .and_then(|v| v.get("webhook_url"))
        .and_then(|v| v.as_str());
    let res = svc
        .test_webhook(webhook_url)
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

// ------------------------------------------------------------------
// Config, Proxy & Xray
// ------------------------------------------------------------------

async fn get_config(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.get_config_for_api()).into_response())
}

async fn put_config(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc.update_config(&payload).await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn network_test_proxy(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let proxy = payload.get("proxy_url").and_then(|v| v.as_str());
    let res = svc.test_proxy(proxy).await.map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

async fn xray_status(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    Ok(Json(svc.get_xray_status()).into_response())
}

async fn xray_generate(
    State(svc): State<Arc<DownloaderService>>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    Json(payload): Json<Value>,
) -> ApiResult {
    require_auth(&svc, &headers, q.auth_token.as_deref())?;
    let res = svc
        .generate_xray_config(
            payload.get("vless_link").and_then(|v| v.as_str()).unwrap_or(""),
            payload.get("listen").and_then(|v| v.as_str()).unwrap_or("0.0.0.0"),
            payload.get("socks_port").and_then(|v| v.as_u64()).unwrap_or(10808) as u16,
            payload.get("http_port").and_then(|v| v.as_u64()).unwrap_or(10809) as u16,
            payload.get("loglevel").and_then(|v| v.as_str()).unwrap_or("warning"),
            payload.get("apply_proxy_url").and_then(|v| v.as_str()),
        )
        .await
        .map_err(map_service_err)?;
    Ok(Json(res).into_response())
}

// ------------------------------------------------------------------
// Embedded Static Assets
// ------------------------------------------------------------------

async fn static_asset(AxumPath(filename): AxumPath<String>) -> Response {
    match filename.as_str() {
        "app.css" => ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS).into_response(),
        "app.js" => (
            [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
            APP_JS,
        )
            .into_response(),
        "miniapp.css" => (
            [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
            MINIAPP_CSS,
        )
            .into_response(),
        "miniapp.js" => (
            [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
            MINIAPP_JS,
        )
            .into_response(),
        _ => err_response(StatusCode::NOT_FOUND, "Not found"),
    }
}
