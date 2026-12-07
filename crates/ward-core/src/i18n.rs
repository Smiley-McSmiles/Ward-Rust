//! Internationalization passthrough helpers (mirrors `ward/i18n.py`).

/// Translate a singular string (currently passthrough; gettext hook point).
#[inline]
pub fn tr(s: &str) -> String {
    s.to_string()
}

/// Mark a string for translation without translating immediately.
#[inline]
pub const fn ntr(s: &str) -> &str {
    s
}

/// Format plural string (currently English singular/plural).
#[inline]
pub fn ngettext(singular: &str, plural: &str, n: u64) -> String {
    if n == 1 {
        singular.to_string()
    } else {
        plural.to_string()
    }
}
