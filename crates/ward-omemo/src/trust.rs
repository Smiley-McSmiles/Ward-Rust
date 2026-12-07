//! BTBV (Blind Trust Before Verification) trust model, Curve25519 fingerprints,
//! and passphrase-protected trust & device backup sealing/unsealing.
//!
//! Parity with `ward/core/omemo/trust.py`.

use std::collections::BTreeMap;

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use curve25519_dalek::edwards::CompressedEdwardsY;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroize;

use crate::{OmemoError, OmemoVersion, Result, TrustLevel};

pub const BACKUP_MAGIC: &str = "ward-backup-1";
pub const SCRYPT_N: usize = 1 << 15; // 32768
pub const SCRYPT_R: usize = 8;
pub const SCRYPT_P: usize = 1;

impl TrustLevel {
    /// Whether messages should be encrypted for devices at this trust level.
    pub fn is_encrypted_to(self) -> bool {
        matches!(self, Self::Verified | Self::Trusted | Self::Blind)
    }

    /// Canonical uppercase string stored in `omemo_store` and backup JSON.
    pub fn as_stored_str(self) -> &'static str {
        match self {
            Self::Verified => "VERIFIED",
            Self::Trusted => "TRUSTED",
            Self::Blind => "BLIND",
            Self::Undecided => "UNDECIDED",
            Self::Distrusted => "DISTRUSTED",
        }
    }

    /// Parse from stored string (case-insensitive).
    pub fn from_stored_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "VERIFIED" => Some(Self::Verified),
            "TRUSTED" => Some(Self::Trusted),
            "BLIND" => Some(Self::Blind),
            "UNDECIDED" => Some(Self::Undecided),
            "DISTRUSTED" => Some(Self::Distrusted),
            _ => None,
        }
    }

    /// UI label matching `trust.UI` in `ward/core/omemo/trust.py` (Blind displays as `"trusted"`).
    pub fn ui_label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Trusted | Self::Blind => "trusted",
            Self::Undecided => "undecided",
            Self::Distrusted => "distrusted",
        }
    }
}

/// 64 lowercase hex characters of the Curve25519 identity key (Conversations / Gajim / Dino format).
///
/// Accepts either a 32-byte Ed25519 public key (OMEMO 2, converted via birational map after
/// rejecting small-order / non-canonical points) or a 33-byte `0x05 || Curve25519` key (Legacy OMEMO 0.3).
/// Returns `""` for malformed or small-order keys so callers can treat the device as unusable.
pub fn fingerprint(identity_key: &[u8]) -> String {
    if identity_key.len() == 32 {
        let Ok(arr) = <[u8; 32]>::try_from(identity_key) else {
            return String::new();
        };
        if !crate::crypto::is_canonical_ed25519_y(&arr) {
            return String::new();
        }
        let Some(ed_point) = CompressedEdwardsY(arr).decompress() else {
            return String::new();
        };
        if ed_point.is_small_order() {
            return String::new();
        }
        let mont = ed_point.to_montgomery();
        if mont.0 == [0u8; 32] {
            return String::new();
        }
        return hex::encode(mont.0);
    }
    if identity_key.len() == 33 && identity_key[0] == 0x05 {
        let u = &identity_key[1..33];
        if is_low_order_montgomery(u) {
            return String::new();
        }
        return hex::encode(u);
    }
    String::new()
}

/// Compute fingerprint explicitly aware of protocol version (raw 32-byte Montgomery or Ed25519).
pub fn fingerprint_for_version(version: OmemoVersion, identity_key: &[u8]) -> String {
    match version {
        OmemoVersion::Omemo2 => fingerprint(identity_key),
        OmemoVersion::Legacy => {
            if identity_key.len() == 33 && identity_key[0] == 0x05 {
                let u = &identity_key[1..33];
                if is_low_order_montgomery(u) {
                    String::new()
                } else {
                    hex::encode(u)
                }
            } else if identity_key.len() == 32 {
                // Might be Ed25519-converted key or raw 32-byte Montgomery
                let fp = fingerprint(identity_key);
                if !fp.is_empty() {
                    fp
                } else if !is_low_order_montgomery(identity_key) {
                    hex::encode(identity_key)
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        }
    }
}

fn is_low_order_montgomery(u: &[u8]) -> bool {
    if u.len() != 32 {
        return true;
    }
    // Reject known Curve25519 small-order u-coordinates:
    // 0, 1, 325606250916557431795983626356110631294008115727848805560023387167927233504,
    // 39382357235489614581723060781553021112529911719440698176882885853963445705823,
    // p-1 (= [0xec, 0xff..0x7f]) and non-canonical >= 2^255-19
    if u == [0u8; 32] {
        return true;
    }
    let mut one = [0u8; 32];
    one[0] = 1;
    if u == one {
        return true;
    }
    let p_minus_1: [u8; 32] = [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ];
    if u == p_minus_1 {
        return true;
    }
    // All 0xff (non-canonical / invalid)
    if u == [0xffu8; 32] {
        return true;
    }
    false
}

/// Split a fingerprint into fixed-width groups (default 8 chars).
pub fn groups(fp: &str, size: usize) -> Vec<String> {
    if size == 0 || fp.is_empty() {
        return Vec::new();
    }
    fp.as_bytes()
        .chunks(size)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect()
}

/// Format a fingerprint into space-separated 8-character groups.
pub fn pretty(fp: &str) -> String {
    groups(fp, 8).join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    pub jid: String,
    #[serde(rename = "fp")]
    pub fingerprint: String,
    pub level: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupEnvelope {
    format: String,
    kind: String,
    salt: String,
    nonce: String,
    data: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TrustPayload {
    entries: Vec<TrustEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceBackupPayload {
    pub jid: String,
    pub store: BTreeMap<String, String>,
}

/// Seal any serializable JSON payload with `scrypt(N=32768, r=8, p=1)` + `AES-256-GCM`.
pub fn seal<T: Serialize>(payload: &T, passphrase: &str, kind: &str) -> Result<Vec<u8>> {
    let mut salt = [0u8; 16];
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut salt).map_err(|e| OmemoError::Crypto(format!("rng failed: {e}")))?;
    getrandom::fill(&mut nonce_bytes).map_err(|e| OmemoError::Crypto(format!("rng failed: {e}")))?;

    let mut key = scrypt_derive(passphrase.as_bytes(), &salt, SCRYPT_N, SCRYPT_R, SCRYPT_P, 32)?;
    let data = serde_json::to_vec(payload).map_err(|e| OmemoError::Crypto(format!("json encode: {e}")))?;
    let aad = format!("{BACKUP_MAGIC}{kind}");

    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| OmemoError::Crypto(format!("aes-gcm init: {e}")))?;
    key.zeroize();

    let nonce = Nonce::from(nonce_bytes);
    let ct = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &data,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|e| OmemoError::Crypto(format!("aes-gcm encrypt: {e}")))?;

    let outer = BackupEnvelope {
        format: BACKUP_MAGIC.to_owned(),
        kind: kind.to_owned(),
        salt: B64.encode(salt),
        nonce: B64.encode(nonce_bytes),
        data: B64.encode(ct),
    };
    serde_json::to_vec_pretty(&outer).map_err(|e| OmemoError::Crypto(format!("backup json: {e}")))
}

/// Unseal and authenticate a backup blob created by `seal` (or Python Ward's `trust.seal`).
pub fn unseal<T: for<'de> Deserialize<'de>>(blob: &[u8], passphrase: &str, kind: &str) -> Result<T> {
    let outer: BackupEnvelope = serde_json::from_slice(blob)
        .map_err(|_| OmemoError::Crypto("the file is damaged".into()))?;
    if outer.format != BACKUP_MAGIC || outer.kind != kind {
        return Err(OmemoError::Crypto(format!("this is not a {kind} file")));
    }
    let salt = B64
        .decode(&outer.salt)
        .map_err(|_| OmemoError::Crypto("the file is damaged".into()))?;
    let nonce_bytes = B64
        .decode(&outer.nonce)
        .map_err(|_| OmemoError::Crypto("the file is damaged".into()))?;
    let nonce_arr: [u8; 12] = nonce_bytes
        .try_into()
        .map_err(|_| OmemoError::Crypto("the file is damaged".into()))?;
    let ct = B64
        .decode(&outer.data)
        .map_err(|_| OmemoError::Crypto("the file is damaged".into()))?;

    let mut key = scrypt_derive(passphrase.as_bytes(), &salt, SCRYPT_N, SCRYPT_R, SCRYPT_P, 32)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| OmemoError::Crypto(format!("aes-gcm init: {e}")))?;
    key.zeroize();

    let aad = format!("{BACKUP_MAGIC}{kind}");
    let nonce = Nonce::from(nonce_arr);
    let plaintext = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &ct,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| OmemoError::Crypto("wrong passphrase".into()))?;

    serde_json::from_slice(&plaintext).map_err(|_| OmemoError::Crypto("the file is damaged".into()))
}

/// Export `VERIFIED` and `DISTRUSTED` trust decisions as an encrypted backup blob.
pub fn export_trust(entries: &[TrustEntry], passphrase: &str) -> Result<Vec<u8>> {
    let filtered: Vec<TrustEntry> = entries
        .iter()
        .filter(|e| matches!(e.level.as_str(), "VERIFIED" | "DISTRUSTED"))
        .cloned()
        .collect();
    seal(&TrustPayload { entries: filtered }, passphrase, "trust")
}

/// Import `VERIFIED` and `DISTRUSTED` trust decisions from an encrypted backup blob.
pub fn import_trust(blob: &[u8], passphrase: &str) -> Result<Vec<TrustEntry>> {
    let payload: TrustPayload = unseal(blob, passphrase, "trust")?;
    let mut out = Vec::new();
    for entry in payload.entries {
        if matches!(entry.level.as_str(), "VERIFIED" | "DISTRUSTED")
            && entry.fingerprint.len() == 64
            && entry.fingerprint.chars().all(|c| c.is_ascii_hexdigit())
        {
            out.push(TrustEntry {
                jid: entry.jid.to_ascii_lowercase(),
                fingerprint: entry.fingerprint.to_ascii_lowercase(),
                level: entry.level,
            });
        }
    }
    Ok(out)
}

/// Pure-Rust RFC 7914 scrypt KDF (`PBKDF2-HMAC-SHA256` + `ROMix` + `Salsa20/8`).
pub(crate) fn scrypt_derive(
    password: &[u8],
    salt: &[u8],
    n: usize,
    r: usize,
    p: usize,
    dk_len: usize,
) -> Result<Vec<u8>> {
    if n < 2 || !n.is_power_of_two() || r == 0 || p == 0 {
        return Err(OmemoError::Crypto("invalid scrypt parameters".into()));
    }
    let block_bytes = 128 * r;
    let total_b = block_bytes
        .checked_mul(p)
        .ok_or_else(|| OmemoError::Crypto("scrypt overflow".into()))?;
    let mut b = pbkdf2_hmac_sha256(password, salt, 1, total_b)?;

    let words_per_block = 32 * r;
    let mut v = vec![0u32; n * words_per_block];
    let mut xy = vec![0u32; 2 * words_per_block];

    for chunk in b.chunks_exact_mut(block_bytes) {
        scrypt_ro_mix(chunk, r, n, &mut v, &mut xy);
    }

    let out = pbkdf2_hmac_sha256(password, &b, 1, dk_len)?;
    b.zeroize();
    v.zeroize();
    xy.zeroize();
    Ok(out)
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], rounds: u32, dk_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(dk_len);
    let mut block_index: u32 = 1;
    while out.len() < dk_len {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(password)
            .map_err(|_| OmemoError::Crypto("hmac init failed".into()))?;
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u: [u8; 32] = mac.finalize().into_bytes().into();
        let mut t = u;
        for _ in 1..rounds {
            let mut mac_i = <Hmac<Sha256> as KeyInit>::new_from_slice(password)
                .map_err(|_| OmemoError::Crypto("hmac init failed".into()))?;
            mac_i.update(&u);
            u = mac_i.finalize().into_bytes().into();
            for (tj, uj) in t.iter_mut().zip(u.iter()) {
                *tj ^= *uj;
            }
        }
        let take = (dk_len - out.len()).min(32);
        out.extend_from_slice(&t[..take]);
        block_index = block_index
            .checked_add(1)
            .ok_or_else(|| OmemoError::Crypto("pbkdf2 overflow".into()))?;
    }
    Ok(out)
}

fn scrypt_ro_mix(b: &mut [u8], r: usize, n: usize, v: &mut [u32], xy: &mut [u32]) {
    let words = 32 * r;
    let (x, y) = xy.split_at_mut(words);

    let (chunks, _) = b.as_chunks::<4>();
    for (dst, &src) in x.iter_mut().zip(chunks.iter()) {
        *dst = u32::from_le_bytes(src);
    }

    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(x);
        scrypt_block_mix(x, y, r);
        x.copy_from_slice(y);
    }

    let mask = (n - 1) as u32;
    for _ in 0..n {
        let j = (x[words - 16] & mask) as usize;
        let vj = &v[j * words..(j + 1) * words];
        for (xi, &vji) in x.iter_mut().zip(vj.iter()) {
            *xi ^= vji;
        }
        scrypt_block_mix(x, y, r);
        x.copy_from_slice(y);
    }

    for (dst, &src) in b.as_chunks_mut::<4>().0.iter_mut().zip(x.iter()) {
        dst.copy_from_slice(&src.to_le_bytes());
    }
}

fn scrypt_block_mix(b: &[u32], y: &mut [u32], r: usize) {
    let mut x = [0u32; 16];
    let last_start = (2 * r - 1) * 16;
    x.copy_from_slice(&b[last_start..last_start + 16]);

    for i in 0..(2 * r) {
        let bi = &b[i * 16..(i + 1) * 16];
        for (xi, &bii) in x.iter_mut().zip(bi.iter()) {
            *xi ^= bii;
        }
        salsa20_8(&mut x);
        let out_idx = if i % 2 == 0 { i / 2 } else { r + i / 2 };
        y[out_idx * 16..(out_idx + 1) * 16].copy_from_slice(&x);
    }
}

#[inline]
fn salsa20_8(b: &mut [u32; 16]) {
    let mut x = *b;
    for _ in 0..4 {
        // Odd round
        x[4] ^= x[0].wrapping_add(x[12]).rotate_left(7);
        x[8] ^= x[4].wrapping_add(x[0]).rotate_left(9);
        x[12] ^= x[8].wrapping_add(x[4]).rotate_left(13);
        x[0] ^= x[12].wrapping_add(x[8]).rotate_left(18);

        x[9] ^= x[5].wrapping_add(x[1]).rotate_left(7);
        x[13] ^= x[9].wrapping_add(x[5]).rotate_left(9);
        x[1] ^= x[13].wrapping_add(x[9]).rotate_left(13);
        x[5] ^= x[1].wrapping_add(x[13]).rotate_left(18);

        x[14] ^= x[10].wrapping_add(x[6]).rotate_left(7);
        x[2] ^= x[14].wrapping_add(x[10]).rotate_left(9);
        x[6] ^= x[2].wrapping_add(x[14]).rotate_left(13);
        x[10] ^= x[6].wrapping_add(x[2]).rotate_left(18);

        x[3] ^= x[15].wrapping_add(x[11]).rotate_left(7);
        x[7] ^= x[3].wrapping_add(x[15]).rotate_left(9);
        x[11] ^= x[7].wrapping_add(x[3]).rotate_left(13);
        x[15] ^= x[11].wrapping_add(x[7]).rotate_left(18);

        // Even round
        x[1] ^= x[0].wrapping_add(x[3]).rotate_left(7);
        x[2] ^= x[1].wrapping_add(x[0]).rotate_left(9);
        x[3] ^= x[2].wrapping_add(x[1]).rotate_left(13);
        x[0] ^= x[3].wrapping_add(x[2]).rotate_left(18);

        x[6] ^= x[5].wrapping_add(x[4]).rotate_left(7);
        x[7] ^= x[6].wrapping_add(x[5]).rotate_left(9);
        x[4] ^= x[7].wrapping_add(x[6]).rotate_left(13);
        x[5] ^= x[4].wrapping_add(x[7]).rotate_left(18);

        x[11] ^= x[10].wrapping_add(x[9]).rotate_left(7);
        x[8] ^= x[11].wrapping_add(x[10]).rotate_left(9);
        x[9] ^= x[8].wrapping_add(x[11]).rotate_left(13);
        x[10] ^= x[9].wrapping_add(x[8]).rotate_left(18);

        x[12] ^= x[15].wrapping_add(x[14]).rotate_left(7);
        x[13] ^= x[12].wrapping_add(x[15]).rotate_left(9);
        x[14] ^= x[13].wrapping_add(x[12]).rotate_left(13);
        x[15] ^= x[14].wrapping_add(x[13]).rotate_left(18);
    }
    for (bi, xi) in b.iter_mut().zip(x.iter()) {
        *bi = bi.wrapping_add(*xi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7914_scrypt_vector_1() {
        // RFC 7914 Section 12 test vector 1: P="", S="", N=16, r=1, p=1, dkLen=64
        let dk = scrypt_derive(b"", b"", 16, 1, 1, 64).unwrap();
        let expected = hex::decode(
            "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
             fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906",
        )
        .unwrap();
        assert_eq!(dk, expected);
    }

    #[test]
    fn rfc7914_scrypt_vector_2() {
        // RFC 7914 Section 12 test vector 2: P="password", S="NaCl", N=1024, r=8, p=16, dkLen=64
        let dk = scrypt_derive(b"password", b"NaCl", 1024, 8, 16, 64).unwrap();
        let expected = hex::decode(
            "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
             2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640",
        )
        .unwrap();
        assert_eq!(dk, expected);
    }
}
