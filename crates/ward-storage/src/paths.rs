//! XDG filesystem locations and profile isolation (mirrors `ward/paths.py`).
//!
//! Priority:
//! 1. `WARD_HOME` env var (moves config/data/cache/state under one directory)
//! 2. `--profile <name>` (`<data_local_dir>/ward-profiles/<name>/...`)
//! 3. Standard XDG Base Directories (`~/.config/ward`, `~/.local/share/ward`, `~/.cache/ward`, `~/.local/state/ward`).

use std::path::{Path, PathBuf};

use crate::Result;
use crate::util::ensure_private_dir;

pub const APP_NAME: &str = "ward";
pub const APP_ID: &str = "io.github.smiley_mcsmiles.Ward";

/// Resolved filesystem directories for a Ward profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WardPaths {
    pub profile: Option<String>,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: Option<PathBuf>,
}

fn home_dir() -> PathBuf {
    if let Some(h) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(h);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn xdg_subdir_with(env_val: Option<PathBuf>, home: &Path, fallback_rel: &str) -> PathBuf {
    if let Some(p) = env_val
        && p.is_absolute()
    {
        return p.join(APP_NAME);
    }
    home.join(fallback_rel).join(APP_NAME)
}

fn xdg_root_with(env_val: Option<PathBuf>, home: &Path, fallback_rel: &str) -> PathBuf {
    if let Some(p) = env_val
        && p.is_absolute()
    {
        return p;
    }
    home.join(fallback_rel)
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

impl WardPaths {
    /// Resolve paths for an optional profile name, honoring `WARD_HOME` and XDG env vars.
    pub fn resolve(profile: Option<&str>) -> Self {
        Self::resolve_with(
            profile,
            env_path("WARD_HOME"),
            &home_dir(),
            env_path("XDG_DATA_HOME"),
            env_path("XDG_CONFIG_HOME"),
            env_path("XDG_CACHE_HOME"),
            env_path("XDG_STATE_HOME"),
            env_path("XDG_RUNTIME_DIR"),
        )
    }

    /// Pure deterministic path resolver (used by `resolve` and unit tests).
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_with(
        profile: Option<&str>,
        ward_home: Option<PathBuf>,
        home: &Path,
        xdg_data_home: Option<PathBuf>,
        xdg_config_home: Option<PathBuf>,
        xdg_cache_home: Option<PathBuf>,
        xdg_state_home: Option<PathBuf>,
        xdg_runtime_dir: Option<PathBuf>,
    ) -> Self {
        let clean_profile = profile
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let runtime_dir = xdg_runtime_dir.filter(|p| p.is_absolute());

        if let Some(base) = ward_home {
            return Self {
                profile: clean_profile,
                data_dir: base.join("data"),
                config_dir: base.join("config"),
                cache_dir: base.join("cache"),
                state_dir: base.join("state"),
                runtime_dir,
            };
        }

        if let Some(ref name) = clean_profile {
            let base = xdg_root_with(xdg_data_home, home, ".local/share")
                .join("ward-profiles")
                .join(name);
            return Self {
                profile: clean_profile,
                data_dir: base.join("data"),
                config_dir: base.join("config"),
                cache_dir: base.join("cache"),
                state_dir: base.join("state"),
                runtime_dir,
            };
        }

        Self {
            profile: None,
            data_dir: xdg_subdir_with(xdg_data_home, home, ".local/share"),
            config_dir: xdg_subdir_with(xdg_config_home, home, ".config"),
            cache_dir: xdg_subdir_with(xdg_cache_home, home, ".cache"),
            state_dir: xdg_subdir_with(xdg_state_home, home, ".local/state"),
            runtime_dir,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("ward.db")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    pub fn custom_css_path(&self) -> PathBuf {
        self.config_dir.join("custom.css")
    }

    pub fn secrets_path(&self) -> PathBuf {
        self.data_dir.join("passwords.json")
    }

    pub fn secrets_enc_path(&self) -> PathBuf {
        self.data_dir.join("passwords.enc")
    }

    pub fn log_path(&self) -> PathBuf {
        self.state_dir.join("ward.log")
    }

    pub fn files_cache(&self) -> PathBuf {
        self.cache_dir.join("files")
    }

    pub fn thumbnails_cache(&self) -> PathBuf {
        self.cache_dir.join("thumbnails")
    }

    pub fn avatars_cache(&self) -> PathBuf {
        self.cache_dir.join("avatars")
    }

    pub fn previews_cache(&self) -> PathBuf {
        self.cache_dir.join("previews")
    }

    pub fn drafts_dir(&self) -> PathBuf {
        self.data_dir.join("drafts")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn scheduled_path(&self) -> PathBuf {
        self.data_dir.join("scheduled.json")
    }

    pub fn downloads_dir(&self) -> PathBuf {
        dirs::download_dir().unwrap_or_else(|| home_dir().join("Downloads"))
    }

    pub fn socket_path(&self) -> PathBuf {
        self.socket_path_with(std::env::var_os("WARD_HOME").is_some_and(|s| !s.is_empty()))
    }

    pub fn socket_path_with(&self, ward_home_set: bool) -> PathBuf {
        if ward_home_set {
            return self.state_dir.join("ward.sock");
        }
        if let Some(ref rt) = self.runtime_dir {
            let name = match self.profile.as_deref() {
                Some(p) if !p.is_empty() => format!("{p}.sock"),
                _ => "ward.sock".to_string(),
            };
            return rt.join(APP_NAME).join(name);
        }
        self.state_dir.join("ward.sock")
    }

    pub fn autostart_file(&self) -> PathBuf {
        xdg_root_with(env_path("XDG_CONFIG_HOME"), &home_dir(), ".config")
            .join("autostart")
            .join(format!("{APP_ID}.desktop"))
    }

    pub fn in_flatpak() -> bool {
        Path::new("/.flatpak-info").exists()
    }

    pub fn appimage() -> String {
        std::env::var("WARD_APPIMAGE").unwrap_or_default()
    }

    /// Ensure `path` exists with `0o700` (when `private`) or `0o755` permissions.
    pub fn ensure_dir(path: &Path, private: bool) -> Result<()> {
        ensure_private_dir(path, if private { 0o700 } else { 0o755 })?;
        Ok(())
    }

    /// Ensure all core profile directories exist with private permissions.
    pub fn ensure_all(&self) -> Result<()> {
        for dir in [
            &self.data_dir,
            &self.config_dir,
            &self.cache_dir,
            &self.state_dir,
            &self.files_cache(),
            &self.thumbnails_cache(),
            &self.avatars_cache(),
            &self.previews_cache(),
            &self.backups_dir(),
        ] {
            Self::ensure_dir(dir, true)?;
        }
        Ok(())
    }
}
