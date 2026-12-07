//! Minimal async `gpg` CLI subprocess wrapper for XEP-0373 / XEP-0374 OpenPGP.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::models::{CoreError, Result};

#[derive(Debug, Clone)]
pub struct GpgKey {
    pub fingerprint: String,
    pub uids: Vec<String>,
    pub has_secret: bool,
}

/// Detect whether `gpg` binary is installed and responsive.
pub async fn gpg_available() -> bool {
    let Ok(out) = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new("gpg").arg("--version").output(),
    )
    .await
    else {
        return false;
    };
    out.is_ok_and(|o| o.status.success())
}

async fn run_gpg(args: &[&str], stdin_data: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("gpg");
    cmd.args(["--batch", "--yes", "--no-tty"])
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::Gpg(format!("failed to spawn gpg: {e}")))?;

    if let Some(input) = stdin_data
        && let Some(mut sin) = child.stdin.take()
    {
        let _ = sin.write_all(input).await;
    }

    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .map_err(|_| CoreError::Gpg("gpg timed out".into()))?
        .map_err(|e| CoreError::Gpg(e.to_string()))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(CoreError::Gpg(if err.is_empty() {
            format!("gpg exited with {}", out.status)
        } else {
            err
        }));
    }
    Ok(out.stdout)
}

pub async fn list_keys(secret_only: bool) -> Result<Vec<GpgKey>> {
    let flag = if secret_only {
        "--list-secret-keys"
    } else {
        "--list-keys"
    };
    let out = run_gpg(&["--with-colons", "--fingerprint", flag], None).await?;
    let text = String::from_utf8_lossy(&out);
    let mut keys = Vec::new();
    let mut cur: Option<GpgKey> = None;

    for line in text.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.first().copied() {
            Some("pub") | Some("sec") => {
                if let Some(k) = cur.take() {
                    keys.push(k);
                }
                cur = Some(GpgKey {
                    fingerprint: String::new(),
                    uids: Vec::new(),
                    has_secret: secret_only || fields[0] == "sec",
                });
            }
            Some("fpr") => {
                if let (Some(k), Some(fpr)) = (cur.as_mut(), fields.get(9))
                    && k.fingerprint.is_empty()
                {
                    k.fingerprint = fpr.to_string();
                }
            }
            Some("uid") => {
                if let (Some(k), Some(uid)) = (cur.as_mut(), fields.get(9)) {
                    k.uids.push(uid.to_string());
                }
            }
            _ => {}
        }
    }
    if let Some(k) = cur {
        keys.push(k);
    }
    Ok(keys)
}

pub async fn export_public_key(fingerprint: &str) -> Result<Vec<u8>> {
    run_gpg(&["--export", fingerprint], None).await
}

pub async fn import_key(data: &[u8]) -> Result<()> {
    let _ = run_gpg(&["--import"], Some(data)).await?;
    Ok(())
}

pub async fn encrypt_sign(
    plaintext: &[u8],
    recipients: &[String],
    signer: Option<&str>,
) -> Result<Vec<u8>> {
    let mut args: Vec<String> = vec![
        "--encrypt".to_string(),
        "--trust-model".to_string(),
        "always".to_string(),
    ];
    if let Some(s) = signer.filter(|x| !x.is_empty()) {
        args.push("--sign".to_string());
        args.push("--local-user".to_string());
        args.push(s.to_string());
    }
    for r in recipients {
        args.push("--recipient".to_string());
        args.push(r.clone());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_gpg(&refs, Some(plaintext)).await
}

pub async fn decrypt(ciphertext: &[u8]) -> Result<(Vec<u8>, Option<String>)> {
    let pt = run_gpg(&["--decrypt"], Some(ciphertext)).await?;
    Ok((pt, None))
}

pub async fn generate_key(jid: &str) -> Result<String> {
    let batch = format!(
        "%no-protection\nKey-Type: eddsa\nKey-Curve: ed25519\nSubkey-Type: ecdh\nSubkey-Curve: cv25519\nName-Real: {jid}\nName-Email: {jid}\n%commit\n"
    );
    let _ = run_gpg(&["--gen-key"], Some(batch.as_bytes())).await?;
    let keys = list_keys(true).await?;
    keys.into_iter()
        .find(|k| k.uids.iter().any(|u| u.contains(jid)))
        .map(|k| k.fingerprint)
        .ok_or_else(|| CoreError::Gpg("generated key not found".into()))
}
