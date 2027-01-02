use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::Sha256;
use tempfile::TempDir;
use tower::ServiceExt;

use telegram_nas_downloader::auth::{
    SESSION_COOKIE_NAME, SESSION_HEADER_NAME, WebAuthManager, verify_telegram_init_data,
};
use telegram_nas_downloader::bot::{
    TelegramPeerTarget, make_webview_button, parse_telegram_message_links,
};
use telegram_nas_downloader::config::{load_config, render_layout, validate_layout};
use telegram_nas_downloader::db::StateStore;
use telegram_nas_downloader::downloader::{
    check_min_free_space, is_file_reference_error, is_transient_download_error,
    matches_keyword_filters,
};
use telegram_nas_downloader::events::{EventHub, LogRingBuffer};
use telegram_nas_downloader::service::{DownloaderService, read_process_memory};
use telegram_nas_downloader::web::build_router;
use telegram_nas_downloader::xray::{build_vless_outbound, read_xray_status, write_xray_config};

type HmacSha256 = Hmac<Sha256>;

fn write_demo_config(tmp: &Path, extra_yaml: &str) -> std::path::PathBuf {
    let data_dir = tmp.join("data");
    let downloads_dir = tmp.join("downloads");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&downloads_dir).unwrap();
    let cfg_path = data_dir.join("config.yaml");
    let yaml = format!(
        r#"telegram:
  api_id: 0
  api_hash: ""
  session: "{session}"
download:
  chats:
    - -1001234567890
  destination: "{dest}"
  tmp_dir: "{tmp_dir}"
  workers: 2
  scan_on_start: false
  backfill_limit: 50
  dedupe: true
  min_size_mb: 0
  max_size_mb: 0
  layout: "{{chat_title}}/{{date:%Y-%m}}/{{message_id}}_{{filename}}"
state:
  db: "{db}"
logging:
  level: INFO
network:
  proxy_url: ""
  proxy_rdns: true
{extra_yaml}
"#,
        session = data_dir.join("telegram.session").display(),
        dest = downloads_dir.display(),
        tmp_dir = downloads_dir.join(".tmp").display(),
        db = data_dir.join("state.sqlite3").display(),
    );
    fs::write(&cfg_path, yaml).unwrap();
    cfg_path
}

fn build_signed_init_data(bot_token: &str, user_json: &str, auth_date: i64) -> String {
    let pairs = [
        ("auth_date", auth_date.to_string()),
        ("query_id", "AAHdF6IQAAAAAN0XohDhrOrc".to_string()),
        ("user", user_json.to_string()),
    ];
    let data_check_string = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut secret_mac = HmacSha256::new_from_slice(b"WebAppData").unwrap();
    secret_mac.update(bot_token.as_bytes());
    let secret_key = secret_mac.finalize().into_bytes();

    let mut hash_mac = HmacSha256::new_from_slice(&secret_key).unwrap();
    hash_mac.update(data_check_string.as_bytes());
    let hash_hex = hex::encode(hash_mac.finalize().into_bytes());

    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in &pairs {
        ser.append_pair(k, v);
    }
    ser.append_pair("hash", &hash_hex);
    ser.finish()
}

async fn read_json(resp: axum::response::Response) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "Failed to parse JSON ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

#[test]
fn test_config_strict_vs_incomplete_and_layout() {
    let dir = TempDir::new().unwrap();
    let cfg_path = write_demo_config(dir.path(), "");

    // Strict mode rejects missing api_id / api_hash.
    assert!(load_config(&cfg_path, false).is_err());

    // Incomplete mode succeeds for WebUI onboarding.
    let cfg = load_config(&cfg_path, true).unwrap();
    assert!(!cfg.has_telegram_credentials());
    assert_eq!(cfg.download.workers, 2);

    // Layout validation & rendering.
    validate_layout("{chat_title}/{date:%Y-%m}/{message_id}_{filename}").unwrap();
    assert!(validate_layout("{unknown_var}/{filename}").is_err());
    assert!(validate_layout("{chat_title}/{filename").is_err());

    let dt = chrono::DateTime::parse_from_rfc3339("2026-06-15T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let rendered = render_layout(
        "{chat_title}/{date:%Y-%m}/{message_id}_{filename}",
        -100123,
        "Demo Chat",
        42,
        dt,
        "clip.mp4",
        ".mp4",
    )
    .unwrap();
    assert_eq!(rendered, "Demo Chat/2026-06/42_clip.mp4");
}

#[test]
fn test_state_store_crud_stats_and_stale_recovery() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("state.sqlite3");
    let store = StateStore::open(&db_path).unwrap();

    let clip = dir.path().join("demo.mp4");
    store.mark_started(-1001, 10, Some("doc:10"), "Test Group", Some(&clip), 1024);
    assert_eq!(store.message_status(-1001, 10).as_deref(), Some("downloading"));
    assert_eq!(store.mark_stale_downloading_failed(), 1);
    assert_eq!(store.message_status(-1001, 10).as_deref(), Some("failed"));

    store.mark_done(-1001, 11, Some("doc:11"), "Test Group", &clip, 2048);
    store.mark_duplicate(-1001, 12, Some("doc:11"), "Test Group", &clip, 2048);
    store.mark_skipped(-1001, 13, Some("doc:13"), "Test Group", "too small", 128);

    assert!(store.has_finished_message(-1001, 11));
    assert!(store.has_finished_message(-1001, 12));
    assert!(!store.has_finished_message(-1001, 10));

    let stats = store.get_stats();
    assert_eq!(stats.counts.get("done").copied(), Some(1));
    assert_eq!(stats.counts.get("failed").copied(), Some(1));
    assert_eq!(stats.counts.get("duplicate").copied(), Some(1));
    assert_eq!(stats.counts.get("skipped").copied(), Some(1));
    assert_eq!(stats.counts.get("total").copied(), Some(4));
    assert_eq!(stats.total_done_bytes, 2048);

    let page = store.list_downloads(Some("done"), None, None, 10, 0);
    assert_eq!(page.total, 1);
    assert_eq!(page.items.len(), 1);
    let rec_id = page.items[0].id;
    assert!(store.delete_download(rec_id).is_some());
    assert!(store.get_download(rec_id).is_none());
}

#[test]
fn test_bot_link_parser_and_webview_button() {
    let text = "Check https://t.me/c/1234567890/42 and t.me/demo_channel/99?single \
                and https://t.me/c/1234567890/5/77 plus duplicate https://t.me/demo_channel/99";
    let refs = parse_telegram_message_links(text);
    assert_eq!(refs.len(), 3);
    assert_eq!(refs[0].peer, TelegramPeerTarget::Channel(-1001234567890));
    assert_eq!(refs[0].message_id, 42);
    assert_eq!(
        refs[1].peer,
        TelegramPeerTarget::Username("@demo_channel".into())
    );
    assert_eq!(refs[1].message_id, 99);
    assert_eq!(refs[2].peer, TelegramPeerTarget::Channel(-1001234567890));
    assert_eq!(refs[2].message_id, 77);

    let _btn = make_webview_button("打开面板", "https://nas.example.com/miniapp");
}

#[test]
fn test_telegram_init_data_hmac_verification() {
    let token = "123456789:ABCDEF_test_bot_token_123456";
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let user_json = r#"{"id":778899,"first_name":"Gavin","username":"gavin_nas"}"#;
    let valid = build_signed_init_data(token, user_json, now);

    let verified = verify_telegram_init_data(&valid, token, 86400, Some(now)).unwrap();
    assert_eq!(verified.user_id, 778899);
    assert_eq!(verified.user["username"], "gavin_nas");

    // Wrong bot token must fail.
    assert!(verify_telegram_init_data(&valid, "999999:wrong_token", 86400, Some(now)).is_err());

    // Tampered payload must fail.
    let tampered = valid.replace("Gavin", "Evil");
    assert!(verify_telegram_init_data(&tampered, token, 86400, Some(now)).is_err());

    // Expired payload must fail.
    let expired = build_signed_init_data(token, user_json, now - 90000);
    assert!(verify_telegram_init_data(&expired, token, 86400, Some(now)).is_err());
}

#[test]
fn test_xray_vless_config_generation() {
    let dir = TempDir::new().unwrap();
    let vless = "vless://11111111-2222-3333-4444-555555555555@example.com:443?encryption=none&security=reality&sni=www.cloudflare.com&fp=chrome&pbk=testpubkey&sid=abcd&type=ws&path=%2Fws&host=cdn.example.com#nas-node";
    let outbound = build_vless_outbound(vless).unwrap();
    assert_eq!(outbound["protocol"], "vless");
    assert_eq!(outbound["streamSettings"]["security"], "reality");
    assert_eq!(outbound["streamSettings"]["network"], "ws");
    assert_eq!(outbound["streamSettings"]["wsSettings"]["path"], "/ws");

    let out_path = dir.path().join("xray-config.json");
    write_xray_config(vless, &out_path, "0.0.0.0", 10808, 10809, "warning").unwrap();
    let status = read_xray_status(&out_path);
    assert!(status.exists);
    assert_eq!(status.socks_port, Some(10808));
    assert_eq!(status.http_port, Some(10809));
    assert_eq!(status.address.as_deref(), Some("example.com"));
}

#[tokio::test]
async fn test_web_router_open_mode_and_file_streaming() {
    let dir = TempDir::new().unwrap();
    let cfg_path = write_demo_config(dir.path(), "");

    let hub = Arc::new(EventHub::new(64));
    let logs = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let svc = DownloaderService::new(cfg_path, Some(false), hub, logs).unwrap();

    // Seed a downloadable sample video inside destination directory.
    let video_path = dir.path().join("downloads").join("sample.mp4");
    fs::write(&video_path, b"0123456789abcdefMP4PAYLOAD").unwrap();
    svc.store().mark_done(
        -1001234567890,
        101,
        Some("doc:101"),
        "Demo Channel",
        &video_path,
        26,
    );
    let rec_id = svc
        .store()
        .list_downloads(None, None, None, 10, 0)
        .items[0]
        .id;

    let app = build_router(Arc::clone(&svc));

    // HTML & static assets & favicon.
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(html.contains("Telegram NAS Downloader"));

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/miniapp").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/favicon.ico")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Health & Overview API.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/overview")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let overview_json = read_json(resp).await;
    assert_eq!(overview_json["stats"]["counts"]["done"], 1);
    #[cfg(target_os = "linux")]
    {
        assert!(
            overview_json["status"]["memory"]["rss_bytes"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
    }

    // Update chats API.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/chats")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "chats": [-1001234567890i64, "@new_channel"] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let chats_json = read_json(resp).await;
    assert_eq!(chats_json["configured_chats"].as_array().unwrap().len(), 2);

    // Invalid layout rejected by PUT /api/config.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "download": { "layout": "{bad_key}/video.mp4" } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid config update persists.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "download": { "workers": 3, "min_size_mb": 5.0 } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(svc.config().download.workers, 3);

    // HTTP Range streaming on /api/downloads/{id}/file.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/downloads/{rec_id}/file"))
                .header(header::RANGE, "bytes=0-9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    let range_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&range_bytes[..], b"0123456789");

    // Xray generate endpoint.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/xray/generate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "vless_link": "vless://11111111-2222-3333-4444-555555555555@example.com:443?encryption=none&security=tls#demo",
                        "socks_port": 10808,
                        "http_port": 10809,
                        "apply_proxy": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Delete record + file.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/api/downloads/{rec_id}?delete_file=true"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let del_json = read_json(resp).await;
    assert_eq!(del_json["file_deleted"], true);
    assert!(!video_path.exists());
}

#[tokio::test]
async fn test_web_password_auth_and_miniapp_whitelist() {
    let dir = TempDir::new().unwrap();
    let bot_token = "123456789:ABCDEF_miniapp_test_token";
    let extra = format!(
        r#"web:
  password: "secret-nas-password"
bot:
  enabled: true
  token: "{bot_token}"
  allowed_user_ids:
    - 10001
"#
    );
    let cfg_path = write_demo_config(dir.path(), &extra);

    let hub = Arc::new(EventHub::new(64));
    let logs = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let svc = DownloaderService::new(cfg_path, Some(false), hub, logs).unwrap();
    let app = build_router(Arc::clone(&svc));

    // Unauthenticated API call gets 401.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/overview")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong password rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "password": "wrong" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Valid password returns token + cookie.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "password": "secret-nas-password" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains(SESSION_COOKIE_NAME));
    let login_json = read_json(resp).await;
    let token = login_json["token"].as_str().unwrap().to_string();
    assert!(!token.is_empty());

    // Access via X-Auth-Token works.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/overview")
                .header(SESSION_HEADER_NAME, &token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Mini App initData auth: allowed user succeeds, stranger gets 403.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let allowed_init = build_signed_init_data(
        bot_token,
        r#"{"id":10001,"first_name":"Owner","username":"owner"}"#,
        now,
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/miniapp/auth")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "init_data": allowed_init }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ma_json = read_json(resp).await;
    assert_eq!(ma_json["ok"], true);
    let ma_token = ma_json["token"].as_str().unwrap();

    // Mini App issued token unlocks /api/overview.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/overview")
                .header(SESSION_HEADER_NAME, ma_token)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Stranger gets 403.
    let stranger_init = build_signed_init_data(
        bot_token,
        r#"{"id":99999,"first_name":"Stranger","username":"stranger"}"#,
        now,
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/miniapp/auth")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "init_data": stranger_init }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // New v0.2.4 POST routes require authentication when password is set.
    for uri in [
        "/api/system/gc",
        "/api/downloads/cleanup",
        "/api/downloads/active/nope/cancel",
        "/api/postprocess/test-emby",
        "/api/postprocess/test-webhook",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 on {uri}"
        );
    }
}

#[test]
fn test_download_error_classifiers_for_file_reference_and_transient() {
    use grammers_mtsender::{InvocationError, RpcError};

    let expired = InvocationError::Rpc(RpcError {
        code: 400,
        name: "FILE_REFERENCE_EXPIRED".into(),
        value: None,
        caused_by: None,
    });
    assert!(is_file_reference_error(&expired));
    assert!(!is_transient_download_error(&expired));

    let indexed = InvocationError::Rpc(RpcError {
        code: 400,
        name: "FILE_REFERENCE_0_EXPIRED".into(),
        value: None,
        caused_by: None,
    });
    assert!(is_file_reference_error(&indexed));

    let upgrade = InvocationError::Rpc(RpcError {
        code: 400,
        name: "FILEREF_UPGRADE_NEEDED".into(),
        value: None,
        caused_by: None,
    });
    assert!(is_file_reference_error(&upgrade));

    let unrelated = InvocationError::Rpc(RpcError {
        code: 400,
        name: "CHAT_ID_INVALID".into(),
        value: None,
        caused_by: None,
    });
    assert!(!is_file_reference_error(&unrelated));
    assert!(!is_transient_download_error(&unrelated));

    let timeout = InvocationError::Rpc(RpcError {
        code: 500,
        name: "TIMEOUT".into(),
        value: None,
        caused_by: None,
    });
    assert!(!is_file_reference_error(&timeout));
    assert!(is_transient_download_error(&timeout));
}

#[test]
fn test_memory_hardening_log_truncation_auth_pruning_sqlite_shrink_and_proc_mem() {
    // 1. LogRingBuffer truncates huge messages so logs cannot bloat RAM.
    let hub = Arc::new(EventHub::new(16));
    let logs = LogRingBuffer::new(Arc::clone(&hub), 4);
    let huge = "A".repeat(4096);
    logs.push("INFO", "test", huge);
    let recent = logs.recent(10, None);
    assert_eq!(recent.len(), 1);
    assert!(recent[0].message.ends_with("…[truncated]"));
    assert!(recent[0].message.chars().count() <= 1040);

    // Ring capacity stays strictly bounded.
    for i in 0..20 {
        logs.push("INFO", "test", format!("msg-{i}"));
    }
    assert_eq!(logs.recent(100, None).len(), 4);

    // 2. WebAuthManager rate-limiter stays bounded even under IP flood.
    let auth = WebAuthManager::new(Some("topsecret".into()));
    for i in 0..1500 {
        let ip = format!("10.0.{}.{}", i / 256, i % 256);
        assert!(!auth.is_rate_limited(&ip));
        assert!(!auth.verify_password("wrong", &ip));
    }
    assert!(auth.verify_password("topsecret", "192.168.1.2"));

    // 3. StateStore shrink_memory executes cleanly after writes.
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("mem_test.sqlite3");
    let store = StateStore::open(&db_path).unwrap();
    let clip = dir.path().join("video.mp4");
    store.mark_done(-1001, 1, Some("doc:1"), "Demo", &clip, 4096);
    store.shrink_memory();
    assert!(store.has_finished_message(-1001, 1));

    // 4. Linux /proc/self/status memory probe works.
    #[cfg(target_os = "linux")]
    {
        let mem = read_process_memory().expect("read_process_memory should work on Linux");
        assert!(mem.rss_bytes > 0);
        assert!(mem.hwm_bytes >= mem.rss_bytes);
    }
}

#[test]
fn test_keyword_filters_and_min_free_space_guards() {
    let empty: Vec<String> = Vec::new();
    assert!(matches_keyword_filters("Hello world", "clip.mp4", &empty, &empty));

    let inc = vec!["4K".to_string(), "纪录片".to_string()];
    let exc = vec!["sample".to_string(), "预告".to_string()];

    // Case-insensitive match in caption or filename
    assert!(matches_keyword_filters("Ultra 4k HDR release", "video.mp4", &inc, &empty));
    assert!(matches_keyword_filters("no keyword", "自然纪录片_EP01.mkv", &inc, &empty));
    assert!(!matches_keyword_filters("1080p rip", "video.mp4", &inc, &empty));

    // Exclude takes priority over include (case-insensitive)
    assert!(!matches_keyword_filters("4K 预告片", "movie.mp4", &inc, &exc));
    assert!(!matches_keyword_filters("4K remux", "SAMPLE_cut.mp4", &inc, &exc));
    assert!(matches_keyword_filters("4K remux", "movie.mp4", &inc, &exc));

    // Disk space guard: disabled (<= 0), tiny threshold passes, impossibly huge fails
    let dir = TempDir::new().unwrap();
    assert!(check_min_free_space(dir.path(), 0.0).is_ok());
    assert!(check_min_free_space(dir.path(), -1.0).is_ok());
    assert!(check_min_free_space(dir.path(), 0.000001).is_ok());
    let err = check_min_free_space(dir.path(), 1_000_000_000.0)
        .expect_err("impossibly large min_free_gb should fail");
    assert!(!err.is_empty());
}

#[tokio::test]
async fn test_config_v024_fields_round_trip_and_speed_limit_helper() {
    let dir = TempDir::new().unwrap();
    let cfg_path = write_demo_config(dir.path(), "");

    let hub = Arc::new(EventHub::new(64));
    let logs = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let svc = DownloaderService::new(cfg_path, Some(false), hub, logs).unwrap();
    let app = build_router(Arc::clone(&svc));

    // PUT /api/config with new download + postprocess fields
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "download": {
                            "speed_limit_mbps": 12.5,
                            "min_free_gb": 10.0,
                            "include_keywords": ["4K", "HDR", "  "],
                            "exclude_keywords": "sample, 预告",
                            "generate_nfo": true
                        },
                        "postprocess": {
                            "emby_url": "http://127.0.0.1:8096",
                            "emby_api_key": "emby-secret-token",
                            "webhook_url": "http://127.0.0.1:9000/hook"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let put_json = read_json(resp).await;
    assert_eq!(put_json["config"]["download"]["speed_limit_mbps"], 12.5);
    assert_eq!(put_json["config"]["download"]["min_free_gb"], 10.0);
    assert_eq!(
        put_json["config"]["download"]["include_keywords"],
        json!(["4K", "HDR"])
    );
    assert_eq!(
        put_json["config"]["download"]["exclude_keywords"],
        json!(["sample", "预告"])
    );
    assert_eq!(put_json["config"]["download"]["generate_nfo"], true);
    assert_eq!(
        put_json["config"]["postprocess"]["emby_url"],
        "http://127.0.0.1:8096"
    );
    assert_eq!(put_json["config"]["postprocess"]["emby_api_key_set"], true);
    assert_eq!(
        put_json["config"]["postprocess"]["webhook_url"],
        "http://127.0.0.1:9000/hook"
    );

    // GET /api/config round-trip matches persisted values
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let get_json = read_json(resp).await;
    assert_eq!(get_json["download"]["speed_limit_mbps"], 12.5);
    assert_eq!(get_json["download"]["min_free_gb"], 10.0);
    assert_eq!(get_json["download"]["include_keywords"], json!(["4K", "HDR"]));
    assert_eq!(
        get_json["download"]["exclude_keywords"],
        json!(["sample", "预告"])
    );
    assert_eq!(get_json["download"]["generate_nfo"], true);
    assert_eq!(
        get_json["postprocess"]["emby_url"],
        "http://127.0.0.1:8096"
    );
    assert_eq!(get_json["postprocess"]["emby_api_key_set"], true);
    assert_eq!(
        get_json["postprocess"]["webhook_url"],
        "http://127.0.0.1:9000/hook"
    );

    // Overview status exposes speed_limit_mbps, min_free_gb, disk_low_space
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/overview")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ov = read_json(resp).await;
    assert_eq!(ov["status"]["speed_limit_mbps"], 12.5);
    assert_eq!(ov["status"]["min_free_gb"], 10.0);
    assert!(ov["status"]["disk_low_space"].is_boolean());

    // Huge min_free_gb triggers disk_low_space = true
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "download": { "min_free_gb": 1_000_000_000.0 } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let low_json = read_json(resp).await;
    assert_eq!(low_json["status"]["disk_low_space"], true);

    // clear_emby_api_key clears persisted key (when not overridden by env)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "postprocess": { "clear_emby_api_key": true } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cleared = read_json(resp).await;
    assert_eq!(cleared["config"]["postprocess"]["emby_api_key_set"], false);

    // set_speed_limit helper (used by Bot /speed)
    let spd_res = svc.set_speed_limit(4.5).await.unwrap();
    assert_eq!(spd_res["ok"], true);
    assert_eq!(spd_res["speed_limit_mbps"], 4.5);
    assert_eq!(svc.config().download.speed_limit_mbps, 4.5);
    assert!(svc.set_speed_limit(-1.0).await.is_err());
}

#[tokio::test]
async fn test_system_gc_cleanup_and_cancel_endpoints() {
    let dir = TempDir::new().unwrap();
    let cfg_path = write_demo_config(dir.path(), "");

    let hub = Arc::new(EventHub::new(64));
    let logs = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let svc = DownloaderService::new(cfg_path, Some(false), hub, logs).unwrap();
    let app = build_router(Arc::clone(&svc));

    // 1. POST /api/system/gc
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/system/gc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let gc_json = read_json(resp).await;
    assert_eq!(gc_json["ok"], true);
    #[cfg(target_os = "linux")]
    {
        assert!(gc_json["before"]["rss_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(gc_json["after"]["rss_bytes"].as_u64().unwrap_or(0) > 0);
    }

    // 2. Seed existing file + orphan DB record + leftover tmp file, then POST /api/downloads/cleanup
    let existing_video = dir.path().join("downloads").join("keep.mp4");
    fs::write(&existing_video, b"valid video bytes").unwrap();
    let missing_video = dir.path().join("downloads").join("deleted_on_nas.mp4");
    svc.store()
        .mark_done(-1001, 1, Some("doc:1"), "Demo", &existing_video, 17);
    svc.store()
        .mark_done(-1001, 2, Some("doc:2"), "Demo", &missing_video, 999);

    let tmp_dir = svc.config().download.tmp_dir;
    fs::create_dir_all(&tmp_dir).unwrap();
    let leftover = tmp_dir.join("-1001_99_deadbeef.part");
    let leftover_bytes = vec![0xABu8; 4096];
    fs::write(&leftover, &leftover_bytes).unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/downloads/cleanup")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let clean_json = read_json(resp).await;
    assert_eq!(clean_json["ok"], true);
    assert_eq!(clean_json["removed_records"], 1);
    assert_eq!(clean_json["removed_tmp_files"], 1);
    assert_eq!(clean_json["freed_bytes"], 4096);
    assert!(!leftover.exists());
    assert!(svc.store().get_download_by_message(-1001, 1).is_some());
    assert!(svc.store().get_download_by_message(-1001, 2).is_none());

    // 3. POST /api/downloads/active/nonexistent/cancel returns 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/downloads/active/nonexistent/cancel")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let cancel_err = read_json(resp).await;
    assert!(cancel_err["detail"].as_str().is_some());
}

#[tokio::test]
async fn test_postprocess_emby_and_webhook_endpoints_with_mock_servers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let dir = TempDir::new().unwrap();
    let cfg_path = write_demo_config(dir.path(), "");

    let hub = Arc::new(EventHub::new(64));
    let logs = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let svc = DownloaderService::new(cfg_path, Some(false), hub, logs).unwrap();
    let app = build_router(Arc::clone(&svc));

    // Mock Emby server
    let emby_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let emby_addr = emby_listener.local_addr().unwrap();
    let (emby_tx, emby_rx) = oneshot::channel::<String>();
    let emby_srv = tokio::spawn(async move {
        let (mut sock, _) = emby_listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = sock.read(&mut buf).await.unwrap();
        let _ = emby_tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
        sock.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    });

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/postprocess/test-emby")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "emby_url": format!("http://{emby_addr}"),
                        "emby_api_key": "mock-emby-key"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let emby_json = read_json(resp).await;
    assert_eq!(emby_json["ok"], true);
    let emby_req = emby_rx.await.unwrap();
    emby_srv.await.unwrap();
    assert!(emby_req.starts_with("POST /Library/Refresh HTTP/1.1\r\n"));
    assert!(emby_req.contains("X-Emby-Token: mock-emby-key\r\n"));

    // Mock Webhook server (also verify fallback to saved config when body overrides are omitted)
    let wh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    let (wh_tx, wh_rx) = oneshot::channel::<String>();
    let wh_srv = tokio::spawn(async move {
        let (mut sock, _) = wh_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = sock.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdrs = String::from_utf8_lossy(&buf[..pos]);
                let cl: usize = hdrs
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + cl {
                    break;
                }
            }
        }
        let _ = wh_tx.send(String::from_utf8_lossy(&buf).into_owned());
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    });

    // Save webhook URL in config first
    let save_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "postprocess": {
                            "webhook_url": format!("http://{wh_addr}/notify")
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_resp.status(), StatusCode::OK);

    // Call test-webhook with empty body to exercise saved config fallback
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/postprocess/test-webhook")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let wh_json = read_json(resp).await;
    assert_eq!(wh_json["ok"], true);
    let wh_req = wh_rx.await.unwrap();
    wh_srv.await.unwrap();
    assert!(wh_req.starts_with("POST /notify HTTP/1.1\r\n"));
    assert!(wh_req.contains("Content-Type: application/json\r\n"));
    let (_, body_str) = wh_req.split_once("\r\n\r\n").unwrap();
    let parsed_body: Value = serde_json::from_str(body_str).unwrap();
    assert_eq!(parsed_body["event"], "test");
    assert_eq!(parsed_body["data"]["test"], true);

    // Unconfigured Emby test returns 400
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/postprocess/test-emby")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
