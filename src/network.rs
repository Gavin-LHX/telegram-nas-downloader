use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use url::Url;

use crate::config::ConfigError;

#[derive(Debug, Clone)]
pub struct ParsedProxy {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub raw_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProxyTestResult {
    pub ok: bool,
    pub target: String,
    pub latency_ms: Option<f64>,
    pub message: String,
}

pub fn parse_proxy_url(proxy_url: Option<&str>) -> Result<Option<ParsedProxy>, ConfigError> {
    let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let parsed = Url::parse(raw)
        .map_err(|_| ConfigError(format!("Invalid network.proxy_url: '{raw}'")))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "socks5" | "http") {
        return Err(ConfigError(format!(
            "Unsupported network.proxy_url scheme '{scheme}'. Use one of: http, socks5."
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ConfigError("network.proxy_url must include a host.".into()))?
        .to_string();
    let port = parsed
        .port()
        .ok_or_else(|| ConfigError("network.proxy_url must include a port.".into()))?;
    let username = if parsed.username().is_empty() {
        None
    } else {
        Some(url_decode(parsed.username()))
    };
    let password = parsed.password().map(url_decode);
    Ok(Some(ParsedProxy {
        scheme,
        host,
        port,
        username,
        password,
        raw_url: raw.to_string(),
    }))
}

pub fn redact_proxy_url(proxy_url: Option<&str>) -> String {
    let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let Ok(parsed) = Url::parse(raw) else {
        return raw.to_string();
    };
    let userinfo = if parsed.username().is_empty() {
        String::new()
    } else {
        format!("{}:***@", parsed.username())
    };
    let host = parsed.host_str().unwrap_or("");
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}://{userinfo}{host}{port}", parsed.scheme())
}

pub async fn test_proxy_connectivity(proxy_url: Option<&str>) -> Result<ProxyTestResult, ConfigError> {
    let parsed = parse_proxy_url(proxy_url)?;
    let (host, port, label) = match parsed {
        Some(p) => (
            p.host,
            p.port,
            format!("代理 {}", redact_proxy_url(Some(&p.raw_url))),
        ),
        None => (
            "149.154.167.50".to_string(),
            443,
            "Telegram 直连 (149.154.167.50:443)".to_string(),
        ),
    };

    let started = Instant::now();
    let connect_fut = TcpStream::connect((host.as_str(), port));
    match tokio::time::timeout(Duration::from_secs(5), connect_fut).await {
        Ok(Ok(mut stream)) => {
            let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
            let _ = stream.shutdown().await;
            Ok(ProxyTestResult {
                ok: true,
                target: label,
                latency_ms: Some(latency_ms),
                message: format!("TCP 连通成功（{latency_ms} ms）"),
            })
        }
        Ok(Err(e)) => Ok(ProxyTestResult {
            ok: false,
            target: label,
            latency_ms: None,
            message: format!("连接失败: {e}"),
        }),
        Err(_) => Ok(ProxyTestResult {
            ok: false,
            target: label,
            latency_ms: None,
            message: "连接超时（5 秒）".into(),
        }),
    }
}

/// Optional local SOCKS5-to-HTTP-CONNECT relay so `grammers-mtsender` (which speaks SOCKS5)
/// seamlessly supports `http://` LAN/Clash proxies as well.
pub struct ProxyBridge {
    pub effective_socks5_url: Option<String>,
    handle: Option<JoinHandle<()>>,
}

impl ProxyBridge {
    pub async fn start(proxy_url: Option<&str>) -> Result<Self, ConfigError> {
        let Some(parsed) = parse_proxy_url(proxy_url)? else {
            return Ok(Self {
                effective_socks5_url: None,
                handle: None,
            });
        };
        if parsed.scheme == "socks5" {
            return Ok(Self {
                effective_socks5_url: Some(parsed.raw_url),
                handle: None,
            });
        }

        // Start a minimal loopback SOCKS5 server that tunnels each connection via HTTP CONNECT.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ConfigError(format!("Failed to bind local HTTP proxy bridge: {e}")))?;
        let local_addr: SocketAddr = listener
            .local_addr()
            .map_err(|e| ConfigError(format!("Failed to read bridge port: {e}")))?;
        let upstream = parsed.clone();

        let handle = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let _ = relay_socks5_to_http_connect(client, upstream).await;
                });
            }
        });

        Ok(Self {
            effective_socks5_url: Some(format!("socks5://127.0.0.1:{}", local_addr.port())),
            handle: Some(handle),
        })
    }
}

impl Drop for ProxyBridge {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

async fn relay_socks5_to_http_connect(
    mut client: TcpStream,
    upstream: ParsedProxy,
) -> std::io::Result<()> {
    // 1. SOCKS5 greeting
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(());
    }
    let nmethods = head[1] as usize;
    let mut methods = vec![0u8; nmethods];
    client.read_exact(&mut methods).await?;
    client.write_all(&[0x05, 0x00]).await?; // NO AUTH

    // 2. SOCKS5 CONNECT request
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Ok(());
    }
    let target_host = match req[3] {
        0x01 => {
            let mut b = [0u8; 4];
            client.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut dom = vec![0u8; len[0] as usize];
            client.read_exact(&mut dom).await?;
            String::from_utf8_lossy(&dom).into_owned()
        }
        0x04 => {
            let mut b = [0u8; 16];
            client.read_exact(&mut b).await?;
            format!("[{}]", Ipv6Addr::from(b))
        }
        _ => return Ok(()),
    };
    let mut port_b = [0u8; 2];
    client.read_exact(&mut port_b).await?;
    let target_port = u16::from_be_bytes(port_b);

    // 3. Connect to upstream HTTP proxy and issue CONNECT
    let mut proxy_stream = TcpStream::connect((upstream.host.as_str(), upstream.port)).await?;
    let mut connect_req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(user) = &upstream.username {
        let creds = format!("{user}:{}", upstream.password.as_deref().unwrap_or(""));
        let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        connect_req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    connect_req.push_str("\r\n");
    proxy_stream.write_all(connect_req.as_bytes()).await?;

    // Read HTTP response headers up to \r\n\r\n
    let mut resp_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while resp_buf.len() < 4096 {
        let n = proxy_stream.read(&mut byte).await?;
        if n == 0 {
            break;
        }
        resp_buf.push(byte[0]);
        if resp_buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let status_line = String::from_utf8_lossy(&resp_buf);
    let ok = status_line
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false);
    if !ok {
        let _ = client
            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Ok(());
    }

    // 4. Reply SOCKS5 success & copy bidirectionally
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut proxy_stream).await;
    Ok(())
}

fn url_decode(s: &str) -> String {
    url::form_urlencoded::parse(s.as_bytes())
        .map(|(k, _)| k.into_owned())
        .next()
        .unwrap_or_else(|| s.to_string())
}
