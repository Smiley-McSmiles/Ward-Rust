//! Credential storage: Secret Service keyring via `oo7` (D-Bus) with AES-256-GCM encrypted
//! `0o600` file fallback and in-memory session cache (mirrors `ward/core/secrets.py`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::paths::{APP_ID, WardPaths};
use crate::util::{read_json_or_default, write_json_atomic};
use crate::{Result, StorageError};

const SCHEMA_VALUE: &str = "io.github.smiley_mcsmiles.Ward.Account";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretMode {
    Keyring,
    File,
    Never,
}

impl SecretMode {
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "file" => Self::File,
            "never" => Self::Never,
            _ => Self::Keyring,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSecretsEnvelope {
    v: u32,
    salt: String,
    nonce: String,
    ct: String,
}

/// Manages account passwords and session secrets across Secret Service (`oo7`),
/// encrypted `0o600` file fallback, and process-lifetime memory.
pub struct SecretStore {
    enc_path: PathBuf,
    legacy_path: PathBuf,
    memory: RwLock<HashMap<(String, String), Zeroizing<String>>>,
}

impl SecretStore {
    pub fn new(paths: &WardPaths) -> Self {
        Self {
            enc_path: paths.secrets_enc_path(),
            legacy_path: paths.secrets_path(),
            memory: RwLock::new(HashMap::new()),
        }
    }

    pub fn from_paths(enc_path: impl Into<PathBuf>, legacy_path: impl Into<PathBuf>) -> Self {
        Self {
            enc_path: enc_path.into(),
            legacy_path: legacy_path.into(),
            memory: RwLock::new(HashMap::new()),
        }
    }

    fn force_memory() -> bool {
        std::env::var("WARD_SECRETS").is_ok_and(|v| v == "memory")
    }

    /// Remember a secret in process memory for the current session only.
    pub fn remember_for_session(&self, jid: &str, secret: &str, kind: &str) {
        if let Ok(mut map) = self.memory.write() {
            map.insert(
                (jid.to_string(), kind.to_string()),
                Zeroizing::new(secret.to_string()),
            );
        }
    }

    /// Check whether a Secret Service daemon is reachable on the D-Bus session bus.
    pub async fn keyring_present() -> bool {
        if Self::force_memory() {
            return false;
        }
        oo7::Keyring::new().await.is_ok()
    }

    /// Look up a secret according to `mode` (`keyring`, `file`, `never`).
    pub async fn lookup(&self, jid: &str, mode: SecretMode, kind: &str) -> Result<Option<String>> {
        if Self::force_memory() || mode == SecretMode::Never {
            let guard = self
                .memory
                .read()
                .map_err(|_| StorageError::Other("secret memory lock poisoned".into()))?;
            return Ok(guard
                .get(&(jid.to_string(), kind.to_string()))
                .map(|z| z.as_str().to_string()));
        }

        if mode == SecretMode::File {
            let map = self.load_file_map()?;
            return Ok(map.get(&file_map_key(jid, kind)).cloned());
        }

        self.keyring_lookup(jid, kind).await
    }

    /// Look up a secret, falling back to the encrypted file store if the Secret Service is unavailable.
    pub async fn lookup_or_fallback(
        &self,
        jid: &str,
        mode: SecretMode,
        kind: &str,
    ) -> Result<Option<String>> {
        match self.lookup(jid, mode, kind).await {
            Ok(Some(v)) => Ok(Some(v)),
            Ok(None) if mode == SecretMode::Keyring => {
                let map = self.load_file_map()?;
                Ok(map.get(&file_map_key(jid, kind)).cloned())
            }
            Ok(None) => Ok(None),
            Err(StorageError::KeyringUnavailable(_)) if mode == SecretMode::Keyring => {
                let map = self.load_file_map()?;
                Ok(map.get(&file_map_key(jid, kind)).cloned())
            }
            Err(e) => Err(e),
        }
    }

    /// Store a secret according to `mode`.
    pub async fn store(
        &self,
        jid: &str,
        secret: &str,
        mode: SecretMode,
        kind: &str,
    ) -> Result<()> {
        if Self::force_memory() || mode == SecretMode::Never {
            self.remember_for_session(jid, secret, kind);
            return Ok(());
        }

        if mode == SecretMode::File {
            let mut map = self.load_file_map()?;
            map.insert(file_map_key(jid, kind), secret.to_string());
            self.save_file_map(&map)?;
            return Ok(());
        }

        let label = if kind == "password" {
            format!("Ward: {jid}")
        } else {
            format!("Ward: {jid} ({kind})")
        };
        self.keyring_store(jid, kind, secret, &label).await
    }

    /// Store a secret, falling back to the encrypted `0o600` file when Secret Service is unavailable.
    /// Returns `Ok(true)` if stored in keyring/memory, `Ok(false)` if stored in the encrypted file fallback.
    pub async fn store_or_fallback(
        &self,
        jid: &str,
        secret: &str,
        mode: SecretMode,
        kind: &str,
    ) -> Result<bool> {
        match self.store(jid, secret, mode, kind).await {
            Ok(()) => Ok(mode != SecretMode::File),
            Err(StorageError::KeyringUnavailable(_)) if mode == SecretMode::Keyring => {
                let mut map = self.load_file_map()?;
                map.insert(file_map_key(jid, kind), secret.to_string());
                self.save_file_map(&map)?;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Remove a secret from memory, encrypted file fallback, legacy file, and keyring.
    pub async fn clear(&self, jid: &str, kind: &str) -> Result<()> {
        if let Ok(mut map) = self.memory.write() {
            map.remove(&(jid.to_string(), kind.to_string()));
        }

        let key = file_map_key(jid, kind);
        if self.enc_path.exists() {
            let mut map = self.load_file_map()?;
            if map.remove(&key).is_some() {
                self.save_file_map(&map)?;
            }
        }

        if self.legacy_path.exists() {
            let mut legacy: HashMap<String, String> =
                read_json_or_default(&self.legacy_path, HashMap::new());
            if legacy.remove(&key).is_some() {
                write_json_atomic(&self.legacy_path, &legacy, 0o600)?;
            }
        }

        if Self::keyring_present().await {
            let _ = self.keyring_clear(jid, kind).await;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ oo7 Secret Service
    async fn keyring_lookup(&self, jid: &str, kind: &str) -> Result<Option<String>> {
        let keyring = oo7::Keyring::new()
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        let attrs = [
            ("xdg:schema", SCHEMA_VALUE),
            ("jid", jid),
            ("kind", kind),
        ];
        let items = keyring
            .search_items(&attrs)
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        let Some(item) = items.into_iter().next() else {
            return Ok(None);
        };
        let secret = item
            .secret()
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        let text = String::from_utf8(secret.as_bytes().to_vec())
            .map_err(|e| StorageError::Crypto(format!("invalid UTF-8 secret in keyring: {e}")))?;
        Ok(Some(text))
    }

    async fn keyring_store(&self, jid: &str, kind: &str, secret: &str, label: &str) -> Result<()> {
        let keyring = oo7::Keyring::new()
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        let attrs = [
            ("xdg:schema", SCHEMA_VALUE),
            ("jid", jid),
            ("kind", kind),
        ];
        keyring
            .create_item(label, &attrs, secret, true)
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        Ok(())
    }

    async fn keyring_clear(&self, jid: &str, kind: &str) -> Result<()> {
        let keyring = oo7::Keyring::new()
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        let attrs = [
            ("xdg:schema", SCHEMA_VALUE),
            ("jid", jid),
            ("kind", kind),
        ];
        keyring
            .delete(&attrs)
            .await
            .map_err(|e| StorageError::KeyringUnavailable(e.to_string()))?;
        Ok(())
    }

    // ------------------------------------------------------------------ encrypted file fallback
    fn load_file_map(&self) -> Result<HashMap<String, String>> {
        if self.enc_path.exists() {
            let env: EncryptedSecretsEnvelope = serde_json::from_str(&fs::read_to_string(&self.enc_path)?)?;
            if env.v != 1 {
                return Err(StorageError::Crypto(format!(
                    "unsupported secrets envelope version {}",
                    env.v
                )));
            }
            let salt = B64
                .decode(&env.salt)
                .map_err(|e| StorageError::Crypto(format!("bad salt: {e}")))?;
            let nonce_bytes = B64
                .decode(&env.nonce)
                .map_err(|e| StorageError::Crypto(format!("bad nonce: {e}")))?;
            let ct = B64
                .decode(&env.ct)
                .map_err(|e| StorageError::Crypto(format!("bad ciphertext: {e}")))?;
            let nonce_arr: [u8; 12] = nonce_bytes
                .try_into()
                .map_err(|_| StorageError::Crypto("invalid AES-GCM nonce length".into()))?;
            let nonce = Nonce::from(nonce_arr);
            let mut decrypted = None;
            for key in candidate_local_keys(&self.enc_path, &salt)? {
                let cipher = Aes256Gcm::new_from_slice(&*key)
                    .map_err(|e| StorageError::Crypto(format!("cipher init failed: {e}")))?;
                if let Ok(pt) = cipher.decrypt(&nonce, ct.as_slice()) {
                    decrypted = Some(Zeroizing::new(pt));
                    break;
                }
            }
            let pt = decrypted
                .ok_or_else(|| StorageError::Crypto("secrets decryption failed".into()))?;
            let map: HashMap<String, String> = serde_json::from_slice(&pt)?;
            return Ok(map);
        }

        if self.legacy_path.exists() {
            let legacy: HashMap<String, String> =
                read_json_or_default(&self.legacy_path, HashMap::new());
            return Ok(legacy);
        }

        Ok(HashMap::new())
    }

    fn save_file_map(&self, map: &HashMap<String, String>) -> Result<()> {
        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        getrandom::fill(&mut salt)
            .map_err(|e| StorageError::Crypto(format!("rng failed: {e}")))?;
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| StorageError::Crypto(format!("rng failed: {e}")))?;

        let key = derive_local_key(&self.enc_path, &salt)?;
        let cipher = Aes256Gcm::new_from_slice(&*key)
            .map_err(|e| StorageError::Crypto(format!("cipher init failed: {e}")))?;
        let nonce = Nonce::from(nonce_bytes);
        let pt = Zeroizing::new(serde_json::to_vec(map)?);
        let ct = cipher
            .encrypt(&nonce, pt.as_slice())
            .map_err(|_| StorageError::Crypto("secrets encryption failed".into()))?;

        let env = EncryptedSecretsEnvelope {
            v: 1,
            salt: B64.encode(salt),
            nonce: B64.encode(nonce_bytes),
            ct: B64.encode(ct),
        };
        write_json_atomic(&self.enc_path, &env, 0o600)
    }
}

fn file_map_key(jid: &str, kind: &str) -> String {
    format!("{jid} {kind}")
}

fn derive_local_key(path: &Path, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let user = primary_username();
    derive_local_key_for_user(path, salt, user.as_deref())
}

fn derive_local_key_for_user(
    path: &Path,
    salt: &[u8],
    user: Option<&str>,
) -> Result<Zeroizing<[u8; 32]>> {
    let mut ikm = Vec::new();
    ikm.extend_from_slice(APP_ID.as_bytes());
    if let Ok(mid) = fs::read_to_string("/etc/machine-id") {
        ikm.extend_from_slice(mid.trim().as_bytes());
    } else if let Ok(mid) = fs::read_to_string("/var/lib/dbus/machine-id") {
        ikm.extend_from_slice(mid.trim().as_bytes());
    }
    if let Some(canon) = path.parent().and_then(|p| p.to_str()) {
        ikm.extend_from_slice(canon.as_bytes());
    }
    #[cfg(unix)]
    {
        if let Some(u) = user
            && !u.is_empty()
        {
            ikm.extend_from_slice(u.as_bytes());
        }
    }
    #[cfg(not(unix))]
    let _ = user;

    let hk = Hkdf::<Sha256>::new(Some(salt), &ikm);
    let mut okm = Zeroizing::new([0u8; 32]);
    hk.expand(b"ward-secrets-v1", &mut *okm)
        .map_err(|_| StorageError::Crypto("HKDF expand failed".into()))?;
    Ok(okm)
}

fn candidate_local_keys(path: &Path, salt: &[u8]) -> Result<Vec<Zeroizing<[u8; 32]>>> {
    let mut users: Vec<Option<String>> = Vec::new();
    #[cfg(unix)]
    {
        for var in ["USER", "LOGNAME"] {
            if let Ok(val) = std::env::var(var)
                && !val.is_empty()
                && !users.iter().any(|u| u.as_deref() == Some(val.as_str()))
            {
                users.push(Some(val));
            }
        }
        if let Some(euser) = resolve_effective_username()
            && !euser.is_empty()
            && !users.iter().any(|u| u.as_deref() == Some(euser.as_str()))
        {
            users.push(Some(euser));
        }
    }
    // Backward compatibility for envelopes created when USER was unset.
    users.push(None);

    let mut keys = Vec::with_capacity(users.len());
    for u in users {
        keys.push(derive_local_key_for_user(path, salt, u.as_deref())?);
    }
    Ok(keys)
}

#[cfg(unix)]
fn primary_username() -> Option<String> {
    std::env::var("USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()))
        .or_else(resolve_effective_username)
}

#[cfg(not(unix))]
fn primary_username() -> Option<String> {
    None
}

#[cfg(unix)]
fn resolve_effective_username() -> Option<String> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let euid = parse_euid_from_proc_status(&status)?;
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    parse_username_from_passwd(&passwd, euid)
}

#[cfg(unix)]
fn parse_euid_from_proc_status(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let real = parts.next()?;
            let effective = parts.next().unwrap_or(real);
            return effective.parse().ok();
        }
    }
    None
}

#[cfg(unix)]
fn parse_username_from_passwd(passwd: &str, uid: u32) -> Option<String> {
    let target = uid.to_string();
    for line in passwd.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _pw = fields.next()?;
        let id = fields.next()?;
        if id == target && !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_proc_status_and_passwd_helpers() {
        #[cfg(unix)]
        {
            let status = "Name:\tward\nUid:\t1000\t1001\t1001\t1001\nGid:\t1000\t1000\n";
            assert_eq!(parse_euid_from_proc_status(status), Some(1001));
            let passwd = "root:x:0:0:root:/root:/bin/bash\npi:x:1001:1001::/home/pi:/bin/bash\n";
            assert_eq!(
                parse_username_from_passwd(passwd, 1001).as_deref(),
                Some("pi")
            );
            assert_eq!(parse_username_from_passwd(passwd, 9999), None);
        }
    }

    #[test]
    fn decrypt_supports_legacy_unset_user_and_effective_user() {
        let dir = std::env::temp_dir().join(format!(
            "ward-secrets-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let enc_path = dir.join("passwords.enc");
        let legacy_path = dir.join("passwords.json");
        let store = SecretStore::from_paths(&enc_path, &legacy_path);

        // Encrypt an envelope with no username (simulating older headless service without USER).
        let salt = [7u8; 16];
        let nonce_bytes = [3u8; 12];
        let key_none = derive_local_key_for_user(&enc_path, &salt, None).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&*key_none).unwrap();
        let mut map = HashMap::new();
        map.insert("bot@example.org password".to_string(), "s3cr3t".to_string());
        let ct = cipher
            .encrypt(&Nonce::from(nonce_bytes), serde_json::to_vec(&map).unwrap().as_slice())
            .unwrap();
        let env = EncryptedSecretsEnvelope {
            v: 1,
            salt: B64.encode(salt),
            nonce: B64.encode(nonce_bytes),
            ct: B64.encode(ct),
        };
        write_json_atomic(&enc_path, &env, 0o600).unwrap();

        // Must decrypt cleanly even when USER is set in the current environment.
        let loaded = store.load_file_map().unwrap();
        assert_eq!(
            loaded.get("bot@example.org password").map(String::as_str),
            Some("s3cr3t")
        );

        // Saving and reloading via normal API also round-trips cleanly.
        let mut map2 = HashMap::new();
        map2.insert("bot@example.org password".to_string(), "rotated".to_string());
        store.save_file_map(&map2).unwrap();
        let loaded2 = store.load_file_map().unwrap();
        assert_eq!(
            loaded2.get("bot@example.org password").map(String::as_str),
            Some("rotated")
        );

        #[cfg(unix)]
        {
            // Encrypt explicitly with effective UID username and verify candidate keys decrypt it.
            if let Some(euser) = resolve_effective_username() {
                let key_euser =
                    derive_local_key_for_user(&enc_path, &salt, Some(euser.as_str())).unwrap();
                let cipher = Aes256Gcm::new_from_slice(&*key_euser).unwrap();
                let ct = cipher
                    .encrypt(
                        &Nonce::from(nonce_bytes),
                        serde_json::to_vec(&map).unwrap().as_slice(),
                    )
                    .unwrap();
                let env = EncryptedSecretsEnvelope {
                    v: 1,
                    salt: B64.encode(salt),
                    nonce: B64.encode(nonce_bytes),
                    ct: B64.encode(ct),
                };
                write_json_atomic(&enc_path, &env, 0o600).unwrap();
                let loaded3 = store.load_file_map().unwrap();
                assert_eq!(
                    loaded3.get("bot@example.org password").map(String::as_str),
                    Some("s3cr3t")
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
