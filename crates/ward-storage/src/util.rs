//! Small shared helpers (JID parsing/normalization, timestamps, formatting, atomic JSON I/O).

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::models::Protocol;
use crate::{Result, StorageError};

/// Current Unix time in seconds (as f64).
pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Current Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Normalize a JID to its lowercased bare form (`local@domain` or `domain`).
pub fn bare_jid(jid: &str) -> String {
    if jid.is_empty() {
        return String::new();
    }
    jid.split('/').next().unwrap_or("").to_lowercase()
}

/// Extract the resource part of a full JID (or `""` if bare).
pub fn resource_part(jid: &str) -> &str {
    match jid.split_once('/') {
        Some((_, res)) => res,
        None => "",
    }
}

/// Extract the localpart of a JID or Matrix ID (`@user:server`, `#alias:server`, `!room:server`).
pub fn localpart(jid: &str) -> &str {
    let bare = jid.split('/').next().unwrap_or("");
    if (bare.starts_with('@') || bare.starts_with('#') || bare.starts_with('!'))
        && let Some((local, _)) = bare[1..].split_once(':')
    {
        return local;
    }
    match bare.split_once('@') {
        Some((local, _)) => local,
        None => bare,
    }
}

/// Extract the lowercased domain/server part of a JID or Matrix ID.
pub fn domain_part(jid: &str) -> String {
    let bare = jid.split('/').next().unwrap_or("");
    if (bare.starts_with('@') || bare.starts_with('#') || bare.starts_with('!'))
        && let Some((_, srv)) = bare[1..].split_once(':')
    {
        return srv.to_lowercase();
    }
    match bare.split_once('@') {
        Some((_, dom)) => dom.to_lowercase(),
        None => bare.to_lowercase(),
    }
}

/// Cheap sanity check for user-supplied bare JIDs (mirrors `ward/util.py:valid_bare_jid`).
pub fn valid_bare_jid(jid: &str) -> bool {
    if jid.is_empty() || jid.len() > 3071 || jid.contains('/') || jid.chars().any(char::is_whitespace) {
        return false;
    }
    if jid.bytes().filter(|&b| b == b'@').count() > 1 {
        return false;
    }
    let (local, dom) = match jid.rsplit_once('@') {
        Some((l, d)) => {
            if l.is_empty() {
                return false;
            }
            (l, d)
        }
        None => ("", jid),
    };
    if dom.is_empty() || dom.starts_with('.') || dom.ends_with('.') || dom.contains("..") {
        return false;
    }
    const FORBIDDEN: &[char] = &['"', '&', '\'', '/', ':', '<', '>', '@'];
    !dom.chars().any(|c| FORBIDDEN.contains(&c)) && !local.chars().any(|c| FORBIDDEN.contains(&c))
}

/// Validate a Matrix server name (`host` or `host:port`, including IPv6 `[::1]:8448`).
pub fn valid_matrix_server_name(server: &str) -> bool {
    if server.is_empty() || server.len() > 255 || server.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = server.strip_prefix('[') {
        let Some((ip, tail)) = rest.split_once(']') else {
            return false;
        };
        if ip.is_empty() {
            return false;
        }
        if tail.is_empty() {
            return true;
        }
        let Some(port) = tail.strip_prefix(':') else {
            return false;
        };
        return !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
    }
    let (host, port) = match server.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (server, None),
    };
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }
    if let Some(p) = port
        && (p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// Validate a Matrix user ID (`@localpart:server_name`).
pub fn valid_matrix_user_id(mxid: &str) -> bool {
    if mxid.is_empty() || mxid.len() > 255 || mxid.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = mxid.strip_prefix('@') else {
        return false;
    };
    let Some((local, server)) = rest.split_once(':') else {
        return false;
    };
    if local.is_empty() || !valid_matrix_server_name(server) {
        return false;
    }
    // Historical + modern Matrix localparts: printable ASCII except `:`.
    local
        .bytes()
        .all(|b| (0x21..=0x7E).contains(&b) && b != b':')
}

/// Validate a Matrix room ID (`!opaque_id:server_name` or room-v12 `!opaque_id`).
pub fn valid_matrix_room_id(room_id: &str) -> bool {
    if room_id.is_empty() || room_id.len() > 255 || room_id.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = room_id.strip_prefix('!') else {
        return false;
    };
    match rest.split_once(':') {
        Some((local, server)) => !local.is_empty() && valid_matrix_server_name(server),
        None => !rest.is_empty() && rest.bytes().all(|b| (0x21..=0x7E).contains(&b)),
    }
}

/// Validate a Matrix room alias (`#alias:server_name`).
pub fn valid_matrix_room_alias(alias: &str) -> bool {
    if alias.is_empty() || alias.len() > 255 || alias.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = alias.strip_prefix('#') else {
        return false;
    };
    let Some((local, server)) = rest.split_once(':') else {
        return false;
    };
    !local.is_empty() && !local.contains(':') && valid_matrix_server_name(server)
}

/// Extract the server name from a Matrix ID (`@user:server`, `!room:server`, `#alias:server`).
pub fn matrix_server_name(id: &str) -> Option<&str> {
    let rest = id
        .strip_prefix('@')
        .or_else(|| id.strip_prefix('!'))
        .or_else(|| id.strip_prefix('#'))?;
    let (_, server) = rest.split_once(':')?;
    if valid_matrix_server_name(server) {
        Some(server)
    } else {
        None
    }
}

/// Protocol-aware validation for an account identifier (`user@domain` for XMPP, `@user:server` for Matrix).
pub fn valid_account_id(protocol: Protocol, id: &str) -> bool {
    match protocol {
        Protocol::Xmpp => valid_bare_jid(id),
        Protocol::Matrix => valid_matrix_user_id(id),
    }
}

/// Protocol-aware validation for a chat/room/peer identifier.
pub fn valid_chat_id(protocol: Protocol, id: &str) -> bool {
    match protocol {
        Protocol::Xmpp => valid_bare_jid(id),
        Protocol::Matrix => {
            valid_matrix_room_id(id) || valid_matrix_room_alias(id) || valid_matrix_user_id(id)
        }
    }
}

/// Normalize an account identifier for storage/lookup.
pub fn normalize_account_id(protocol: Protocol, id: &str) -> String {
    match protocol {
        Protocol::Xmpp => bare_jid(id),
        Protocol::Matrix => id.trim().to_string(),
    }
}

/// Generate a per-install resource like `ward.k3f9`.
pub fn random_resource(prefix: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let suffix = random_from_alphabet(ALPHABET, 4);
    format!("{prefix}.{suffix}")
}

/// Generate a random alphanumeric ID of length `n`.
pub fn random_id(n: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    random_from_alphabet(ALPHABET, n)
}

fn random_from_alphabet(alphabet: &[u8], len: usize) -> String {
    let mut bytes = vec![0u8; len];
    if getrandom::fill(&mut bytes).is_err() {
        // Fallback deterministic-free mix from timestamp if getrandom ever failed (should not happen on Linux)
        let nanos = now_ms() as u64;
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((nanos >> ((i % 8) * 8)) as u8).wrapping_add(i as u8);
        }
    }
    bytes
        .into_iter()
        .map(|b| alphabet[(b as usize) % alphabet.len()] as char)
        .collect()
}

/// Format a byte count using decimal SI units (`B`, `KB`, `MB`, `GB`, `TB`).
pub fn human_size(bytes: Option<u64>) -> String {
    let Some(b) = bytes else {
        return String::new();
    };
    let mut n = b as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if n.abs() < 1000.0 || unit == "TB" {
            if unit == "B" {
                return format!("{} B", n as i64);
            }
            return if n < 10.0 {
                format!("{n:.1} {unit}")
            } else {
                format!("{n:.0} {unit}")
            };
        }
        n /= 1000.0;
    }
    format!("{n:.0} TB")
}

/// Clamp `v` between `lo` and `hi`.
pub fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    v.clamp(lo, hi)
}

/// Return the first non-empty line of `text`, truncated to `limit` characters with `…`.
pub fn first_line(text: &str, limit: usize) -> String {
    if text.is_empty() || limit == 0 {
        return String::new();
    }
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if !line.is_empty() {
            let count = line.chars().count();
            if count <= limit {
                return line.to_string();
            }
            let truncated: String = line.chars().take(limit.saturating_sub(1)).collect();
            return format!("{truncated}…");
        }
    }
    String::new()
}

/// Read JSON from `path`; if missing return `default`. If corrupt/unreadable, rename to `.broken` and return `default`.
pub fn read_json_or_default<T: DeserializeOwned>(path: &Path, default: T) -> T {
    let content = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return default,
        Err(_) => {
            rename_broken(path);
            return default;
        }
    };
    match serde_json::from_str::<T>(&content) {
        Ok(v) => v,
        Err(_) => {
            rename_broken(path);
            default
        }
    }
}

fn rename_broken(path: &Path) {
    if let Some(os_str) = path.as_os_str().to_str() {
        let broken = format!("{os_str}.broken");
        let _ = fs::rename(path, broken);
    }
}

/// Atomically write JSON to `path` with private permissions (e.g., `0o600` on Unix).
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, data: &T, mode: u32) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(data)?;
    bytes.push(b'\n');
    write_bytes_atomic(path, &bytes, mode)
}

/// Atomically write raw bytes to `path` via a sibling temp file, fsync, chmod, and rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    ensure_private_dir(dir, 0o700)?;

    let tmp_name = format!(
        ".tmp-{}-{}",
        std::process::id(),
        random_id(8)
    );
    let tmp_path = dir.join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        set_permissions(&tmp_path, mode)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e));
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e));
    }
    Ok(())
}

pub(crate) fn ensure_private_dir(path: &Path, mode: u32) -> std::io::Result<()> {
    if !path.exists() {
        fs::create_dir_all(path)?;
        set_permissions(path, mode)?;
    }
    Ok(())
}

pub(crate) fn set_permissions(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}
