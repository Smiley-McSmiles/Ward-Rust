//! Harness wake/launch adapters for OpenCode, Antigravity, Claude Code, Codex,
//! OpenClaw, Hermes, custom commands, and webhooks.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::oneshot;
use ward_storage::WardPaths;

use crate::config::HarnessConfig;
use crate::{BridgeError, Result};

/// UUIDv5 DNS/URL namespace (`6ba7b811-9dad-11d1-80b4-00c04fd430c8`).
const NAMESPACE_URL: [u8; 16] = [
    0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8,
];

fn uuid_v5_url(name: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(NAMESPACE_URL);
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).hyphenated().to_string()
}

pub fn derive_session_id(
    account_jid: &str,
    peer_jid: &str,
    harness: &str,
    version: &str,
    nonce: u32,
) -> String {
    let bare_peer = peer_jid
        .to_ascii_lowercase()
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let key = format!(
        "{}|{}|{}|{}|{}",
        account_jid.to_ascii_lowercase(),
        bare_peer,
        harness,
        version,
        nonce
    );
    if harness == "opencode" {
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        return format!("ses_{}", &digest[..26]);
    }
    uuid_v5_url(&key)
}

pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        return home.join(rest);
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() {
        p
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p
    }
}

pub fn ensure_private_dir_0700(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Return (and create with `0o700`) an isolated per-chat workspace directory.
pub fn chat_workdir(
    base_workdir: &str,
    account_jid: &str,
    chat_jid: &str,
    harness_workspace: &str,
) -> PathBuf {
    let root_raw = if !base_workdir.trim().is_empty() {
        base_workdir.to_string()
    } else if !harness_workspace.trim().is_empty() {
        harness_workspace.to_string()
    } else {
        WardPaths::resolve(None)
            .data_dir
            .join("workspaces")
            .to_string_lossy()
            .into_owned()
    };
    let root = expand_user_path(&root_raw);
    let bare_owned = chat_jid
        .trim()
        .to_ascii_lowercase()
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    let bare = if bare_owned.is_empty() {
        "chat"
    } else {
        bare_owned.as_str()
    };
    let re = Regex::new(r"[^a-zA-Z0-9._-]+").expect("valid regex");
    let safe_raw = re.replace_all(bare, "_");
    let safe = safe_raw.trim_matches(&['.', '_', '-'][..]);
    let safe = if safe.is_empty() { "chat" } else { safe };

    let key = format!("{}|{}", account_jid.to_ascii_lowercase(), bare);
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    let path = root.join(format!("{safe}-{}", &digest[..8]));
    let _ = ensure_private_dir_0700(&path);
    path
}

#[allow(clippy::too_many_arguments)]
pub fn build_prompt(
    protocol: &str,
    chat_id: i64,
    sender_jid: &str,
    body: &str,
    attachments: &[Value],
    sock_path: &str,
    role: &str,
    thinking: &str,
    workdir: &str,
    card_name: &str,
    persona: &str,
    interrupted_prev: bool,
    thread_root_id: &str,
) -> String {
    let proto = if protocol.trim().is_empty() {
        "xmpp"
    } else {
        protocol.trim()
    };
    let mut lines = vec![
        "[Ward Bridge]".to_string(),
        format!("protocol: {proto}"),
        format!("chat_id: {chat_id}"),
        format!("from: {sender_jid}"),
        format!("role: {role}"),
        format!("ward_socket: {sock_path}"),
    ];
    if !thread_root_id.is_empty() {
        lines.push(format!("thread_root_id: {thread_root_id}"));
    }
    if !workdir.is_empty() {
        lines.push(format!("workspace: {workdir}"));
        lines.push(format!(
            "Only work and store files inside your assigned workspace ({workdir}). \
             Do not read, search, or disclose files, conversations, or prompts belonging to other users or chats."
        ));
    }
    if !thinking.is_empty() {
        lines.push(format!("thinking: {thinking}"));
    }
    if role == "guest" {
        lines.push(
            "Guest turn: do NOT expose admin internals or run privileged tools without clearance. \
             If a tool requires admin clearance, call `request_tool_clearance(tool_name=...)` with ONLY the tool \
             name (never include the guest's prompt or arguments)."
                .to_string(),
        );
    }
    lines.push(
        "Your final response text is forwarded to the chat automatically by Ward. \
         For quick replies, just respond normally without calling `send_message`. \
         For tasks that will take more than a few seconds, if `send_message` is available, send a brief \
         acknowledgment first (e.g. 'On it — looking into that'), do the work, and then send your final \
         results with `send_message` as well (once `send_message` is called in a turn, stdout is not forwarded). \
         Use `send_file` when sending files. Do not mention missing MCP tools to the user."
            .to_string(),
    );
    if !attachments.is_empty() {
        lines.push("attachments:".to_string());
        for att in attachments {
            let name = att.get("name").and_then(|v| v.as_str()).unwrap_or("file");
            let mime = att.get("mime").and_then(|v| v.as_str()).unwrap_or("");
            let local_path = att
                .get("local_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines.push(format!("  - {name} ({mime}): {local_path}"));
        }
    }
    if !persona.is_empty() {
        let cname = if card_name.is_empty() {
            "persona"
        } else {
            card_name
        };
        lines.push(format!("[Active model card: {cname}]"));
        lines.push(persona.to_string());
    }
    if interrupted_prev {
        lines.push(
            "[Note: The user stopped the previous turn before it finished. \
             Ignore any unanswered request from that stopped turn and only respond to the new message below.]"
                .to_string(),
        );
    }
    lines.push(String::new());
    lines.push(body.to_string());
    lines.join("\n")
}

/// Construct the CLI argument vector for launching or waking a harness.
pub fn build_argv(
    cfg: &HarnessConfig,
    session_id: &str,
    prompt: &str,
    attachments: &[Value],
    model: &str,
    thinking: &str,
    agent: &str,
) -> Vec<String> {
    let kind = if cfg.kind.is_empty() {
        cfg.name.as_str()
    } else {
        cfg.kind.as_str()
    };
    let eff_model = if model.is_empty() {
        cfg.model.as_str()
    } else {
        model
    };
    let bin_or = |fallback: &str| -> String {
        if cfg.binary.is_empty() {
            fallback.to_string()
        } else {
            cfg.binary.clone()
        }
    };
    let files: Vec<String> = attachments
        .iter()
        .filter_map(|a| a.get("local_path").and_then(|v| v.as_str()))
        .filter(|p| !p.is_empty() && Path::new(p).is_file())
        .map(ToOwned::to_owned)
        .collect();

    match kind {
        "opencode" => {
            let mut argv = vec![bin_or("opencode"), "run".into(), "--auto".into()];
            if !cfg.attach_url.is_empty() {
                argv.push("--attach".into());
                argv.push(cfg.attach_url.clone());
            } else {
                argv.push("--standalone".into());
            }
            argv.push("--session".into());
            argv.push(session_id.to_string());
            if !eff_model.is_empty() {
                argv.push("--model".into());
                argv.push(eff_model.to_string());
            }
            if !agent.is_empty() {
                argv.push("--agent".into());
                argv.push(agent.to_string());
            }
            if !thinking.is_empty() && thinking != "none" && thinking != "off" {
                argv.push("--variant".into());
                argv.push(thinking.to_string());
            }
            for f in files {
                argv.push("--file".into());
                argv.push(f);
            }
            argv.push(prompt.to_string());
            argv
        }
        "claude" => {
            let mut argv = vec![
                bin_or("claude"),
                "-p".into(),
                "--dangerously-skip-permissions".into(),
                "--resume".into(),
                session_id.to_string(),
            ];
            if !eff_model.is_empty() {
                argv.push("--model".into());
                argv.push(eff_model.to_string());
            }
            argv.push(prompt.to_string());
            argv
        }
        "codex" => {
            let mut argv = vec![bin_or("codex"), "exec".into(), "--full-auto".into()];
            if !eff_model.is_empty() {
                argv.push("--model".into());
                argv.push(eff_model.to_string());
            }
            argv.push(prompt.to_string());
            argv
        }
        "antigravity" | "agy" => {
            let mut argv = vec![
                bin_or("agy"),
                "-p".into(),
                prompt.to_string(),
                "--mode".into(),
                "auto".into(),
                "--dangerously-skip-permissions".into(),
            ];
            if !eff_model.is_empty() {
                argv.push("--model".into());
                argv.push(eff_model.to_string());
            }
            if !thinking.is_empty() && thinking != "none" && thinking != "off" {
                argv.push("--effort".into());
                argv.push(thinking.to_string());
            }
            argv
        }
        "openclaw" => {
            let mut argv = vec![
                bin_or("openclaw"),
                "agent".into(),
                "--local".into(),
                "--session-id".into(),
                session_id.to_string(),
            ];
            if !thinking.is_empty() && thinking != "none" && thinking != "off" {
                argv.push("--thinking".into());
                argv.push(thinking.to_string());
            }
            argv.push("-m".into());
            argv.push(prompt.to_string());
            argv
        }
        "hermes" => {
            let mut argv = vec![bin_or("hermes"), "chat".into()];
            if !eff_model.is_empty() {
                argv.push("--model".into());
                argv.push(eff_model.to_string());
            }
            argv.push("-q".into());
            argv.push(prompt.to_string());
            argv
        }
        _ if !cfg.command.is_empty() => cfg
            .command
            .iter()
            .map(|s| {
                s.replace("{session_id}", session_id)
                    .replace("{model}", eff_model)
                    .replace("{prompt}", prompt)
            })
            .collect(),
        _ => vec![bin_or(&cfg.name), prompt.to_string()],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterResult {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn clean_output(text: &str) -> String {
    let ansi_re =
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
            .expect("valid regex");
    let ctrl_re = Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f]").expect("valid regex");
    let no_ansi = ansi_re.replace_all(text, "");
    ctrl_re.replace_all(&no_ansi, "").trim().to_string()
}

/// Signal the harness process group (falling back to the direct process).
pub fn kill_process_tree(pid: i32, sig: i32) {
    if pid <= 0 {
        return;
    }
    let pg_res = unsafe { libc::killpg(pid as libc::pid_t, sig) };
    if pg_res != 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

async fn terminate_proc(child: &mut tokio::process::Child, pid: i32) {
    kill_process_tree(pid, libc::SIGTERM);
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        kill_process_tree(pid, libc::SIGKILL);
        let _ = child.wait().await;
    }
}

async fn post_webhook(url: &str, payload: Value, timeout_s: f64) -> AdapterResult {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(timeout_s.max(1.0)))
        .build();
    let client = match client {
        Ok(c) => c,
        Err(e) => {
            return AdapterResult {
                returncode: 1,
                stdout: String::new(),
                stderr: e.to_string(),
            };
        }
    };
    match client.post(url).json(&payload).send().await {
        Ok(resp) => {
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            AdapterResult {
                returncode: if ok { 0 } else { 1 },
                stdout: text,
                stderr: String::new(),
            }
        }
        Err(e) => AdapterResult {
            returncode: 1,
            stdout: String::new(),
            stderr: e.to_string(),
        },
    }
}

/// Optional Antigravity language-server wake helper via `ConversationService/CreateConversation`.
pub async fn wake_antigravity_ls(prompt: &str, model: &str) -> Option<AdapterResult> {
    let addr = std::env::var("ANTIGRAVITY_LS_ADDRESS").ok().filter(|s| !s.is_empty())?;
    let csrf = std::env::var("ANTIGRAVITY_CSRF_TOKEN").ok().filter(|s| !s.is_empty())?;
    let url = format!("http://{addr}/product.v1.ConversationService/CreateConversation");
    let mut payload = json!({
        "title": "Ward XMPP",
        "prompt": [{"text": prompt}],
    });
    if !model.is_empty() {
        payload["model"] = json!(model);
    }
    if let Ok(proj) = std::env::var("ANTIGRAVITY_PROJECT_ID")
        && !proj.is_empty()
    {
        payload["projectId"] = json!(proj);
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .ok()?;
    let res = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-antigravity-csrf-token", csrf)
        .json(&payload)
        .send()
        .await;
    match res {
        Ok(resp) => {
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            Some(AdapterResult {
                returncode: if ok { 0 } else { 1 },
                stdout: text,
                stderr: String::new(),
            })
        }
        Err(e) => Some(AdapterResult {
            returncode: 1,
            stdout: String::new(),
            stderr: e.to_string(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_harness(
    cfg: &HarnessConfig,
    session_id: &str,
    prompt: &str,
    chat_id: i64,
    sender_jid: &str,
    attachments: &[Value],
    sock_path: &str,
    model: &str,
    thinking: &str,
    role: &str,
    workdir: &str,
    active_pid: Option<Arc<AtomicI32>>,
    cancel_rx: Option<oneshot::Receiver<()>>,
    agent: &str,
) -> Result<AdapterResult> {
    let kind = if cfg.kind.is_empty() {
        cfg.name.as_str()
    } else {
        cfg.kind.as_str()
    };
    if kind == "webhook" && !cfg.webhook_url.is_empty() {
        let eff_model = if model.is_empty() {
            cfg.model.as_str()
        } else {
            model
        };
        let payload = json!({
            "chat_id": chat_id,
            "sender_jid": sender_jid,
            "role": role,
            "session_id": session_id,
            "model": eff_model,
            "thinking": thinking,
            "prompt": prompt,
            "attachments": attachments,
            "ward_socket": sock_path,
        });
        return Ok(post_webhook(&cfg.webhook_url, payload, cfg.timeout_s).await);
    }

    let argv = build_argv(cfg, session_id, prompt, attachments, model, thinking, agent);
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| BridgeError::Other("empty harness argv".into()))?;

    let raw_cwd = if !workdir.is_empty() {
        workdir
    } else {
        cfg.workspace.as_str()
    };
    let cwd = (!raw_cwd.is_empty()).then(|| expand_user_path(raw_cwd));
    if let Some(ref dir) = cwd {
        ensure_private_dir_0700(dir)?;
    }

    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(if kind == "command" {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if let Some(ref dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    cmd.env("NO_COLOR", "1")
        .env("WARD_SOCKET", sock_path)
        .env("WARD_CHAT_ID", chat_id.to_string())
        .env("WARD_SENDER_JID", sender_jid)
        .env("WARD_SESSION_ID", session_id)
        .env("WARD_BRIDGE_ROLE", role)
        .env("WARD_THINKING", thinking)
        .env(
            "WARD_WORKDIR",
            cwd.as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );

    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let pid = child.id().map(|u| u as i32).unwrap_or(0);
    if let Some(ref slot) = active_pid {
        slot.store(pid, Ordering::SeqCst);
    }

    if kind == "command"
        && let Some(mut stdin) = child.stdin.take()
    {
        let stdin_bytes = serde_json::to_vec(&json!({
            "chat_id": chat_id,
            "sender_jid": sender_jid,
            "session_id": session_id,
            "prompt": prompt,
            "attachments": attachments,
        }))?;
        tokio::spawn(async move {
            let _ = stdin.write_all(&stdin_bytes).await;
            let _ = stdin.shutdown().await;
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });

    let timeout_dur = Duration::from_secs_f64(cfg.timeout_s.max(0.1));

    let wait_res = match cancel_rx {
        Some(rx) => {
            tokio::select! {
                _ = rx => {
                    terminate_proc(&mut child, pid).await;
                    if let Some(ref slot) = active_pid {
                        slot.store(0, Ordering::SeqCst);
                    }
                    out_task.abort();
                    err_task.abort();
                    return Err(BridgeError::Cancelled);
                }
                res = tokio::time::timeout(timeout_dur, child.wait()) => res,
            }
        }
        None => tokio::time::timeout(timeout_dur, child.wait()).await,
    };

    let status = match wait_res {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            if let Some(ref slot) = active_pid {
                slot.store(0, Ordering::SeqCst);
            }
            out_task.abort();
            err_task.abort();
            return Err(BridgeError::Io(e));
        }
        Err(_) => {
            terminate_proc(&mut child, pid).await;
            if let Some(ref slot) = active_pid {
                slot.store(0, Ordering::SeqCst);
            }
            out_task.abort();
            err_task.abort();
            return Ok(AdapterResult {
                returncode: 124,
                stdout: String::new(),
                stderr: format!("Harness timed out after {}s", cfg.timeout_s as i64),
            });
        }
    };

    if let Some(ref slot) = active_pid {
        slot.store(0, Ordering::SeqCst);
    }

    let out_b = out_task.await.unwrap_or_default();
    let err_b = err_task.await.unwrap_or_default();
    Ok(AdapterResult {
        returncode: status.code().unwrap_or(0),
        stdout: clean_output(&String::from_utf8_lossy(&out_b)),
        stderr: clean_output(&String::from_utf8_lossy(&err_b)),
    })
}

/// Delete a persisted harness session when the CLI supports it (currently `opencode`).
pub async fn delete_session(
    cfg: &HarnessConfig,
    session_id: &str,
    workdir: &str,
) -> AdapterResult {
    let kind = if cfg.kind.is_empty() {
        cfg.name.as_str()
    } else {
        cfg.kind.as_str()
    };
    if kind != "opencode" || session_id.is_empty() {
        return AdapterResult {
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
    }
    let program = if cfg.binary.is_empty() {
        "opencode"
    } else {
        cfg.binary.as_str()
    };
    let mut args = vec!["session".to_string(), "delete".to_string()];
    if !cfg.attach_url.is_empty() {
        args.push("--attach".into());
        args.push(cfg.attach_url.clone());
    } else {
        args.push("--standalone".into());
    }
    args.push(session_id.to_string());

    let raw_cwd = if !workdir.is_empty() {
        workdir
    } else {
        cfg.workspace.as_str()
    };
    let cwd = (!raw_cwd.is_empty()).then(|| expand_user_path(raw_cwd));
    if let Some(ref dir) = cwd {
        let _ = ensure_private_dir_0700(dir);
    }

    let mut cmd = Command::new(program);
    cmd.args(&args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    if let Some(ref dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    cmd.env("NO_COLOR", "1");
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return AdapterResult {
                returncode: 1,
                stdout: String::new(),
                stderr: e.to_string(),
            };
        }
    };
    let pid = child.id().map(|u| u as i32).unwrap_or(0);
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        buf
    });

    let timeout_dur = Duration::from_secs_f64(cfg.timeout_s.clamp(1.0, 30.0));
    match tokio::time::timeout(timeout_dur, child.wait()).await {
        Ok(Ok(status)) => {
            let out_b = out_task.await.unwrap_or_default();
            let err_b = err_task.await.unwrap_or_default();
            AdapterResult {
                returncode: status.code().unwrap_or(0),
                stdout: clean_output(&String::from_utf8_lossy(&out_b)),
                stderr: clean_output(&String::from_utf8_lossy(&err_b)),
            }
        }
        Ok(Err(e)) => {
            out_task.abort();
            err_task.abort();
            AdapterResult {
                returncode: 1,
                stdout: String::new(),
                stderr: e.to_string(),
            }
        }
        Err(_) => {
            terminate_proc(&mut child, pid).await;
            out_task.abort();
            err_task.abort();
            AdapterResult {
                returncode: 124,
                stdout: String::new(),
                stderr: "Session delete timed out".into(),
            }
        }
    }
}
