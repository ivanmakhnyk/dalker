//! `dalkerd` — the Dalker host agent.
//!
//! Threads:
//! * **capture** – owns the [`ScreenCapturer`], publishes the latest frame on a
//!   `watch` channel (only while someone is watching).
//! * **input** – owns the [`InputInjector`], applies events from every session
//!   and releases held keys when a session ends.
//! * **clipboard** – owns the host's [`Clipboard`], publishes its text while someone is
//!   watching and applies text a viewer copied.
//! * **tokio** – HTTP (login, signaling) and WebRTC; one encoder thread per viewer.
//! * **files** – one per viewer with file transfers open, acting as the signed-in user.

// A release build on Windows is a background app: no console window. Command line use still
// prints, because `attach_parent_console` reconnects to the terminal that started it, and
// the agent logs to a file when there is nowhere else to log.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cli;
mod config_watch;
mod diagnostics;
mod listeners;
mod monitors;
mod settings;
mod stream;
mod stun;
mod tls;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, FromArgMatches};
use dalker_core::{
    CaptureError, Clipboard, ClipboardError, DisplayInfo, FrameSource, InputEvent, InputInjector,
    InputTracker, MockCapturer, MockClipboard, MockInjector, PlatformError, RawFrame,
    ScreenCapturer, MAX_CLIPBOARD_BYTES,
};
use dalker_mcp::tokens::{self, TokenRecord};
use dalker_mcp::{HostCommand, McpServer};
use dalker_web::{Authenticator, BoxFuture, Credentials, SignalingHandler};
use dalker_webrtc::{
    ClipboardState, ControlMessage, EndReason, SessionId, WebRtcConfig, WebRtcEngine,
};
use tokio::sync::{mpsc, oneshot, watch};

use cli::{CaptureMode, Cli, Command, McpTokenCommand, OnOff};

fn main() -> Result<()> {
    dalker_platform::attach_parent_console();
    // Config file first (before any threads): env vars override it, flags override both.
    let config_path = cli::config_path();
    // A config file this user can't read (root-only on Linux) only stops the agent itself:
    // `mcp-token list --config <file>`, `--version` and the like still work.
    let (loaded, config_error) = match cli::load_config_into_env(&config_path) {
        Ok(loaded) => (loaded, None),
        Err(e) => (None, Some(e)),
    };
    let matches = Cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if matches!(cli.command, Some(Command::Diagnostics)) {
        use std::io::Write;

        let config = settings::store::read_file(&config_path);
        let report = diagnostics::collect(config.as_deref().ok(), Some(cli.capture), None);
        std::io::stdout().lock().write_all(report.as_bytes())?;
        return Ok(());
    }
    if let Some(e) = config_error {
        if matches!(cli.command, None | Some(Command::Service)) {
            return Err(e);
        }
    }
    let service = matches!(cli.command, Some(Command::Service));
    if service {
        // The agents the service starts read the config file themselves, so they see a password
        // changed on the host instead of the value the service read at boot.
        for key in loaded.iter().flatten() {
            std::env::remove_var(key);
        }
    }
    if service && std::env::var_os(LOG_DIR_ENV).is_none() {
        // SYSTEM's own profile is a poor place for logs; the agent inherits this too.
        std::env::set_var(LOG_DIR_ENV, service_log_dir());
    }
    init_logging(if service { "service.log" } else { "dalker.log" });
    install_panic_hook();

    if service {
        return run_service();
    }

    if let Some(Command::HashPassword { password }) = &cli.command {
        let password = match password {
            Some(p) => p.clone(),
            None => cli::read_password_from_stdin("hash-password")?,
        };
        println!("{}", dalker_web::hash_password(&password)?);
        return Ok(());
    }

    if let Some(Command::SetPassword {
        password,
        view_only,
        remove_view_only,
        config,
    }) = &cli.command
    {
        let path = config.clone().unwrap_or_else(|| config_path.clone());
        if *remove_view_only {
            anyhow::ensure!(password.is_none(), "--remove-view-only takes no password");
            if cli::remove_config_value(&path, settings::KEY_VIEW_PASSWORD_HASH)? {
                println!("view-only password removed from {}", path.display());
            } else {
                println!("no view-only password in {}", path.display());
            }
            return Ok(());
        }
        let password = match password {
            Some(p) => p.clone(),
            None => cli::read_password_from_stdin("set-password")?,
        };
        // The same rule as the settings window, whichever way the password came in.
        settings::check_new_password(&password, &password, settings::MIN_PASSWORD_LEN)
            .map_err(anyhow::Error::msg)?;
        let text = settings::store::read_file(&path).unwrap_or_default();
        let other = if *view_only {
            settings::KEY_PASSWORD_HASH
        } else {
            settings::KEY_VIEW_PASSWORD_HASH
        };
        anyhow::ensure!(
            !settings::password_matches(&text, other, &password),
            "{}",
            settings::SAME_PASSWORDS
        );
        let key = if *view_only {
            settings::KEY_VIEW_PASSWORD_HASH
        } else {
            settings::KEY_PASSWORD_HASH
        };
        cli::write_config_value(&path, key, &dalker_web::hash_password(&password)?)?;
        if *view_only {
            println!("view-only password updated in {}", path.display());
        } else {
            println!("password updated in {}", path.display());
        }
        return Ok(());
    }

    if let Some(Command::Settings {
        config,
        elevated,
        no_window,
    }) = &cli.command
    {
        let path = config.clone().unwrap_or_else(|| config_path.clone());
        return settings::run(&path, *elevated, *no_window);
    }

    if let Some(Command::SettingsHelper {
        config,
        listen,
        owner,
    }) = &cli.command
    {
        let path = config.clone().unwrap_or_else(|| config_path.clone());
        #[cfg(unix)]
        if let (Some(socket), Some(owner)) = (listen, owner) {
            return settings::store::run_socket_helper(&path, socket, owner);
        }
        #[cfg(not(unix))]
        anyhow::ensure!(
            listen.is_none() && owner.is_none(),
            "--listen is for Linux only"
        );
        return settings::store::run_helper(&path);
    }

    if let Some(Command::TlsCert { renew }) = &cli.command {
        let certs = tls::Certs::new(cli.tls_cert.clone(), cli.tls_key.clone(), &config_path);
        anyhow::ensure!(
            !(*renew && certs.is_own()),
            "DALKER_TLS_CERT is set: the agent serves that certificate, not a self-signed one"
        );
        let id = if *renew {
            certs.renew()?
        } else {
            certs.load()?
        };
        println!("certificate: {}", id.cert_path.display());
        println!("SHA-256 fingerprint: {}", id.fingerprint);
        if *renew {
            println!("Restart Dalker to serve the new certificate.");
        } else if cli.tls == OnOff::On && cli.web == OnOff::On {
            report_served_certificate(cli.bind, &id.fingerprint);
        }
        return Ok(());
    }

    if let Some(Command::McpToken { action }) = &cli.command {
        return run_mcp_token(action, &config_path);
    }

    if let Some(Command::SetConfig {
        key,
        value,
        config,
        if_missing,
    }) = &cli.command
    {
        anyhow::ensure!(key.starts_with("DALKER_"), "only DALKER_* keys can be set");
        let path = config.clone().unwrap_or_else(|| config_path.clone());
        if *if_missing {
            if !cli::write_config_value_if_missing(&path, key, value)? {
                println!("{key} already set in {}; left as it is", path.display());
                return Ok(());
            }
        } else {
            cli::write_config_value(&path, key, value)?;
        }
        println!("{key} set in {}", path.display());
        return Ok(());
    }

    if loaded.is_some() {
        tracing::info!(config = %config_path.display(), "loaded config");
    }
    // The listener settings and stream limits the config file may change while the agent runs:
    // not those given on the command line or as environment variables of their own.
    let from_file = loaded.unwrap_or_default();
    let pinned = [
        ("web", listeners::KEY_WEB),
        ("bind", listeners::KEY_BIND),
        ("mcp", listeners::KEY_MCP),
        ("mcp_bind", listeners::KEY_MCP_BIND),
        ("tls", listeners::KEY_TLS),
        ("tls_redirect", listeners::KEY_TLS_REDIRECT),
        ("fps", stream::KEY_FPS),
        ("bitrate_kbps", stream::KEY_BITRATE_KBPS),
        ("max_width", stream::KEY_MAX_WIDTH),
    ]
    .into_iter()
    .filter(|(id, key)| match matches.value_source(id) {
        Some(clap::parser::ValueSource::CommandLine) => true,
        Some(clap::parser::ValueSource::EnvVariable) => !from_file.iter().any(|k| k == key),
        _ => false,
    })
    .map(|(_, key)| key)
    .collect::<Vec<_>>();
    // STUN: the public servers unless `--stun` or `DALKER_STUN` say otherwise. Read from the
    // environment directly, where an empty value (LAN only) is not the same as none.
    let stun_from_flag =
        matches.value_source("stun") == Some(clap::parser::ValueSource::CommandLine);
    let stun = if stun_from_flag {
        stun::Stun::from_list(&cli.stun)
    } else {
        stun::Stun::from_value(std::env::var(stun::KEY).ok().as_deref())
    };
    let mut pinned = pinned;
    if stun_from_flag
        || (std::env::var_os(stun::KEY).is_some() && !from_file.iter().any(|k| k == stun::KEY))
    {
        pinned.push(stun::KEY);
    }
    stun.log("STUN");
    cli.stun = stun.servers();
    let startup = listeners::Startup {
        web: cli.web == OnOff::On,
        bind: cli.bind,
        mcp: cli.mcp == OnOff::On,
        mcp_bind: cli.mcp_bind,
        tls: cli.tls == OnOff::On,
        tls_redirect: cli.tls_redirect == OnOff::On,
        pinned,
    };
    dalker_platform::init_process();
    // On macOS the main thread stays with AppKit (red border, menu bar icon).
    dalker_platform::run_app(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(run(cli, startup))
    })
}

/// Overrides where log files go (set by the service for itself and the agent it starts).
const LOG_DIR_ENV: &str = "DALKER_LOG_DIR";

fn service_log_dir() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    std::path::Path::new(&base).join("Dalker").join("logs")
}

/// Folder for the agent's own files (log): `DALKER_LOG_DIR`, else per user
/// (`%LOCALAPPDATA%\\Dalker` on Windows, `~/Library/Logs/Dalker` on macOS).
fn local_data_dir() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os(LOG_DIR_ENV) {
        return Some(dir.into());
    }
    if cfg!(target_os = "macos") {
        return std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join("Library/Logs/Dalker"));
    }
    std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("Dalker"))
}

/// Says which certificate the agent running on this computer serves on `bind`, when that is
/// not the one `dalkerd tls-cert` found: on Linux, an agent made for a GNOME on Wayland session
/// runs as the desktop user and can have one of its own. Browsers show the served one.
fn report_served_certificate(bind: std::net::SocketAddr, file: &str) {
    let addr = tls::loopback(bind);
    match dalker_web::tls::fetch_fingerprint(addr, Duration::from_secs(2)) {
        Some(served) if served == file => println!("The agent on {addr} serves this certificate."),
        Some(served) => {
            println!();
            println!("The agent on {addr} serves a different certificate:");
            println!("SHA-256 fingerprint: {served}");
            println!(
                "Browsers show that one. Restart Dalker to serve the certificate above \
                 (on Linux: sudo systemctl restart dalker)."
            );
        }
        None => println!("No agent answers over HTTPS on {addr} right now."),
    }
}

/// Folder for this user's own state (the agent's certificate where the config folder isn't
/// writable, when Dalker Settings last looked for a new version): [`local_data_dir`], else
/// `$XDG_STATE_HOME/dalker` (`~/.local/state/dalker`).
fn user_state_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Some(dir) = local_data_dir() {
        return Some(dir);
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("dalker"))
}

/// `dalkerd [options] service`: hand over to the service control manager and keep
/// `dalkerd [options] --no-tray` running in the console session.
#[cfg(windows)]
fn run_service() -> Result<()> {
    use dalker_platform::windows::service;
    let exe = std::env::current_exe().context("own path")?;
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // Options come before the subcommand, so `service` is the last argument.
    if args.last().map(String::as_str) == Some("service") {
        args.pop();
    }
    // The tray menu of a SYSTEM process would open the browser as SYSTEM.
    if !args.iter().any(|a| a == "--no-tray") {
        args.push("--no-tray".into());
    }
    let command = std::iter::once(exe.display().to_string())
        .chain(args)
        .map(|a| service::quote_arg(&a))
        .collect::<Vec<_>>()
        .join(" ");
    service::run(command).map_err(anyhow::Error::msg)
}

#[cfg(not(windows))]
fn run_service() -> Result<()> {
    bail!("`service` is only available on Windows")
}

/// Threads the agent can't work without: if one of them panics, the process ends so the service
/// (systemd, the Windows service, launchd) starts a fresh one, instead of serving a black screen
/// or ignoring input.
const ESSENTIAL_THREADS: [&str; 3] = ["dalker-capture", "dalker-input", "dalker-clipboard"];

/// Logs every panic where the agent's log goes (stderr may go nowhere on Windows and macOS), and
/// aborts when an essential thread panicked.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_owned();
        let message = panic_message(info.payload());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        tracing::error!(thread = %name, %location, "panic: {message}");
        default(info);
        if ESSENTIAL_THREADS.contains(&name.as_str()) {
            tracing::error!(thread = %name, "an essential thread panicked; stopping so Dalker is restarted");
            std::process::abort();
        }
    }));
}

/// The text a panic was raised with (`panic!("...")` gives a `&str` or a `String`).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_owned())
}

fn init_logging(file_name: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "info,rmcp=warn,webrtc=warn,webrtc_ice=warn,webrtc_mdns=warn,webrtc_dtls=warn,webrtc_sctp=warn,webrtc_srtp=warn".into()
    });
    if dalker_platform::has_std_error() {
        tracing_subscriber::fmt().with_env_filter(filter).init();
        return;
    }
    // No console (GUI build started by the service): log to a file instead.
    let file = local_data_dir().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(file_name);
        if std::fs::metadata(&path)
            .map(|m| m.len() > 5 * 1024 * 1024)
            .unwrap_or(false)
        {
            let _ = std::fs::rename(&path, dir.join(format!("{file_name}.old")));
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    if let Some(file) = file {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    }
}

/// The viewer's address on this host right now, if the web server runs.
#[cfg(any(windows, target_os = "macos"))]
fn web_url(status: &listeners::Status) -> Option<String> {
    let addr = (*status.web.lock().unwrap())?;
    let host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_owned()
    } else {
        addr.ip().to_string()
    };
    let host = if addr.is_ipv6() && !addr.ip().is_unspecified() {
        format!("[{host}]")
    } else {
        host
    };
    Some(format!("http://{host}:{}/", addr.port()))
}

/// The language of the host's own menus: the one chosen in Dalker Settings (the config file, when
/// this process can read it), else the operating system's.
#[cfg(any(windows, target_os = "macos"))]
fn host_language(
    config: watch::Receiver<config_watch::Snapshot>,
) -> impl Fn() -> &'static str + Send + Sync {
    let config = std::sync::Mutex::new(config);
    move || {
        let config = config.lock().unwrap();
        let snapshot = config.borrow();
        dalker_platform::i18n::current(config_watch::value(
            &snapshot,
            dalker_platform::i18n::CONFIG_KEY,
        ))
    }
}

/// Opens the host's settings window, a process of its own (on Windows it asks for
/// administrator rights itself).
#[cfg(any(windows, target_os = "macos"))]
fn open_settings_window() {
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(e) = std::process::Command::new(exe).arg("settings").spawn() {
                tracing::warn!("could not open settings: {e}");
            }
        }
        Err(e) => tracing::warn!("could not open settings: {e}"),
    }
}

/// The menu bar icon (macOS): open the viewer, Dalker Settings, quit.
#[cfg(target_os = "macos")]
fn start_menu_bar(
    status: &Arc<listeners::Status>,
    exit: &Arc<tokio::sync::Notify>,
    disconnect_all: Arc<dyn Fn() + Send + Sync>,
    config: &watch::Receiver<config_watch::Snapshot>,
    needs_password: bool,
) -> Option<dalker_platform::macos::MenuBar> {
    let web = Arc::clone(status);
    let exit = Arc::clone(exit);
    let cfg = dalker_platform::macos::MenuBarConfig {
        open_url: Box::new(move || web_url(&web)),
        on_settings: Box::new(open_settings_window),
        on_disconnect: Box::new(move || disconnect_all()),
        on_exit: Box::new(move || exit.notify_one()),
        language: host_language(config.clone())(),
        needs_password,
    };
    match dalker_platform::macos::MenuBar::start(cfg) {
        Ok(m) => {
            tracing::info!("menu bar icon ready");
            Some(m)
        }
        Err(e) => {
            tracing::warn!("no menu bar icon: {e}");
            None
        }
    }
}

#[cfg(windows)]
fn start_tray(
    status: &Arc<listeners::Status>,
    viewers: &Arc<AtomicUsize>,
    mcp: &McpServer,
    exit: &Arc<tokio::sync::Notify>,
    config: &watch::Receiver<config_watch::Snapshot>,
) -> Option<dalker_platform::windows::Tray> {
    let exit = Arc::clone(exit);
    // "Disconnect AI agents": ends their sessions and keeps them out until allowed again.
    let ai_agents = {
        let (a, b, c) = (mcp.clone(), mcp.clone(), mcp.clone());
        let running = Arc::clone(status);
        dalker_platform::windows::AiAgentsMenu {
            running: Box::new(move || running.mcp.lock().unwrap().is_some()),
            connected: Box::new(move || a.session_count()),
            blocked: Box::new(move || b.is_blocked()),
            set_blocked: Box::new(move |blocked| c.set_blocked(blocked)),
        }
    };
    let web = Arc::clone(status);
    let cfg = dalker_platform::windows::TrayConfig {
        // Wherever the web server is now (the settings window can move it or turn it off).
        open_url: Box::new(move || web_url(&web)),
        on_settings: Box::new(open_settings_window),
        log_dir: local_data_dir().map(|d| d.display().to_string()),
        viewers: Arc::clone(viewers),
        ai_agents: Some(ai_agents),
        on_exit: Box::new(move || exit.notify_one()),
        language: Box::new(host_language(config.clone())),
    };
    match dalker_platform::windows::Tray::start(cfg) {
        Ok(t) => {
            tracing::info!("tray icon ready");
            Some(t)
        }
        Err(e) => {
            tracing::warn!("no tray icon: {e}");
            None
        }
    }
}

async fn run(cli: Cli, startup: listeners::Startup) -> Result<()> {
    let password_hash = match (&cli.password_hash, &cli.password) {
        (Some(h), _) => h.clone(),
        (None, Some(p)) => {
            tracing::warn!("plain --password/DALKER_PASSWORD given; prefer DALKER_PASSWORD_HASH (see `dalkerd hash-password`)");
            dalker_web::hash_password(p)?
        }
        // Installers ask for no password: nobody can sign in until it is set on the host
        // (settings window, `dalkerd set-password`), which is picked up below.
        (None, None) => {
            tracing::warn!("no access password set yet: choose one in Dalker Settings (or `dalkerd set-password`)");
            String::new()
        }
    };
    // The password can only be changed on the host (settings window, `dalkerd set-password`),
    // which rewrites the config file; pick that up without a restart.
    let auth = Arc::new(
        Authenticator::new(
            Credentials {
                password_hash,
                view_password_hash: cli.view_password_hash.clone().unwrap_or_default(),
            },
            Duration::from_secs(cli.session_hours * 3600),
        )?
        .with_cookie_secure(cli.cookie_secure),
    );
    // Shown to viewers: the backend of the detected desktop, or the one the probe below
    // actually started.
    let desktop = dalker_platform::Desktop::detect();
    let mut capture_name = match cli.capture {
        CaptureMode::Mock => "mock",
        CaptureMode::Native => desktop.capture_name(),
    }
    .to_string();
    // Backends. Mock capture pairs with a mock injector so input is visible on screen.
    let (capture_factory, injector): (CaptureFactory, Option<Box<dyn InputInjector>>) = match cli
        .capture
    {
        CaptureMode::Mock => {
            let inj = MockInjector::new();
            let (w, h, fps) = (cli.mock_width, cli.mock_height, cli.fps);
            let mock_monitors = cli.mock_monitors;
            let several = mock_monitors > 1;
            let paired = inj.clone();
            (
                Box::new(move |monitor: Option<&str>| {
                    let one = |n: u32| {
                        let cap = MockCapturer::new(w, h, fps).with_injector(&paired);
                        if several {
                            cap.with_label(&format!("Display {n}"))
                        } else {
                            cap
                        }
                    };
                    if several && monitor == Some(dalker_core::ALL_MONITORS) {
                        let parts = (1..=mock_monitors)
                            .map(|n| (Box::new(one(n)) as Box<dyn ScreenCapturer>, (n - 1) * w, 0))
                            .collect();
                        return Ok(Box::new(dalker_core::CompositeCapturer::new(parts)?) as _);
                    }
                    // "mock-2" → "DISPLAY 2"
                    let n = monitor
                        .and_then(|m| m.strip_prefix("mock-"))
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(1);
                    Ok(Box::new(one(n)) as _)
                }),
                Some(Box::new(inj)),
            )
        }
        CaptureMode::Native => {
            // The service must be ready immediately, even before a display exists
            // (login screen not up yet, Wayland session...). Capture is retried in the
            // background, so a failed probe only logs.
            tracing::info!(?desktop, "desktop detected");
            let probe = match dalker_platform::capture_backend_without_probe(desktop) {
                Some(name) => {
                    tracing::info!(
                        backend = name,
                        "capture starts when a viewer connects (the host may be asked to allow screen sharing)"
                    );
                    capture_name = name.to_string();
                    None
                }
                None => Some(dalker_platform::create_capturer(desktop, None)),
            };
            match probe {
                None => {}
                Some(Ok(probe)) => {
                    tracing::info!(backend = probe.name(), display = ?probe.display(), "capture backend ready");
                    capture_name = probe.name().to_string();
                }
                Some(Err(e)) => FailureLog::default().failed(
                    "no screen to capture yet",
                    &e,
                    "serving anyway and retrying",
                ),
            }
            let injector = match dalker_platform::create_injector() {
                Ok(i) => {
                    tracing::info!(backend = i.name(), "input backend ready");
                    Some(i)
                }
                Err(e) => {
                    FailureLog::default().failed("input injection disabled", &e, "view-only");
                    None
                }
            };
            // Detected again on every attempt: GNOME may come up after the agent.
            (
                Box::new(|monitor: Option<&str>| {
                    dalker_platform::create_capturer(dalker_platform::Desktop::detect(), monitor)
                }),
                injector,
            )
        }
    };
    let monitors = Arc::new(match cli.capture {
        CaptureMode::Mock => {
            monitors::Monitors::mock(cli.mock_monitors, cli.mock_width, cli.mock_height)
        }
        CaptureMode::Native => monitors::Monitors::native(),
    });
    let (frame_tx, _) = watch::channel::<Option<Arc<RawFrame>>>(None);
    let (display_tx, display_rx) = watch::channel::<Option<DisplayInfo>>(None);
    let (control_tx, control_rx) = mpsc::unbounded_channel::<(SessionId, ControlMessage)>();

    // Mock sources show no real screen, so they need no border; native capture runs only
    // while a viewer is connected and the border is actually on screen (see below).
    let mock = cli.capture == CaptureMode::Mock;
    let border_ready = Arc::new(AtomicBool::new(mock));
    let border_shown = Arc::new(AtomicBool::new(mock));
    let active = Arc::new(AtomicUsize::new(0));
    // The monitor generation of the last frame published (see `PointerGate`).
    let visible_generation = Arc::new(AtomicU64::new(0));
    spawn_capture_thread(
        capture_factory,
        monitors.subscribe(),
        Arc::clone(&visible_generation),
        frame_tx.clone(),
        display_tx,
        Arc::clone(&active),
        Arc::clone(&border_shown),
    )?;
    let clipboard_factory: ClipboardFactory = match cli.capture {
        CaptureMode::Mock => {
            let clip = MockClipboard::new();
            Box::new(move || Ok(Box::new(clip.clone()) as _))
        }
        CaptureMode::Native => {
            Box::new(|| dalker_platform::create_clipboard(dalker_platform::Desktop::detect()))
        }
    };
    let (clipboard_tx, clipboard_rx) = watch::channel(ClipboardState::default());
    let clipboard_requests =
        spawn_clipboard_thread(clipboard_factory, clipboard_tx, Arc::clone(&active))?;
    let input_available = injector.is_some();
    spawn_input_thread(
        injector,
        control_rx,
        display_rx,
        PointerGate::new(visible_generation),
        clipboard_requests.clone(),
    )?;

    let limits = stream::Limits {
        fps: cli.fps,
        bitrate_kbps: cli.bitrate_kbps,
        max_width: cli.max_width,
    };
    let engine = Arc::new(
        WebRtcEngine::new(WebRtcConfig {
            ice_servers: cli.stun.clone(),
            udp_port: cli.udp_port,
            public_ips: cli.public_ip.clone(),
            encoder: limits.encoder(),
            encoder_backend: cli.encoder.backend(),
            ..Default::default()
        })
        .await?
        // File transfers run as the signed-in user, never as SYSTEM or root (see FileAccess).
        .with_files(Arc::new(dalker_platform::open_file_access)),
    );

    let signaling = Arc::new(Agent {
        engine,
        frames: frame_tx,
        clipboard: clipboard_rx,
        control: control_tx,
        active,
        sign_out: watch::channel(None).0,
        streams: Arc::new(AtomicUsize::new(0)),
        max_sessions: cli.max_sessions,
        info: serde_json::json!({
            "hostname": hostname(),
            "os": std::env::consts::OS,
            "capture": capture_name,
            "version": env!("CARGO_PKG_VERSION"),
            // "ice_servers" is added by `info()`: the host can turn STUN on or off while the
            // agent runs.
            // Viewers can send files to the host and fetch files from it.
            "files": true,
            // "stream", the most a viewer can ask for, is added by `info()`: the host can
            // change it while the agent runs.
        }),
        border_ready: Arc::clone(&border_ready),
        refused_until: std::sync::Mutex::new(None),
        input_available,
        clipboard_requests,
        file_access: Arc::new(dalker_platform::open_file_access),
        mcp_active: Arc::new(AtomicUsize::new(0)),
        next_mcp_id: AtomicU64::new(1),
        monitors,
        switching: std::sync::Mutex::new(()),
    });
    let mcp = mcp_server(&cli, &signaling);
    // "Disconnect everyone" from the border's own controls (GNOME panel, macOS menu bar).
    let disconnect_all: Arc<dyn Fn() + Send + Sync> = {
        let (agent, mcp) = (Arc::clone(&signaling), mcp.clone());
        Arc::new(move || disconnect_everyone(&agent, &mcp))
    };
    let status = Arc::new(listeners::Status::default());

    // No indicator, no remote access: the red border is what tells people at the
    // machine that it is being viewed. There is intentionally no flag to skip it
    // for a real desktop (the mock source shows no real screen). Until the border
    // can be shown, capture stays off, so no desktop frame is ever published
    // without it. Creation is retried, so the service copes with a display that
    // appears later (login screen, user session).
    if cli.capture == CaptureMode::Native {
        let active = Arc::clone(&signaling.active);
        let mcp_active = Arc::clone(&signaling.mcp_active);
        let ready = Arc::clone(&border_ready);
        let shown = Arc::clone(&border_shown);
        let disconnect_all = Arc::clone(&disconnect_all);
        tokio::spawn(async move {
            let mut indicator: Option<Box<dyn dalker_core::ViewerIndicator>> = None;
            let mut failures = FailureLog::default();
            let mut last_on = false;
            let mut last_mcp_on = false;
            loop {
                if indicator.is_none() {
                    let create =
                        || dalker_platform::create_indicator(dalker_platform::Desktop::detect());
                    let created = tokio::task::spawn_blocking(create)
                        .await
                        .unwrap_or_else(|e| {
                            Err(PlatformError::Fatal(format!(
                                "the border backend failed: {e}"
                            )))
                        });
                    match created {
                        Ok(i) => {
                            tracing::info!(backend = i.name(), "remote-session border ready");
                            indicator = Some(i);
                            last_on = false;
                            last_mcp_on = false;
                            failures.recovered();
                            ready.store(true, Ordering::SeqCst);
                        }
                        Err(e) => failures.failed(
                            "remote-session border unavailable",
                            &e,
                            "the desktop is not served until it can be shown",
                        ),
                    }
                }
                if indicator.as_ref().is_some_and(|i| !i.healthy()) {
                    tracing::warn!("remote-session border went away; the desktop is not served until it is back");
                    shown.store(false, Ordering::SeqCst);
                    ready.store(false, Ordering::SeqCst);
                    indicator = None;
                    failures.recovered();
                }
                if let Some(i) = &indicator {
                    let on = active.load(Ordering::SeqCst) > 0;
                    let mcp_on = mcp_active.load(Ordering::SeqCst) > 0;
                    if on != last_on || mcp_on != last_mcp_on {
                        i.set_label((on && mcp_on).then_some("AI agent"));
                        i.set_active(on);
                        last_on = on;
                        last_mcp_on = mcp_on;
                    }
                    // Frames flow only once the backend reports the border drawn.
                    shown.store(on && i.shown(), Ordering::SeqCst);
                    if on && i.take_disconnect_request() {
                        disconnect_all();
                    }
                }
                let pause = if indicator.is_some() { 50 } else { 1000 };
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
        });
    }

    // One reader for the config file: the password, the MCP tokens and the listeners follow it.
    let config = config_watch::spawn(cli::config_path());
    {
        let signaling = Arc::clone(&signaling);
        tokio::spawn(follow_password_changes(
            config.clone(),
            Arc::clone(&auth),
            move || signaling.end_streams(EndReason::PasswordChanged),
        ));
    }
    tokio::spawn(follow_view_password_changes(
        config.clone(),
        Arc::clone(&auth),
    ));

    let exit = Arc::new(tokio::sync::Notify::new());
    #[cfg(windows)]
    let _tray = if cli.no_tray {
        None
    } else {
        start_tray(&status, &signaling.active, &mcp, &exit, &config)
    };
    #[cfg(target_os = "macos")]
    let _menu_bar = if cli.no_tray {
        None
    } else {
        start_menu_bar(
            &status,
            &exit,
            Arc::clone(&disconnect_all),
            &config,
            cli.password_hash.is_none() && cli.password.is_none(),
        )
    };

    // Without a readable file at start, tokens and listeners come from the environment and
    // can't change while the agent runs.
    let follow_file = followed_config_file().is_some();
    if follow_file {
        tokio::spawn(follow_mcp_tokens(config.clone(), mcp.clone()));
    }
    let stream_pinned = startup.pinned.clone();
    if follow_file {
        // Stream limits (Dalker Settings): running streams switch to them too.
        let engine = Arc::clone(&signaling.engine);
        tokio::spawn(stream::follow_config(
            config.clone(),
            limits,
            stream_pinned,
            move |l| engine.set_encoder(l.encoder()),
        ));
    }
    if follow_file && !startup.pinned.contains(&stun::KEY) {
        // STUN on or off (Dalker Settings): new viewers get the new servers.
        let engine = Arc::clone(&signaling.engine);
        tokio::spawn(stun::follow_config(
            config.clone(),
            cli.stun.clone(),
            move |servers| engine.set_ice_servers(servers),
        ));
    }
    let (wanted_tx, wanted_rx) = watch::channel(startup.wanted());
    if follow_file {
        tokio::spawn(listeners::follow_config(config, startup, wanted_tx));
    }
    let (stop_tx, stop_rx) = watch::channel(false);
    let web = listeners::WebParts {
        // The web client's "AI agents" panel: MCP tokens, for signed-in viewers.
        extra: web_settings_api(&auth, &status),
        auth,
        signaling: Arc::clone(&signaling) as Arc<dyn SignalingHandler>,
        sign_out: {
            let signaling = Arc::clone(&signaling);
            Box::new(move |reason| signaling.end_streams(reason))
        },
    };
    let mcp = listeners::McpParts {
        server: mcp,
        allow_plaintext: cli.mcp_allow_plaintext,
    };
    let certs = tls::Certs::new(
        cli.tls_cert.clone(),
        cli.tls_key.clone(),
        &cli::config_path(),
    );
    let supervisor = tokio::spawn(listeners::supervise(
        wanted_rx,
        web,
        mcp,
        stop_rx,
        Arc::clone(&status),
        certs,
    ));

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = exit.notified() => {}
    }
    tracing::info!("shutting down");
    // Tell the viewers the host is going away, and give the message a moment to leave.
    signaling.end_streams(EndReason::HostShutdown);
    let deadline = Instant::now() + Duration::from_millis(1500);
    while signaling.streams.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = stop_tx.send(true);
    let _ = supervisor.await;
    Ok(())
}

/// The settings API the web client uses (its "AI agents" panel): MCP tokens only, for viewers
/// signed in with the access password. The password, the switches and the ports stay
/// host-only (Dalker Settings).
fn web_settings_api(auth: &Arc<Authenticator>, status: &Arc<listeners::Status>) -> axum::Router {
    use settings::api::{Access, Api, Live};
    let signed_in = {
        let auth = Arc::clone(auth);
        move |h: &axum::http::HeaderMap| dalker_web::signed_in(&auth, h)
    };
    let live = {
        let status = Arc::clone(status);
        move || Live {
            web: Some(status.web.lock().unwrap().is_some()),
            mcp: Some(status.mcp.lock().unwrap().is_some()),
            fingerprint: status.fingerprint.lock().unwrap().clone(),
        }
    };
    let path = cli::config_path();
    // GNOME on Wayland: the agent runs as the desktop user, and the launcher's root helper
    // changes the tokens for it.
    #[cfg(unix)]
    if let Some(socket) = std::env::var_os("DALKER_SETTINGS_SOCKET") {
        let store = settings::store::SocketStore::new(std::path::Path::new(&socket), &path);
        return Api::new(Box::new(store), Access::Tokens, signed_in, live).router();
    }
    let writable = std::fs::OpenOptions::new().append(true).open(&path).is_ok()
        && cli::is_writable_config(&path);
    if writable {
        let store = settings::store::FileStore::new(&path);
        Api::new(Box::new(store), Access::Tokens, signed_in, live).router()
    } else {
        Api::unavailable(
            "MCP tokens can't be changed from the web client here: the agent can't write its settings file. Use Dalker \
             Settings on the host."
                .to_owned(),
            signed_in,
        )
        .router()
    }
}

/// Applies a new `DALKER_PASSWORD_HASH` written to the config file on the host and calls
/// `sign_out` to end the running streams. Only changes to the file count, so a password given
/// on the command line stays until the file changes.
async fn follow_password_changes(
    mut config: watch::Receiver<config_watch::Snapshot>,
    auth: Arc<Authenticator>,
    sign_out: impl Fn(),
) {
    const KEY: &str = "DALKER_PASSWORD_HASH";
    let mut seen = config_watch::value(&config.borrow_and_update(), KEY).map(str::to_owned);
    while config.changed().await.is_ok() {
        let now = config_watch::value(&config.borrow_and_update(), KEY).map(str::to_owned);
        if now == seen {
            continue;
        }
        if let Some(hash) = &now {
            match auth.set_password_hash(hash) {
                Ok(()) => {
                    tracing::info!("login password changed on the host; all viewers signed out");
                    sign_out();
                }
                Err(e) => tracing::warn!("ignoring the new password in the config file: {e:#}"),
            }
        }
        seen = now;
    }
}

/// Applies a view-only password set, changed or removed in the config file on the host. Its
/// sessions are signed out, which ends their streams; the others stay.
async fn follow_view_password_changes(
    mut config: watch::Receiver<config_watch::Snapshot>,
    auth: Arc<Authenticator>,
) {
    let key = settings::KEY_VIEW_PASSWORD_HASH;
    let mut seen = config_watch::value(&config.borrow_and_update(), key).map(str::to_owned);
    while config.changed().await.is_ok() {
        let now = config_watch::value(&config.borrow_and_update(), key).map(str::to_owned);
        if now == seen {
            continue;
        }
        match auth.set_view_password_hash(now.as_deref().unwrap_or_default()) {
            Ok(()) if now.is_some() => {
                tracing::info!("view-only password changed on the host; its viewers signed out")
            }
            Ok(()) => tracing::info!("view-only password removed on the host"),
            Err(e) => tracing::warn!("ignoring the new view-only password: {e:#}"),
        }
        seen = now;
    }
}

// ------------------------------------------------------------------ MCP

/// `dalkerd mcp-token create|list|revoke`: tokens live in the config file, so (like the
/// password) they can only be managed on the host.
fn run_mcp_token(action: &McpTokenCommand, default_path: &std::path::Path) -> Result<()> {
    let path_of = |config: &Option<std::path::PathBuf>| {
        config.clone().unwrap_or_else(|| default_path.to_owned())
    };
    match action {
        McpTokenCommand::Create {
            name,
            scopes,
            expires,
            config,
        } => {
            let path = path_of(config);
            let scopes = tokens::parse_scopes(scopes).map_err(anyhow::Error::msg)?;
            let lifetime = match expires {
                Some(e) => tokens::parse_lifetime(e).map_err(anyhow::Error::msg)?,
                None => None,
            };
            if mcp_tokens_in(&path).iter().any(|r| r.name == *name) {
                bail!(
                    "a token named `{name}` already exists in {} (revoke it first)",
                    path.display()
                );
            }
            let (token, record) = tokens::generate(name, scopes, lifetime)?;
            // The token itself is kept too, so Dalker Settings can copy it again later.
            cli::edit_config(
                &path,
                &[
                    (record.config_key(), record.config_value()),
                    (record.secret_key(), token.clone()),
                ],
                &[],
            )?;
            eprintln!(
                "Token `{name}` (id {}, scopes {}, expires {}) stored in {}.",
                record.id,
                tokens::format_scopes(&record.scopes),
                record.expires.map_or("never".to_owned(), date),
                path.display()
            );
            eprintln!("Give it to the AI client as a bearer token (Dalker Settings can copy it again later):");
            println!("{token}");
            Ok(())
        }
        McpTokenCommand::List { config } => {
            let path = path_of(config);
            let records = mcp_tokens_in(&path);
            if records.is_empty() {
                println!("no MCP tokens in {}", path.display());
                return Ok(());
            }
            let now = tokens::unix_now();
            println!(
                "{:<10} {:<24} {:<22} {:<11} {:<11} STATUS",
                "ID", "NAME", "SCOPES", "CREATED", "EXPIRES"
            );
            for r in records {
                println!(
                    "{:<10} {:<24} {:<22} {:<11} {:<11} {}",
                    r.id,
                    r.name,
                    tokens::format_scopes(&r.scopes),
                    date(r.created),
                    r.expires.map_or("never".to_owned(), date),
                    if r.expired_at(now) {
                        "expired"
                    } else {
                        "active"
                    }
                );
            }
            Ok(())
        }
        McpTokenCommand::Revoke { name_or_id, config } => {
            let path = path_of(config);
            let records = mcp_tokens_in(&path);
            let matches: Vec<&TokenRecord> = records
                .iter()
                .filter(|r| r.name == *name_or_id || r.id == *name_or_id)
                .collect();
            match matches.as_slice() {
                [] => bail!("no MCP token named `{name_or_id}` in {}", path.display()),
                [r] => {
                    cli::edit_config(&path, &[], &[r.config_key(), r.secret_key()])?;
                    println!(
                        "token `{}` ({}) revoked; a running agent ends its sessions within seconds",
                        r.name, r.id
                    );
                    Ok(())
                }
                _ => bail!("several tokens match `{name_or_id}`; revoke by id"),
            }
        }
    }
}

/// The MCP token records in a config file (malformed lines are skipped with a warning).
fn mcp_tokens_in(path: &std::path::Path) -> Vec<TokenRecord> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    mcp_tokens_of(&cli::parse_config(&text), path)
}

/// The MCP token records among a config file's settings (`path` is only for the warnings).
fn mcp_tokens_of(settings: &[(String, String)], path: &std::path::Path) -> Vec<TokenRecord> {
    settings
        .iter()
        .filter(|(k, _)| k.starts_with(tokens::CONFIG_KEY_PREFIX))
        .filter_map(|(k, v)| {
            let r = TokenRecord::from_config(k, v);
            if r.is_none() {
                tracing::warn!(
                    "ignoring malformed MCP token line {k} in {}",
                    path.display()
                );
            }
            r
        })
        .collect()
}

/// The config file the agent follows while it runs (password, MCP tokens, listeners), if this
/// process can read it. On Linux the launcher gives a GNOME-on-Wayland agent (which runs as
/// the desktop user) its own copy of the root-only config.
fn followed_config_file() -> Option<std::path::PathBuf> {
    let path = cli::config_path();
    let regular = std::fs::metadata(&path).is_ok_and(|m| m.is_file());
    (regular && std::fs::File::open(&path).is_ok()).then_some(path)
}

/// MCP token records passed as `DALKER_MCP_TOKEN_*` environment variables.
fn mcp_tokens_from_env() -> Vec<TokenRecord> {
    let mut records: Vec<TokenRecord> = std::env::vars()
        .filter(|(k, _)| k.starts_with(tokens::CONFIG_KEY_PREFIX))
        .filter_map(|(k, v)| {
            let r = TokenRecord::from_config(&k, &v);
            if r.is_none() {
                tracing::warn!("ignoring malformed MCP token variable {k}");
            }
            r
        })
        .collect();
    records.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    records
}

/// `YYYY-MM-DD` (UTC) of a unix time.
fn date(unix: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The MCP server, whether or not it listens yet (the host can turn it on while the agent runs).
fn mcp_server(cli: &Cli, agent: &Arc<Agent>) -> McpServer {
    let records = match followed_config_file() {
        Some(path) => mcp_tokens_in(&path),
        None => {
            tracing::info!(
                "MCP tokens taken from the environment (the config file isn't readable here); restart the service \
                 after creating or revoking tokens"
            );
            mcp_tokens_from_env()
        }
    };
    let config = dalker_mcp::McpConfig {
        max_sessions: cli.mcp_max_sessions,
        ..Default::default()
    };
    let agent: Arc<dyn dalker_mcp::DesktopHandle> = Arc::clone(agent) as _;
    McpServer::new(
        agent,
        Arc::new(dalker_mcp::TokenStore::new(records)),
        config,
    )
}

/// Picks up tokens created or revoked on the host (`mcp-token`) without a restart; a revoked
/// token's sessions end at once.
async fn follow_mcp_tokens(mut config: watch::Receiver<config_watch::Snapshot>, server: McpServer) {
    let mut seen = server.tokens().records();
    while config.changed().await.is_ok() {
        let snapshot = config.borrow_and_update().clone();
        let mut now = mcp_tokens_of(&snapshot, &cli::config_path());
        now.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        if now != seen {
            tracing::info!(tokens = now.len(), "MCP tokens changed on the host");
            server.set_tokens(now.clone());
            seen = now;
        }
    }
}

/// Input-session ids of AI agents start here, far from the WebRTC engine's own counter.
const MCP_SESSION_BASE: SessionId = 1 << 62;

impl dalker_mcp::DesktopHandle for Agent {
    fn info(&self) -> serde_json::Value {
        let mut info = serde_json::json!({});
        for key in ["hostname", "os", "capture", "version"] {
            info[key] = self.info[key].clone();
        }
        info["locked"] = serde_json::Value::Bool(dalker_platform::screen_locked());
        add_monitors(&mut info, &self.monitors);
        info
    }

    fn select_monitor(&self, id: Option<&str>) -> Result<(), String> {
        Agent::select_monitor(self, id)
    }

    fn current_monitor(&self) -> Option<String> {
        self.monitors.info()["monitor"].as_str().map(str::to_owned)
    }

    fn monitor_generation(&self) -> u64 {
        self.monitors.selection().generation
    }

    fn frames(&self) -> dalker_mcp::FrameWatch {
        self.frames.subscribe()
    }

    fn screen_ready(&self) -> bool {
        self.border_ready.load(Ordering::SeqCst)
    }

    fn input_available(&self) -> bool {
        self.input_available
    }

    fn check_viewer_slot(&self) -> Result<(), String> {
        if self.active.load(Ordering::SeqCst) >= self.max_sessions {
            return Err(format!(
                "too many viewers connected (max {})",
                self.max_sessions
            ));
        }
        Ok(())
    }

    fn open_viewer(&self) -> Result<u64, String> {
        // Shares the viewer limit (and the border) with WebRTC viewers.
        if !reserve_slot(&self.active, self.max_sessions) {
            return Err(format!(
                "too many viewers connected (max {})",
                self.max_sessions
            ));
        }
        self.mcp_active.fetch_add(1, Ordering::SeqCst);
        Ok(MCP_SESSION_BASE + self.next_mcp_id.fetch_add(1, Ordering::SeqCst))
    }

    fn close_viewer(&self, id: u64) {
        self.mcp_active.fetch_sub(1, Ordering::SeqCst);
        let n = self.active.fetch_sub(1, Ordering::SeqCst) - 1;
        tracing::info!(session = id, remaining = n, "AI agent left");
    }

    fn send(&self, id: u64, cmd: HostCommand) {
        let msg = match cmd {
            HostCommand::Input(ev) => ControlMessage::Input(ev),
            HostCommand::AimedInput { event, generation } => {
                ControlMessage::AimedInput { event, generation }
            }
            HostCommand::SetClipboard(text) => ControlMessage::Clipboard(text),
            HostCommand::EndSession => ControlMessage::Closed,
        };
        let _ = self.control.send((id, msg));
    }

    fn flush(&self, id: u64) -> dalker_mcp::BoxFuture<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = self.control.send((id, ControlMessage::Flush(tx))).is_ok();
        Box::pin(async move {
            if sent {
                // Typing on Windows takes ~30 ms a character; the caller bounds the wait.
                let _ =
                    tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(600)))
                        .await;
            }
        })
    }

    fn read_clipboard(&self) -> dalker_mcp::BoxFuture<Result<Option<String>, String>> {
        let (tx, rx) = oneshot::channel();
        let sent = self
            .clipboard_requests
            .send(ClipboardRequest::Get(tx))
            .is_ok();
        Box::pin(async move {
            if !sent {
                return Err("the host's clipboard is not available".into());
            }
            match tokio::time::timeout(Duration::from_secs(2), rx).await {
                Ok(Ok(result)) => result,
                _ => Err("the host's clipboard did not answer".into()),
            }
        })
    }

    fn file_access(&self) -> Option<dalker_core::files::FileAccessFactory> {
        Some(Arc::clone(&self.file_access))
    }
}

// ------------------------------------------------------------------ signaling

struct Agent {
    engine: Arc<WebRtcEngine>,
    frames: watch::Sender<Option<Arc<RawFrame>>>,
    clipboard: watch::Receiver<ClipboardState>,
    control: mpsc::UnboundedSender<(SessionId, ControlMessage)>,
    active: Arc<AtomicUsize>,
    /// Set when the host ends every running stream (password changed, web access turned off,
    /// shutdown): each stream tells its viewer the reason and closes.
    sign_out: watch::Sender<Option<EndReason>>,
    /// WebRTC streams still running (unlike `active`, without MCP sessions).
    streams: Arc<AtomicUsize>,
    max_sessions: usize,
    info: serde_json::Value,
    /// False while the border can't be shown (capture is off then).
    border_ready: Arc<AtomicBool>,
    /// After "Disconnect everyone": new viewers are refused until then.
    refused_until: std::sync::Mutex<Option<Instant>>,
    input_available: bool,
    clipboard_requests: std::sync::mpsc::Sender<ClipboardRequest>,
    file_access: dalker_core::files::FileAccessFactory,
    mcp_active: Arc<AtomicUsize>,
    next_mcp_id: AtomicU64,
    monitors: Arc<monitors::Monitors>,
    /// Held while a switch is chosen and announced to the input thread, so two switches at
    /// once reach it in the order of their generations.
    switching: std::sync::Mutex<()>,
}

impl Agent {
    /// Streams the monitor called `id` (`None` = the primary one) to everyone watching.
    fn select_monitor(&self, id: Option<&str>) -> Result<(), String> {
        let _order = self.switching.lock().unwrap();
        if let Some(chosen) = self.monitors.select(id)? {
            // Nobody may see (or click on) a frame of the old monitor as if it were the new
            // one: viewers keep their last picture until the new monitor's first frame.
            self.frames.send_replace(None);
            // Input queued so far was aimed at the old monitor and lands there; pointer input
            // after this waits for the new monitor's first frame (see `PointerGate`).
            let _ = self.control.send((
                0,
                ControlMessage::SwitchMonitor {
                    monitor: chosen.id,
                    generation: chosen.generation,
                },
            ));
        }
        Ok(())
    }

    /// Ends every running WebRTC stream, telling each viewer why.
    fn end_streams(&self, reason: EndReason) {
        self.sign_out.send_replace(Some(reason));
    }

    /// Why a new viewer is refused right now, if it is.
    fn refused(&self) -> Option<String> {
        let until = (*self.refused_until.lock().unwrap())?;
        let left = until.checked_duration_since(Instant::now())?;
        Some(format!(
            "the person at the host disconnected everyone; try again in {} min",
            left.as_secs().div_ceil(60).max(1)
        ))
    }
}

/// How long "Disconnect everyone" keeps viewers and AI agents out.
const DISCONNECT_PAUSE: Duration = Duration::from_secs(10 * 60);

/// "Disconnect everyone", chosen by the person at the host (no password needed): ends every
/// viewer's stream and every AI agent's session, and keeps both out for [`DISCONNECT_PAUSE`].
/// Callable from any thread.
fn disconnect_everyone(agent: &Arc<Agent>, mcp: &McpServer) {
    let until = Instant::now() + DISCONNECT_PAUSE;
    *agent.refused_until.lock().unwrap() = Some(until);
    tracing::info!(
        minutes = DISCONNECT_PAUSE.as_secs() / 60,
        "the person at the host disconnected everyone"
    );
    agent.end_streams(EndReason::HostDisconnected);
    // AI agents blocked by hand (Windows tray) stay blocked after the pause.
    let was_blocked = mcp.is_blocked();
    mcp.set_blocked(true);
    let (agent, mcp) = (Arc::clone(agent), mcp.clone());
    let _ = std::thread::Builder::new()
        .name("dalker-disconnect-pause".into())
        .spawn(move || {
            std::thread::sleep(DISCONNECT_PAUSE);
            let mut refused = agent.refused_until.lock().unwrap();
            // A later "Disconnect everyone" starts its own pause.
            if *refused == Some(until) {
                *refused = None;
                if !was_blocked {
                    mcp.set_blocked(false);
                }
            }
        });
}

/// The stream's end reason when the viewer's sign-in ends.
fn end_reason(why: dalker_web::SignOut) -> EndReason {
    match why {
        dalker_web::SignOut::LoggedOut => EndReason::SignedOut,
        dalker_web::SignOut::Expired => EndReason::SessionExpired,
        dalker_web::SignOut::PasswordChanged => EndReason::PasswordChanged,
    }
}

/// Takes one of `max` viewer slots, or returns false when they are all in use.
fn reserve_slot(active: &AtomicUsize, max: usize) -> bool {
    let mut n = active.load(Ordering::SeqCst);
    while n < max {
        match active.compare_exchange_weak(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

impl SignalingHandler for Agent {
    fn handle_offer(
        &self,
        offer_sdp: String,
        sign_in: dalker_web::SignIn,
    ) -> BoxFuture<Result<String, String>> {
        if let Some(why) = self.refused() {
            return Box::pin(async move { Err(why) });
        }
        // Reserve a slot up front so concurrent offers can't exceed the limit.
        let active = Arc::clone(&self.active);
        if !reserve_slot(&active, self.max_sessions) {
            let max = self.max_sessions;
            return Box::pin(async move { Err(format!("too many viewers (max {max})")) });
        }
        let frames = self.frames.subscribe();
        let clipboard = self.clipboard.clone();
        let mut sign_out = self.sign_out.subscribe();
        let streams = Arc::clone(&self.streams);
        let control = self.control.clone();
        let engine = Arc::clone(&self.engine);
        let view_only = sign_in.view_only();
        Box::pin(async move {
            match engine
                .accept_offer(offer_sdp, frames, clipboard, control, view_only)
                .await
            {
                Ok((answer, mut session)) => {
                    streams.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let reason = tokio::select! {
                            _ = session.wait_closed() => None,
                            Ok(()) = sign_out.changed() => {
                                Some(sign_out.borrow_and_update().unwrap_or(EndReason::HostShutdown))
                            }
                            why = sign_in.ended() => Some(end_reason(why)),
                        };
                        if let Some(reason) = reason {
                            tracing::info!(
                                session = session.id,
                                reason = reason.as_str(),
                                "the host ends the stream"
                            );
                            session.end(reason).await;
                        }
                        streams.fetch_sub(1, Ordering::SeqCst);
                        let n = active.fetch_sub(1, Ordering::SeqCst) - 1;
                        tracing::info!(session = session.id, remaining = n, "viewer left");
                    });
                    Ok(answer)
                }
                Err(e) => {
                    active.fetch_sub(1, Ordering::SeqCst);
                    Err(format!("{e:#}"))
                }
            }
        })
    }

    fn info(&self) -> serde_json::Value {
        let mut info = self.info.clone();
        // The same STUN/TURN servers as the host's side of the connection.
        info["ice_servers"] = serde_json::json!(self.engine.ice_servers());
        // The most a viewer can ask for in its stream settings.
        let limits = self.engine.encoder();
        info["stream"] = serde_json::json!({
            "max_fps": limits.max_fps.round() as u32,
            "max_bitrate_kbps": limits.bitrate_bps / 1000,
            "max_downscale": dalker_webrtc::settings::MAX_DOWNSCALE,
        });
        info["locked"] = serde_json::Value::Bool(dalker_platform::screen_locked());
        add_monitors(&mut info, &self.monitors);
        info
    }

    fn select_monitor(&self, id: Option<String>) -> Result<(), String> {
        Agent::select_monitor(self, id.as_deref())
    }
}

/// Adds the monitors viewers can choose from, and the one streamed, to the host's info.
fn add_monitors(info: &mut serde_json::Value, monitors: &monitors::Monitors) {
    let m = monitors.info();
    info["monitors"] = m["monitors"].clone();
    info["monitor"] = m["monitor"].clone();
}

// ------------------------------------------------------------------ capture

/// Desktop frames are captured only while a viewer holds a slot and the red border is on screen.
/// The receiver count alone is not enough: an ended MCP session's tool call can still hold one.
fn may_capture(
    frames: &watch::Sender<Option<Arc<RawFrame>>>,
    viewers: &AtomicUsize,
    border_shown: &AtomicBool,
) -> bool {
    frames.receiver_count() > 0
        && viewers.load(Ordering::SeqCst) > 0
        && border_shown.load(Ordering::SeqCst)
}

/// Starts the capture of a monitor (`None` = the primary one).
type CaptureFactory =
    Box<dyn Fn(Option<&str>) -> Result<Box<dyn ScreenCapturer>, PlatformError> + Send>;

fn spawn_capture_thread(
    factory: CaptureFactory,
    mut monitor: watch::Receiver<monitors::Selection>,
    visible_generation: Arc<AtomicU64>,
    frames: watch::Sender<Option<Arc<RawFrame>>>,
    display: watch::Sender<Option<DisplayInfo>>,
    viewers: Arc<AtomicUsize>,
    border_shown: Arc<AtomicBool>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("dalker-capture".into())
        .spawn(move || {
            let mut capturer: Option<Box<dyn ScreenCapturer>> = None;
            // The monitor choice the capturer was started for; stamped on its frames.
            let mut source = FrameSource::default();
            let mut failures = FailureLog::default();
            loop {
                // Idle: release the capture backend entirely. Recreating it on
                // demand also guarantees DXGI hands us a fresh full frame.
                if !may_capture(&frames, &viewers, &border_shown) {
                    if capturer.take().is_some() {
                        tracing::info!("no viewers; capture paused");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                // Another monitor was chosen: start over on it.
                if monitor.has_changed().unwrap_or(false) {
                    monitor.borrow_and_update();
                    if capturer.take().is_some() {
                        tracing::info!("switching to another monitor");
                    }
                }
                let cap = match &mut capturer {
                    Some(c) => c,
                    None => match factory({
                        let chosen = monitor.borrow_and_update().clone();
                        source = FrameSource {
                            generation: chosen.generation,
                            monitor: chosen.id.map(Into::into),
                        };
                        source.monitor.as_deref()
                    }) {
                        Ok(c) => {
                            tracing::info!(backend = c.name(), display = ?c.display(), "capture started");
                            failures.recovered();
                            display.send_replace(Some(c.display()));
                            capturer.insert(c)
                        }
                        Err(e) => {
                            failures.failed("capture init failed", &e, "retrying");
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    },
                };
                match cap.next_frame(Duration::from_millis(100)) {
                    // The border may have gone off while this frame was being grabbed, or
                    // another monitor been chosen.
                    Ok(Some(_)) if !may_capture(&frames, &viewers, &border_shown) => {}
                    Ok(Some(_)) if monitor.has_changed().unwrap_or(false) => {}
                    Ok(Some(mut frame)) => {
                        let info = frame.display_info();
                        if *display.borrow() != Some(info) {
                            display.send_replace(Some(info));
                        }
                        frame.source = source.clone();
                        // Before the frame is out, so whoever sees it may point at it.
                        visible_generation.store(source.generation, Ordering::SeqCst);
                        frames.send_replace(Some(Arc::new(frame)));
                    }
                    Ok(None) => {}
                    Err(CaptureError::Lost(why)) => {
                        tracing::info!("capture lost ({why}); recreating");
                        capturer = None;
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Err(e) => {
                        tracing::warn!("capture error: {e}");
                        capturer = None;
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        })
        .context("spawn capture thread")?;
    Ok(())
}

// ------------------------------------------------------------------ input

/// Keeps pointer input meant for one monitor off another. After a switch, pointer events
/// (moves, clicks, scrolls) wait for the new monitor's first frame: until it is published,
/// whoever sent them was still looking at the old monitor. Viewers and AI agents also say
/// which monitor generation they aimed at, so events for the old monitor are dropped even
/// after the new one is published. Keys are not tied to a position and pass, unless they were
/// aimed too (modifiers held for a click).
struct PointerGate {
    /// The generation of the last frame published (set by the capture thread).
    visible: Arc<AtomicU64>,
    /// The generation of the last switch the input thread applied.
    current: u64,
}

impl PointerGate {
    fn new(visible: Arc<AtomicU64>) -> Self {
        Self {
            visible,
            current: 0,
        }
    }

    /// The input thread moved its injector to the monitor of `generation`.
    fn switched(&mut self, generation: u64) {
        self.current = self.current.max(generation);
    }

    /// Whether `ev` may be applied; `aimed` is the generation it was aimed at, if known.
    fn admits(&self, ev: &InputEvent, aimed: Option<u64>) -> bool {
        let pointer = matches!(
            ev,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseButton { .. }
                | InputEvent::Wheel { .. }
        );
        if !pointer && aimed.is_none() {
            return true;
        }
        self.visible.load(Ordering::SeqCst) >= self.current
            && aimed.is_none_or(|g| g == self.current)
    }
}

fn spawn_input_thread(
    mut injector: Option<Box<dyn InputInjector>>,
    mut control: mpsc::UnboundedReceiver<(SessionId, ControlMessage)>,
    mut display: watch::Receiver<Option<DisplayInfo>>,
    mut gate: PointerGate,
    clipboard: std::sync::mpsc::Sender<ClipboardRequest>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("dalker-input".into())
        .spawn(move || {
            let mut trackers: HashMap<SessionId, InputTracker> = HashMap::new();
            let mut errors = InjectErrorLog::default();
            let mut apply = |inj: &mut Option<Box<dyn InputInjector>>, ev: &InputEvent| {
                if let Some(inj) = inj {
                    if let Err(e) = inj.inject(ev) {
                        errors.failed(&e.to_string(), ev, Instant::now());
                    }
                }
            };
            while let Some((id, msg)) = control.blocking_recv() {
                // Before the new monitor's size is applied: buttons and keys held on the old
                // monitor are let go there.
                if let ControlMessage::SwitchMonitor {
                    monitor,
                    generation,
                } = &msg
                {
                    for t in trackers.values_mut() {
                        for ev in t.drain_release_events() {
                            apply(&mut injector, &ev);
                        }
                    }
                    if let Some(inj) = &mut injector {
                        inj.set_monitor(monitor.as_deref());
                    }
                    gate.switched(*generation);
                    continue;
                }
                if display.has_changed().unwrap_or(false) {
                    if let (Some(inj), Some(d)) = (&mut injector, *display.borrow_and_update()) {
                        tracing::debug!(?d, "input mapped to display");
                        inj.set_display(d);
                    }
                }
                // Pointer input aimed at a monitor that is no longer streamed is dropped.
                let msg = match msg {
                    ControlMessage::Input(ev) if !gate.admits(&ev, None) => continue,
                    ControlMessage::AimedInput { event, generation } => {
                        if !gate.admits(&event, Some(generation)) {
                            continue;
                        }
                        ControlMessage::Input(event)
                    }
                    msg => msg,
                };
                let tracker = trackers.entry(id).or_default();
                match msg {
                    ControlMessage::Input(InputEvent::ReleaseAll) => {
                        for ev in tracker.drain_release_events() {
                            apply(&mut injector, &ev);
                        }
                    }
                    // Some keyboards (IME, dead keys, some mobile keyboards) send key events
                    // with no physical code: nothing to press, so drop them quietly.
                    ControlMessage::Input(InputEvent::Key { code, .. }) if code.is_empty() => {
                        tracing::debug!("ignoring key event without a code");
                    }
                    ControlMessage::Input(ev) => {
                        tracker.observe(&ev);
                        apply(&mut injector, &ev);
                    }
                    ControlMessage::Clipboard(text) => {
                        // Wait until it is on the clipboard, so a paste shortcut sent right
                        // after it pastes this text and not the previous one.
                        let (done_tx, done_rx) = std::sync::mpsc::channel();
                        if clipboard.send(ClipboardRequest::Set(text, done_tx)).is_ok() {
                            let _ = done_rx.recv_timeout(Duration::from_secs(1));
                        }
                    }
                    ControlMessage::Flush(done) => {
                        let _ = done.send(());
                    }
                    ControlMessage::Closed => {
                        if let Some(mut t) = trackers.remove(&id) {
                            for ev in t.drain_release_events() {
                                apply(&mut injector, &ev);
                            }
                        }
                    }
                    // Handled above.
                    ControlMessage::SwitchMonitor { .. } | ControlMessage::AimedInput { .. } => {}
                }
            }
        })
        .context("spawn input thread")?;
    Ok(())
}

// ------------------------------------------------------------------ clipboard

type ClipboardFactory = Box<dyn Fn() -> Result<Box<dyn Clipboard>, PlatformError> + Send>;

/// What the clipboard thread is asked to do.
enum ClipboardRequest {
    /// Text a viewer copied, and who to tell once it is on the host's clipboard.
    Set(String, std::sync::mpsc::Sender<()>),
    /// Read the host's text now (an AI agent's `clipboard_get`), whether or not it changed.
    Get(oneshot::Sender<Result<Option<String>, String>>),
}

/// How often the host's clipboard is checked for changes while someone is viewing.
const CLIPBOARD_POLL: Duration = Duration::from_millis(250);
/// How long to wait before opening the clipboard again after it failed.
const CLIPBOARD_RETRY: Duration = Duration::from_secs(5);

/// Calls `op` again (up to four more times, 50 ms apart) while another program holds the
/// clipboard.
fn retry_busy<T>(mut op: impl FnMut() -> Result<T, ClipboardError>) -> Result<T, ClipboardError> {
    let mut result = op();
    for _ in 0..4 {
        let Err(ClipboardError::Busy(_)) = &result else {
            break;
        };
        std::thread::sleep(Duration::from_millis(50));
        result = op();
    }
    result
}

/// Line ends as the browser uses them; Windows apps put CRLF on the clipboard.
fn browser_line_ends(text: String) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

/// Runs the host's clipboard on its own thread (Windows ties it to one) and returns where to
/// send requests (text a viewer copied, a read). While viewers are connected, every change of
/// the host's text is published on `state`; what was copied before they connected is not.
fn spawn_clipboard_thread(
    factory: ClipboardFactory,
    state: watch::Sender<ClipboardState>,
    viewers: Arc<AtomicUsize>,
) -> Result<std::sync::mpsc::Sender<ClipboardRequest>> {
    let (set_tx, set_rx) = std::sync::mpsc::channel::<ClipboardRequest>();
    std::thread::Builder::new()
        .name("dalker-clipboard".into())
        .spawn(move || {
            let mut clip: Option<Box<dyn Clipboard>> = None;
            let mut next_open = Instant::now();
            let mut next_poll = Instant::now();
            // What the viewers last saw: (marker, text). `None` = take a fresh baseline.
            let mut seen: Option<(Option<u64>, Option<String>)> = None;
            let fail =
                |clip: &mut Option<Box<dyn Clipboard>>, next_open: &mut Instant, why: String| {
                    *clip = None;
                    *next_open = Instant::now() + CLIPBOARD_RETRY;
                    state.send_if_modified(|s| {
                        let changed = s.available || s.reason.as_deref() != Some(why.as_str());
                        if changed {
                            tracing::warn!("host clipboard not shared: {why}");
                            s.available = false;
                            s.reason = Some(why);
                        }
                        changed
                    });
                };
            loop {
                // Short waits keep the window messages flowing (Windows); see WinClipboard.
                let request = match set_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(r) => Some(r),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                };
                if clip.is_none() && Instant::now() >= next_open {
                    match factory() {
                        Ok(c) => {
                            tracing::info!(backend = c.name(), "host clipboard ready");
                            state.send_modify(|s| {
                                s.available = true;
                                s.backend = c.name().to_string();
                                s.reason = None;
                            });
                            clip = Some(c);
                        }
                        Err(e) => fail(&mut clip, &mut next_open, e.to_string()),
                    }
                }
                if let Some(ClipboardRequest::Get(reply)) = request {
                    let result = match clip.as_mut() {
                        None => Err(state
                            .borrow()
                            .reason
                            .clone()
                            .unwrap_or_else(|| "the host's clipboard is not available".into())),
                        Some(c) => match retry_busy(|| c.get_text()) {
                            Ok(t) => Ok(t.map(browser_line_ends)),
                            Err(ClipboardError::Busy(why)) => Err(why),
                            Err(ClipboardError::Failed(why)) => {
                                fail(&mut clip, &mut next_open, why.clone());
                                Err(why)
                            }
                        },
                    };
                    let _ = reply.send(result);
                    continue;
                }
                if let Some(ClipboardRequest::Set(text, done)) = request {
                    if let Some(c) = clip.as_mut() {
                        match retry_busy(|| c.set_text(&text)) {
                            Ok(()) => {}
                            Err(ClipboardError::Busy(why)) => {
                                tracing::info!("viewer's clipboard text not applied: {why}")
                            }
                            Err(ClipboardError::Failed(why)) => {
                                fail(&mut clip, &mut next_open, why)
                            }
                        }
                    }
                    let _ = done.send(());
                    // Look at once: other viewers get it without waiting for the next poll.
                    next_poll = Instant::now();
                }
                if viewers.load(Ordering::SeqCst) == 0 {
                    seen = None;
                    continue;
                }
                let Some(c) = clip.as_mut() else { continue };
                if Instant::now() < next_poll {
                    continue;
                }
                next_poll = Instant::now() + CLIPBOARD_POLL;
                let marker = match c.change_marker() {
                    Ok(m) => m,
                    Err(ClipboardError::Busy(_)) => continue,
                    Err(ClipboardError::Failed(why)) => {
                        fail(&mut clip, &mut next_open, why);
                        continue;
                    }
                };
                if marker.is_some() && seen.as_ref().is_some_and(|(m, _)| *m == marker) {
                    continue;
                }
                let text = match c.get_text() {
                    Ok(t) => t.map(browser_line_ends),
                    Err(ClipboardError::Busy(_)) => continue,
                    Err(ClipboardError::Failed(why)) => {
                        fail(&mut clip, &mut next_open, why);
                        continue;
                    }
                };
                let first = seen.is_none();
                let changed = seen.as_ref().is_none_or(|(_, t)| *t != text);
                seen = Some((marker, text.clone()));
                if first || !changed {
                    continue;
                }
                if let Some(t) = text {
                    if t.len() > MAX_CLIPBOARD_BYTES {
                        tracing::info!(bytes = t.len(), "host clipboard text too large to share");
                        continue;
                    }
                    tracing::debug!(chars = t.chars().count(), "host clipboard changed");
                    state.send_modify(|s| {
                        s.serial += 1;
                        s.text = Some(t.into());
                    });
                }
            }
        })
        .context("spawn clipboard thread")?;
    Ok(set_tx)
}

/// Logs a backend that could not be opened, once per kind of failure: a retry loop that keeps
/// failing the same way only says so again at debug level. The kind decides how loud (a
/// transient wait is info, an unsupported desktop a warning, an unexpected failure an error),
/// never the message, which may change from one attempt to the next.
#[derive(Default)]
struct FailureLog {
    last: Option<PlatformError>,
}

impl FailureLog {
    /// `what` failed with `e`; `meanwhile` says what the agent does about it.
    fn failed(&mut self, what: &str, e: &PlatformError, meanwhile: &str) {
        if !self.is_news(e) {
            tracing::debug!("{what} ({e}); {meanwhile}");
        } else {
            match e {
                PlatformError::Transient(_) => tracing::info!("{what} ({e}); {meanwhile}"),
                PlatformError::Unsupported(_) => tracing::warn!("{what} ({e}); {meanwhile}"),
                PlatformError::Fatal(_) => tracing::error!("{what} ({e}); {meanwhile}"),
            }
        }
        self.last = Some(e.clone());
    }

    /// The backend opened: the next failure is news again.
    fn recovered(&mut self) {
        self.last = None;
    }

    /// Whether `e` is a different kind of failure than the last one, or the first.
    fn is_news(&self, e: &PlatformError) -> bool {
        !self.last.as_ref().is_some_and(|l| l.same_kind(e))
    }
}

/// Logs injection failures where people look (warn), without one line per mouse move:
/// a new or changed error is logged at once, a repeating one at most every
/// [`InjectErrorLog::REPEAT`] with a count of what was suppressed in between.
#[derive(Default)]
struct InjectErrorLog {
    last: Option<(String, Instant)>,
    suppressed: u32,
}

impl InjectErrorLog {
    const REPEAT: Duration = Duration::from_secs(30);

    /// Returns true when the failure was logged at warn level.
    fn failed(&mut self, msg: &str, ev: &InputEvent, now: Instant) -> bool {
        let loud = match &self.last {
            Some((m, at)) => m != msg || now.duration_since(*at) >= Self::REPEAT,
            None => true,
        };
        if loud {
            if self.suppressed > 0 {
                tracing::warn!(
                    "input injection failed: {msg} ({} similar failures suppressed)",
                    self.suppressed
                );
            } else {
                tracing::warn!("input injection failed: {msg}");
            }
            self.last = Some((msg.to_string(), now));
            self.suppressed = 0;
        } else {
            tracing::debug!("inject {ev:?}: {msg}");
            self.suppressed += 1;
        }
        loud
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_needs_a_viewer_and_the_border_on_screen() {
        let (frames, _) = watch::channel::<Option<Arc<RawFrame>>>(None);
        let viewers = AtomicUsize::new(0);
        let shown = AtomicBool::new(false);
        assert!(!may_capture(&frames, &viewers, &shown), "nobody listening");

        // A receiver alone (e.g. a closed MCP session's tool call) doesn't start capture.
        let rx = frames.subscribe();
        assert!(!may_capture(&frames, &viewers, &shown));
        viewers.store(1, Ordering::SeqCst);
        assert!(
            !may_capture(&frames, &viewers, &shown),
            "border not drawn yet"
        );
        shown.store(true, Ordering::SeqCst);
        assert!(may_capture(&frames, &viewers, &shown));
        viewers.store(0, Ordering::SeqCst);
        assert!(!may_capture(&frames, &viewers, &shown), "viewer left");
        drop(rx);
    }

    /// Records what reaches the injector, monitor switches included.
    #[derive(Clone, Default)]
    struct Recorder(Arc<std::sync::Mutex<Vec<String>>>);

    impl InputInjector for Recorder {
        fn name(&self) -> &str {
            "recorder"
        }
        fn set_display(&mut self, _display: DisplayInfo) {}
        fn set_monitor(&mut self, monitor: Option<&str>) {
            let m = monitor.unwrap_or("primary");
            self.0.lock().unwrap().push(format!("monitor {m}"));
        }
        fn inject(&mut self, event: &InputEvent) -> Result<(), dalker_core::InputError> {
            let line = match event {
                InputEvent::MouseMove { x, .. } => format!("move {x}"),
                InputEvent::MouseButton { down, x, .. } => format!("button {down} {x}"),
                InputEvent::Key { code, down } => format!("key {code} {down}"),
                other => format!("{other:?}"),
            };
            self.0.lock().unwrap().push(line);
            Ok(())
        }
    }

    impl Recorder {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// Sends `msgs` to the input thread and waits until it has handled them.
    fn feed(
        control: &mpsc::UnboundedSender<(SessionId, ControlMessage)>,
        msgs: Vec<ControlMessage>,
    ) {
        for m in msgs {
            control.send((7, m)).unwrap();
        }
        let (done, applied) = std::sync::mpsc::channel();
        control.send((7, ControlMessage::Flush(done))).unwrap();
        applied.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    fn mv(x: f32) -> InputEvent {
        InputEvent::MouseMove { x, y: 0.5 }
    }

    fn click(down: bool, x: f32) -> InputEvent {
        InputEvent::MouseButton {
            button: dalker_core::MouseButton::Left,
            down,
            x,
            y: 0.5,
        }
    }

    #[test]
    fn pointer_input_for_the_old_monitor_never_reaches_the_new_one() {
        let rec = Recorder::default();
        let (control, control_rx) = mpsc::unbounded_channel();
        let (_display, display_rx) = watch::channel(None);
        let (clipboard, _clipboard_rx) = std::sync::mpsc::channel();
        let visible = Arc::new(AtomicU64::new(0));
        spawn_input_thread(
            Some(Box::new(rec.clone())),
            control_rx,
            display_rx,
            PointerGate::new(Arc::clone(&visible)),
            clipboard,
        )
        .unwrap();
        let key = |code: &str| InputEvent::Key {
            code: code.into(),
            down: true,
        };

        // A's input queued before the switch lands on A; the button held there is let go
        // there. B's first frame is late: what the viewer sent while it still saw A is dropped.
        feed(
            &control,
            vec![
                ControlMessage::Input(mv(0.1)),
                ControlMessage::Input(click(true, 0.1)),
                ControlMessage::SwitchMonitor {
                    monitor: Some("B".into()),
                    generation: 1,
                },
                ControlMessage::AimedInput {
                    event: mv(0.2),
                    generation: 0,
                },
                ControlMessage::Input(click(true, 0.2)),
                ControlMessage::Input(click(false, 0.2)),
                ControlMessage::Input(InputEvent::Wheel { dx: 0.0, dy: 120.0 }),
                ControlMessage::Input(key("KeyA")),
            ],
        );
        assert_eq!(
            rec.take(),
            [
                "move 0.1",
                "button true 0.1",
                "button false 0.1",
                "monitor B",
                "key KeyA true"
            ]
        );

        // B's first frame is out. A viewer that hasn't got it yet is still aimed at A; one
        // that has (or input that says nothing, like an AI agent's) reaches B.
        visible.store(1, Ordering::SeqCst);
        feed(
            &control,
            vec![
                ControlMessage::AimedInput {
                    event: click(true, 0.3),
                    generation: 0,
                },
                ControlMessage::AimedInput {
                    event: mv(0.4),
                    generation: 1,
                },
                ControlMessage::AimedInput {
                    event: click(true, 0.4),
                    generation: 1,
                },
                ControlMessage::Input(click(false, 0.5)),
            ],
        );
        assert_eq!(
            rec.take(),
            ["move 0.4", "button true 0.4", "button false 0.5"]
        );
    }

    /// The rest of an AI agent's drag, aimed at a screenshot of A, after a switch to B whose
    /// frames are out already.
    #[test]
    fn a_drag_aimed_at_the_old_monitor_ends_with_the_switch() {
        let rec = Recorder::default();
        let (control, control_rx) = mpsc::unbounded_channel();
        let (_display, display_rx) = watch::channel(None);
        let (clipboard, _clipboard_rx) = std::sync::mpsc::channel();
        spawn_input_thread(
            Some(Box::new(rec.clone())),
            control_rx,
            display_rx,
            PointerGate::new(Arc::new(AtomicU64::new(1))),
            clipboard,
        )
        .unwrap();
        let aimed = |event| ControlMessage::AimedInput {
            event,
            generation: 0,
        };
        let ctrl = |down| InputEvent::Key {
            code: "ControlLeft".into(),
            down,
        };
        feed(
            &control,
            vec![
                aimed(ctrl(true)),
                aimed(click(true, 0.1)),
                ControlMessage::SwitchMonitor {
                    monitor: Some("B".into()),
                    generation: 1,
                },
                aimed(mv(0.2)),
                aimed(click(false, 0.3)),
                aimed(click(true, 0.3)),
                aimed(InputEvent::Wheel { dx: 0.0, dy: 120.0 }),
                aimed(ctrl(false)),
                aimed(ctrl(true)),
                ControlMessage::Input(InputEvent::ReleaseAll),
            ],
        );
        assert_eq!(
            rec.take(),
            [
                "key ControlLeft true",
                "button true 0.1",
                "button false 0.1",
                "key ControlLeft false",
                "monitor B"
            ]
        );
    }

    #[test]
    fn frames_carry_the_monitor_they_were_captured_on() {
        let monitors = monitors::Monitors::mock(2, 64, 36);
        let (frames, mut rx) = watch::channel::<Option<Arc<RawFrame>>>(None);
        let (display, _display_rx) = watch::channel(None);
        let visible = Arc::new(AtomicU64::new(0));
        let factory: CaptureFactory = Box::new(|_monitor: Option<&str>| {
            Ok(Box::new(MockCapturer::new(64, 36, 60)) as Box<dyn ScreenCapturer>)
        });
        spawn_capture_thread(
            factory,
            monitors.subscribe(),
            Arc::clone(&visible),
            frames,
            display,
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        let source_of = |rx: &mut watch::Receiver<Option<Arc<RawFrame>>>, g: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(f) = rx.borrow_and_update().clone() {
                    if f.source.generation == g {
                        return f.source.clone();
                    }
                }
                assert!(Instant::now() < deadline, "no frame of generation {g}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(source_of(&mut rx, 0).monitor, None);
        monitors.select(Some("mock-2")).unwrap();
        assert_eq!(source_of(&mut rx, 1).monitor.as_deref(), Some("mock-2"));
        assert_eq!(visible.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failures_log_again_only_when_the_kind_changes() {
        let mut log = FailureLog::default();
        let starting = PlatformError::Transient("GNOME is starting".into());
        assert!(log.is_news(&starting), "the first failure");
        log.failed("border", &starting, "waiting");
        assert!(
            !log.is_news(&PlatformError::Transient("the screen is locked".into())),
            "same kind, other words"
        );
        assert!(log.is_news(&PlatformError::Fatal("GNOME is starting".into())));
        log.recovered();
        assert!(log.is_news(&starting), "news again after it worked");
    }

    #[test]
    fn clipboard_helpers() {
        assert_eq!(browser_line_ends("a\r\nb\nc".into()), "a\nb\nc");
        let mut calls = 0;
        let r = retry_busy(|| {
            calls += 1;
            if calls < 3 {
                Err(ClipboardError::Busy("held".into()))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(r.ok(), Some(3));
        let mut calls = 0;
        let r: Result<(), _> = retry_busy(|| {
            calls += 1;
            Err(ClipboardError::Busy("held".into()))
        });
        assert!(r.is_err());
        assert_eq!(calls, 5, "one try and four retries");
    }

    #[test]
    fn panic_messages_are_read_from_both_payload_kinds() {
        let fixed = std::panic::catch_unwind(|| panic!("fixed text")).unwrap_err();
        assert_eq!(panic_message(fixed.as_ref()), "fixed text");
        let n = 3;
        let formatted = std::panic::catch_unwind(|| panic!("formatted {n}")).unwrap_err();
        assert_eq!(panic_message(formatted.as_ref()), "formatted 3");
        let other = std::panic::catch_unwind(|| std::panic::panic_any(42u8)).unwrap_err();
        assert_eq!(panic_message(other.as_ref()), "(no message)");
    }

    #[test]
    fn inject_errors_are_rate_limited_per_message() {
        let mut log = InjectErrorLog::default();
        let ev = InputEvent::MouseMove { x: 0.5, y: 0.5 };
        let t0 = Instant::now();
        assert!(
            log.failed("secure desktop", &ev, t0),
            "first failure is logged"
        );
        assert!(
            !log.failed("secure desktop", &ev, t0 + Duration::from_secs(1)),
            "repeat is suppressed"
        );
        assert!(
            log.failed("uipi", &ev, t0 + Duration::from_secs(2)),
            "a different error is logged"
        );
        assert!(!log.failed("uipi", &ev, t0 + Duration::from_secs(3)));
        assert!(
            log.failed("uipi", &ev, t0 + Duration::from_secs(33)),
            "repeats again after REPEAT"
        );
        assert_eq!(log.suppressed, 0);
    }
}
