//! File transfers: XEP-0363 HTTP Upload, XEP-0454 `aesgcm://` encryption,
//! XEP-0447 SFS / XEP-0066 OOB, auto-downloads, thumbnails, and cache management.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::cipher::consts::U16;
use aes_gcm::{Aes256Gcm, AesGcm, Nonce};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use ward_storage::{AttachmentRow, NewAttachment};
use ward_xmpp::stanzas::{self, ParsedMessage};
use ward_xmpp::{uri, Element};

use crate::core::Core;
use crate::disco::DiscoService;
use crate::http::{HttpRequestOptions, Transfer};
use crate::images;
use crate::i18n::tr;
use crate::models::{
    ChatRuntime, CoreError, CoreEvent, MessageView, NewMessage, Result, message_status,
};
use crate::session::AccountSession;
use crate::util::is_under_dir;

pub const NS_UPLOAD: &str = "urn:xmpp:http:upload:0";
pub const TAG_LEN: usize = 16;
pub const CHUNK_SIZE: usize = 256 * 1024;
pub const ALLOWED_PUT_HEADERS: &[&str] = &["authorization", "cookie", "expires"];

/// Encrypt a file using AES-256-GCM (12-byte IV, 16-byte tag appended as `aesgcm://` specifies).
pub fn encrypt_file(src: &Path, dst: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut key = [0u8; 32];
    let mut iv = [0u8; 12];
    getrandom::fill(&mut key).map_err(|e| CoreError::Other(e.to_string()))?;
    getrandom::fill(&mut iv).map_err(|e| CoreError::Other(e.to_string()))?;

    let plaintext = std::fs::read(src).map_err(|e| CoreError::Other(e.to_string()))?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| CoreError::Other(e.to_string()))?;
    let ciphertext = cipher
        .encrypt(&iv.into(), plaintext.as_slice())
        .map_err(|e| CoreError::Other(format!("AES-GCM encrypt failed: {e}")))?;

    std::fs::write(dst, &ciphertext).map_err(|e| CoreError::Other(e.to_string()))?;
    Ok((key.to_vec(), iv.to_vec()))
}

type Aes256GcmIv16 = AesGcm<aes_gcm::aes::Aes256, U16>;

/// Decrypt an AES-256-GCM file (`ciphertext || 16-byte tag`) into `dst` atomically via `.part`.
///
/// Supports both standard 12-byte (96-bit) and legacy 16-byte (128-bit) XEP-0454 IVs.
pub fn decrypt_file(src: &Path, dst: &Path, key: &[u8], iv: &[u8]) -> Result<()> {
    if key.len() != 32 || !matches!(iv.len(), 12 | 16) {
        return Err(CoreError::Other("invalid AES-GCM key/IV length".into()));
    }
    let data = std::fs::read(src).map_err(|e| CoreError::Other(e.to_string()))?;
    if data.len() < TAG_LEN {
        return Err(CoreError::Other("encrypted file too short".into()));
    }
    let plaintext = match iv.len() {
        12 => {
            let iv_arr: [u8; 12] = iv
                .try_into()
                .map_err(|_| CoreError::Other("invalid AES-GCM IV".into()))?;
            let cipher =
                Aes256Gcm::new_from_slice(key).map_err(|e| CoreError::Other(e.to_string()))?;
            cipher
                .decrypt(&Nonce::from(iv_arr), data.as_slice())
                .map_err(|_| CoreError::Other("AES-GCM authentication failed".into()))?
        }
        16 => {
            let iv_arr: [u8; 16] = iv
                .try_into()
                .map_err(|_| CoreError::Other("invalid AES-GCM IV".into()))?;
            let cipher =
                Aes256GcmIv16::new_from_slice(key).map_err(|e| CoreError::Other(e.to_string()))?;
            cipher
                .decrypt(&Nonce::from(iv_arr), data.as_slice())
                .map_err(|_| CoreError::Other("AES-GCM authentication failed".into()))?
        }
        _ => unreachable!(),
    };
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::Other(e.to_string()))?;
    }
    let part = dst.with_extension(format!("part.{}", Uuid::new_v4().simple()));
    std::fs::write(&part, &plaintext).map_err(|e| CoreError::Other(e.to_string()))?;
    std::fs::rename(&part, dst).map_err(|e| CoreError::Other(e.to_string()))?;
    Ok(())
}

/// Compute SHA-256 hex digest of a file on disk.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut fh = std::fs::File::open(path).map_err(|e| CoreError::Other(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    use std::io::Read as _;
    loop {
        let n = fh.read(&mut buf).map_err(|e| CoreError::Other(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Sanitize a filename so it never traverses directories or uses illegal characters.
pub fn safe_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .replace('\0', "");
    let cleaned: String = base
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') && (*c as u32) >= 32)
        .take(120)
        .collect();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

/// Guess MIME type from filename extension.
pub fn guess_mime(path: &Path) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("svg") => "image/svg+xml",
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mp3") => "audio/mpeg",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt" | "log" | "md") => "text/plain",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Extract `aesgcm://` URLs when a message body is purely encrypted file links.
pub fn extract_body_aesgcm(pm: &ParsedMessage) -> Vec<String> {
    let body = pm.body.as_deref().unwrap_or("").trim();
    if body.is_empty() {
        return Vec::new();
    }
    let lines: Vec<String> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    if lines.is_empty() || !lines.iter().all(|l| l.starts_with("aesgcm://")) {
        return Vec::new();
    }
    lines
}

/// Manages file uploads, encrypted downloads, thumbnails, and file cache pruning.
pub struct Files {
    core: Weak<Core>,
    transfers: RwLock<HashMap<i64, Transfer>>,
}

impl Files {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            transfers: RwLock::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn cancel_transfer(&self, attachment_id: i64) {
        if let Some(t) = self.transfers.read().unwrap().get(&attachment_id).cloned() {
            t.cancel();
        }
    }

    pub async fn request_slot(
        &self,
        session: &AccountSession,
        filename: &str,
        size: u64,
        content_type: &str,
    ) -> Result<(String, String, BTreeMap<String, String>)> {
        let Some((service, max_size)) = DiscoService::upload_service(session) else {
            return Err(CoreError::Upload(tr("Server has no HTTP Upload service")));
        };
        if max_size > 0 && size > max_size {
            return Err(CoreError::Upload(format!(
                "File ({} B) exceeds server upload limit ({} B)",
                size, max_size
            )));
        }
        let req = Element::new("request", NS_UPLOAD)
            .with_attr("filename", safe_name(filename))
            .with_attr("size", size.to_string())
            .with_attr("content-type", content_type);
        let iq = session
            .iq("get", Some(&service), req, Duration::from_secs(30))
            .await?;
        let slot = iq
            .child("slot", NS_UPLOAD)
            .ok_or_else(|| CoreError::Upload("missing <slot> in upload response".into()))?;
        let put = slot
            .child("put", NS_UPLOAD)
            .ok_or_else(|| CoreError::Upload("missing <put> in upload slot".into()))?;
        let get = slot
            .child("get", NS_UPLOAD)
            .ok_or_else(|| CoreError::Upload("missing <get> in upload slot".into()))?;
        let put_url = put
            .attr("url")
            .ok_or_else(|| CoreError::Upload("missing put url".into()))?
            .to_string();
        let get_url = get
            .attr("url")
            .ok_or_else(|| CoreError::Upload("missing get url".into()))?
            .to_string();
        if !put_url.starts_with("https://") || !get_url.starts_with("https://") {
            return Err(CoreError::Upload("upload slot URL must be HTTPS".into()));
        }
        let mut headers = BTreeMap::new();
        for h in put.children("header", NS_UPLOAD) {
            if let Some(name) = h.attr("name") {
                let lower = name.to_ascii_lowercase();
                if ALLOWED_PUT_HEADERS.contains(&lower.as_str()) {
                    headers.insert(name.to_string(), h.text().trim().to_string());
                }
            }
        }
        Ok((put_url, get_url, headers))
    }

    pub async fn send_file(
        &self,
        chat: &ChatRuntime,
        file_path: &Path,
        caption: &str,
        original_quality: bool,
    ) -> Result<MessageView> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = &core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id) {
            if !mx.online() {
                return Err(CoreError::NotConnected("account offline".into()));
            }
            let encrypted = core.e2e.method(chat) == "matrix_e2ee";
            let ev_id = mx.send_file(chat, file_path, caption, encrypted).await?;
            let nm = NewMessage {
                chat_id: chat.row.id,
                stanza_id: Some(ev_id.clone()),
                msg_id: Some(ev_id),
                sender: core
                    .accounts
                    .get(chat.row.account_id)
                    .map(|a| a.row.jid)
                    .unwrap_or_default(),
                direction: 1,
                timestamp: ward_storage::util::now_ms(),
                body: caption.to_string(),
                kind: if caption.is_empty() { "file" } else { "text" }.to_string(),
                encryption: if encrypted { "matrix_e2ee" } else { "" }.to_string(),
                status: message_status::SENT,
                ..Default::default()
            };
            let row = core
                .db
                .run(move |db| db.insert_message(&nm, &[], None))
                .await?;
            let view = core
                .chats
                .reload_message(chat.row.id, row.id)
                .await?
                .ok_or_else(|| CoreError::Other("inserted file message missing".into()))?;
            core.chats.show_message(chat.row.id, &view).await;
            return Ok(view);
        }
        let session = core
            .sessions
            .get(chat.row.account_id)
            .ok_or_else(|| CoreError::NotConnected("account offline".into()))?;
        if core.e2e.policy(chat) == "always" {
            let (enc_state, enc_reason) = core.e2e.describe(chat);
            if enc_state == "blocked" {
                return Err(CoreError::EncryptionBlocked(enc_reason));
            }
        }

        let quality = if original_quality {
            "original".to_string()
        } else {
            core.settings.get_str("media.image_quality")
        };
        let strip_exif = core.settings.get_bool("media.strip_exif");
        let path_owned = file_path.to_path_buf();
        let (prepared_path, is_temp_prep) = tokio::task::spawn_blocking(move || {
            images::prepare_for_upload(&path_owned, &quality, strip_exif)
        })
        .await
        .map_err(|e| CoreError::Other(e.to_string()))??;

        let name = safe_name(
            file_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file"),
        );
        let mime = guess_mime(&prepared_path);
        let (probe_mime, width, height) = images::probe(&prepared_path);
        let final_mime = if probe_mime.is_empty() { mime } else { probe_mime };
        let sha256 = sha256_file(&prepared_path)?;
        let raw_size = std::fs::metadata(&prepared_path)
            .map(|m| m.len())
            .map_err(|e| CoreError::Other(e.to_string()))?;

        let thumb_path = if let Some(tb) = images::thumbnail(&prepared_path, 480, "webp") {
            let tp = core
                .paths
                .thumbnails_cache()
                .join(format!("{}.webp", Uuid::new_v4().simple()));
            let _ = std::fs::create_dir_all(core.paths.thumbnails_cache());
            if std::fs::write(&tp, tb).is_ok() {
                tp.to_string_lossy().into_owned()
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        let body_text = caption.trim().to_string();
        let pending_att = NewAttachment {
            url: String::new(),
            aes_key: String::new(),
            aes_iv: String::new(),
            name: name.clone(),
            mime: final_mime.clone(),
            size: Some(raw_size as i64),
            width: (width > 0).then_some(width as i32),
            height: (height > 0).then_some(height as i32),
            duration: None,
            sha256: sha256.clone(),
            local_path: file_path.to_string_lossy().into_owned(),
            thumbnail: thumb_path,
            state: "uploading".to_string(),
        };

        // Insert & show the uploading message bubble immediately (matching Python Ward)
        // so the user sees live upload progress and a Cancel button right away.
        let pending_view = core
            .messaging
            .insert_pending_file_message(chat, &body_text, pending_att)
            .await?;
        let msg_id = pending_view.row.id;
        let att_id = pending_view
            .attachments
            .first()
            .map(|a| a.id)
            .unwrap_or(0);

        let encrypted = core.e2e.method(chat) != "none";
        let upload_stage: Result<(String, Vec<u8>, Vec<u8>)> = async {
            let (upload_path, aes_key, aes_iv, temp_enc) = if encrypted {
                let enc_tmp = std::env::temp_dir().join(format!(
                    "ward-up-{}.enc",
                    Uuid::new_v4().simple()
                ));
                let prep_clone = prepared_path.clone();
                let enc_clone = enc_tmp.clone();
                let (k, iv) =
                    tokio::task::spawn_blocking(move || encrypt_file(&prep_clone, &enc_clone))
                        .await
                        .map_err(|e| CoreError::Other(e.to_string()))??;
                (enc_tmp, k, iv, true)
            } else {
                (prepared_path.clone(), Vec::new(), Vec::new(), false)
            };

            tracing::debug!(
                chat_id = chat.row.id,
                att_id,
                name = %name,
                mime = %final_mime,
                raw_size,
                width,
                height,
                encrypted,
                "send_file: prepared attachment"
            );

            let upload_size = std::fs::metadata(&upload_path)
                .map(|m| m.len())
                .map_err(|e| CoreError::Other(e.to_string()))?;

            let slot_res = self
                .request_slot(
                    &session,
                    &name,
                    upload_size,
                    if encrypted {
                        "application/octet-stream"
                    } else {
                        &final_mime
                    },
                )
                .await;
            let (put_url, get_url, headers) = match slot_res {
                Ok(v) => v,
                Err(e) => {
                    if temp_enc {
                        let _ = std::fs::remove_file(&upload_path);
                    }
                    return Err(e);
                }
            };
            tracing::debug!(
                chat_id = chat.row.id,
                att_id,
                upload_size,
                encrypted,
                get_url = %get_url,
                "send_file: HTTP upload slot acquired"
            );

            let mut opts = HttpRequestOptions::new();
            opts.timeout = Duration::from_secs(300);
            for (k, v) in headers {
                opts.headers.insert(k, v);
            }
            opts.headers.insert(
                "Content-Type".to_string(),
                if encrypted {
                    "application/octet-stream".to_string()
                } else {
                    final_mime.clone()
                },
            );
            opts.proxy_url = core.proxy_for_account(chat.row.account_id);

            let weak_core = self.core.clone();
            let last_pct = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let last_pct_c = Arc::clone(&last_pct);
            let transfer = Transfer::new(
                upload_size,
                Some(Arc::new(move |done, total| {
                    if total == 0 {
                        return;
                    }
                    let pct = ((done as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as u32;
                    let prev = last_pct_c.load(std::sync::atomic::Ordering::Relaxed);
                    if pct != prev || done >= total {
                        last_pct_c.store(pct, std::sync::atomic::Ordering::Relaxed);
                        if let Some(c) = weak_core.upgrade() {
                            c.emit(CoreEvent::TransferProgress {
                                attachment_id: att_id,
                                progress: (done as f64 / total as f64).clamp(0.0, 1.0),
                            });
                        }
                    }
                })),
            );
            if att_id > 0 {
                self.transfers
                    .write()
                    .unwrap()
                    .insert(att_id, transfer.clone());
            }

            let upload_res = core
                .http
                .put_file(&put_url, &upload_path, Some(transfer), opts)
                .await;

            if att_id > 0 {
                self.transfers.write().unwrap().remove(&att_id);
            }
            if temp_enc {
                let _ = std::fs::remove_file(&upload_path);
            }
            let upload_resp = upload_res?;
            check_upload_status(upload_resp.status, &upload_resp.body)?;

            let share_url = if encrypted {
                uri::build_aesgcm(&get_url, &aes_iv, &aes_key)
                    .map_err(|e| CoreError::Other(e.to_string()))?
            } else {
                get_url
            };
            Ok((share_url, aes_key, aes_iv))
        }
        .await;

        if is_temp_prep {
            let _ = std::fs::remove_file(&prepared_path);
        }

        let (share_url, aes_key, aes_iv) = match upload_stage {
            Ok(v) => v,
            Err(e) => {
                if att_id > 0 {
                    let _ = core
                        .db
                        .run(move |db| db.update_attachment_state(att_id, "failed", None))
                        .await;
                }
                core.messaging
                    .fail_file_message(chat.row.id, msg_id, &e.to_string())
                    .await;
                return Err(e);
            }
        };

        let key_hex = if encrypted {
            hex::encode(&aes_key)
        } else {
            String::new()
        };
        let iv_hex = if encrypted {
            hex::encode(&aes_iv)
        } else {
            String::new()
        };
        if att_id > 0 {
            let u_c = share_url.clone();
            let k_c = key_hex.clone();
            let i_c = iv_hex.clone();
            let _ = core
                .db
                .run(move |db| db.update_attachment_uploaded(att_id, &u_c, &k_c, &i_c, "local"))
                .await;
        }
        let updated_view = core
            .chats
            .reload_message(chat.row.id, msg_id)
            .await?
            .unwrap_or(pending_view);
        core.emit(CoreEvent::MessageUpdated(updated_view.row.clone()));

        let info = stanzas::FileInfo {
            url: share_url,
            name,
            mime: final_mime,
            size: Some(raw_size),
            width: (width > 0).then_some(width),
            height: (height > 0).then_some(height),
            duration: None,
            sha256,
            desc: body_text.clone(),
            thumbnail: None,
            thumbnail_mime: String::new(),
            encrypted,
        };

        tracing::info!(
            chat_id = chat.row.id,
            att_id,
            name = %info.name,
            mime = %info.mime,
            size = raw_size,
            encrypted,
            has_caption = !body_text.is_empty(),
            "send_file: upload complete, sending message stanza"
        );

        core.messaging
            .transmit_uploaded_file_message(&session, chat, &updated_view, &[info])
            .await
    }

    pub async fn download_attachment(&self, att: &AttachmentRow, account_id: i64) -> Result<PathBuf> {
        self.download_attachment_with_limit(att, account_id, None).await
    }

    pub async fn download_attachment_with_limit(
        &self,
        att: &AttachmentRow,
        account_id: i64,
        max_bytes: Option<u64>,
    ) -> Result<PathBuf> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        if !att.local_path.is_empty() && Path::new(&att.local_path).exists() {
            return Ok(PathBuf::from(&att.local_path));
        }
        if self.transfers.read().unwrap().contains_key(&att.id) {
            return Err(CoreError::Other("download already in progress".into()));
        }

        if att.url.starts_with("mxc://") {
            let mx = core
                .backends
                .get_matrix(account_id)
                .ok_or_else(|| CoreError::NotConnected("Matrix account offline".into()))?;
            let dest = core
                .paths
                .cache_dir
                .join("downloads")
                .join(format!("{}_{}", att.id, safe_name(&att.name)));
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let limit = max_bytes.unwrap_or_else(|| self.effective_auto_download_bytes(account_id));
            let enc_json = (!att.aes_key.is_empty()).then_some(att.aes_key.as_str());
            mx.download_media(&att.url, &dest, enc_json, limit).await?;
            let dest_s = dest.to_string_lossy().to_string();
            let att_id = att.id;
            let _ = core
                .db
                .run(move |db| db.update_attachment_state(att_id, "local", Some(&dest_s)))
                .await;
            return Ok(dest);
        }

        let (https_url, parsed_key, parsed_iv) = if att.url.starts_with("aesgcm://") {
            let parsed = uri::parse_aesgcm(&att.url)
                .ok_or_else(|| CoreError::Other("invalid aesgcm URI".into()))?;
            (parsed.https_url, Some(parsed.key), Some(parsed.iv))
        } else if att.url.starts_with("https://") {
            let k = (!att.aes_key.is_empty())
                .then(|| hex::decode(&att.aes_key).ok())
                .flatten();
            let iv = (!att.aes_iv.is_empty())
                .then(|| hex::decode(&att.aes_iv).ok())
                .flatten();
            (att.url.clone(), k, iv)
        } else {
            return Err(CoreError::Other("unsupported attachment URL scheme".into()));
        };

        let att_id = att.id;
        let _ = core
            .db
            .run(move |db| db.update_attachment_state(att_id, "downloading", None))
            .await;

        let dir = core.paths.files_cache().join(att.id.to_string());
        std::fs::create_dir_all(&dir).map_err(|e| CoreError::Other(e.to_string()))?;
        let final_path = dir.join(safe_name(&att.name));
        let dl_target = if parsed_key.is_some() {
            dir.join(format!(".enc.{}", Uuid::new_v4().simple()))
        } else {
            final_path.clone()
        };

        let weak_core = self.core.clone();
        let transfer = Transfer::new(
            att.size.unwrap_or(0).max(0) as u64,
            Some(Arc::new(move |done, total| {
                if let Some(c) = weak_core.upgrade() {
                    let progress = if total > 0 {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    c.emit(CoreEvent::TransferProgress {
                        attachment_id: att_id,
                        progress,
                    });
                }
            })),
        );
        self.transfers.write().unwrap().insert(att.id, transfer.clone());

        let mut opts = HttpRequestOptions::new();
        opts.timeout = Duration::from_secs(300);
        opts.proxy_url = core.proxy_for_account(account_id);
        opts.max_bytes = max_bytes;
        tracing::debug!(att_id, name = %att.name, url = %https_url, ?max_bytes, "download_attachment: starting HTTP GET");
        let dl_res = core
            .http
            .download_file(&https_url, &dl_target, Some(transfer), opts)
            .await;
        self.transfers.write().unwrap().remove(&att.id);

        match dl_res {
            Ok(r) if r.status < 300 => {}
            Ok(r) => {
                let _ = std::fs::remove_file(&dl_target);
                let _ = core
                    .db
                    .run(move |db| db.update_attachment_state(att_id, "failed", None))
                    .await;
                return Err(CoreError::Http {
                    status: r.status,
                    message: format!("download failed (HTTP {})", r.status),
                });
            }
            Err(e) => {
                let _ = std::fs::remove_file(&dl_target);
                // If an automatic download stopped because the remote file exceeded max_bytes,
                // leave it as "remote" so the user sees a normal Download button instead of "Failed".
                let state = if max_bytes.is_some()
                    && matches!(&e, CoreError::Http { message, .. } if message.contains("larger than allowed"))
                {
                    "remote"
                } else {
                    "failed"
                };
                let _ = core
                    .db
                    .run(move |db| db.update_attachment_state(att_id, state, None))
                    .await;
                return Err(e);
            }
        }

        if let (Some(k), Some(iv)) = (parsed_key, parsed_iv) {
            let src = dl_target.clone();
            let dst = final_path.clone();
            let dec_res = tokio::task::spawn_blocking(move || decrypt_file(&src, &dst, &k, &iv))
                .await
                .map_err(|e| CoreError::Other(e.to_string()))?;
            let _ = std::fs::remove_file(&dl_target);
            if let Err(e) = dec_res {
                let _ = core
                    .db
                    .run(move |db| db.update_attachment_state(att_id, "failed", None))
                    .await;
                return Err(e);
            }
        }

        if !att.sha256.is_empty()
            && let Ok(actual) = sha256_file(&final_path)
            && actual != att.sha256.to_ascii_lowercase()
        {
            let _ = std::fs::remove_file(&final_path);
            let _ = core
                .db
                .run(move |db| db.update_attachment_state(att_id, "failed", None))
                .await;
            return Err(CoreError::Other("downloaded file SHA-256 mismatch".into()));
        }

        let local_str = final_path.to_string_lossy().into_owned();
        let ls_clone = local_str.clone();
        let _ = core
            .db
            .run(move |db| db.update_attachment_state(att_id, "local", Some(&ls_clone)))
            .await;

        if att.thumbnail.is_empty() && att.mime.starts_with("image/") {
            let fp_clone = final_path.clone();
            if let Ok(Some(tb)) =
                tokio::task::spawn_blocking(move || images::thumbnail(&fp_clone, 480, "webp")).await
            {
                let tp = core
                    .paths
                    .thumbnails_cache()
                    .join(format!("{}.webp", Uuid::new_v4().simple()));
                let _ = std::fs::create_dir_all(core.paths.thumbnails_cache());
                if std::fs::write(&tp, tb).is_ok() {
                    let tp_str = tp.to_string_lossy().into_owned();
                    let _ = core
                        .db
                        .run(move |db| db.update_attachment_thumbnail(att_id, &tp_str))
                        .await;
                }
            }
        }

        Ok(final_path)
    }

    /// Effective automatic download limit in bytes (0 = disabled).
    /// Uses the per-account `autodownload_mb` override if explicitly set; otherwise
    /// follows the global `chats.auto_download_mb` preference (default 5 MB).
    pub fn effective_auto_download_bytes(&self, account_id: i64) -> u64 {
        let Some(core) = self.core() else {
            return 0;
        };
        let mb = core
            .accounts
            .get(account_id)
            .and_then(|acc| acc.row.options.get("autodownload_mb").and_then(|v| v.as_i64()))
            .unwrap_or_else(|| core.settings.get_i64("chats.auto_download_mb"));
        (mb.max(0) as u64).saturating_mul(1_000_000)
    }

    pub fn should_auto_download(
        &self,
        chat: &ChatRuntime,
        att: &AttachmentRow,
        outgoing: bool,
    ) -> bool {
        let Some(core) = self.core() else {
            return false;
        };
        if att.url.is_empty() {
            return false;
        }
        if !att.local_path.is_empty() && Path::new(&att.local_path).exists() {
            return false;
        }
        if matches!(att.state.as_str(), "downloading" | "uploading") {
            return false;
        }
        let max_bytes = self.effective_auto_download_bytes(chat.row.account_id);
        if max_bytes == 0 {
            return false;
        }
        let allow_strangers = core.settings.get_bool("privacy.stranger_media");
        if chat.row.is_request && !allow_strangers {
            return false;
        }
        if chat.row.chat_type == "chat" && !outgoing {
            let in_roster = core
                .roster
                .contacts
                .get(chat.row.account_id, &chat.row.jid)
                .is_some_and(|c| c.row.in_roster);
            if !in_roster && !allow_strangers {
                return false;
            }
        }
        if let Some(sz) = att.size
            && sz > 0
            && (sz as u64) > max_bytes
        {
            return false;
        }
        true
    }

    /// Delete a cached media/thumbnail file if and only if it resides inside `paths.cache_dir()`.
    pub fn forget(&self, path: &str) {
        let Some(core) = self.core() else {
            return;
        };
        let p = Path::new(path);
        if is_under_dir(p, &core.paths.cache_dir) && p.exists() {
            let _ = std::fs::remove_file(p);
        }
    }

    pub fn cache_usage(&self) -> u64 {
        let Some(core) = self.core() else {
            return 0;
        };
        dir_size(&core.paths.cache_dir)
    }

    pub fn enforce_cache_limit(&self) -> u64 {
        let Some(core) = self.core() else {
            return 0;
        };
        let limit_mb = core.settings.get_i64("files.cache_limit_mb");
        if limit_mb <= 0 {
            return 0;
        }
        let limit = (limit_mb as u64) * 1_048_576;
        let media = core.paths.files_cache();
        let mut files = Vec::new();
        collect_files(&media, &mut files);
        files.sort_by_key(|(_, mtime, _)| *mtime);
        let mut total: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
        let mut freed = 0u64;
        for (p, _, sz) in files {
            if total <= limit {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(sz);
                freed += sz;
            }
        }
        freed
    }
}

fn check_upload_status(status: u16, body: &[u8]) -> Result<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(body);
    let snippet = detail
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('<'))
        .unwrap_or("");
    let msg = if status == 413 {
        "Upload rejected: file exceeds server or reverse-proxy HTTP size limit (HTTP 413)"
            .to_string()
    } else if !snippet.is_empty() {
        format!(
            "Upload failed (HTTP {status}): {}",
            snippet.chars().take(160).collect::<String>()
        )
    } else {
        format!("Upload failed (HTTP {status})")
    };
    Err(CoreError::Upload(msg))
}

fn dir_size(dir: &Path) -> u64 {
    let mut files = Vec::new();
    collect_files(dir, &mut files);
    files.into_iter().map(|(_, _, sz)| sz).sum()
}

fn collect_files(dir: &Path, out: &mut Vec<(PathBuf, i64, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            out.push((path, mtime, meta.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_status_accepts_2xx_and_rejects_errors() {
        assert!(check_upload_status(200, b"").is_ok());
        assert!(check_upload_status(201, b"").is_ok());
        assert!(check_upload_status(204, b"").is_ok());

        let err_413 = check_upload_status(413, b"<html><title>413 Request Entity Too Large</title></html>")
            .unwrap_err()
            .to_string();
        assert!(err_413.contains("HTTP 413"), "unexpected 413 message: {err_413}");

        let err_403 = check_upload_status(403, b"Forbidden slot")
            .unwrap_err()
            .to_string();
        assert!(err_403.contains("HTTP 403") && err_403.contains("Forbidden slot"), "unexpected 403 message: {err_403}");
    }

    #[test]
    fn decrypt_file_supports_legacy_16_byte_iv_and_rejects_tamper() {
        let dir = std::env::temp_dir().join(format!("ward-iv16-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let enc_path = dir.join("legacy.enc");
        let dec_path = dir.join("legacy.txt");

        let key = [0x42u8; 32];
        let iv = [0x24u8; 16];
        let plaintext = b"legacy XEP-0454 16-byte IV attachment";
        let cipher = Aes256GcmIv16::new_from_slice(&key).unwrap();
        let ct = cipher.encrypt(&Nonce::from(iv), plaintext.as_slice()).unwrap();
        std::fs::write(&enc_path, &ct).unwrap();

        decrypt_file(&enc_path, &dec_path, &key, &iv).unwrap();
        assert_eq!(std::fs::read(&dec_path).unwrap(), plaintext);

        let mut bad = ct.clone();
        bad[0] ^= 0x01;
        std::fs::write(&enc_path, &bad).unwrap();
        assert!(decrypt_file(&enc_path, &dec_path, &key, &iv).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
