//! Capability and runtime diagnostics for `ward --check` and Preferences -> Advanced -> Libraries.

use std::process::Command;

#[cfg(feature = "gui")]
use gtk4 as gtk;
#[cfg(feature = "gui")]
use libadwaita as adw;

#[derive(Debug, Clone)]
pub struct FeatureReport {
    pub key: &'static str,
    pub title: &'static str,
    pub available: bool,
    pub detail: String,
    pub required: bool,
}

pub fn features() -> Vec<FeatureReport> {
    let gpg_path = find_program("gpg").or_else(|| find_program("gpg2"));
    let audio_player = ["pw-play", "paplay", "gst-play-1.0", "ogg123"]
        .into_iter()
        .find_map(|bin| find_program(bin).map(|p| format!("{bin} ({p})")));

    let mut list = Vec::new();

    #[cfg(feature = "gui")]
    {
        let gtk_ver = format!(
            "{}.{}.{}",
            gtk::major_version(),
            gtk::minor_version(),
            gtk::micro_version()
        );
        let adw_ready = gtk::is_initialized() || adw::init().is_ok();
        let adw_ver = if adw_ready {
            format!(
                "{}.{}.{}",
                adw::major_version(),
                adw::minor_version(),
                adw::micro_version()
            )
        } else {
            "installed (no display initialized)".to_string()
        };

        list.push(FeatureReport {
            key: "gtk",
            title: "GTK 4 (native)",
            available: true,
            detail: gtk_ver,
            required: true,
        });
        list.push(FeatureReport {
            key: "adw",
            title: "Libadwaita (native)",
            available: true,
            detail: adw_ver,
            required: true,
        });
    }

    #[cfg(not(feature = "gui"))]
    {
        list.push(FeatureReport {
            key: "gui",
            title: "Desktop GUI (GTK 4 / Libadwaita)",
            available: false,
            detail: "headless build (--headless / --mcp / --api / --setup-agent)".to_string(),
            required: false,
        });
    }

    list.extend([
        FeatureReport {
            key: "sqlite",
            title: "SQLite 3 + FTS5 (bundled rusqlite)",
            available: true,
            detail: rusqlite_version(),
            required: true,
        },
        FeatureReport {
            key: "xmpp",
            title: "XMPP stream, DNS SRV & TLS (ward-xmpp / tokio-rustls)",
            available: true,
            detail: "pure Rust".to_string(),
            required: true,
        },
        FeatureReport {
            key: "matrix",
            title: "Matrix Client-Server & Olm/Megolm E2EE (ward-matrix / vodozemac)",
            available: true,
            detail: "pure Rust".to_string(),
            required: true,
        },
        FeatureReport {
            key: "markup",
            title: "Markdown, XEP-0393 & LaTeX math (ward-markup)",
            available: true,
            detail: "pulldown-cmark + native renderer".to_string(),
            required: true,
        },
        FeatureReport {
            key: "pq",
            title: "Ward PQ encryption (PQXDH + SPQR via ward_pq)",
            available: true,
            detail: format!("v{}", ward_pq::version()),
            required: false,
        },
        FeatureReport {
            key: "omemo",
            title: "OMEMO 2 & Legacy OMEMO 0.3 (ward-omemo)",
            available: true,
            detail: "pure Rust".to_string(),
            required: false,
        },
        FeatureReport {
            key: "gpg",
            title: "OpenPGP (GnuPG CLI)",
            available: gpg_path.is_some(),
            detail: gpg_path.unwrap_or_else(|| "install gnupg".to_string()),
            required: false,
        },
        FeatureReport {
            key: "secret",
            title: "System keyring + encrypted fallback (oo7 / zbus)",
            available: true,
            detail: "pure Rust D-Bus".to_string(),
            required: false,
        },
        FeatureReport {
            key: "calls",
            title: "Audio & video calls (ward-calls / str0m WebRTC)",
            available: true,
            detail: "pure Rust Jingle, Matrix VoIP & MatrixRTC".to_string(),
            required: false,
        },
        FeatureReport {
            key: "images",
            title: "Image decoding, thumbnails & EXIF stripping (image)",
            available: true,
            detail: "pure Rust PNG/JPEG/GIF/WebP".to_string(),
            required: false,
        },
        FeatureReport {
            key: "qr",
            title: "QR code generation (qrcode)",
            available: true,
            detail: "built-in".to_string(),
            required: false,
        },
        FeatureReport {
            key: "sounds",
            title: "Notification sound playback",
            available: audio_player.is_some(),
            detail: audio_player.unwrap_or_else(|| "install pipewire or pulseaudio-utils".to_string()),
            required: false,
        },
    ]);
    list
}

fn rusqlite_version() -> String {
    "SQLite 3 (bundled FTS5)".to_string()
}

fn find_program(bin: &str) -> Option<String> {
    let out = Command::new("which").arg(bin).output().ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

pub fn report() -> String {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let variant = if cfg!(feature = "gui") {
        "Rust"
    } else {
        "Rust, headless"
    };
    let mut lines = vec![
        format!(
            "Ward v{} ({variant}) on {os}/{arch}",
            env!("CARGO_PKG_VERSION")
        ),
        format!("App ID: {}", ward_core::APP_ID),
        String::new(),
    ];
    for f in features() {
        let mark = if f.available {
            "ok "
        } else if f.required {
            "MISSING"
        } else {
            "-- "
        };
        let detail = if f.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", f.detail)
        };
        lines.push(format!("  [{mark}] {}{detail}", f.title));
    }
    lines.join("\n")
}
