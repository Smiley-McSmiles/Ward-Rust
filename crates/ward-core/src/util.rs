//! Shared utility functions (mirrors `ward/util.py` + `ward-storage::util`).

pub use ward_storage::util::{
    bare_jid, clamp, domain_part, first_line, human_size, localpart, now_ms, now_secs,
    random_id, random_resource, read_json_or_default, resource_part, valid_bare_jid,
    write_bytes_atomic, write_json_atomic,
};

use std::path::Path;

/// Return `now_ms()` as `i64`.
#[inline]
pub fn timestamp_ms() -> i64 {
    now_ms()
}

/// Return current Unix timestamp in whole seconds.
#[inline]
pub fn timestamp_secs() -> i64 {
    now_ms() / 1000
}

/// Generate a hex string of `n_bytes` random bytes.
pub fn random_hex(n_bytes: usize) -> String {
    let mut buf = vec![0u8; n_bytes];
    let _ = getrandom::fill(&mut buf);
    hex::encode(buf)
}

/// Check if a path is safely inside `base_dir` (canonicalized prefix check).
pub fn is_under_dir(path: &Path, base_dir: &Path) -> bool {
    let Ok(real_base) = std::fs::canonicalize(base_dir) else {
        return false;
    };
    let Ok(real_path) = std::fs::canonicalize(path) else {
        return false;
    };
    real_path.starts_with(&real_base) && real_path != real_base
}
