//! Cryptographic primitives for OMEMO 2 (XEP-0384) and Legacy OMEMO (0.3 / Signal v3):
//! - XEdDSA signing and verification via `curve25519-dalek` Montgomery <-> Edwards conversion
//! - X25519 Diffie-Hellman with contributory check
//! - HKDF-SHA-256, HMAC-SHA-256, AES-256-CBC (PKCS#7), AES-128-GCM
//! - Wire-compatible Signal Protobuf v3 (`SignalMessage` / `PreKeySignalMessage`)
//!   and OMEMO 2 v4 (`OMEMOMessage` / `OMEMOAuthenticatedMessage` / `OMEMOKeyExchange`) codecs.

use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use aes_gcm::{
    Aes128Gcm, Nonce as GcmNonce,
    aead::{Aead as _, KeyInit as _},
};
use curve25519_dalek::{
    constants::ED25519_BASEPOINT_POINT,
    edwards::{CompressedEdwardsY, EdwardsPoint},
    montgomery::MontgomeryPoint,
    scalar::Scalar,
};
use ed25519_dalek::VerifyingKey;
use getrandom::SysRng;
use hkdf::Hkdf;
use hmac::{Hmac, Mac as _};
use rand_core::{Rng, UnwrapErr};
use sha2::{Digest, Sha256, Sha512};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};
use zeroize::Zeroize;

use crate::{OmemoError, Result};

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

pub const SIGNAL_V3_VERSION_BYTE: u8 = 0x33; // (3 << 4) | 3
pub const SIGNAL_V3_MAC_LEN: usize = 8;
pub const OMEMO2_MAC_LEN: usize = 16;

pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    let mut rng = UnwrapErr(SysRng);
    rng.fill_bytes(&mut buf);
    Ok(buf)
}

/// Generate a positive 31-bit device ID in `1..=i32::MAX`.
pub fn random_device_id() -> Result<u32> {
    loop {
        let bytes = random_bytes::<4>()?;
        let id = u32::from_be_bytes(bytes) & 0x7FFF_FFFF;
        if id != 0 {
            return Ok(id);
        }
    }
}

/// Clamp a 32-byte X25519 private scalar per RFC 7748.
pub fn clamp_x25519_secret(mut sk: [u8; 32]) -> [u8; 32] {
    sk[0] &= 248;
    sk[31] &= 127;
    sk[31] |= 64;
    sk
}

/// Generate a clamped X25519 secret key and its Montgomery public key.
pub fn generate_x25519_keypair() -> Result<([u8; 32], [u8; 32])> {
    let sk_bytes = clamp_x25519_secret(random_bytes::<32>()?);
    let secret = StaticSecret::from(sk_bytes);
    let pk = X25519PublicKey::from(&secret).to_bytes();
    Ok((sk_bytes, pk))
}

/// Perform X25519 Diffie-Hellman and reject non-contributory outputs.
pub fn x25519_dh(sk_bytes: &[u8; 32], pk_bytes: &[u8; 32]) -> Result<[u8; 32]> {
    let sk = StaticSecret::from(*sk_bytes);
    let pk = X25519PublicKey::from(*pk_bytes);
    let shared = sk.diffie_hellman(&pk);
    if !shared.was_contributory() {
        return Err(OmemoError::InvalidKey("non-contributory X25519 DH output".into()));
    }
    Ok(shared.to_bytes())
}

/// Reject non-canonical Ed25519 y-coordinates (`y >= 2^255 - 19`, RFC 8032 §5.1.3).
pub fn is_canonical_ed25519_y(ed_pk: &[u8; 32]) -> bool {
    !((ed_pk[31] & 0x7F) == 0x7F && ed_pk[1..31].iter().all(|&b| b == 0xFF) && ed_pk[0] >= 0xED)
}

/// Convert a 32-byte Ed25519 public key to its Curve25519 Montgomery u-coordinate.
pub fn ed25519_pub_to_curve25519_pub(ed_pk: &[u8; 32]) -> Result<[u8; 32]> {
    if !is_canonical_ed25519_y(ed_pk) {
        return Err(OmemoError::InvalidKey("non-canonical Ed25519 public key".into()));
    }
    let _vk = VerifyingKey::from_bytes(ed_pk)
        .map_err(|e| OmemoError::InvalidKey(format!("invalid Ed25519 public key: {e}")))?;
    let point = CompressedEdwardsY(*ed_pk)
        .decompress()
        .ok_or_else(|| OmemoError::InvalidKey("cannot decompress Ed25519 point".into()))?;
    if point.is_small_order() {
        return Err(OmemoError::InvalidKey("small-order Ed25519 public key".into()));
    }
    let mont = point.to_montgomery().0;
    if mont == [0u8; 32] {
        return Err(OmemoError::InvalidKey("zero Montgomery point".into()));
    }
    Ok(mont)
}

/// Lift a Curve25519 Montgomery public key to an Ed25519 public key with the given sign bit (0 or 1).
pub fn curve25519_pub_to_ed25519_pub(mont_pk: &[u8; 32], sign_bit: u8) -> Result<[u8; 32]> {
    let point = MontgomeryPoint(*mont_pk)
        .to_edwards(sign_bit & 1)
        .ok_or_else(|| OmemoError::InvalidKey("Montgomery point not on Curve25519".into()))?;
    if point.is_small_order() {
        return Err(OmemoError::InvalidKey("small-order Curve25519 public key".into()));
    }
    Ok(point.compress().to_bytes())
}

/// XEdDSA `calculate_key_pair`: derive `(a, A_ed_bytes)` with sign bit 0 from a Curve25519 private key.
pub fn calculate_xeddsa_keypair(mont_priv: &[u8; 32]) -> Result<(Scalar, [u8; 32])> {
    let clamped = clamp_x25519_secret(*mont_priv);
    let k_scalar = Scalar::from_bytes_mod_order(clamped);
    let e_point = k_scalar * ED25519_BASEPOINT_POINT;
    if e_point.is_small_order() {
        return Err(OmemoError::InvalidKey("small-order private key".into()));
    }
    let e_bytes = e_point.compress().to_bytes();
    if (e_bytes[31] & 0x80) != 0 {
        let neg_a = -k_scalar;
        let neg_e_bytes = (-e_point).compress().to_bytes();
        Ok((neg_a, neg_e_bytes))
    } else {
        Ok((k_scalar, e_bytes))
    }
}

/// Generate an XEdDSA identity keypair: `(x25519_clamped_priv, ed25519_pub_sign0)`.
pub fn generate_xeddsa_identity() -> Result<([u8; 32], [u8; 32])> {
    let sk_bytes = clamp_x25519_secret(random_bytes::<32>()?);
    let (_a, ed_pub) = calculate_xeddsa_keypair(&sk_bytes)?;
    Ok((sk_bytes, ed_pub))
}

/// Sign `msg` using XEdDSA with the given 32-byte Curve25519 private key.
pub fn xeddsa_sign(mont_priv: &[u8; 32], msg: &[u8]) -> Result<[u8; 64]> {
    let (mut a, a_pub) = calculate_xeddsa_keypair(mont_priv)?;
    let mut z = random_bytes::<64>()?;

    // prefix = 0xFE followed by 31 bytes of 0xFF (XEdDSA spec section 2.2)
    let mut prefix = [0xFFu8; 32];
    prefix[0] = 0xFE;

    let mut hasher_r = Sha512::new();
    hasher_r.update(prefix);
    let mut a_bytes = a.to_bytes();
    hasher_r.update(a_bytes);
    hasher_r.update(msg);
    hasher_r.update(z);
    let r_digest: [u8; 64] = hasher_r.finalize().into();
    z.zeroize();

    let r = Scalar::from_bytes_mod_order_wide(&r_digest);
    let r_point = (r * ED25519_BASEPOINT_POINT).compress().to_bytes();

    let mut hasher_h = Sha512::new();
    hasher_h.update(r_point);
    hasher_h.update(a_pub);
    hasher_h.update(msg);
    let h_digest: [u8; 64] = hasher_h.finalize().into();
    let h = Scalar::from_bytes_mod_order_wide(&h_digest);

    let s = r + h * a;
    a.zeroize();
    a_bytes.zeroize();

    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r_point);
    sig[32..].copy_from_slice(&s.to_bytes());
    Ok(sig)
}

/// Verify an XEdDSA / Ed25519 signature against a 32-byte Ed25519 public key.
pub fn xeddsa_verify_ed25519(ed_pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<()> {
    if !is_canonical_ed25519_y(ed_pk) {
        return Err(OmemoError::InvalidKey("non-canonical Ed25519 public key".into()));
    }
    let point_a = CompressedEdwardsY(*ed_pk)
        .decompress()
        .ok_or_else(|| OmemoError::InvalidKey("invalid Ed25519 public key".into()))?;
    if point_a.is_small_order() {
        return Err(OmemoError::InvalidKey("small-order Ed25519 public key".into()));
    }

    let r_bytes: [u8; 32] = sig[..32]
        .try_into()
        .map_err(|_| OmemoError::Crypto("invalid signature length".into()))?;
    let s_bytes: [u8; 32] = sig[32..]
        .try_into()
        .map_err(|_| OmemoError::Crypto("invalid signature length".into()))?;

    let s_opt = Scalar::from_canonical_bytes(s_bytes);
    if bool::from(s_opt.is_none()) {
        return Err(OmemoError::Crypto("non-canonical XEdDSA s scalar".into()));
    }
    let s = s_opt.unwrap();

    let mut hasher = Sha512::new();
    hasher.update(r_bytes);
    hasher.update(ed_pk);
    hasher.update(msg);
    let h_digest: [u8; 64] = hasher.finalize().into();
    let h = Scalar::from_bytes_mod_order_wide(&h_digest);

    let r_check = EdwardsPoint::vartime_double_scalar_mul_basepoint(&(-h), &point_a, &s);
    if r_check.compress().to_bytes() != r_bytes {
        return Err(OmemoError::Crypto("XEdDSA signature verification failed".into()));
    }
    Ok(())
}

/// Verify an XEdDSA or Signal `curve25519_sign` signature against a 32-byte Curve25519
/// Montgomery public key.
///
/// Signal's legacy `curve25519_sign` (used by libsignal, oldmemo, Conversations, Gajim)
/// packs the Edwards sign bit into bit 7 of `sig[63]`, whereas XEdDSA fixes the sign bit
/// to 0 (so `sig[63] & 0x80 == 0`). Extracting `(sig[63] & 0x80) >> 7` and clearing bit 7
/// of `sig[63]` verifies both schemes cleanly.
pub fn xeddsa_verify_montgomery(mont_pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<()> {
    let sign_bit = (sig[63] & 0x80) >> 7;
    let mut clean_sig = *sig;
    clean_sig[63] &= 0x7F;
    let ed_pk = curve25519_pub_to_ed25519_pub(mont_pk, sign_bit)?;
    xeddsa_verify_ed25519(&ed_pk, msg, &clean_sig)
}

/// Encode a 32-byte Curve25519 Montgomery public key into Signal's 33-byte `0x05 || pk` format.
pub fn encode_signal_pubkey(mont_pk: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.push(0x05);
    out.extend_from_slice(mont_pk);
    out
}

/// Decode a 33-byte `0x05 || pk` (or raw 32-byte) Curve25519 Montgomery public key.
pub fn decode_signal_pubkey(bytes: &[u8]) -> Result<[u8; 32]> {
    match bytes.len() {
        33 if bytes[0] == 0x05 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes[1..33]);
            Ok(out)
        }
        32 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(bytes);
            Ok(out)
        }
        _ => Err(OmemoError::InvalidKey(format!(
            "unexpected Curve25519 key length {}",
            bytes.len()
        ))),
    }
}

pub fn hkdf_sha256(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) -> Result<()> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    hk.expand(info, out)
        .map_err(|_| OmemoError::Crypto("HKDF-SHA-256 expand failed".into()))
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key)
        .map_err(|_| OmemoError::Crypto("HMAC-SHA-256 init failed".into()))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

pub fn hmac_sha256_verify_prefix(key: &[u8], data: &[u8], expected_prefix: &[u8]) -> Result<()> {
    if expected_prefix.is_empty() || expected_prefix.len() > 32 {
        return Err(OmemoError::Crypto("invalid MAC length".into()));
    }
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key)
        .map_err(|_| OmemoError::Crypto("HMAC-SHA-256 init failed".into()))?;
    mac.update(data);
    mac.verify_truncated_left(expected_prefix)
        .map_err(|_| OmemoError::Crypto("MAC verification failed".into()))
}

pub fn aes_256_cbc_encrypt(key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>> {
    let enc = Aes256CbcEnc::new(key.into(), iv.into());
    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    let ct_len = enc
        .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
        .map_err(|_| OmemoError::Crypto("AES-256-CBC padding failed".into()))?
        .len();
    buf.truncate(ct_len);
    Ok(buf)
}

pub fn aes_256_cbc_decrypt(key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let dec = Aes256CbcDec::new(key.into(), iv.into());
    let mut buf = ciphertext.to_vec();
    let pt_len = dec
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(|_| OmemoError::Crypto("AES-256-CBC decryption/padding failed".into()))?
        .len();
    buf.truncate(pt_len);
    Ok(buf)
}

pub fn aes_128_gcm_encrypt(key: &[u8; 16], iv: &[u8; 12], plaintext: &[u8]) -> Result<(Vec<u8>, [u8; 16])> {
    let cipher = Aes128Gcm::new_from_slice(key)
        .map_err(|e| OmemoError::Crypto(format!("AES-128-GCM init failed: {e}")))?;
    let nonce = GcmNonce::from(*iv);
    let mut ct_and_tag = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| OmemoError::Crypto(format!("AES-128-GCM encrypt failed: {e}")))?;
    if ct_and_tag.len() < 16 {
        return Err(OmemoError::Crypto("short AES-128-GCM output".into()));
    }
    let tag_start = ct_and_tag.len() - 16;
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&ct_and_tag[tag_start..]);
    ct_and_tag.truncate(tag_start);
    Ok((ct_and_tag, tag))
}

pub fn aes_128_gcm_decrypt(
    key: &[u8; 16],
    iv: &[u8; 12],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>> {
    let cipher = Aes128Gcm::new_from_slice(key)
        .map_err(|e| OmemoError::Crypto(format!("AES-128-GCM init failed: {e}")))?;
    let nonce = GcmNonce::from(*iv);
    let mut combined = Vec::with_capacity(ciphertext.len() + 16);
    combined.extend_from_slice(ciphertext);
    combined.extend_from_slice(tag);
    cipher
        .decrypt(&nonce, combined.as_ref())
        .map_err(|_| OmemoError::Crypto("AES-128-GCM authentication failed".into()))
}

// =========================================================================
// Minimal Wire Protobuf Codec (Signal v3 + OMEMO 2 v4)
// =========================================================================

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
            out.push(b);
        } else {
            out.push(b);
            break;
        }
    }
}

fn decode_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        if *pos >= buf.len() {
            return Err(OmemoError::Crypto("truncated protobuf varint".into()));
        }
        let b = buf[*pos];
        *pos += 1;
        if shift >= 64 || (shift == 63 && b > 1) {
            return Err(OmemoError::Crypto("protobuf varint overflow".into()));
        }
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

fn encode_tag_varint(field: u32, val: u64, out: &mut Vec<u8>) {
    encode_varint((field as u64) << 3, out);
    encode_varint(val, out);
}

fn encode_tag_bytes(field: u32, val: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field as u64) << 3) | 2, out);
    encode_varint(val.len() as u64, out);
    out.extend_from_slice(val);
}

fn skip_field(wire_type: u64, buf: &[u8], pos: &mut usize) -> Result<()> {
    match wire_type {
        0 => {
            decode_varint(buf, pos)?;
            Ok(())
        }
        1 => {
            if pos.checked_add(8).is_none_or(|end| end > buf.len()) {
                return Err(OmemoError::Crypto("truncated 64-bit protobuf field".into()));
            }
            *pos += 8;
            Ok(())
        }
        2 => {
            let len = usize::try_from(decode_varint(buf, pos)?)
                .map_err(|_| OmemoError::Crypto("protobuf bytes length overflow".into()))?;
            let end = pos
                .checked_add(len)
                .ok_or_else(|| OmemoError::Crypto("protobuf bytes length overflow".into()))?;
            if end > buf.len() {
                return Err(OmemoError::Crypto("truncated bytes protobuf field".into()));
            }
            *pos = end;
            Ok(())
        }
        5 => {
            if pos.checked_add(4).is_none_or(|end| end > buf.len()) {
                return Err(OmemoError::Crypto("truncated 32-bit protobuf field".into()));
            }
            *pos += 4;
            Ok(())
        }
        _ => Err(OmemoError::Crypto(format!("unsupported protobuf wire type {wire_type}"))),
    }
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let len = usize::try_from(decode_varint(buf, pos)?)
        .map_err(|_| OmemoError::Crypto("protobuf length-delimited field overflow".into()))?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| OmemoError::Crypto("protobuf length-delimited field overflow".into()))?;
    if end > buf.len() {
        return Err(OmemoError::Crypto("truncated protobuf length-delimited field".into()));
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

// --- OMEMO 2 (v4) Protobuf Messages ---

/// `OMEMOMessage` (XEP-0384):
/// - 1: `n` (uint32)
/// - 2: `pn` (uint32)
/// - 3: `dh_pub` (bytes, 32-byte Curve25519)
/// - 4: `ciphertext` (optional bytes)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmemoMessageProto {
    pub n: u32,
    pub pn: u32,
    pub dh_pub: [u8; 32],
    pub ciphertext: Vec<u8>,
}

impl OmemoMessageProto {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + self.ciphertext.len());
        encode_tag_varint(1, self.n as u64, &mut out);
        encode_tag_varint(2, self.pn as u64, &mut out);
        encode_tag_bytes(3, &self.dh_pub, &mut out);
        if !self.ciphertext.is_empty() {
            encode_tag_bytes(4, &self.ciphertext, &mut out);
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut n = None;
        let mut pn = None;
        let mut dh_pub: Option<[u8; 32]> = None;
        let mut ciphertext = Vec::new();
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field = (tag >> 3) as u32;
            let wt = tag & 7;
            match (field, wt) {
                (1, 0) => n = Some(decode_varint(buf, &mut pos)? as u32),
                (2, 0) => pn = Some(decode_varint(buf, &mut pos)? as u32),
                (3, 2) => {
                    let b = read_bytes(buf, &mut pos)?;
                    let arr: [u8; 32] = b
                        .try_into()
                        .map_err(|_| OmemoError::InvalidKey("OMEMOMessage.dh_pub must be 32 bytes".into()))?;
                    dh_pub = Some(arr);
                }
                (4, 2) => {
                    ciphertext = read_bytes(buf, &mut pos)?.to_vec();
                }
                _ => skip_field(wt, buf, &mut pos)?,
            }
        }
        Ok(Self {
            n: n.ok_or_else(|| OmemoError::Crypto("OMEMOMessage missing n".into()))?,
            pn: pn.ok_or_else(|| OmemoError::Crypto("OMEMOMessage missing pn".into()))?,
            dh_pub: dh_pub.ok_or_else(|| OmemoError::Crypto("OMEMOMessage missing dh_pub".into()))?,
            ciphertext,
        })
    }
}

/// `OMEMOAuthenticatedMessage` (XEP-0384):
/// - 1: `mac` (bytes, 16-byte truncated HMAC-SHA-256)
/// - 2: `message` (bytes, serialized `OMEMOMessage`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmemoAuthenticatedMessageProto {
    pub mac: Vec<u8>,
    pub message: Vec<u8>,
}

impl OmemoAuthenticatedMessageProto {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.mac.len() + self.message.len() + 8);
        encode_tag_bytes(1, &self.mac, &mut out);
        encode_tag_bytes(2, &self.message, &mut out);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut mac = None;
        let mut message = None;
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field = (tag >> 3) as u32;
            let wt = tag & 7;
            match (field, wt) {
                (1, 2) => mac = Some(read_bytes(buf, &mut pos)?.to_vec()),
                (2, 2) => message = Some(read_bytes(buf, &mut pos)?.to_vec()),
                _ => skip_field(wt, buf, &mut pos)?,
            }
        }
        Ok(Self {
            mac: mac.ok_or_else(|| OmemoError::Crypto("OMEMOAuthenticatedMessage missing mac".into()))?,
            message: message
                .ok_or_else(|| OmemoError::Crypto("OMEMOAuthenticatedMessage missing message".into()))?,
        })
    }
}

/// `OMEMOKeyExchange` (XEP-0384):
/// - 1: `pk_id` (uint32)
/// - 2: `spk_id` (uint32)
/// - 3: `ik` (bytes, 32-byte Ed25519)
/// - 4: `ek` (bytes, 32-byte Curve25519)
/// - 5: `message` (embedded `OMEMOAuthenticatedMessage`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmemoKeyExchangeProto {
    pub pk_id: u32,
    pub spk_id: u32,
    pub ik: [u8; 32],
    pub ek: [u8; 32],
    pub message: OmemoAuthenticatedMessageProto,
}

impl OmemoKeyExchangeProto {
    pub fn encode(&self) -> Vec<u8> {
        let inner = self.message.encode();
        let mut out = Vec::with_capacity(80 + inner.len());
        encode_tag_varint(1, self.pk_id as u64, &mut out);
        encode_tag_varint(2, self.spk_id as u64, &mut out);
        encode_tag_bytes(3, &self.ik, &mut out);
        encode_tag_bytes(4, &self.ek, &mut out);
        encode_tag_bytes(5, &inner, &mut out);
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut pk_id = None;
        let mut spk_id = None;
        let mut ik: Option<[u8; 32]> = None;
        let mut ek: Option<[u8; 32]> = None;
        let mut message = None;
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field = (tag >> 3) as u32;
            let wt = tag & 7;
            match (field, wt) {
                (1, 0) => pk_id = Some(decode_varint(buf, &mut pos)? as u32),
                (2, 0) => spk_id = Some(decode_varint(buf, &mut pos)? as u32),
                (3, 2) => {
                    let b = read_bytes(buf, &mut pos)?;
                    ik = Some(
                        b.try_into()
                            .map_err(|_| OmemoError::InvalidKey("OMEMOKeyExchange.ik must be 32 bytes".into()))?,
                    );
                }
                (4, 2) => {
                    let b = read_bytes(buf, &mut pos)?;
                    ek = Some(
                        b.try_into()
                            .map_err(|_| OmemoError::InvalidKey("OMEMOKeyExchange.ek must be 32 bytes".into()))?,
                    );
                }
                (5, 2) => {
                    let b = read_bytes(buf, &mut pos)?;
                    message = Some(OmemoAuthenticatedMessageProto::decode(b)?);
                }
                _ => skip_field(wt, buf, &mut pos)?,
            }
        }
        Ok(Self {
            pk_id: pk_id.ok_or_else(|| OmemoError::Crypto("OMEMOKeyExchange missing pk_id".into()))?,
            spk_id: spk_id.ok_or_else(|| OmemoError::Crypto("OMEMOKeyExchange missing spk_id".into()))?,
            ik: ik.ok_or_else(|| OmemoError::Crypto("OMEMOKeyExchange missing ik".into()))?,
            ek: ek.ok_or_else(|| OmemoError::Crypto("OMEMOKeyExchange missing ek".into()))?,
            message: message.ok_or_else(|| OmemoError::Crypto("OMEMOKeyExchange missing message".into()))?,
        })
    }
}

// --- Legacy OMEMO 0.3 (Signal v3) Protobuf Messages ---

/// `SignalMessage` (WhisperTextProtocol v3):
/// Wire format: `[0x33] || protobuf(ratchetKey=1, counter=2, previousCounter=3, ciphertext=4) || mac[..8]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalMessageProto {
    pub ratchet_key: Vec<u8>,
    pub counter: u32,
    pub previous_counter: u32,
    pub ciphertext: Vec<u8>,
}

impl SignalMessageProto {
    pub fn encode_body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + self.ciphertext.len());
        encode_tag_bytes(1, &self.ratchet_key, &mut out);
        encode_tag_varint(2, self.counter as u64, &mut out);
        encode_tag_varint(3, self.previous_counter as u64, &mut out);
        encode_tag_bytes(4, &self.ciphertext, &mut out);
        out
    }

    pub fn encode_with_mac(
        &self,
        mac_key: &[u8; 32],
        sender_ik_33: &[u8],
        receiver_ik_33: &[u8],
    ) -> Result<Vec<u8>> {
        let body = self.encode_body();
        let mut mac_input = Vec::with_capacity(sender_ik_33.len() + receiver_ik_33.len() + 1 + body.len());
        mac_input.extend_from_slice(sender_ik_33);
        mac_input.extend_from_slice(receiver_ik_33);
        mac_input.push(SIGNAL_V3_VERSION_BYTE);
        mac_input.extend_from_slice(&body);
        let full_mac = hmac_sha256(mac_key, &mac_input)?;

        let mut wire = Vec::with_capacity(1 + body.len() + SIGNAL_V3_MAC_LEN);
        wire.push(SIGNAL_V3_VERSION_BYTE);
        wire.extend_from_slice(&body);
        wire.extend_from_slice(&full_mac[..SIGNAL_V3_MAC_LEN]);
        Ok(wire)
    }

    /// Split a wire `SignalMessage` into `(serialized_body_with_version, parsed_fields, mac8)`.
    pub fn decode_wire(wire: &[u8]) -> Result<(&[u8], Self, [u8; SIGNAL_V3_MAC_LEN])> {
        if wire.len() < 1 + SIGNAL_V3_MAC_LEN + 2 {
            return Err(OmemoError::Crypto("truncated SignalMessage".into()));
        }
        if wire[0] != SIGNAL_V3_VERSION_BYTE {
            return Err(OmemoError::Crypto(format!(
                "unsupported SignalMessage version byte 0x{:02x}",
                wire[0]
            )));
        }
        let split = wire.len() - SIGNAL_V3_MAC_LEN;
        let signed_part = &wire[..split];
        let body = &wire[1..split];
        let mut mac8 = [0u8; SIGNAL_V3_MAC_LEN];
        mac8.copy_from_slice(&wire[split..]);

        let parsed = Self::decode_body(body)?;
        Ok((signed_part, parsed, mac8))
    }

    pub fn decode_body(buf: &[u8]) -> Result<Self> {
        let mut ratchet_key = None;
        let mut counter = None;
        let mut previous_counter = 0u32;
        let mut ciphertext = None;
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field = (tag >> 3) as u32;
            let wt = tag & 7;
            match (field, wt) {
                (1, 2) => ratchet_key = Some(read_bytes(buf, &mut pos)?.to_vec()),
                (2, 0) => counter = Some(decode_varint(buf, &mut pos)? as u32),
                (3, 0) => previous_counter = decode_varint(buf, &mut pos)? as u32,
                (4, 2) => ciphertext = Some(read_bytes(buf, &mut pos)?.to_vec()),
                _ => skip_field(wt, buf, &mut pos)?,
            }
        }
        Ok(Self {
            ratchet_key: ratchet_key
                .ok_or_else(|| OmemoError::Crypto("SignalMessage missing ratchetKey".into()))?,
            counter: counter.ok_or_else(|| OmemoError::Crypto("SignalMessage missing counter".into()))?,
            previous_counter,
            ciphertext: ciphertext
                .ok_or_else(|| OmemoError::Crypto("SignalMessage missing ciphertext".into()))?,
        })
    }
}

/// `PreKeySignalMessage` (WhisperTextProtocol v3):
/// Wire format: `[0x33] || protobuf(preKeyId=1, baseKey=2, identityKey=3, message=4, registrationId=5, signedPreKeyId=6)`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreKeySignalMessageProto {
    pub registration_id: u32,
    pub prekey_id: Option<u32>,
    pub signed_prekey_id: u32,
    pub base_key: Vec<u8>,
    pub identity_key: Vec<u8>,
    pub message: Vec<u8>,
}

impl PreKeySignalMessageProto {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96 + self.message.len());
        out.push(SIGNAL_V3_VERSION_BYTE);
        encode_tag_varint(5, self.registration_id as u64, &mut out);
        if let Some(pk_id) = self.prekey_id {
            encode_tag_varint(1, pk_id as u64, &mut out);
        }
        encode_tag_varint(6, self.signed_prekey_id as u64, &mut out);
        encode_tag_bytes(2, &self.base_key, &mut out);
        encode_tag_bytes(3, &self.identity_key, &mut out);
        encode_tag_bytes(4, &self.message, &mut out);
        out
    }

    pub fn decode(wire: &[u8]) -> Result<Self> {
        if wire.len() < 2 {
            return Err(OmemoError::Crypto("truncated PreKeySignalMessage".into()));
        }
        if wire[0] != SIGNAL_V3_VERSION_BYTE {
            return Err(OmemoError::Crypto(format!(
                "unsupported PreKeySignalMessage version byte 0x{:02x}",
                wire[0]
            )));
        }
        let buf = &wire[1..];
        let mut registration_id = 0u32;
        let mut prekey_id = None;
        let mut signed_prekey_id = None;
        let mut base_key = None;
        let mut identity_key = None;
        let mut message = None;
        let mut pos = 0;
        while pos < buf.len() {
            let tag = decode_varint(buf, &mut pos)?;
            let field = (tag >> 3) as u32;
            let wt = tag & 7;
            match (field, wt) {
                (1, 0) => prekey_id = Some(decode_varint(buf, &mut pos)? as u32),
                (2, 2) => base_key = Some(read_bytes(buf, &mut pos)?.to_vec()),
                (3, 2) => identity_key = Some(read_bytes(buf, &mut pos)?.to_vec()),
                (4, 2) => message = Some(read_bytes(buf, &mut pos)?.to_vec()),
                (5, 0) => registration_id = decode_varint(buf, &mut pos)? as u32,
                (6, 0) => signed_prekey_id = Some(decode_varint(buf, &mut pos)? as u32),
                _ => skip_field(wt, buf, &mut pos)?,
            }
        }
        Ok(Self {
            registration_id,
            prekey_id,
            signed_prekey_id: signed_prekey_id
                .ok_or_else(|| OmemoError::Crypto("PreKeySignalMessage missing signedPreKeyId".into()))?,
            base_key: base_key
                .ok_or_else(|| OmemoError::Crypto("PreKeySignalMessage missing baseKey".into()))?,
            identity_key: identity_key
                .ok_or_else(|| OmemoError::Crypto("PreKeySignalMessage missing identityKey".into()))?,
            message: message
                .ok_or_else(|| OmemoError::Crypto("PreKeySignalMessage missing message".into()))?,
        })
    }
}
