//! Ward GTK 4 + Libadwaita desktop frontend and unified CLI entry point.

#[cfg(feature = "gui")]
pub mod about;
#[cfg(feature = "gui")]
pub mod admin;
#[cfg(feature = "gui")]
pub mod app;
#[cfg(feature = "gui")]
pub mod chat;
#[cfg(feature = "gui")]
pub mod chatrow;
pub mod check;
#[cfg(feature = "gui")]
pub mod context;
#[cfg(feature = "gui")]
pub mod details;
#[cfg(feature = "gui")]
pub mod devtools;
#[cfg(feature = "gui")]
pub mod dialogs;
#[cfg(feature = "gui")]
pub mod forms_view;
pub mod main_helpers {
    pub use crate::check;
}
#[cfg(feature = "gui")]
pub mod matrix_recovery;
#[cfg(feature = "gui")]
pub mod matrix_verify;
#[cfg(feature = "gui")]
pub mod members;
pub mod memreport;
#[cfg(feature = "gui")]
pub mod models;
#[cfg(feature = "gui")]
pub mod prefs;
#[cfg(feature = "gui")]
pub mod runtime;
#[cfg(feature = "gui")]
pub mod sidebar;
#[cfg(feature = "gui")]
pub mod style;
#[cfg(feature = "gui")]
pub mod tools;
#[cfg(feature = "gui")]
pub mod tray;
#[cfg(feature = "gui")]
pub mod trust;
#[cfg(feature = "gui")]
pub mod welcome;
#[cfg(feature = "gui")]
pub mod widgets;
#[cfg(feature = "gui")]
pub mod window;

use std::path::PathBuf;

use clap::Parser;
#[cfg(feature = "gui")]
use ward_core::Settings;
use ward_core::WardPaths;

#[cfg(feature = "gui")]
pub const STYLE_CSS: &str = include_str!("../resources/style.css");

#[derive(Debug, Parser)]
#[command(name = "ward", version, about = "Ward — an XMPP & Matrix client, encrypted by default")]
pub struct Cli {
    /// xmpp: or matrix: URIs to open
    pub uris: Vec<String>,
    /// Start hidden in background
    #[arg(short = 'b', long)]
    pub background: bool,
    /// Quit the running instance
    #[arg(short = 'q', long)]
    pub quit: bool,
    /// Show available libraries and features, then exit
    #[arg(long)]
    pub check: bool,
    /// Print memory breakdown of the running Ward instance
    #[arg(long)]
    pub memory_report: bool,
    /// Use an isolated profile directory
    #[arg(long, default_value = "")]
    pub profile: String,
    /// Run headless Ward core + Unix-socket JSON-RPC API
    #[arg(long)]
    pub headless: bool,
    /// Enable the AI harness bridge in headless mode
    #[arg(long)]
    pub bridge: bool,
    /// Install and start a systemd service for headless bridge mode
    #[arg(long)]
    pub systemd: bool,
    /// Run the stdio MCP server
    #[arg(long)]
    pub mcp: bool,
    /// Call the running Ward JSON API: --api <METHOD> [JSON]
    #[arg(long, num_args = 1..=2, value_names = ["METHOD", "JSON"])]
    pub api: Option<Vec<String>>,
    /// Configure an agent XMPP or Matrix account from the CLI
    #[arg(long)]
    pub setup_agent: bool,
    /// Agent JID or Matrix ID (@user:server) for --setup-agent
    #[arg(long, default_value = "")]
    pub jid: String,
    /// Protocol for --setup-agent (xmpp or matrix; auto-detected from --jid if omitted)
    #[arg(long, default_value = "")]
    pub protocol: String,
    /// Matrix homeserver URL for --setup-agent (auto-discovered via .well-known if omitted)
    #[arg(long, default_value = "")]
    pub homeserver: String,
    /// Password file for --setup-agent
    #[arg(long, default_value = "")]
    pub password_file: String,
    /// Owner bare JID or Matrix ID for --setup-agent (repeatable)
    #[arg(long)]
    pub owner: Vec<String>,
    /// Default AI harness (e.g. agy, opencode, claude, codex)
    #[arg(long, default_value = "")]
    pub harness: String,
    /// Default model or alias
    #[arg(long, default_value = "")]
    pub model: String,
    /// Base workspace directory for per-chat isolated agent directories
    #[arg(long, default_value = "")]
    pub workdir: String,
    /// OS user to run the service/bridge as
    #[arg(long, default_value = "")]
    pub user: String,
    /// Verbose logging to terminal
    #[arg(long)]
    pub debug: bool,
}

#[cfg(feature = "gui")]
fn choose_renderer(paths: &WardPaths) {
    if std::env::var_os("GSK_RENDERER").is_some_and(|v| !v.is_empty()) {
        if let Ok(r) = std::env::var("GSK_RENDERER") {
            disable_unused_backends(&r);
        }
        return;
    }
    let choice = std::env::var("WARD_RENDERER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let settings = Settings::load(paths.settings_path());
            settings.get_str("advanced.renderer")
        });
    let renderer = match choice.as_str() {
        "opengl" | "gl" | "ngl" => "gl",
        "software" | "cairo" => "cairo",
        "" | "auto" => "",
        other => other,
    };
    if !renderer.is_empty() {
        // Safe before GTK/GLib threads are spawned.
        unsafe {
            std::env::set_var("GSK_RENDERER", renderer);
        }
        disable_unused_backends(renderer);
    }
}

#[cfg(feature = "gui")]
fn disable_unused_backends(renderer: &str) {
    let existing = std::env::var("GDK_DISABLE").unwrap_or_default();
    let mut parts: Vec<String> = existing
        .split(',')
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if parts.iter().any(|p| p == "all") {
        return;
    }
    let add: &[&str] = match renderer {
        "cairo" => &["gl", "vulkan"],
        "gl" | "ngl" => &["vulkan"],
        _ => &[],
    };
    for f in add {
        if !parts.iter().any(|p| p == f) {
            parts.push((*f).to_string());
        }
    }
    if !parts.is_empty() {
        unsafe {
            std::env::set_var("GDK_DISABLE", parts.join(","));
        }
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if !cli.profile.is_empty() && std::env::var_os("WARD_HOME").is_none_or(|v| v.is_empty()) {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::data_local_dir())
            .unwrap_or_else(|| PathBuf::from(".local/share"));
        let prof_dir = base.join("ward-profiles").join(&cli.profile);
        unsafe {
            std::env::set_var("WARD_HOME", prof_dir);
        }
    }

    let paths = WardPaths::resolve(Some(&cli.profile));
    let debug_mode = cli.debug
        || std::env::var("WARD_DEBUG")
            .ok()
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"));

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if debug_mode {
            tracing_subscriber::EnvFilter::new(
                "ward_gtk=debug,ward_core=debug,ward_xmpp=debug,ward_matrix=debug,ward_pq=debug,ward_omemo=debug,ward_calls=debug,ward_bridge=debug,ward_storage=debug,ward_markup=debug,info",
            )
        } else {
            tracing_subscriber::EnvFilter::new("warn,ward_gtk=info,ward_core=info")
        }
    });

    if debug_mode {
        let log_path = paths.data_dir.join("ward-debug.log");
        let _ = std::fs::create_dir_all(&paths.data_dir);
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
        {
            use tracing_subscriber::fmt::writer::MakeWriterExt;
            let file_writer = std::sync::Mutex::new(file);
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_target(true)
                .with_line_number(true)
                .with_writer(std::io::stderr.and(file_writer))
                .init();
            tracing::info!(
                log_file = %log_path.display(),
                profile = %cli.profile,
                "Ward debug logging enabled"
            );
        } else {
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_target(true)
                .with_line_number(true)
                .with_writer(std::io::stderr)
                .init();
        }
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_writer(std::io::stderr)
            .init();
    }

    ward_core::http::ensure_rustls_provider();

    if cli.check {
        println!("{}", check::report());
        return Ok(());
    }

    if cli.memory_report {
        let code = memreport::run_cli(&paths)?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if cli.systemd {
        let code = ward_bridge::headless::install_systemd_service(
            &cli.profile,
            &cli.harness,
            &cli.model,
            &cli.workdir,
            &cli.user,
            cli.debug,
        )?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if cli.setup_agent || cli.headless || cli.mcp || cli.api.is_some() {
        let sock = std::env::var_os("WARD_SOCKET")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.socket_path());

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let code = rt.block_on(async {
            if cli.setup_agent {
                ward_bridge::headless::run_setup_agent(
                    &cli.jid,
                    &cli.password_file,
                    &cli.owner,
                    &cli.harness,
                    &cli.model,
                    &cli.protocol,
                    &cli.homeserver,
                )
                .await
            } else if let Some(ref api_args) = cli.api {
                let method = api_args.first().map(|s| s.as_str()).unwrap_or("");
                let raw = api_args.get(1).map(|s| s.as_str());
                ward_bridge::headless::run_api_call(sock, method, raw).await
            } else if cli.mcp {
                ward_bridge::mcp::run_stdio(sock).await
            } else {
                ward_bridge::headless::run_headless(
                    sock,
                    cli.bridge,
                    &cli.harness,
                    &cli.model,
                    &cli.workdir,
                )
                .await
            }
        })?;

        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    #[cfg(feature = "gui")]
    {
        choose_renderer(&paths);
        let code = app::run(paths, cli.background, cli.quit, cli.uris)?;
        if code != 0 {
            std::process::exit(code);
        }
        Ok(())
    }

    #[cfg(not(feature = "gui"))]
    {
        let _ = (cli.background, cli.quit, cli.uris);
        eprintln!(
            "ward was built in headless mode (without GTK 4 / Libadwaita GUI).\n\
             Run with --headless, --mcp, --api <METHOD> [JSON], --setup-agent, --check, or --help."
        );
        std::process::exit(1);
    }
}
