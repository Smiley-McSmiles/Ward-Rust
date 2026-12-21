//! Bounded on-disk cache for Matrix `mxc://` avatar and media thumbnails.
//!
//! Limits concurrent homeserver downloads to 4 via `tokio::sync::Semaphore`,
//! deduplicates concurrent requests for the same `(mxc_url, size)` pair, and
//! persists thumbnails under `{cache_dir}/mxc/{sha256}_{size}.bin`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tokio::sync::{Notify, Semaphore};
use ward_matrix::http::MatrixHttp;
use ward_matrix::media::{download_media, download_thumbnail};
use ward_matrix::types::MxcUri;

use crate::models::{CoreError, Result};

const MAX_CONCURRENT_DOWNLOADS: usize = 4;

/// Bounded, deduplicating on-disk cache for Matrix `mxc://` thumbnails.
#[derive(Clone)]
pub struct MxcAvatarCache {
    cache_dir: PathBuf,
    semaphore: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashSet<(String, u32)>>>,
    notify: Arc<Notify>,
}

struct InFlightGuard {
    key: (String, u32),
    in_flight: Arc<Mutex<HashSet<(String, u32)>>>,
    notify: Arc<Notify>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.in_flight.lock() {
            set.remove(&self.key);
        }
        self.notify.notify_waiters();
    }
}

impl MxcAvatarCache {
    /// Create a new cache rooted at `cache_dir` (files stored in `{cache_dir}/mxc/`).
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Return the root directory for cached MXC thumbnails (`{cache_dir}/mxc`).
    pub fn mxc_dir(&self) -> PathBuf {
        self.cache_dir.join("mxc")
    }

    /// Compute the deterministic on-disk path `{cache_dir}/mxc/{sha256}_{size}.bin`.
    pub fn cached_path(&self, mxc_url: &str, size: u32) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(mxc_url.as_bytes());
        let digest = hex::encode(hasher.finalize());
        self.mxc_dir().join(format!("{digest}_{size}.bin"))
    }

    /// Return `Some(path)` if a non-empty cached thumbnail already exists on disk.
    pub fn get_cached(&self, mxc_url: &str, size: u32) -> Option<PathBuf> {
        let path = self.cached_path(mxc_url, size);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => Some(path),
            _ => None,
        }
    }

    /// Return the cached thumbnail path, downloading and caching it if missing.
    pub async fn get_or_fetch(
        &self,
        http: &MatrixHttp,
        mxc_url: &str,
        size: u32,
    ) -> Result<PathBuf> {
        if let Some(path) = self.get_cached(mxc_url, size) {
            return Ok(path);
        }

        let mxc = MxcUri::parse(mxc_url)?;
        let key = (mxc_url.to_string(), size);

        // Deduplicate concurrent fetches for the same (mxc_url, size).
        loop {
            let notified = self.notify.notified();
            let acquired_slot = {
                let mut set = self
                    .in_flight
                    .lock()
                    .map_err(|_| CoreError::Other("mxc_cache lock poisoned".into()))?;
                if set.contains(&key) {
                    false
                } else {
                    set.insert(key.clone());
                    true
                }
            };
            if acquired_slot {
                break;
            }
            notified.await;
            if let Some(path) = self.get_cached(mxc_url, size) {
                return Ok(path);
            }
        }

        let _guard = InFlightGuard {
            key,
            in_flight: Arc::clone(&self.in_flight),
            notify: Arc::clone(&self.notify),
        };

        // Re-check disk before acquiring a download permit.
        if let Some(path) = self.get_cached(mxc_url, size) {
            return Ok(path);
        }

        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| CoreError::Other("mxc_cache semaphore closed".into()))?;

        // Re-check disk after acquiring permit in case another task just wrote it.
        if let Some(path) = self.get_cached(mxc_url, size) {
            return Ok(path);
        }

        let bytes = match download_thumbnail(http, &mxc, size, size, "crop").await {
            Ok((b, _)) if !b.is_empty() => b,
            thumb_res => {
                match download_media(http, &mxc).await {
                    Ok((b, _)) if !b.is_empty() => b,
                    Err(e) => {
                        tracing::debug!(
                            mxc = %mxc_url,
                            size,
                            thumb_err = ?thumb_res.err(),
                            download_err = %e,
                            "MXC avatar fetch failed on both thumbnail and media endpoints"
                        );
                        return Err(e.into());
                    }
                    Ok(_) => {
                        return Err(CoreError::Other("empty MXC avatar payload".into()));
                    }
                }
            }
        };
        let target = self.cached_path(mxc_url, size);
        write_bytes_atomic(&target, &bytes).await?;
        Ok(target)
    }
}

async fn write_bytes_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| CoreError::Other(format!("failed to create mxc cache dir: {e}")))?;
    }
    let tmp = target.with_extension("bin.tmp");
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| CoreError::Other(format!("failed to write mxc cache temp file: {e}")))?;
    tokio::fs::rename(&tmp, target)
        .await
        .map_err(|e| CoreError::Other(format!("failed to rename mxc cache file: {e}")))?;
    Ok(())
}
