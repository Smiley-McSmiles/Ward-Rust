//! Embedded CSS stylesheet, custom icon theme registration, dynamic appearance CSS, and user `custom.css`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use gtk4 as gtk;
use gtk::gdk;
use gtk::glib::prelude::ObjectExt;
use libadwaita as adw;
use ward_core::{Settings, WardPaths};
use ward_storage::schema::ACCENT_COLORS;

pub const STYLE_CSS: &str = include_str!("../resources/style.css");

// Embed the app icon and symbolic action icons so standalone binaries work anywhere without an install prefix.
const EMBEDDED_ICONS: &[(&str, &str)] = &[
    (
        "hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward.svg",
        include_str!("../resources/icons/hicolor/scalable/apps/io.github.smiley_mcsmiles.Ward.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-attach-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-attach-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-chat-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-chat-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-check-double-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-check-double-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-check-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-check-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-clock-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-clock-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-contacts-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-contacts-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-edited-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-edited-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-emoji-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-emoji-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-error-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-error-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-group-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-group-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-key-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-key-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-lock-open-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-lock-open-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-lock-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-lock-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-markdown-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-markdown-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-members-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-members-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-mic-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-mic-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-muted-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-muted-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-pin-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-pin-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-qr-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-qr-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-react-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-react-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-reply-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-reply-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-send-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-send-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-server-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-server-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-shield-off-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-shield-off-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-shield-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-shield-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-shield-verified-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-shield-verified-symbolic.svg"),
    ),
    (
        "hicolor/scalable/actions/ward-shield-warning-symbolic.svg",
        include_str!("../resources/icons/hicolor/scalable/actions/ward-shield-warning-symbolic.svg"),
    ),
];

struct StyleState {
    base: Option<gtk::CssProvider>,
    dynamic: Option<gtk::CssProvider>,
    custom: Option<gtk::CssProvider>,
    last_dynamic_css: String,
    accent: String,
    scale: i64,
    font: String,
    code_font: String,
    spacing: String,
    shape: String,
    bubble_plain: String,
    bubble_omemo: String,
    bubble_pq: String,
}

impl Default for StyleState {
    fn default() -> Self {
        Self {
            base: None,
            dynamic: None,
            custom: None,
            last_dynamic_css: String::new(),
            accent: "system".to_string(),
            scale: 100,
            font: String::new(),
            code_font: String::new(),
            spacing: "normal".to_string(),
            shape: "circle".to_string(),
            bubble_plain: "#e01b24".to_string(),
            bubble_omemo: "#3a944a".to_string(),
            bubble_pq: "#3584e4".to_string(),
        }
    }
}

thread_local! {
    static STYLE_STATE: RefCell<StyleState> = RefCell::new(StyleState::default());
}

/// Locate or materialize Ward's icon theme directory so `ward-*-symbolic` and app icons always load.
pub fn ensure_icon_search_paths(paths: &WardPaths) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let theme = gtk::IconTheme::for_display(&display);

    let manifest_icons = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/icons");
    if manifest_icons.is_dir() {
        theme.add_search_path(&manifest_icons);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for rel in ["../share/icons", "../../data/icons", "icons"] {
            let cand = dir.join(rel);
            if cand.is_dir() {
                theme.add_search_path(&cand);
            }
        }
    }
    let cache_icons = paths.cache_dir.join("icons");
    materialize_icons(&cache_icons);
    theme.add_search_path(&cache_icons);
}

fn materialize_icons(root: &Path) {
    for (rel, content) in EMBEDDED_ICONS {
        let dest = root.join(rel);
        if !dest.exists() {
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&dest, content);
        }
    }
}

/// Install the embedded `style.css` and dynamic CSS provider on the default display.
pub fn install() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    STYLE_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.base.is_none() {
            let base = gtk::CssProvider::new();
            base.load_from_string(STYLE_CSS);
            gtk::style_context_add_provider_for_display(
                &display,
                &base,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            let dyn_prov = gtk::CssProvider::new();
            gtk::style_context_add_provider_for_display(
                &display,
                &dyn_prov,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
            st.base = Some(base);
            st.dynamic = Some(dyn_prov);
            st.last_dynamic_css.clear();
        }
    });
    apply_dynamic();
}

pub fn set_appearance(settings: &Settings) {
    STYLE_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.accent = settings.get_str("appearance.accent");
        st.scale = settings.get_i64("appearance.text_scale").clamp(50, 250);
        st.font = settings.get_str("appearance.message_font");
        st.code_font = settings.get_str("appearance.code_font");
        st.spacing = settings.get_str("appearance.line_spacing");
        st.shape = settings.get_str("appearance.avatar_shape");
        let bp = settings.get_str("appearance.bubble_color_plain");
        if !bp.is_empty() {
            st.bubble_plain = bp;
        }
        let bo = settings.get_str("appearance.bubble_color_omemo");
        if !bo.is_empty() {
            st.bubble_omemo = bo;
        }
        let bq = settings.get_str("appearance.bubble_color_pq");
        if !bq.is_empty() {
            st.bubble_pq = bq;
        }
    });
    apply_dynamic();

    let sm = adw::StyleManager::default();
    let target = match settings.get_str("appearance.style").as_str() {
        "light" => adw::ColorScheme::ForceLight,
        "dark" => adw::ColorScheme::ForceDark,
        _ => adw::ColorScheme::Default,
    };
    if sm.color_scheme() != target {
        sm.set_color_scheme(target);
    }
}

pub fn load_custom(paths: &WardPaths, enabled: bool) -> String {
    let Some(display) = gdk::Display::default() else {
        return String::new();
    };
    STYLE_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if let Some(prev) = st.custom.take() {
            gtk::style_context_remove_provider_for_display(&display, &prev);
        }
        let path = paths.custom_css_path();
        if !enabled || !path.is_file() {
            return String::new();
        }
        let prov = gtk::CssProvider::new();
        let err_msg = std::rc::Rc::new(RefCell::new(String::new()));
        let err_clone = err_msg.clone();
        let hid = prov.connect_parsing_error(move |_p, _sec, err| {
            let mut slot = err_clone.borrow_mut();
            if slot.is_empty() {
                *slot = err.message().to_string();
            }
        });
        prov.load_from_path(&path);
        prov.disconnect(hid);
        gtk::style_context_add_provider_for_display(
            &display,
            &prov,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
        st.custom = Some(prov);
        let msg = err_msg.borrow().clone();
        msg
    })
}

pub fn is_dark() -> bool {
    adw::StyleManager::default().is_dark()
}

fn apply_dynamic() {
    STYLE_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(dyn_prov) = st.dynamic.clone() else {
            return;
        };
        let mut css = Vec::new();
        if let Some((_, hex)) = ACCENT_COLORS.iter().find(|(k, _)| *k == st.accent) {
            css.push(format!(
                "@define-color accent_bg_color {hex}; @define-color accent_color {hex}; @define-color accent_fg_color #ffffff;"
            ));
        }
        if st.scale != 100 {
            let s = st.scale;
            let math_scale = ((s as f64) * 1.12).round() as i64;
            css.push(format!(
                ".message-text, .message-sender, .chat-row-title, .chat-row-preview, .composer-box textview, .composer-box .dim-label {{ font-size: {s}%; }}"
            ));
            css.push(format!(".message-math .math-body {{ font-size: {math_scale}%; }}"));
        }
        if !st.font.is_empty() {
            let f = st.font.replace('"', "");
            css.push(format!(".message-text {{ font-family: \"{f}\"; }}"));
        }
        if !st.code_font.is_empty() {
            let f = st.code_font.replace('"', "");
            css.push(format!(".message-code, .message-text .code {{ font-family: \"{f}\"; }}"));
        }
        let lh = match st.spacing.as_str() {
            "compact" => 1.1,
            "relaxed" => 1.6,
            _ => 1.3,
        };
        css.push(format!(".message-text {{ line-height: {lh:.2}; }}"));
        if st.shape == "rounded" {
            css.push("avatar { border-radius: 22%; }".to_string());
        }
        for (cls, c) in [
            ("enc-plain", st.bubble_plain.as_str()),
            ("enc-omemo", st.bubble_omemo.as_str()),
            ("enc-pq", st.bubble_pq.as_str()),
        ] {
            css.push(format!(
                ".bubbles .message-row:not(.outgoing).{cls} .message-content {{ background-color: alpha({c}, 0.14); }}\n\
                 @keyframes bubble-fade-{cls} {{\n\
                   0% {{ background-color: alpha({c}, 0.36); }}\n\
                   100% {{ background-color: alpha(@window_fg_color, 0.09); }}\n\
                 }}\n\
                 @keyframes row-fade-{cls} {{\n\
                   0% {{ background-color: alpha({c}, 0.36); }}\n\
                   100% {{ background-color: transparent; }}\n\
                 }}\n\
                 .bubbles .message-row.outgoing.enc-flash.{cls} .message-content {{\n\
                   animation: bubble-fade-{cls} 2.5s ease-out forwards;\n\
                 }}\n\
                 .cozy .message-row.enc-flash.{cls},\n\
                 .compact .message-row.enc-flash.{cls} {{\n\
                   animation: row-fade-{cls} 2.5s ease-out forwards;\n\
                 }}\n\
                 .cozy .message-row.animate-enter.enc-flash.{cls},\n\
                 .compact .message-row.animate-enter.enc-flash.{cls} {{\n\
                   animation: msg-enter 220ms cubic-bezier(0.22, 1, 0.36, 1) both, row-fade-{cls} 2.5s ease-out forwards;\n\
                 }}\n\
                 button.send-button.{cls} {{ background-color: {c}; color: #ffffff; }}\n\
                 button.send-button.{cls}:hover {{ background-color: shade({c}, 1.08); color: #ffffff; }}\n\
                 button.send-button.{cls}:active {{ background-color: shade({c}, 0.92); color: #ffffff; }}\n\
                 button.send-button.{cls}:disabled {{ background-color: alpha({c}, 0.50); color: alpha(#ffffff, 0.78); }}"
            ));
        }
        let joined = css.join("\n");
        if joined != st.last_dynamic_css {
            st.last_dynamic_css = joined.clone();
            dyn_prov.load_from_string(&joined);
        }
    });
}
