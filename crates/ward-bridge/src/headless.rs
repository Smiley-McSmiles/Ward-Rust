//! Headless runner, CLI API client, agent account setup, and systemd unit installer.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use tokio::signal::unix::{signal, SignalKind};
use ward_core::Core;
use ward_storage::WardPaths;

use crate::adapters::{ensure_private_dir_0700, expand_user_path};
use crate::api::{ApiClient, ApiServer};
use crate::config::{config_path, load_config, resolve_model_alias};
use crate::runner::BridgeRunner;
use crate::{BridgeError, Result};

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn acquire(lock_path: &Path) -> std::result::Result<Self, String> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(lock_path)
            .map_err(|e| e.to_string())?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();
        Ok(Self { file })
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub async fn run_headless(
    sock_path: PathBuf,
    with_bridge: bool,
    harness: &str,
    model: &str,
    workdir: &str,
) -> Result<i32> {
    let lock_path = PathBuf::from(format!("{}.lock", sock_path.display()));
    let _lock = match FlockGuard::acquire(&lock_path) {
        Ok(g) => g,
        Err(_) => {
            eprintln!(
                "Another Ward headless instance is already running for {}.",
                sock_path.display()
            );
            return Ok(1);
        }
    };

    let paths = WardPaths::resolve(None);
    paths.ensure_all().map_err(ward_core::CoreError::from)?;
    let core = Core::new(paths)?;
    core.start().await?;

    let bridge = if with_bridge {
        let mut cfg = load_config(None);
        if !workdir.trim().is_empty() {
            cfg.workdir = expand_user_path(workdir).to_string_lossy().into_owned();
        }
        if !harness.trim().is_empty() {
            let mut h = harness.trim().to_ascii_lowercase();
            if !cfg.harnesses.contains_key(&h)
                && h == "antigravity"
                && cfg.harnesses.contains_key("agy")
            {
                h = "agy".to_string();
            }
            if cfg.harnesses.contains_key(&h) {
                let old_h = cfg.default_harness.clone();
                cfg.default_harness = h.clone();
                if cfg.guest_harness == old_h {
                    cfg.guest_harness = h;
                }
            }
        }
        if !model.trim().is_empty() {
            let old_m = cfg.default_model.clone();
            let resolved_m = resolve_model_alias(&cfg, model.trim());
            cfg.default_model = resolved_m.clone();
            if cfg.guest_model == old_m {
                cfg.guest_model = resolved_m;
            }
        }
        Some(BridgeRunner::start(core.clone(), cfg, sock_path.clone(), None))
    } else {
        None
    };

    let mut server = ApiServer::serve(sock_path, core.clone(), bridge.clone()).await?;

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
    }

    if let Some(ref br) = bridge {
        br.close().await;
    }
    server.stop().await;
    core.shutdown().await;
    Ok(0)
}

pub async fn run_api_call(
    sock_path: PathBuf,
    method: &str,
    raw_params: Option<&str>,
) -> Result<i32> {
    let params: Value = match raw_params {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw)?,
        _ => serde_json::json!({}),
    };
    let timeout_s = if method == "wait_for_messages" {
        params.get("timeout").and_then(|v| v.as_f64()).unwrap_or(60.0) + 5.0
    } else {
        30.0
    };
    let res = ApiClient::new(sock_path)
        .call(method, params, Some(Duration::from_secs_f64(timeout_s)))
        .await?;
    println!("{}", serde_json::to_string_pretty(&res)?);
    Ok(0)
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Configure an isolated agent XMPP or Matrix account and `bridge.toml` from the command line.
pub async fn run_setup_agent(
    jid: &str,
    password_file: &str,
    owners: &[String],
    harness: &str,
    model: &str,
    protocol: &str,
    homeserver: &str,
) -> Result<i32> {
    let jid_val = if jid.trim().is_empty() {
        prompt_line("Agent ID (e.g. bot@example.org or @bot:matrix.org): ")?
    } else {
        jid.trim().to_string()
    };
    let proto_norm = protocol.trim().to_ascii_lowercase();
    let is_matrix = proto_norm == "matrix" || (proto_norm.is_empty() && jid_val.starts_with('@'));
    if is_matrix {
        if !(jid_val.starts_with('@') && jid_val.contains(':')) {
            eprintln!("error: invalid Matrix ID (expected @user:server)");
            return Ok(1);
        }
    } else if !jid_val.contains('@') {
        eprintln!("error: invalid JID");
        return Ok(1);
    }

    let password = if !password_file.trim().is_empty() {
        let expanded = expand_user_path(password_file);
        fs::read_to_string(expanded)?.trim().to_string()
    } else {
        prompt_line(&format!("Password for {jid_val}: "))?
    };

    let mut owner_list: Vec<String> = owners
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if owner_list.is_empty() {
        let raw = prompt_line(
            "Owner JID / Matrix ID(s) allowed to command this agent (comma-separated, optional): ",
        )?;
        owner_list = raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    let harness_val = if harness.trim().is_empty() {
        let inp = prompt_line(
            "Default harness [opencode/agy/claude/codex/openclaw/hermes] (default: agy): ",
        )?;
        if inp.is_empty() {
            "agy".to_string()
        } else {
            inp
        }
    } else {
        harness.trim().to_string()
    };

    let paths = WardPaths::resolve(None);
    paths.ensure_all().map_err(ward_core::CoreError::from)?;
    let data_dir_str = paths.data_dir.to_string_lossy().into_owned();
    let core = Core::new(paths)?;
    core.accounts.load().await?;
    if is_matrix {
        let hs_url = if !homeserver.trim().is_empty() {
            homeserver.trim().trim_end_matches('/').to_string()
        } else {
            let server_name = jid_val
                .split_once(':')
                .map(|(_, s)| s)
                .ok_or_else(|| BridgeError::Other("Invalid Matrix ID: missing server".into()))?;
            let disc_http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig::default())?;
            match ward_matrix::discovery::discover_server(&disc_http, server_name).await {
                Ok(disc) => disc.homeserver_url.trim_end_matches('/').to_string(),
                Err(_) => format!("https://{server_name}"),
            }
        };
        let http = ward_matrix::http::MatrixHttp::new(&ward_matrix::MatrixConfig {
            homeserver_url: hs_url.clone(),
            ..Default::default()
        })?;
        let resp = ward_matrix::auth::login_password(
            &http,
            &jid_val,
            &password,
            None,
            Some("Ward Bridge"),
            false,
        )
        .await?;
        core.accounts
            .add_matrix(
                &resp.user_id,
                &hs_url,
                &resp.device_id,
                Some(&resp.access_token),
                "file",
                None,
            )
            .await?;
    } else {
        core.accounts
            .add(&jid_val, Some(&password), "file", None)
            .await?;
    }
    core.shutdown().await;

    let cfg_file = config_path();
    if let Some(parent) = cfg_file.parent() {
        ensure_private_dir_0700(parent)?;
    }
    if !cfg_file.exists() {
        let owners_toml = owner_list
            .iter()
            .map(|o| serde_json::to_string(o).unwrap_or_else(|_| format!("\"{o}\"")))
            .collect::<Vec<_>>()
            .join(", ");
        let h_json = serde_json::to_string(&harness_val)?;
        let m_json = serde_json::to_string(model)?;
        let content = format!(
            "[bridge]\nowners = [{owners_toml}]\ndefault_harness = {h_json}\ndefault_model = {m_json}\ndebounce_ms = 1200\n"
        );
        fs::write(&cfg_file, content)?;
        fs::set_permissions(&cfg_file, fs::Permissions::from_mode(0o600))?;
    }

    println!("Configured agent account {jid_val} in {data_dir_str}");
    println!("Bridge config: {}", cfg_file.display());
    Ok(0)
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/' | ':'))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

struct PasswdInfo {
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: PathBuf,
}

fn lookup_user(username: &str) -> Result<PasswdInfo> {
    let c_user = CString::new(username)
        .map_err(|e| BridgeError::Other(format!("invalid username: {e}")))?;
    let pw = unsafe { libc::getpwnam(c_user.as_ptr()) };
    if pw.is_null() {
        return Err(BridgeError::Other(format!("Unknown system user: {username}")));
    }
    unsafe {
        let dir_cstr = std::ffi::CStr::from_ptr((*pw).pw_dir);
        Ok(PasswdInfo {
            uid: (*pw).pw_uid,
            gid: (*pw).pw_gid,
            home: PathBuf::from(dir_cstr.to_string_lossy().into_owned()),
        })
    }
}

fn chown_path(path: &Path, uid: libc::uid_t, gid: libc::gid_t) {
    if let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes()) {
        unsafe {
            libc::chown(c_path.as_ptr(), uid, gid);
        }
    }
}

fn command_in_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
        .unwrap_or(false)
}

/// Install and start a systemd auto-restarting service for headless bridge mode.
pub fn install_systemd_service(
    profile: &str,
    harness: &str,
    model: &str,
    workdir: &str,
    user: &str,
    debug: bool,
) -> Result<i32> {
    let re = Regex::new(r"[^a-zA-Z0-9_.-]+").expect("valid regex");
    let safe_raw = re.replace_all(profile.trim(), "-");
    let safe = safe_raw.trim_matches('-');
    let unit_name = if safe.is_empty() {
        "ward.service".to_string()
    } else {
        format!("ward-{safe}.service")
    };

    let system_mode = !user.trim().is_empty();
    let unit_dir = if system_mode {
        PathBuf::from("/etc/systemd/system")
    } else {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("systemd")
            .join("user")
    };
    fs::create_dir_all(&unit_dir)?;
    let unit_path = unit_dir.join(&unit_name);

    let ward_bin = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ward".to_string());
    let mut cmd = vec![ward_bin];
    if !profile.trim().is_empty() {
        cmd.push("--profile".into());
        cmd.push(profile.trim().to_string());
    }
    cmd.push("--headless".into());
    cmd.push("--bridge".into());
    if !harness.trim().is_empty() {
        cmd.push("--harness".into());
        cmd.push(harness.trim().to_string());
    }
    if !model.trim().is_empty() {
        cmd.push("--model".into());
        cmd.push(model.trim().to_string());
    }
    let abs_workdir = if !workdir.trim().is_empty() {
        Some(expand_user_path(workdir))
    } else {
        None
    };
    if let Some(ref wd) = abs_workdir {
        cmd.push("--workdir".into());
        cmd.push(wd.to_string_lossy().into_owned());
    }
    if debug {
        cmd.push("--debug".into());
    }

    let exec_start = cmd
        .iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let desc = if profile.trim().is_empty() {
        "Ward Messaging Bridge".to_string()
    } else {
        format!("Ward Messaging Bridge ({})", profile.trim())
    };

    let mut lines = vec![
        "[Unit]".to_string(),
        format!("Description={desc}"),
        "After=network-online.target".to_string(),
        "Wants=network-online.target".to_string(),
        String::new(),
        "[Service]".to_string(),
        "Type=simple".to_string(),
    ];

    let pw_info = if system_mode {
        let info = lookup_user(user.trim())?;
        lines.push(format!("User={}", user.trim()));
        lines.push(format!("Group={}", info.gid));
        Some(info)
    } else {
        None
    };

    if let Some(ref wd) = abs_workdir {
        fs::create_dir_all(wd)?;
        fs::set_permissions(wd, fs::Permissions::from_mode(0o750))?;
        if let Some(ref pw) = pw_info {
            chown_path(wd, pw.uid, pw.gid);
        }
        lines.push(format!("WorkingDirectory={}", wd.display()));
    }

    lines.extend([
        format!("ExecStart={exec_start}"),
        "Restart=on-failure".to_string(),
        "RestartSec=5".to_string(),
        "Environment=GSETTINGS_BACKEND=memory".to_string(),
        "NoNewPrivileges=yes".to_string(),
        "PrivateTmp=yes".to_string(),
    ]);

    if let (Some(wd), Some(pw)) = (abs_workdir.as_ref(), pw_info.as_ref()) {
        let rw_paths = vec![
            wd.clone(),
            pw.home.join(".local/share"),
            pw.home.join(".local/state"),
            pw.home.join(".cache"),
            pw.home.join(".config/opencode"),
            pw.home.join(".gemini"),
        ];
        for p in &rw_paths {
            fs::create_dir_all(p)?;
            fs::set_permissions(p, fs::Permissions::from_mode(0o750))?;
            chown_path(p, pw.uid, pw.gid);
        }
        let joined = rw_paths
            .iter()
            .map(|p| shell_quote(&p.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push("ProtectSystem=strict".to_string());
        lines.push("ProtectHome=read-only".to_string());
        lines.push(format!("ReadWritePaths={joined}"));
    }

    lines.extend([
        String::new(),
        "[Install]".to_string(),
        if system_mode {
            "WantedBy=multi-user.target".to_string()
        } else {
            "WantedBy=default.target".to_string()
        },
        String::new(),
    ]);

    fs::write(&unit_path, lines.join("\n"))?;
    println!(
        "Wrote systemd {} unit: {}",
        if system_mode { "system" } else { "user" },
        unit_path.display()
    );

    let sc_base: Vec<&str> = if system_mode {
        vec!["systemctl"]
    } else {
        vec!["systemctl", "--user"]
    };

    if !command_in_path("systemctl") {
        let base_str = sc_base.join(" ");
        println!("systemctl not found; enable manually with:");
        println!("  {base_str} daemon-reload && {base_str} enable --now {unit_name}");
        return Ok(0);
    }

    for extra in [&["daemon-reload"][..], &["enable", "--now", &unit_name][..]] {
        let mut command = Command::new(sc_base[0]);
        for arg in &sc_base[1..] {
            command.arg(arg);
        }
        command.args(extra);
        let status = command.status()?;
        if !status.success() {
            let code = status.code().unwrap_or(1);
            eprintln!(
                "Command failed ({code}): {} {}",
                sc_base.join(" "),
                extra.join(" ")
            );
            return Ok(code);
        }
    }

    println!("Started and enabled {unit_name} (Restart=on-failure).");
    println!(
        "Logs:   journalctl {}-u {unit_name} -f",
        if system_mode { "" } else { "--user " }
    );
    println!("Status: {} status {unit_name}", sc_base.join(" "));
    Ok(0)
}
