use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{info, warn};
use url::{Host, Url};

use crate::config::AppConfig;

const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RESPONSE_BYTES: usize = 8 * 1024;
const USER_AGENT: &str = "telegram-nas-downloader";
const NFO_TITLE_MAX_CHARS: usize = 120;
const NFO_PLOT_MAX_CHARS: usize = 4000;

#[derive(Debug, Clone)]
pub struct CompletedVideoMeta {
    pub chat_id: i64,
    pub chat_title: String,
    pub message_id: i32,
    pub caption: String,
    pub file_path: PathBuf,
    pub size_bytes: u64,
    pub date_utc: DateTime<Utc>,
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    reason: String,
    body: String,
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Strip illegal XML 1.0 control characters while preserving \t, \n, \r.
            c if c < '\u{20}' && c != '\t' && c != '\n' && c != '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn derive_nfo_title(meta: &CompletedVideoMeta) -> String {
    if let Some(first_line) = meta
        .caption
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
    {
        return truncate_chars(first_line, NFO_TITLE_MAX_CHARS);
    }

    if let Some(stem) = meta
        .file_path
        .file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return truncate_chars(&stem, NFO_TITLE_MAX_CHARS);
    }

    format!("Telegram Video {}", meta.message_id)
}

/// Writes an Emby / Jellyfin / Kodi compatible `<movie>` XML sidecar at
/// `meta.file_path.with_extension("nfo")`.
pub fn write_emby_nfo(meta: &CompletedVideoMeta) -> io::Result<PathBuf> {
    let nfo_path = meta.file_path.with_extension("nfo");
    if let Some(parent) = nfo_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let title = xml_escape(&derive_nfo_title(meta));
    let plot = xml_escape(&truncate_chars(meta.caption.trim(), NFO_PLOT_MAX_CHARS));
    let studio_raw = meta.chat_title.trim();
    let studio = xml_escape(studio_raw);
    let premiered = meta.date_utc.format("%Y-%m-%d").to_string();
    let year = meta.date_utc.format("%Y").to_string();
    let dateadded = meta.date_utc.format("%Y-%m-%d %H:%M:%S").to_string();

    let mut xml = String::with_capacity(512 + plot.len());
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n");
    xml.push_str("<movie>\n");
    xml.push_str(&format!("  <title>{title}</title>\n"));
    xml.push_str(&format!("  <plot>{plot}</plot>\n"));
    xml.push_str(&format!("  <studio>{studio}</studio>\n"));
    xml.push_str(&format!("  <premiered>{premiered}</premiered>\n"));
    xml.push_str(&format!("  <year>{year}</year>\n"));
    xml.push_str(&format!("  <dateadded>{dateadded}</dateadded>\n"));
    xml.push_str("  <tag>Telegram</tag>\n");
    if !studio.is_empty() && !studio_raw.eq_ignore_ascii_case("telegram") {
        xml.push_str(&format!("  <tag>{studio}</tag>\n"));
    }
    xml.push_str(&format!(
        "  <uniqueid type=\"telegram\" default=\"true\">{}:{}</uniqueid>\n",
        meta.chat_id, meta.message_id
    ));
    xml.push_str("</movie>\n");

    fs::write(&nfo_path, xml)?;
    Ok(nfo_path)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_status_line(header_bytes: &[u8]) -> Option<(u16, String)> {
    let text = String::from_utf8_lossy(header_bytes);
    let first_line = text.lines().next()?.trim();
    let mut parts = first_line.splitn(3, ' ');
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    let code = parts.next()?.trim().parse::<u16>().ok()?;
    let reason = parts.next().unwrap_or("").trim().to_string();
    Some((code, reason))
}

fn parse_content_length(header_bytes: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(header_bytes);
    for line in text.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(len) = val.trim().parse::<usize>()
        {
            return Some(len);
        }
    }
    None
}

fn format_http_error_detail(resp: &HttpResponse) -> String {
    let status_part = if resp.reason.is_empty() {
        format!("HTTP {}", resp.status)
    } else {
        format!("HTTP {} {}", resp.status, resp.reason)
    };
    if resp.body.is_empty() {
        status_part
    } else {
        let snippet = truncate_chars(&resp.body, 200);
        format!("{status_part} - {snippet}")
    }
}

async fn http_post(
    raw_url: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Result<HttpResponse, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("请求地址不能为空".into());
    }

    let parsed = Url::parse(trimmed).map_err(|e| format!("无效的 URL 地址（{e}）"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme == "https" {
        return Err(
            "暂不支持 https:// 地址：为保持程序精简与低内存占用，未内置 TLS 客户端，请使用本机或局域网 http:// 地址"
                .into(),
        );
    }
    if scheme != "http" {
        return Err(format!("不支持的协议 {scheme}://，仅支持 http:// 地址"));
    }

    for (name, value) in extra_headers {
        if name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(format!("请求头 {name} 包含非法字符"));
        }
    }

    let host = parsed
        .host()
        .ok_or_else(|| "URL 缺少有效主机名或 IP 地址".to_string())?;
    let port = parsed.port_or_known_default().unwrap_or(80);
    let (connect_target, host_only) = match host {
        Host::Domain(domain) => (format!("{domain}:{port}"), domain.to_string()),
        Host::Ipv4(ip) => (format!("{ip}:{port}"), ip.to_string()),
        Host::Ipv6(ip) => (format!("[{ip}]:{port}"), format!("[{ip}]")),
    };
    let host_header = if port == 80 {
        host_only
    } else {
        format!("{host_only}:{port}")
    };

    let path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let target = match parsed.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };

    let mut req = Vec::with_capacity(256 + body.len());
    req.extend_from_slice(format!("POST {target} HTTP/1.1\r\n").as_bytes());
    req.extend_from_slice(format!("Host: {host_header}\r\n").as_bytes());
    req.extend_from_slice(format!("User-Agent: {USER_AGENT}\r\n").as_bytes());
    req.extend_from_slice(b"Accept: */*\r\n");
    req.extend_from_slice(b"Connection: close\r\n");
    for (name, value) in extra_headers {
        req.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    req.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    req.extend_from_slice(body);

    let raw_resp = tokio::time::timeout(HTTP_TIMEOUT, async move {
        let mut stream = TcpStream::connect(&connect_target)
            .await
            .map_err(|e| format!("无法连接到 {connect_target}：{e}"))?;
        stream
            .write_all(&req)
            .await
            .map_err(|e| format!("发送 HTTP 请求失败：{e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("发送 HTTP 请求失败：{e}"))?;

        let mut resp_buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 2048];
        let mut header_end: Option<usize> = None;
        let mut expected_total: Option<usize> = None;

        while resp_buf.len() < MAX_RESPONSE_BYTES {
            let remaining = MAX_RESPONSE_BYTES - resp_buf.len();
            let read_len = remaining.min(chunk.len());
            let n = stream
                .read(&mut chunk[..read_len])
                .await
                .map_err(|e| format!("读取 HTTP 响应失败：{e}"))?;
            if n == 0 {
                break;
            }
            resp_buf.extend_from_slice(&chunk[..n]);

            if header_end.is_none()
                && let Some(pos) = find_header_end(&resp_buf)
            {
                header_end = Some(pos);
                let header_bytes = &resp_buf[..pos];
                let status_code = parse_status_line(header_bytes).map(|(code, _)| code);
                if matches!(status_code, Some(204 | 304)) {
                    expected_total = Some(pos + 4);
                } else if let Some(cl) = parse_content_length(header_bytes) {
                    expected_total = Some((pos + 4).saturating_add(cl).min(MAX_RESPONSE_BYTES));
                }
            }

            if let Some(total) = expected_total
                && resp_buf.len() >= total
            {
                break;
            }
        }

        Ok::<Vec<u8>, String>(resp_buf)
    })
    .await
    .map_err(|_| format!("HTTP 请求超时（超过 {} 秒）", HTTP_TIMEOUT.as_secs()))??;

    let (header_slice, body_slice) = if let Some(pos) = find_header_end(&raw_resp) {
        (&raw_resp[..pos], &raw_resp[pos + 4..])
    } else {
        (raw_resp.as_slice(), &[][..])
    };
    let (status, reason) =
        parse_status_line(header_slice).ok_or_else(|| "服务端返回了无效的 HTTP 响应".to_string())?;
    let body_text = String::from_utf8_lossy(body_slice).trim().to_string();

    Ok(HttpResponse {
        status,
        reason,
        body: body_text,
    })
}

/// Triggers an Emby / Jellyfin library scan via `POST {trimmed_base}/Library/Refresh`.
pub async fn trigger_emby_refresh(emby_url: &str, api_key: &str) -> Result<String, String> {
    let base = emby_url.trim();
    if base.is_empty() {
        return Err("Emby / Jellyfin 地址不能为空".into());
    }
    let key = api_key.trim();
    if key.is_empty() {
        return Err("Emby / Jellyfin API Key 不能为空".into());
    }

    let endpoint = format!("{}/Library/Refresh", base.trim_end_matches('/'));
    let resp = http_post(&endpoint, &[("X-Emby-Token", key)], &[]).await?;
    if (200..=299).contains(&resp.status) {
        Ok(format!("Emby 媒体库刷新已触发（HTTP {}）", resp.status))
    } else {
        let detail = format_http_error_detail(&resp);
        Err(format!("Emby 媒体库刷新失败：{detail}"))
    }
}

/// Sends a JSON event payload to a configured HTTP webhook endpoint.
pub async fn send_webhook(
    webhook_url: &str,
    event: &str,
    payload: &Value,
) -> Result<String, String> {
    let url = webhook_url.trim();
    if url.is_empty() {
        return Err("Webhook 地址不能为空".into());
    }

    let envelope = json!({
        "event": event,
        "timestamp": Utc::now().to_rfc3339(),
        "data": payload,
    });
    let body =
        serde_json::to_vec(&envelope).map_err(|e| format!("序列化 Webhook 请求体失败：{e}"))?;

    let resp = http_post(url, &[("Content-Type", "application/json")], &body).await?;
    if (200..=299).contains(&resp.status) {
        Ok(format!("Webhook 推送成功（HTTP {}）", resp.status))
    } else {
        let detail = format_http_error_detail(&resp);
        Err(format!("Webhook 推送失败：{detail}"))
    }
}

/// Executes optional post-download actions (NFO sidecar generation, Emby/Jellyfin refresh,
/// and Webhook notification). All failures are logged and treated as non-fatal.
pub async fn run_postprocess(cfg: AppConfig, meta: CompletedVideoMeta) {
    if cfg.download.generate_nfo {
        let meta_for_nfo = meta.clone();
        match tokio::task::spawn_blocking(move || write_emby_nfo(&meta_for_nfo)).await {
            Ok(Ok(nfo_path)) => {
                info!(
                    path = %nfo_path.display(),
                    chat_id = meta.chat_id,
                    message_id = meta.message_id,
                    "Generated Emby NFO sidecar"
                );
            }
            Ok(Err(e)) => {
                warn!(
                    error = %e,
                    file = %meta.file_path.display(),
                    "Failed to generate Emby NFO sidecar"
                );
            }
            Err(e) => {
                warn!(
                    error = %e,
                    file = %meta.file_path.display(),
                    "NFO generation task failed"
                );
            }
        }
    }

    let emby_url = cfg
        .postprocess
        .emby_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let emby_api_key = cfg
        .postprocess
        .emby_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(url), Some(api_key)) = (emby_url, emby_api_key) {
        match trigger_emby_refresh(url, api_key).await {
            Ok(msg) => info!(
                chat_id = meta.chat_id,
                message_id = meta.message_id,
                "{msg}"
            ),
            Err(err) => warn!(
                chat_id = meta.chat_id,
                message_id = meta.message_id,
                "Emby refresh failed: {err}"
            ),
        }
    }

    let webhook_url = cfg
        .postprocess
        .webhook_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(url) = webhook_url {
        let file_name = meta
            .file_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let payload = json!({
            "chat_id": meta.chat_id,
            "chat_title": meta.chat_title,
            "message_id": meta.message_id,
            "caption": truncate_chars(meta.caption.trim(), 1000),
            "file_path": meta.file_path.to_string_lossy(),
            "file_name": file_name,
            "size_bytes": meta.size_bytes,
            "date_utc": meta.date_utc.to_rfc3339(),
        });
        match send_webhook(url, "download_completed", &payload).await {
            Ok(msg) => info!(
                chat_id = meta.chat_id,
                message_id = meta.message_id,
                "{msg}"
            ),
            Err(err) => warn!(
                chat_id = meta.chat_id,
                message_id = meta.message_id,
                "Webhook delivery failed: {err}"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    async fn read_full_http_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        let mut expected_total: Option<usize> = None;

        loop {
            let n = stream.read(&mut chunk).await.expect("read request chunk");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if expected_total.is_none()
                && let Some(pos) = find_header_end(&buf)
            {
                let cl = parse_content_length(&buf[..pos]).unwrap_or(0);
                expected_total = Some(pos + 4 + cl);
            }
            if let Some(total) = expected_total
                && buf.len() >= total
            {
                break;
            }
        }
        buf
    }

    #[test]
    fn test_xml_escape_special_chars_and_control_chars() {
        let raw = "A & B <tag> \"double\" 'single'\nline2\t\x00\x07中文";
        let escaped = xml_escape(raw);
        assert_eq!(
            escaped,
            "A &amp; B &lt;tag&gt; &quot;double&quot; &apos;single&apos;\nline2\t中文"
        );
    }

    #[test]
    fn test_write_emby_nfo_with_caption_and_escaping() {
        let dir = tempfile::tempdir().expect("tempdir");
        let video_path = dir.path().join("sub").join("101_clip.mp4");
        let date_utc = DateTime::from_timestamp(1735689600, 0).expect("valid timestamp"); // 2025-01-01 00:00:00 UTC

        let meta = CompletedVideoMeta {
            chat_id: -1001234567890,
            chat_title: "Film & Series <4K>".to_string(),
            message_id: 101,
            caption: "\n  Episode 1: \"Pilot\" & 'Intro' <HD>\nSecond line description".to_string(),
            file_path: video_path.clone(),
            size_bytes: 12_345_678,
            date_utc,
        };

        let nfo_path = write_emby_nfo(&meta).expect("write nfo");
        assert_eq!(nfo_path, video_path.with_extension("nfo"));
        let content = fs::read_to_string(&nfo_path).expect("read nfo");

        assert!(content.contains("<movie>"));
        assert!(content.contains(
            "<title>Episode 1: &quot;Pilot&quot; &amp; &apos;Intro&apos; &lt;HD&gt;</title>"
        ));
        assert!(content.contains(
            "<plot>Episode 1: &quot;Pilot&quot; &amp; &apos;Intro&apos; &lt;HD&gt;\nSecond line description</plot>"
        ));
        assert!(content.contains("<studio>Film &amp; Series &lt;4K&gt;</studio>"));
        assert!(content.contains("<premiered>2025-01-01</premiered>"));
        assert!(content.contains("<dateadded>2025-01-01 00:00:00</dateadded>"));
        assert!(content.contains("<tag>Telegram</tag>"));
        assert!(content.contains("<tag>Film &amp; Series &lt;4K&gt;</tag>"));
        assert!(
            content.contains("<uniqueid type=\"telegram\" default=\"true\">-1001234567890:101</uniqueid>")
        );
    }

    #[test]
    fn test_write_emby_nfo_fallback_stem_and_truncation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let date_utc = DateTime::from_timestamp(1735689600, 0).expect("valid timestamp");

        // 1. Blank caption falls back to file stem.
        let video_path = dir.path().join("my_nas_video_01.mkv");
        let meta_blank = CompletedVideoMeta {
            chat_id: 42,
            chat_title: "Telegram".to_string(),
            message_id: 7,
            caption: "   \n  \t ".to_string(),
            file_path: video_path.clone(),
            size_bytes: 1024,
            date_utc,
        };
        let nfo_path = write_emby_nfo(&meta_blank).expect("write fallback nfo");
        let content = fs::read_to_string(&nfo_path).expect("read fallback nfo");
        assert!(content.contains("<title>my_nas_video_01</title>"));
        assert_eq!(content.matches("<tag>Telegram</tag>").count(), 1);

        // 2. Long Unicode caption truncates title to 120 chars and plot to 4000 chars.
        let long_caption = "影".repeat(4500);
        let video_long = dir.path().join("long.mp4");
        let meta_long = CompletedVideoMeta {
            chat_id: 42,
            chat_title: "频道".to_string(),
            message_id: 8,
            caption: long_caption,
            file_path: video_long,
            size_bytes: 2048,
            date_utc,
        };
        let nfo_long = write_emby_nfo(&meta_long).expect("write long nfo");
        let long_xml = fs::read_to_string(&nfo_long).expect("read long nfo");
        assert!(long_xml.contains(&format!("<title>{}</title>", "影".repeat(120))));
        assert!(long_xml.contains(&format!("<plot>{}</plot>", "影".repeat(4000))));
    }

    #[tokio::test]
    async fn test_http_rejects_https_and_invalid_urls() {
        let err_emby = trigger_emby_refresh("https://emby.local:8920", "secret")
            .await
            .expect_err("https should be rejected");
        assert!(err_emby.contains("https://"));
        assert!(err_emby.contains("http://"));

        let err_webhook = send_webhook("https://example.com/hook", "test", &json!({}))
            .await
            .expect_err("https webhook should be rejected");
        assert!(err_webhook.contains("https://"));

        let err_invalid = send_webhook("not-a-url", "test", &json!({}))
            .await
            .expect_err("invalid url should fail");
        assert!(err_invalid.contains("无效"));

        let err_scheme = trigger_emby_refresh("ftp://127.0.0.1:8096", "secret")
            .await
            .expect_err("ftp should fail");
        assert!(err_scheme.contains("http://"));
    }

    #[tokio::test]
    async fn test_trigger_emby_refresh_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (tx, rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let req = read_full_http_request(&mut socket).await;
            let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .expect("write resp");
        });

        let base_url = format!("http://{addr}/emby/");
        let result = trigger_emby_refresh(&base_url, "test-api-key-123").await;
        assert!(result.is_ok(), "expected Ok, got: {result:?}");

        let raw_req = rx.await.expect("captured request");
        server.await.expect("server join");

        assert!(raw_req.starts_with("POST /emby/Library/Refresh HTTP/1.1\r\n"));
        assert!(raw_req.contains("X-Emby-Token: test-api-key-123\r\n"));
        assert!(raw_req.contains("Content-Length: 0\r\n"));
        assert!(raw_req.contains(&format!("Host: {addr}\r\n")));
    }

    #[tokio::test]
    async fn test_trigger_emby_refresh_handles_non_2xx() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_full_http_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 11\r\n\r\nInvalid key",
                )
                .await
                .expect("write resp");
        });

        let err = trigger_emby_refresh(&format!("http://{addr}"), "bad-key")
            .await
            .expect_err("401 should fail");
        server.await.expect("server join");

        assert!(err.contains("401"));
        assert!(err.contains("Invalid key"));
    }

    #[tokio::test]
    async fn test_send_webhook_mock_server_with_query_and_json() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let (tx, rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let req = read_full_http_request(&mut socket).await;
            let _ = tx.send(req);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("write resp");
        });

        let url = format!("http://{addr}/hooks/notify?token=abc&source=nas");
        let payload = json!({
            "chat_id": -100123,
            "chat_title": "测试频道",
            "message_id": 99,
            "size_bytes": 4096
        });
        let result = send_webhook(&url, "download_completed", &payload).await;
        assert!(result.is_ok(), "expected Ok, got: {result:?}");

        let raw_req = rx.await.expect("captured request");
        server.await.expect("server join");

        let pos = find_header_end(&raw_req).expect("header separator");
        let headers_str = String::from_utf8_lossy(&raw_req[..pos]);
        let body_json: Value =
            serde_json::from_slice(&raw_req[pos + 4..]).expect("valid json body");

        assert!(headers_str.starts_with("POST /hooks/notify?token=abc&source=nas HTTP/1.1\r\n"));
        assert!(headers_str.contains("Content-Type: application/json\r\n"));
        assert!(headers_str.contains("User-Agent: telegram-nas-downloader\r\n"));
        assert_eq!(body_json["event"], "download_completed");
        assert!(
            body_json["timestamp"]
                .as_str()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
        );
        assert_eq!(body_json["data"]["message_id"], 99);
        assert_eq!(body_json["data"]["chat_title"], "测试频道");
    }

    #[tokio::test]
    async fn test_http_response_capped_at_8kb() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_full_http_request(&mut socket).await;
            let big_body = vec![b'X'; 32 * 1024];
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                big_body.len()
            );
            let _ = socket.write_all(hdr.as_bytes()).await;
            let _ = socket.write_all(&big_body).await;
        });

        let resp = http_post(&format!("http://{addr}/big"), &[], b"{}")
            .await
            .expect("should succeed within 8KB cap");
        let _ = server.await;

        assert_eq!(resp.status, 200);
        assert!(resp.body.len() <= MAX_RESPONSE_BYTES);
    }

    #[tokio::test]
    async fn test_http_ipv6_loopback_if_available() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let addr = listener.local_addr().expect("local_addr");
        let (tx, rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let req = read_full_http_request(&mut socket).await;
            let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .expect("write resp");
        });

        let url = format!("http://[::1]:{}/hook", addr.port());
        let res = send_webhook(&url, "ping", &json!({"ok": true})).await;
        assert!(res.is_ok(), "IPv6 webhook failed: {res:?}");

        let raw_req = rx.await.expect("captured ipv6 request");
        server.await.expect("server join");
        assert!(raw_req.contains(&format!("Host: [::1]:{}\r\n", addr.port())));
    }
}
