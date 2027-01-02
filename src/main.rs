use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use grammers_client::{Client, SignInError};
use grammers_mtsender::{ConnectionParams, SenderPool};
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use telegram_nas_downloader::config::{load_config, load_env_file, resolve_path};
use telegram_nas_downloader::events::{EventHub, LogRingBuffer, RingBufferLogLayer};
use telegram_nas_downloader::network::{ProxyBridge, redact_proxy_url};
use telegram_nas_downloader::service::DownloaderService;
use telegram_nas_downloader::session::RusqliteSession;
use telegram_nas_downloader::web::build_router;
use telegram_nas_downloader::xray::write_xray_config;

#[derive(Parser)]
#[command(
    name = "telegram-nas",
    version,
    about = "Download Telegram videos to a NAS folder (WebUI + Bot + Mini App + CLI)."
)]
struct Cli {
    #[arg(short = 'c', long = "config", default_value = "config.yaml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the WebUI control panel together with the background Telegram downloader and Bot.
    Web {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        no_auto_start: bool,
    },
    /// Scan optional recent history, then keep listening for new videos (headless CLI mode).
    Run,
    /// Download videos from recent chat history, then exit.
    Backfill {
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Log in interactively and create/update the Telegram session file.
    Auth,
    /// List recent dialogs and IDs for config.
    ListChats,
    /// Generate Xray config JSON from a VLESS link.
    XrayConfig {
        #[arg(long)]
        vless_link: Option<String>,
        #[arg(long, default_value = "./data/xray-config.json")]
        output: PathBuf,
        #[arg(long, default_value = "0.0.0.0")]
        listen: String,
        #[arg(long, default_value_t = 10808)]
        socks_port: u16,
        #[arg(long, default_value_t = 10809)]
        http_port: u16,
        #[arg(long, default_value = "warning")]
        loglevel: String,
    },
}

fn init_logging(level: &str, ring_buffer: Option<Arc<LogRingBuffer>>) {
    let filter_str = match level.to_ascii_uppercase().as_str() {
        "DEBUG" => "debug,grammers_mtsender=info,hickory_resolver=warn",
        "WARNING" | "WARN" => "warn",
        "ERROR" => "error",
        _ => "info,grammers_mtsender=warn,hickory_resolver=warn",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter_str));
    let fmt_layer = tracing_subscriber::fmt::layer().with_target(true);

    if let Some(buf) = ring_buffer {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt_layer)
            .with(RingBufferLogLayer::new(buf))
            .init();
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt_layer)
            .init();
    }
}

fn main() {
    let worker_threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(16)
        .enable_all()
        .build()
        .expect("Failed to create Tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    let cli = Cli::parse();

    match cli.command {
        Commands::XrayConfig {
            vless_link,
            output,
            listen,
            socks_port,
            http_port,
            loglevel,
        } => {
            run_xray_config(
                &cli.config,
                vless_link,
                &output,
                &listen,
                socks_port,
                http_port,
                &loglevel,
            );
        }
        Commands::Web {
            host,
            port,
            no_auto_start,
        } => {
            if let Err(e) = run_web(&cli.config, host, port, no_auto_start).await {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Auth => {
            if let Err(e) = run_auth(&cli.config).await {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Commands::ListChats => {
            if let Err(e) = run_list_chats(&cli.config).await {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Backfill { limit } => {
            if let Err(e) = run_backfill_cli(&cli.config, limit).await {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Run => {
            if let Err(e) = run_headless(&cli.config).await {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn run_xray_config(
    config_path: &Path,
    vless_link: Option<String>,
    output: &Path,
    listen: &str,
    socks_port: u16,
    http_port: u16,
    loglevel: &str,
) {
    load_env_file(Path::new(".env"));
    if let Some(parent) = config_path.parent() {
        load_env_file(&parent.join(".env"));
    }
    let link = vless_link.or_else(|| std::env::var("VLESS_LINK").ok());
    let Some(link) = link.filter(|s| !s.trim().is_empty()) else {
        eprintln!("Provide --vless-link or set VLESS_LINK in .env.");
        std::process::exit(1);
    };
    let out = resolve_path(output);
    if let Err(e) = write_xray_config(&link, &out, listen, socks_port, http_port, loglevel) {
        eprintln!("{e}");
        std::process::exit(1);
    }
    println!("Wrote Xray config: {}", out.display());
}

async fn run_web(
    config_path: &Path,
    host_override: Option<String>,
    port_override: Option<u16>,
    no_auto_start: bool,
) -> Result<(), String> {
    let hub = Arc::new(EventHub::new(64));
    let log_buffer = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 200));
    let service = DownloaderService::new(
        config_path.to_path_buf(),
        if no_auto_start { Some(false) } else { None },
        hub,
        log_buffer,
    )
    .map_err(|e| format!("Config error: {e}"))?;

    let cfg = service.config();
    init_logging(&cfg.logging.level, Some(Arc::clone(&service.log_buffer)));

    let host = host_override.unwrap_or_else(|| cfg.web.host.clone());
    let port = port_override.unwrap_or(cfg.web.port);
    let auth_mode = if service.auth.enabled() {
        "password protected"
    } else {
        "open (no password configured)"
    };
    info!("WebUI listening on http://{host}:{port} ({auth_mode})");

    service.spawn_background_startup();

    let app = build_router(Arc::clone(&service));
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("Invalid bind address {host}:{port}: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Failed to bind {addr}: {e}"))?;

    let svc_shutdown = Arc::clone(&service);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        svc_shutdown.shutdown().await;
    })
    .await
    .map_err(|e| format!("HTTP server error: {e}"))?;
    Ok(())
}

async fn run_auth(config_path: &Path) -> Result<(), String> {
    let cfg = load_config(config_path, true).map_err(|e| e.0)?;
    if !cfg.has_telegram_credentials() {
        return Err("telegram.api_id and telegram.api_hash are required in config or .env.".into());
    }
    init_logging(&cfg.logging.level, None);

    let _bridge = ProxyBridge::start(cfg.network.proxy_url.as_deref())
        .await
        .map_err(|e| e.0)?;
    if let Some(ref p) = cfg.network.proxy_url {
        info!("Using Telegram proxy: {}", redact_proxy_url(Some(p)));
    }
    let session = Arc::new(
        RusqliteSession::open(&cfg.telegram.session).map_err(|e| e.to_string())?,
    );
    let mut params = ConnectionParams::default();
    params.proxy_url = _bridge.effective_socks5_url.clone();
    let pool = SenderPool::with_configuration(Arc::clone(&session), cfg.telegram.api_id, params);
    let client = Client::new(pool.handle);
    let pool_task = tokio::spawn(pool.runner.run());

    if !client.is_authorized().await.map_err(|e| e.to_string())? {
        let phone = prompt("Enter your phone number (e.g. +8613800138000): ")?;
        let token = client
            .request_login_code(&phone, &cfg.telegram.api_hash)
            .await
            .map_err(|e| e.to_string())?;
        let code = prompt("Enter the Telegram verification code: ")?;
        match client.sign_in(&token, &code).await {
            Ok(_) => {}
            Err(SignInError::PasswordRequired(pw_token)) => {
                let hint = pw_token.hint().unwrap_or("none");
                let pwd = prompt(&format!("Enter your 2FA password (hint: {hint}): "))?;
                client
                    .check_password(pw_token, pwd.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(e.to_string()),
        }
    }

    let me = client.get_me().await.map_err(|e| e.to_string())?;
    println!(
        "Logged in as {} (@{}), session: {}",
        me.first_name().unwrap_or(""),
        me.username().unwrap_or("no_username"),
        cfg.telegram.session.display()
    );
    client.disconnect();
    pool_task.abort();
    Ok(())
}

async fn run_list_chats(config_path: &Path) -> Result<(), String> {
    let hub = Arc::new(EventHub::new(16));
    let buf = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 50));
    let service = DownloaderService::new(config_path.to_path_buf(), Some(false), hub, buf)
        .map_err(|e| e.0)?;
    init_logging(&service.config().logging.level, None);

    service.connect_telegram(false).await;
    let data = service
        .list_dialogs(true, 300)
        .await
        .map_err(|e| e.message)?;
    println!("Recent dialogs:");
    if let Some(items) = data.get("items").and_then(|v| v.as_array()) {
        for d in items {
            let id = d["id"].as_i64().unwrap_or(0);
            let name = d["name"].as_str().unwrap_or("");
            let uname = d["username"].as_str().unwrap_or("");
            println!("{id}\t{name}\t{uname}");
        }
    }
    service.shutdown().await;
    Ok(())
}

async fn run_backfill_cli(config_path: &Path, limit: Option<usize>) -> Result<(), String> {
    let _ = load_config(config_path, false).map_err(|e| e.0)?;
    let hub = Arc::new(EventHub::new(16));
    let buf = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 50));
    let service = DownloaderService::new(config_path.to_path_buf(), Some(false), hub, buf)
        .map_err(|e| e.0)?;
    init_logging(&service.config().logging.level, None);

    service.connect_telegram(false).await;
    service
        .start_backfill(limit, None)
        .await
        .map_err(|e| e.message)?;
    while service.is_backfill_running() {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    service.shutdown().await;
    Ok(())
}

async fn run_headless(config_path: &Path) -> Result<(), String> {
    let _ = load_config(config_path, false).map_err(|e| e.0)?;
    let hub = Arc::new(EventHub::new(16));
    let buf = Arc::new(LogRingBuffer::new(Arc::clone(&hub), 50));
    let service = DownloaderService::new(config_path.to_path_buf(), Some(true), hub, buf)
        .map_err(|e| e.0)?;
    init_logging(&service.config().logging.level, None);

    service.connect_telegram(true).await;
    let _ = service.bot.start(Arc::clone(&service)).await;
    service.spawn_memory_hygiene();
    info!("Listening for new Telegram video messages. Press Ctrl+C to stop.");
    shutdown_signal().await;
    service.shutdown().await;
    Ok(())
}

fn prompt(msg: &str) -> Result<String, String> {
    print!("{msg}");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
