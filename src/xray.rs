use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Local};
use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::config::ConfigError;

#[derive(Debug, Clone, Serialize)]
pub struct XrayStatus {
    pub exists: bool,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks_port: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_port: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn write_xray_config(
    vless_link: &str,
    output: &Path,
    listen: &str,
    socks_port: u16,
    http_port: u16,
    loglevel: &str,
) -> Result<(), ConfigError> {
    let config = build_xray_config(vless_link, listen, socks_port, http_port, loglevel)?;
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| ConfigError(format!("Failed to create xray dir: {e}")))?;
    }
    let rendered = serde_json::to_string_pretty(&config)
        .map_err(|e| ConfigError(format!("Failed to serialize xray config: {e}")))?;
    fs::write(output, format!("{rendered}\n"))
        .map_err(|e| ConfigError(format!("Failed to write xray config: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(output, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn build_xray_config(
    vless_link: &str,
    listen: &str,
    socks_port: u16,
    http_port: u16,
    loglevel: &str,
) -> Result<Value, ConfigError> {
    let outbound = build_vless_outbound(vless_link)?;
    Ok(json!({
        "log": { "loglevel": loglevel },
        "inbounds": [
            {
                "tag": "socks-in",
                "listen": listen,
                "port": socks_port,
                "protocol": "socks",
                "settings": { "auth": "noauth", "udp": false }
            },
            {
                "tag": "http-in",
                "listen": listen,
                "port": http_port,
                "protocol": "http",
                "settings": {}
            }
        ],
        "outbounds": [
            outbound,
            { "tag": "direct", "protocol": "freedom" },
            { "tag": "block", "protocol": "blackhole" }
        ]
    }))
}

pub fn build_vless_outbound(vless_link: &str) -> Result<Value, ConfigError> {
    let parsed = Url::parse(vless_link.trim())
        .map_err(|_| ConfigError("VLESS link format is invalid.".into()))?;
    if !parsed.scheme().eq_ignore_ascii_case("vless") {
        return Err(ConfigError("VLESS link must start with vless://".into()));
    }
    if parsed.username().is_empty() {
        return Err(ConfigError(
            "VLESS link must include the UUID before '@'.".into(),
        ));
    }
    let address = parsed
        .host_str()
        .ok_or_else(|| ConfigError("VLESS link must include a host.".into()))?
        .to_string();
    let port = parsed
        .port()
        .ok_or_else(|| ConfigError("VLESS link must include a port.".into()))?;

    let query: HashMap<String, String> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let network = query
        .get("type")
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "tcp".into());
    let security = query
        .get("security")
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let encryption = query
        .get("encryption")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".into());
    let flow = query.get("flow").cloned().unwrap_or_default();

    let mut user = Map::new();
    user.insert("id".into(), Value::String(parsed.username().to_string()));
    user.insert("encryption".into(), Value::String(encryption));
    if !flow.is_empty() {
        user.insert("flow".into(), Value::String(flow));
    }

    let mut stream = Map::new();
    stream.insert("network".into(), Value::String(network.clone()));
    stream.insert("security".into(), Value::String(security.clone()));

    match network.as_str() {
        "ws" => {
            let mut ws = Map::new();
            let path = query
                .get("path")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/".into());
            ws.insert("path".into(), Value::String(path));
            if let Some(host) = query.get("host").filter(|s| !s.is_empty()) {
                ws.insert("headers".into(), json!({ "Host": host }));
            }
            stream.insert("wsSettings".into(), Value::Object(ws));
        }
        "grpc" => {
            let mut grpc = Map::new();
            if let Some(svc) = query.get("serviceName").filter(|s| !s.is_empty()) {
                grpc.insert("serviceName".into(), Value::String(svc.clone()));
            }
            if query.get("mode").map(|s| s.as_str()) == Some("multi") {
                grpc.insert("multiMode".into(), Value::Bool(true));
            }
            stream.insert("grpcSettings".into(), Value::Object(grpc));
        }
        "httpupgrade" | "splithttp" | "xhttp" => {
            let mut s = Map::new();
            if let Some(path) = query.get("path").filter(|v| !v.is_empty()) {
                s.insert("path".into(), Value::String(path.clone()));
            }
            if let Some(host) = query.get("host").filter(|v| !v.is_empty()) {
                s.insert("host".into(), Value::String(host.clone()));
            }
            let key = if network == "httpupgrade" {
                "httpupgradeSettings"
            } else {
                "xhttpSettings"
            };
            stream.insert(key.into(), Value::Object(s));
        }
        "tcp" => {
            if let Some(ht) = query.get("headerType").filter(|v| !v.is_empty()) {
                stream.insert("tcpSettings".into(), json!({ "header": { "type": ht } }));
            }
        }
        _ => {}
    }

    match security.as_str() {
        "tls" => {
            let mut tls = Map::new();
            let sni = query
                .get("sni")
                .or_else(|| query.get("serverName"))
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| address.clone());
            tls.insert("serverName".into(), Value::String(sni));
            if let Some(alpn) = query.get("alpn").filter(|s| !s.is_empty()) {
                let items: Vec<Value> = alpn
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                if !items.is_empty() {
                    tls.insert("alpn".into(), Value::Array(items));
                }
            }
            if let Some(fp) = query.get("fp").filter(|s| !s.is_empty()) {
                tls.insert("fingerprint".into(), Value::String(fp.clone()));
            }
            if query
                .get("allowInsecure")
                .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false)
            {
                tls.insert("allowInsecure".into(), Value::Bool(true));
            }
            stream.insert("tlsSettings".into(), Value::Object(tls));
        }
        "reality" => {
            let mut reality = Map::new();
            let sni = query
                .get("sni")
                .or_else(|| query.get("serverName"))
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| address.clone());
            reality.insert("serverName".into(), Value::String(sni));
            for (src, dst) in [
                ("fp", "fingerprint"),
                ("pbk", "publicKey"),
                ("sid", "shortId"),
                ("spx", "spiderX"),
            ] {
                if let Some(v) = query.get(src).filter(|s| !s.is_empty()) {
                    reality.insert(dst.into(), Value::String(v.clone()));
                }
            }
            stream.insert("realitySettings".into(), Value::Object(reality));
        }
        _ => {}
    }

    Ok(json!({
        "tag": "proxy",
        "protocol": "vless",
        "settings": {
            "vnext": [{
                "address": address,
                "port": port,
                "users": [Value::Object(user)]
            }]
        },
        "streamSettings": Value::Object(stream)
    }))
}

pub fn read_xray_status(path: &Path) -> XrayStatus {
    let path_str = path.to_string_lossy().into_owned();
    if !path.exists() {
        return XrayStatus {
            exists: false,
            path: path_str,
            protocol: None,
            address: None,
            port: None,
            network: None,
            security: None,
            socks_port: None,
            http_port: None,
            updated_at: None,
            error: None,
        };
    }

    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return XrayStatus {
                exists: true,
                path: path_str,
                protocol: None,
                address: None,
                port: None,
                network: None,
                security: None,
                socks_port: None,
                http_port: None,
                updated_at: None,
                error: Some(e.to_string()),
            };
        }
    };

    let data: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            return XrayStatus {
                exists: true,
                path: path_str,
                protocol: None,
                address: None,
                port: None,
                network: None,
                security: None,
                socks_port: None,
                http_port: None,
                updated_at: None,
                error: Some(e.to_string()),
            };
        }
    };

    let proxy_out = data
        .get("outbounds")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.iter().find(|o| o.get("tag").and_then(|t| t.as_str()) == Some("proxy")));
    let vnext = proxy_out
        .and_then(|o| o.get("settings"))
        .and_then(|s| s.get("vnext"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let stream = proxy_out.and_then(|o| o.get("streamSettings"));

    let mut socks_port = None;
    let mut http_port = None;
    if let Some(inbounds) = data.get("inbounds").and_then(|v| v.as_array()) {
        for item in inbounds {
            let proto = item.get("protocol").and_then(|p| p.as_str());
            let port = item.get("port").and_then(|p| p.as_u64());
            if proto == Some("socks") {
                socks_port = port;
            } else if proto == Some("http") {
                http_port = port;
            }
        }
    }

    let updated_at = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| DateTime::<Local>::from(t).format("%Y-%m-%d %H:%M:%S").to_string());

    XrayStatus {
        exists: true,
        path: path_str,
        protocol: proxy_out
            .and_then(|o| o.get("protocol"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        address: vnext
            .and_then(|v| v.get("address"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        port: vnext.and_then(|v| v.get("port")).and_then(|v| v.as_u64()),
        network: stream
            .and_then(|s| s.get("network"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        security: stream
            .and_then(|s| s.get("security"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        socks_port,
        http_port,
        updated_at,
        error: None,
    }
}
