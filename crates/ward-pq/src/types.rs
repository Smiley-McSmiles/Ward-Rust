use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::error::{PqError, PqResult};

pub const MLKEM1024_EK_LEN: usize = 1568;
pub const MLKEM1024_CT_LEN: usize = 1568;
pub const MLKEM_SEED_LEN: usize = 64;
pub const MLKEM_SS_LEN: usize = 32;

pub const MAX_SKIP: u32 = 1000;
pub const MAX_SKIPPED_CACHE: usize = 2000;
pub const MAX_PAST_PQ_KEYS: usize = 4;
pub const MAX_PREV_PREKEYS: usize = 4;
pub const MAX_SECONDARY_SESSIONS: usize = 4;
pub const SPQR_INTERVAL: u32 = 16;

pub fn b64_encode(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn b64_decode(s: &str) -> PqResult<Vec<u8>> {
    B64.decode(s.as_bytes())
        .map_err(|e| PqError::InvalidInput(format!("invalid base64: {e}")))
}

pub fn b64_decode_exact<const N: usize>(s: &str, label: &str) -> PqResult<[u8; N]> {
    let raw = b64_decode(s)?;
    raw.try_into()
        .map_err(|v: Vec<u8>| PqError::InvalidKey(format!("{label}: expected {N} bytes, got {}", v.len())))
}

/// Fixed-size secret byte array serialized as base64 in JSON and zeroized on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SecretBytes<const N: usize>(pub [u8; N]);

impl<const N: usize> core::fmt::Debug for SecretBytes<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SecretBytes<{N}>([REDACTED])")
    }
}

impl<const N: usize> Serialize for SecretBytes<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&b64_encode(&self.0))
    }
}

impl<'de, const N: usize> Deserialize<'de> for SecretBytes<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        let raw = B64
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)?;
        let arr: [u8; N] = raw
            .try_into()
            .map_err(|v: Vec<u8>| serde::de::Error::custom(format!("expected {N} bytes, got {}", v.len())))?;
        Ok(SecretBytes(arr))
    }
}

/// Arbitrary-length public byte array serialized as base64 in JSON.
#[derive(Clone, PartialEq, Eq, Debug, Zeroize)]
pub struct PubBytes(pub Vec<u8>);

impl Serialize for PubBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&b64_encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for PubBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        let raw = B64
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)?;
        Ok(PubBytes(raw))
    }
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct X25519KeyRecord {
    pub id: u32,
    pub sk: SecretBytes<32>,
    #[zeroize(skip)]
    pub pk: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct MlKemKeyRecord {
    pub id: u32,
    pub seed: SecretBytes<64>,
    pub ek: PubBytes,
    #[zeroize(skip)]
    pub sig: Vec<u8>,
}

/// Custom serde for fixed [u8; 32] / [u8; 64] public arrays as base64 strings.
pub mod b64_32 {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&b64_encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let str_val = String::deserialize(d)?;
        b64_decode_exact::<32>(&str_val, "32B field").map_err(serde::de::Error::custom)
    }
}

pub mod b64_opt_32 {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(arr) => s.serialize_some(&b64_encode(arr)),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 32]>, D::Error> {
        let opt: Option<String> = Option::deserialize(d)?;
        match opt {
            Some(str_val) => b64_decode_exact::<32>(&str_val, "opt 32B field")
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

pub mod b64_64 {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&b64_encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let str_val = String::deserialize(d)?;
        b64_decode_exact::<64>(&str_val, "64B field").map_err(serde::de::Error::custom)
    }
}

pub mod b64_vec {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Vec<u8>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&b64_encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let str_val = String::deserialize(d)?;
        b64_decode(&str_val).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SpkRecord {
    pub id: u32,
    pub sk: SecretBytes<32>,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub pk: [u8; 32],
    #[zeroize(skip)]
    #[serde(with = "b64_64")]
    pub sig: [u8; 64],
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PqPrekeyRecord {
    pub id: u32,
    pub seed: SecretBytes<64>,
    #[zeroize(skip)]
    pub ek: PubBytes,
    #[zeroize(skip)]
    #[serde(with = "b64_64")]
    pub sig: [u8; 64],
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct OpkRecord {
    pub id: u32,
    pub sk: SecretBytes<32>,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub pk: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct IdentityState {
    pub version: u32,
    pub device_id: u32,
    #[zeroize(skip)]
    pub own_jid: String,
    pub ik_ed_sk: SecretBytes<32>,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub ik_ed_pk: [u8; 32],
    pub ik_x_sk: SecretBytes<32>,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub ik_x_pk: [u8; 32],
    #[zeroize(skip)]
    #[serde(with = "b64_64")]
    pub ik_bind_sig: [u8; 64],
    #[zeroize(skip)]
    pub fingerprint: String,
    pub spk: SpkRecord,
    pub prev_spks: Vec<SpkRecord>,
    pub pqspk: PqPrekeyRecord,
    pub prev_pqspks: Vec<PqPrekeyRecord>,
    pub opks: Vec<OpkRecord>,
    pub pqopks: Vec<PqPrekeyRecord>,
    pub next_spk_id: u32,
    pub next_pqspk_id: u32,
    pub next_opk_id: u32,
    pub next_pqopk_id: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublicOpk {
    pub id: u32,
    pub pk: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublicPqopk {
    pub id: u32,
    pub ek: String,
    pub sig: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublicBundle {
    pub device_id: u32,
    pub ik_ed: String,
    pub ik_x: String,
    pub ik_bind_sig: String,
    pub fingerprint: String,
    pub spk_id: u32,
    pub spk: String,
    pub spks: String,
    pub pqspk_id: u32,
    pub pqspk: String,
    pub pqspks: String,
    pub opks: Vec<PublicOpk>,
    pub pqopks: Vec<PublicPqopk>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PendingPqxdh {
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub ek_a_pk: [u8; 32],
    pub spk_id: u32,
    pub opk_id: Option<u32>,
    pub pq_key_id: u32,
    pub is_pqopk: bool,
    #[zeroize(skip)]
    pub pq_ct: PubBytes,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct PqEpochSecret {
    pub epoch_id: u32,
    pub seed: SecretBytes<64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct CachedSpqrCt {
    pub pq_target_id: u32,
    #[zeroize(skip)]
    pub pq_ct: PubBytes,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SkippedKeyEntry {
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub dh_pub: [u8; 32],
    pub n: u32,
    pub mk: SecretBytes<32>,
    pub nonce: SecretBytes<12>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct RatchetCoreState {
    #[zeroize(skip)]
    pub peer_jid: String,
    pub peer_device_id: u32,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub peer_ik_ed: [u8; 32],
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub peer_ik_x: [u8; 32],
    #[zeroize(skip)]
    pub peer_fingerprint: String,
    pub rk: SecretBytes<32>,
    pub ck_s: Option<SecretBytes<32>>,
    pub ck_r: Option<SecretBytes<32>>,
    pub dhs_sk: SecretBytes<32>,
    #[zeroize(skip)]
    #[serde(with = "b64_32")]
    pub dhs_pk: [u8; 32],
    #[zeroize(skip)]
    #[serde(with = "b64_opt_32")]
    pub dhr: Option<[u8; 32]>,
    pub ns: u32,
    pub nr: u32,
    pub pn: u32,
    pub needs_send_ratchet: bool,
    pub pending_pqxdh: Option<PendingPqxdh>,
    /// For responder: tracks the initiator's EK_A + sha256(pq_ct) so additional initial PQXDH messages route here.
    #[zeroize(skip)]
    #[serde(with = "b64_opt_32")]
    pub initial_pqxdh_ek: Option<[u8; 32]>,
    /// Own advertised SPQR ML-KEM-1024 keypair
    pub own_pq_epoch_id: u32,
    pub own_pq_seed: SecretBytes<64>,
    #[zeroize(skip)]
    pub own_pq_ek: PubBytes,
    pub past_pq_keys: Vec<PqEpochSecret>,
    /// Peer's advertised SPQR ML-KEM-1024 public key
    pub peer_pq_epoch_id: Option<u32>,
    #[zeroize(skip)]
    pub peer_pq_ek: Option<PubBytes>,
    pub last_encapsulated_pq_epoch: Option<u32>,
    pub msgs_since_last_spqr: u32,
    pub active_spqr_ct: Option<CachedSpqrCt>,
    pub skipped_keys: Vec<SkippedKeyEntry>,
    pub has_received: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SessionState {
    pub version: u32,
    pub primary: RatchetCoreState,
    pub secondary: Vec<RatchetCoreState>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TargetInput {
    pub jid: String,
    pub device_id: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct InitIdentityOutput {
    pub identity_state: IdentityState,
    pub bundle: PublicBundle,
}

#[derive(Clone, Debug, Serialize)]
pub struct RotatePrekeysOutput {
    pub identity_state: IdentityState,
    pub bundle: PublicBundle,
    pub changed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExportBundleOutput {
    pub bundle: PublicBundle,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifyBundleOutput {
    pub valid: bool,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InitSessionOutput {
    pub session_state: SessionState,
    pub peer_fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EncryptedEnvelopeOut {
    pub jid: String,
    pub device_id: u32,
    pub kex: String,
    pub envelope_b64: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EncryptOutput {
    pub payload_b64: Option<String>,
    pub envelopes: Vec<EncryptedEnvelopeOut>,
    pub updated_sessions: std::collections::BTreeMap<String, SessionState>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DecryptOutput {
    pub plaintext_b64: Option<String>,
    pub identity_state: IdentityState,
    pub session_state: SessionState,
    pub sender_fingerprint: String,
    pub pqxdh_used: bool,
    pub spqr_ratchet_used: bool,
    pub consumed_opk_id: Option<u32>,
    pub consumed_pqopk_id: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FingerprintOutput {
    pub fingerprint: String,
}
