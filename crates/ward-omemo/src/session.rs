//! High-level `OmemoManager` orchestrating OMEMO 2 (XEP-0384) and Legacy OMEMO (0.3),
//! X3DH session setup/replacement, Double Ratchet encryption/decryption, BTBV trust,
//! SCE envelopes, diagnostics, and encrypted trust/device backups.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as B64, URL_SAFE as B64_URL},
};

fn decode_ik_b64(s: &str) -> std::result::Result<Vec<u8>, base64::DecodeError> {
    B64_URL.decode(s).or_else(|_| B64.decode(s))
}
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use zeroize::Zeroize;

use crate::crypto::{
    OmemoKeyExchangeProto, PreKeySignalMessageProto, aes_128_gcm_decrypt, aes_128_gcm_encrypt,
    aes_256_cbc_decrypt, aes_256_cbc_encrypt, decode_signal_pubkey, ed25519_pub_to_curve25519_pub,
    encode_signal_pubkey, generate_x25519_keypair, generate_xeddsa_identity, hkdf_sha256,
    hmac_sha256, hmac_sha256_verify_prefix, random_bytes, random_device_id, xeddsa_sign,
    xeddsa_verify_ed25519, xeddsa_verify_montgomery,
};
use crate::ratchet::{
    DoubleRatchetSession, SESSION_VERSION_LEGACY, SESSION_VERSION_OMEMO2, X25519KeyPair,
};
use crate::sce::{self, SceEnvelope};
use crate::stanzas::DeviceListEntry;
use crate::store::{
    OmemoStore, bare_jid, key_device_field, key_device_list, key_double_ratchet, key_own,
    key_peer_bundle, key_session_device_ids, repair_device_lists, version_prefix,
};
use crate::trust::{self, DeviceBackupPayload, TrustEntry};
use crate::{
    DecryptedMessage, EncryptedEnvelope, EncryptedKeyElement, NS_OMEMO_LEGACY, NS_OMEMO2,
    OmemoError, OmemoVersion, PreKeyBundle, Result, TrustLevel,
};

pub const DEFAULT_PREKEY_COUNT: usize = 100;
const OMEMO2_TAG_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub jid: String,
    pub device_id: u32,
    pub fingerprint: String,
    pub label: Option<String>,
    pub trust: TrustLevel,
    pub active: bool,
    pub own: bool,
    pub this_device: bool,
    pub versions: Vec<OmemoVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmemoDiagnostics {
    pub own_jid: String,
    pub omemo2_device_id: Option<u32>,
    pub legacy_device_id: Option<u32>,
    pub omemo2_fingerprint: Option<String>,
    pub legacy_fingerprint: Option<String>,
    pub omemo2_session_count: usize,
    pub legacy_session_count: usize,
    pub total_session_count: usize,
    pub omemo2_prekey_count: usize,
    pub legacy_prekey_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignedPreKeyRecord {
    id: u32,
    priv_key: [u8; 32],
    pub_key: [u8; 32],
    sig: Vec<u8>,
}

impl Drop for SignedPreKeyRecord {
    fn drop(&mut self) {
        self.priv_key.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OwnIdentityState {
    own_jid: String,
    device_id: u32,
    ik_priv: [u8; 32],
    ik_pub: Vec<u8>,
    spk: SignedPreKeyRecord,
    prev_spk: Option<SignedPreKeyRecord>,
    prekeys: BTreeMap<u32, X25519KeyPair>,
    next_prekey_id: u32,
    label: Option<String>,
}

impl Drop for OwnIdentityState {
    fn drop(&mut self) {
        self.ik_priv.zeroize();
    }
}

/// Stateful OMEMO 2 + Legacy OMEMO 0.3 manager backed by any `OmemoStore`.
pub struct OmemoManager<S: OmemoStore> {
    store: S,
    btbv: bool,
    lock: Mutex<()>,
}

impl<S: OmemoStore> OmemoManager<S> {
    pub fn new(store: S) -> Self {
        Self::with_btbv(store, true)
    }

    pub fn with_btbv(store: S, btbv: bool) -> Self {
        Self {
            store,
            btbv,
            lock: Mutex::new(()),
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Initialize both OMEMO 2 and Legacy OMEMO identities (if not already present)
    /// and return the primary OMEMO 2 `PreKeyBundle`.
    pub fn init(&self, own_jid: &str) -> Result<PreKeyBundle> {
        let _guard = self.lock()?;
        let _ = repair_device_lists(&self.store);
        let bare = bare_jid(own_jid);
        let bundle2 = self.ensure_own_state_locked(&bare, OmemoVersion::Omemo2)?;
        let _bundle1 = self.ensure_own_state_locked(&bare, OmemoVersion::Legacy)?;
        Ok(self.state_to_bundle(OmemoVersion::Omemo2, &bundle2))
    }

    /// Initialize (or load) a specific OMEMO version and return its `PreKeyBundle`.
    pub fn init_version(&self, own_jid: &str, version: OmemoVersion) -> Result<PreKeyBundle> {
        let _guard = self.lock()?;
        let bare = bare_jid(own_jid);
        let state = self.ensure_own_state_locked(&bare, version)?;
        Ok(self.state_to_bundle(version, &state))
    }

    /// Return the current public `PreKeyBundle` for `version`.
    pub fn own_bundle(&self, version: OmemoVersion) -> Result<PreKeyBundle> {
        let _guard = self.lock()?;
        let state = self.load_own_state_locked(version)?;
        Ok(self.state_to_bundle(version, &state))
    }

    pub fn own_device_id(&self, version: OmemoVersion) -> Result<u32> {
        let _guard = self.lock()?;
        let state = self.load_own_state_locked(version)?;
        Ok(state.device_id)
    }

    pub fn own_fingerprint(&self, version: OmemoVersion) -> Result<String> {
        let _guard = self.lock()?;
        let state = self.load_own_state_locked(version)?;
        Ok(trust::fingerprint_for_version(version, &state.ik_pub))
    }

    pub fn set_own_label(&self, label: Option<&str>) -> Result<()> {
        let _guard = self.lock()?;
        let mut state = self.load_own_state_locked(OmemoVersion::Omemo2)?;
        state.label = label.map(str::to_owned).filter(|s| !s.is_empty());
        self.save_own_state_locked(OmemoVersion::Omemo2, &state)?;
        let bare = state.own_jid.clone();
        self.set_json(
            &key_device_field(&bare, state.device_id, "label"),
            &state.label,
        )
    }

    /// Rotate the signed prekey for `version`, keeping the previous SPK for in-flight handshakes.
    pub fn rotate_signed_prekey(&self, version: OmemoVersion) -> Result<PreKeyBundle> {
        let _guard = self.lock()?;
        let mut state = self.load_own_state_locked(version)?;
        let new_id = state.spk.id.wrapping_add(1).max(1);
        let (priv_key, pub_key) = generate_x25519_keypair()?;
        let sig = sign_spk(version, &state.ik_priv, &pub_key)?;
        state.prev_spk = Some(state.spk.clone());
        state.spk = SignedPreKeyRecord {
            id: new_id,
            priv_key,
            pub_key,
            sig,
        };
        self.save_own_state_locked(version, &state)?;
        Ok(self.state_to_bundle(version, &state))
    }

    /// Ensure at least `target_count` one-time prekeys exist for `version`.
    pub fn replenish_prekeys(&self, version: OmemoVersion, target_count: usize) -> Result<PreKeyBundle> {
        let _guard = self.lock()?;
        let mut state = self.load_own_state_locked(version)?;
        while state.prekeys.len() < target_count {
            let pid = state.next_prekey_id.max(1);
            state.next_prekey_id = pid.wrapping_add(1).max(1);
            let (priv_key, pub_key) = generate_x25519_keypair()?;
            state
                .prekeys
                .insert(pid, X25519KeyPair { priv_key, pub_key });
        }
        self.save_own_state_locked(version, &state)?;
        Ok(self.state_to_bundle(version, &state))
    }

    /// Update the known device list for `jid` from PEP for `version`.
    pub fn update_device_list(
        &self,
        jid: &str,
        version: OmemoVersion,
        entries: &[DeviceListEntry],
    ) -> Result<()> {
        let _guard = self.lock()?;
        let bare = bare_jid(jid);
        let ns_str = namespace_for_version(version);

        let mut list: Vec<u32> = self
            .get_json(&key_device_list(&bare))?
            .unwrap_or_default();
        let incoming_ids: BTreeSet<u32> = entries.iter().map(|e| e.id).collect();

        // Mark previously active devices for this namespace that disappeared as inactive.
        for &did in &list {
            if !incoming_ids.contains(&did) {
                let mut namespaces: Vec<String> = self
                    .get_json(&key_device_field(&bare, did, "namespaces"))?
                    .unwrap_or_default();
                let had_ns = namespaces.iter().any(|n| n == ns_str);
                namespaces.retain(|n| n != ns_str);
                self.set_json(&key_device_field(&bare, did, "namespaces"), &namespaces)?;
                let mut active_map = self.get_active_map_locked(&bare, did)?;
                if had_ns || active_map.contains_key(ns_str) {
                    active_map.insert(ns_str.to_owned(), false);
                }
                self.set_json(&key_device_field(&bare, did, "active"), &active_map)?;
            }
        }

        for entry in entries {
            if !list.contains(&entry.id) {
                list.push(entry.id);
            }
            let mut active_map = self.get_active_map_locked(&bare, entry.id)?;
            active_map.insert(ns_str.to_owned(), true);
            self.set_json(&key_device_field(&bare, entry.id, "active"), &active_map)?;
            if version == OmemoVersion::Omemo2 {
                self.set_json(&key_device_field(&bare, entry.id, "label"), &entry.label)?;
            } else if self
                .store
                .get(&key_device_field(&bare, entry.id, "label"))?
                .is_none()
            {
                self.set_json(
                    &key_device_field(&bare, entry.id, "label"),
                    &Option::<String>::None,
                )?;
            }
            let mut namespaces: Vec<String> = self
                .get_json(&key_device_field(&bare, entry.id, "namespaces"))?
                .unwrap_or_default();
            if !namespaces.iter().any(|n| n == ns_str) {
                namespaces.push(ns_str.to_owned());
                self.set_json(&key_device_field(&bare, entry.id, "namespaces"), &namespaces)?;
            }
            if self
                .get_json::<String>(&key_device_field(&bare, entry.id, "trust"))?
                .is_none()
            {
                let initial = self.initial_trust_for_device_locked(&bare, entry.id)?;
                self.set_json(
                    &key_device_field(&bare, entry.id, "trust"),
                    &initial.as_stored_str(),
                )?;
            }
        }
        self.set_json(&key_device_list(&bare), &list)
    }

    /// Verify and store a peer's `PreKeyBundle`, updating device metadata and BTBV trust.
    pub fn process_bundle(&self, jid: &str, bundle: PreKeyBundle) -> Result<()> {
        let _guard = self.lock()?;
        let bare = bare_jid(jid);
        verify_bundle(&bundle)?;

        let fp = trust::fingerprint_for_version(bundle.version, &bundle.identity_key);
        if fp.is_empty() {
            return Err(OmemoError::InvalidKey("bundle has unusable identity key".into()));
        }

        // Check for identity key change on this device ID by comparing canonical
        // Curve25519 fingerprints (a dual-stack OMEMO 2 + Legacy device has a 32-byte
        // Ed25519 key in OMEMO 2 and a 33-byte 0x05||Curve25519 key in Legacy that
        // map to the same canonical fingerprint).
        if let Some(prev_b64) =
            self.get_json::<String>(&key_device_field(&bare, bundle.device_id, "identity_key"))?
            && let Ok(prev_bytes) = decode_ik_b64(&prev_b64)
        {
            let prev_fp = trust::fingerprint(&prev_bytes);
            if !prev_fp.is_empty() && prev_fp != fp {
                warn!(
                    jid = %bare,
                    device_id = bundle.device_id,
                    "identity key changed for device; resetting session and trust"
                );
                self.store
                    .delete(&key_double_ratchet(bundle.version, &bare, bundle.device_id))?;
                let reset_trust = self.initial_trust_for_device_locked(&bare, bundle.device_id)?;
                self.set_json(
                    &key_device_field(&bare, bundle.device_id, "trust"),
                    &reset_trust.as_stored_str(),
                )?;
            }
        }

        self.register_device_locked(
            &bare,
            bundle.device_id,
            bundle.version,
            &bundle.identity_key,
            None,
        )?;
        self.set_json(
            &key_peer_bundle(bundle.version, &bare, bundle.device_id),
            &bundle,
        )
    }

    pub fn has_session(&self, jid: &str, device_id: u32, version: OmemoVersion) -> bool {
        let Ok(_guard) = self.lock() else {
            return false;
        };
        let bare = bare_jid(jid);
        self.store
            .get(&key_double_ratchet(version, &bare, device_id))
            .ok()
            .flatten()
            .is_some()
    }

    pub fn has_session_or_bundle(&self, jid: &str, device_id: u32, version: OmemoVersion) -> bool {
        let Ok(_guard) = self.lock() else {
            return false;
        };
        let bare = bare_jid(jid);
        let has_dr = self
            .store
            .get(&key_double_ratchet(version, &bare, device_id))
            .ok()
            .flatten()
            .is_some();
        if has_dr {
            return true;
        }
        self.store
            .get(&key_peer_bundle(version, &bare, device_id))
            .ok()
            .flatten()
            .is_some()
    }

    pub fn set_trust(&self, jid: &str, device_id: u32, trust_level: TrustLevel) -> Result<()> {
        let _guard = self.lock()?;
        let bare = bare_jid(jid);
        let mut list: Vec<u32> = self
            .get_json(&key_device_list(&bare))?
            .unwrap_or_default();
        if !list.contains(&device_id) {
            list.push(device_id);
            self.set_json(&key_device_list(&bare), &list)?;
        }
        if self
            .store
            .get(&key_device_field(&bare, device_id, "active"))?
            .is_none()
        {
            let active_map: BTreeMap<String, bool> = BTreeMap::new();
            self.set_json(&key_device_field(&bare, device_id, "active"), &active_map)?;
        }
        if self
            .store
            .get(&key_device_field(&bare, device_id, "label"))?
            .is_none()
        {
            self.set_json(
                &key_device_field(&bare, device_id, "label"),
                &Option::<String>::None,
            )?;
        }
        self.set_json(
            &key_device_field(&bare, device_id, "trust"),
            &trust_level.as_stored_str(),
        )
    }

    pub fn list_devices(&self, jid: &str) -> Result<Vec<DeviceInfo>> {
        let _guard = self.lock()?;
        let bare = bare_jid(jid);
        let own2 = self.load_own_state_locked(OmemoVersion::Omemo2).ok();
        let own1 = self.load_own_state_locked(OmemoVersion::Legacy).ok();
        let own_jid = own2
            .as_ref()
            .or(own1.as_ref())
            .map(|s| s.own_jid.clone())
            .unwrap_or_default();
        let own2_id = own2.as_ref().map(|s| s.device_id);
        let own1_id = own1.as_ref().map(|s| s.device_id);

        let mut list: Vec<u32> = self
            .get_json(&key_device_list(&bare))?
            .unwrap_or_default();
        list.sort_unstable();

        let mut out = Vec::with_capacity(list.len());
        for did in list {
            let active = self.is_device_active_locked(&bare, did)?;
            let label = self
                .get_json::<Option<String>>(&key_device_field(&bare, did, "label"))?
                .flatten();
            let trust_lvl = self.get_trust_locked(&bare, did)?;
            let ns_list: Vec<String> = self
                .get_json(&key_device_field(&bare, did, "namespaces"))?
                .unwrap_or_default();
            let mut versions = Vec::new();
            if ns_list.iter().any(|n| n == NS_OMEMO2) {
                versions.push(OmemoVersion::Omemo2);
            }
            if ns_list.iter().any(|n| n == NS_OMEMO_LEGACY) {
                versions.push(OmemoVersion::Legacy);
            }

            let fp = match self
                .get_json::<String>(&key_device_field(&bare, did, "identity_key"))?
                .and_then(|b64| decode_ik_b64(&b64).ok())
            {
                Some(ik) => trust::fingerprint(&ik),
                None => String::new(),
            };

            let is_own = !own_jid.is_empty() && bare == own_jid;
            let this_device = is_own && (Some(did) == own2_id || Some(did) == own1_id);
            out.push(DeviceInfo {
                jid: bare.clone(),
                device_id: did,
                fingerprint: fp,
                label,
                trust: trust_lvl,
                active,
                own: is_own,
                this_device,
                versions,
            });
        }
        Ok(out)
    }

    /// Encrypt `plaintext` for `recipients` using `version`.
    pub fn encrypt(
        &self,
        recipients: &[(&str, u32)],
        version: OmemoVersion,
        plaintext: &[u8],
    ) -> Result<EncryptedEnvelope> {
        self.encrypt_inner(recipients, version, Some(plaintext))
    }

    /// Build an empty key-exchange message (`kex=true` / `prekey=true`, no payload) for session healing.
    pub fn encrypt_empty(
        &self,
        recipients: &[(&str, u32)],
        version: OmemoVersion,
    ) -> Result<EncryptedEnvelope> {
        self.encrypt_inner(recipients, version, None)
    }

    /// Delete any existing session for `(jid, device_id)` and initiate a fresh empty X3DH key-exchange.
    pub fn replace_session(
        &self,
        jid: &str,
        device_id: u32,
        version: OmemoVersion,
    ) -> Result<EncryptedEnvelope> {
        let bare = bare_jid(jid);
        {
            let _guard = self.lock()?;
            self.store
                .delete(&key_double_ratchet(version, &bare, device_id))?;
        }
        self.encrypt_empty(&[(&bare, device_id)], version)
    }

    fn encrypt_inner(
        &self,
        recipients: &[(&str, u32)],
        version: OmemoVersion,
        plaintext: Option<&[u8]>,
    ) -> Result<EncryptedEnvelope> {
        let _guard = self.lock()?;
        if recipients.is_empty() {
            return Err(OmemoError::Crypto("no recipients specified".into()));
        }
        let own = self.load_own_state_locked(version)?;

        let (ratchet_pt, iv_out, payload_out) = match (version, plaintext) {
            (OmemoVersion::Omemo2, Some(pt)) => {
                let mut payload_key = random_bytes::<32>()?;
                let mut okm = [0u8; 80];
                hkdf_sha256(&[0u8; 32], &payload_key, b"OMEMO Payload", &mut okm)?;
                let mut enc_key = [0u8; 32];
                let mut auth_key = [0u8; 32];
                let mut iv = [0u8; 16];
                enc_key.copy_from_slice(&okm[..32]);
                auth_key.copy_from_slice(&okm[32..64]);
                iv.copy_from_slice(&okm[64..80]);
                okm.zeroize();

                let ct = aes_256_cbc_encrypt(&enc_key, &iv, pt)?;
                enc_key.zeroize();
                iv.zeroize();

                let full_mac = hmac_sha256(&auth_key, &ct)?;
                auth_key.zeroize();

                let mut key_and_tag = Vec::with_capacity(32 + OMEMO2_TAG_LEN);
                key_and_tag.extend_from_slice(&payload_key);
                key_and_tag.extend_from_slice(&full_mac[..OMEMO2_TAG_LEN]);
                payload_key.zeroize();

                (key_and_tag, None, Some(ct))
            }
            (OmemoVersion::Omemo2, None) => (vec![0u8; 32], None, None),
            (OmemoVersion::Legacy, Some(pt)) => {
                let mut aes_key = random_bytes::<16>()?;
                let iv = random_bytes::<12>()?;
                let (ct, tag) = aes_128_gcm_encrypt(&aes_key, &iv, pt)?;

                let mut key_and_tag = Vec::with_capacity(32);
                key_and_tag.extend_from_slice(&aes_key);
                key_and_tag.extend_from_slice(&tag);
                aes_key.zeroize();

                (key_and_tag, Some(iv.to_vec()), Some(ct))
            }
            (OmemoVersion::Legacy, None) => (vec![0u8; 32], None, None),
        };

        let mut grouped: BTreeMap<String, Vec<EncryptedKeyElement>> = BTreeMap::new();
        let mut first_untrusted: Option<(String, u32)> = None;

        for &(raw_jid, did) in recipients {
            let bare = bare_jid(raw_jid);
            if bare == own.own_jid && did == own.device_id {
                continue;
            }
            let trust_lvl = self.get_trust_locked(&bare, did)?;
            if !trust_lvl.is_encrypted_to() {
                if first_untrusted.is_none() {
                    first_untrusted = Some((bare, did));
                }
                continue;
            }
            if let Some(ik_b64) =
                self.get_json::<String>(&key_device_field(&bare, did, "identity_key"))?
                && let Ok(ik_bytes) = decode_ik_b64(&ik_b64)
                    && trust::fingerprint_for_version(version, &ik_bytes).is_empty() {
                        if first_untrusted.is_none() {
                            first_untrusted = Some((bare, did));
                        }
                        continue;
                    }

            let mut session = self.load_or_init_session_locked(&own, version, &bare, did)?;
            let (is_kex, wire_key) = session.encrypt(&ratchet_pt)?;
            self.save_session_locked(version, &bare, did, &session)?;

            grouped.entry(bare).or_default().push(EncryptedKeyElement {
                rid: did,
                prekey: is_kex,
                payload: wire_key,
            });
        }

        if grouped.is_empty() {
            if let Some((jid, device_id)) = first_untrusted {
                return Err(OmemoError::UntrustedDevice { jid, device_id });
            }
            return Err(OmemoError::NoSession {
                jid: bare_jid(recipients[0].0),
                device_id: recipients[0].1,
            });
        }

        Ok(EncryptedEnvelope {
            version,
            sender_device_id: own.device_id,
            keys: grouped.into_iter().collect(),
            iv: iv_out,
            payload: payload_out,
        })
    }

    /// Decrypt an incoming `EncryptedEnvelope` from `sender_jid`.
    pub fn decrypt(&self, sender_jid: &str, env: &EncryptedEnvelope) -> Result<DecryptedMessage> {
        let _guard = self.lock()?;
        let bare_sender = bare_jid(sender_jid);
        let mut own = self.load_own_state_locked(env.version)?;

        let key_el = env
            .keys
            .iter()
            .flat_map(|(_jid, elems)| elems.iter())
            .find(|el| el.rid == own.device_id)
            .ok_or(OmemoError::NotForThisDevice)?;

        let existing_trust = self.get_trust_locked(&bare_sender, env.sender_device_id)?;
        if existing_trust == TrustLevel::Distrusted {
            return Err(OmemoError::UntrustedDevice {
                jid: bare_sender,
                device_id: env.sender_device_id,
            });
        }

        let (ratchet_pt, sender_ik) = match env.version {
            OmemoVersion::Omemo2 => {
                if key_el.prekey {
                    let kex = OmemoKeyExchangeProto::decode(&key_el.payload)?;
                    let existing = self.load_session_locked(
                        OmemoVersion::Omemo2,
                        &bare_sender,
                        env.sender_device_id,
                    )?;
                    if let Some(mut sess) = existing {
                        if sess.initial_ek == Some(kex.ek)
                            && sess.version == SESSION_VERSION_OMEMO2
                            && sess.remote_ik == kex.ik.to_vec()
                        {
                            let inner_wire = kex.message.encode();
                            let pt = sess.decrypt_omemo2_auth(&inner_wire)?;
                            self.save_session_locked(
                                OmemoVersion::Omemo2,
                                &bare_sender,
                                env.sender_device_id,
                                &sess,
                            )?;
                            (pt, kex.ik.to_vec())
                        } else {
                            self.decrypt_new_omemo2_kex(
                                &mut own,
                                &bare_sender,
                                env.sender_device_id,
                                &kex,
                            )?
                        }
                    } else {
                        self.decrypt_new_omemo2_kex(
                            &mut own,
                            &bare_sender,
                            env.sender_device_id,
                            &kex,
                        )?
                    }
                } else {
                    let mut sess = self
                        .load_session_locked(
                            OmemoVersion::Omemo2,
                            &bare_sender,
                            env.sender_device_id,
                        )?
                        .ok_or_else(|| OmemoError::NoSession {
                            jid: bare_sender.clone(),
                            device_id: env.sender_device_id,
                        })?;
                    let pt = sess.decrypt_omemo2_auth(&key_el.payload)?;
                    let ik = sess.remote_ik.clone();
                    self.save_session_locked(
                        OmemoVersion::Omemo2,
                        &bare_sender,
                        env.sender_device_id,
                        &sess,
                    )?;
                    (pt, ik)
                }
            }
            OmemoVersion::Legacy => {
                if key_el.prekey {
                    let prekey_msg = PreKeySignalMessageProto::decode(&key_el.payload)?;
                    let ek_x = decode_signal_pubkey(&prekey_msg.base_key)?;
                    let existing = self.load_session_locked(
                        OmemoVersion::Legacy,
                        &bare_sender,
                        env.sender_device_id,
                    )?;
                    if let Some(mut sess) = existing {
                        if sess.initial_ek == Some(ek_x)
                            && sess.version == SESSION_VERSION_LEGACY
                            && sess.remote_ik == prekey_msg.identity_key
                        {
                            let pt = sess.decrypt_legacy_signal(&prekey_msg.message)?;
                            self.save_session_locked(
                                OmemoVersion::Legacy,
                                &bare_sender,
                                env.sender_device_id,
                                &sess,
                            )?;
                            (pt, prekey_msg.identity_key)
                        } else {
                            self.decrypt_new_legacy_prekey(
                                &mut own,
                                &bare_sender,
                                env.sender_device_id,
                                &prekey_msg,
                            )?
                        }
                    } else {
                        self.decrypt_new_legacy_prekey(
                            &mut own,
                            &bare_sender,
                            env.sender_device_id,
                            &prekey_msg,
                        )?
                    }
                } else {
                    let mut sess = self
                        .load_session_locked(
                            OmemoVersion::Legacy,
                            &bare_sender,
                            env.sender_device_id,
                        )?
                        .ok_or_else(|| OmemoError::NoSession {
                            jid: bare_sender.clone(),
                            device_id: env.sender_device_id,
                        })?;
                    let pt = sess.decrypt_legacy_signal(&key_el.payload)?;
                    let ik = sess.remote_ik.clone();
                    self.save_session_locked(
                        OmemoVersion::Legacy,
                        &bare_sender,
                        env.sender_device_id,
                        &sess,
                    )?;
                    (pt, ik)
                }
            }
        };

        let fp = trust::fingerprint_for_version(env.version, &sender_ik);
        let trust_lvl = self.get_trust_locked(&bare_sender, env.sender_device_id)?;

        let plaintext = match (env.version, env.payload.as_deref()) {
            (_, None) | (_, Some([])) => Vec::new(),
            (OmemoVersion::Omemo2, Some(ct)) => {
                if ratchet_pt.len() < 32 + OMEMO2_TAG_LEN {
                    return Err(OmemoError::Crypto("invalid OMEMO 2 payload key length".into()));
                }
                let payload_key = &ratchet_pt[..32];
                let tag = &ratchet_pt[32..32 + OMEMO2_TAG_LEN];
                let mut okm = [0u8; 80];
                hkdf_sha256(&[0u8; 32], payload_key, b"OMEMO Payload", &mut okm)?;
                let mut enc_key = [0u8; 32];
                let mut auth_key = [0u8; 32];
                let mut iv = [0u8; 16];
                enc_key.copy_from_slice(&okm[..32]);
                auth_key.copy_from_slice(&okm[32..64]);
                iv.copy_from_slice(&okm[64..80]);
                okm.zeroize();

                let mac_res = hmac_sha256_verify_prefix(&auth_key, ct, tag);
                auth_key.zeroize();
                if let Err(e) = mac_res {
                    enc_key.zeroize();
                    iv.zeroize();
                    return Err(e);
                }
                let pt = aes_256_cbc_decrypt(&enc_key, &iv, ct)?;
                enc_key.zeroize();
                iv.zeroize();
                pt
            }
            (OmemoVersion::Legacy, Some(ct)) => {
                let iv_bytes = env
                    .iv
                    .as_deref()
                    .ok_or_else(|| OmemoError::Crypto("legacy OMEMO payload missing IV".into()))?;
                if iv_bytes.is_empty() {
                    Vec::new()
                } else {
                    let iv: [u8; 12] = iv_bytes.try_into().map_err(|_| {
                        OmemoError::Crypto(format!("expected 12-byte GCM IV, got {}", iv_bytes.len()))
                    })?;
                    if ratchet_pt.len() == 32 {
                        let aes_key: [u8; 16] = ratchet_pt[..16].try_into().unwrap();
                        let tag: [u8; 16] = ratchet_pt[16..32].try_into().unwrap();
                        aes_128_gcm_decrypt(&aes_key, &iv, ct, &tag)?
                    } else if ratchet_pt.len() == 16 && ct.len() >= 16 {
                        let aes_key: [u8; 16] = ratchet_pt[..16].try_into().unwrap();
                        let split = ct.len() - 16;
                        let tag: [u8; 16] = ct[split..].try_into().unwrap();
                        aes_128_gcm_decrypt(&aes_key, &iv, &ct[..split], &tag)?
                    } else {
                        return Err(OmemoError::Crypto("invalid legacy OMEMO key material".into()));
                    }
                }
            }
        };

        Ok(DecryptedMessage {
            version: env.version,
            sender_jid: bare_sender,
            sender_device_id: env.sender_device_id,
            identity_fingerprint: fp,
            trust: trust_lvl,
            plaintext,
        })
    }

    /// Convenience: wrap `content_xml` in an XEP-0420 SCE envelope and encrypt with OMEMO 2.
    pub fn encrypt_sce(
        &self,
        recipients: &[(&str, u32)],
        to_jid: &str,
        content_xml: &[&str],
    ) -> Result<EncryptedEnvelope> {
        let own_jid = {
            let _guard = self.lock()?;
            self.load_own_state_locked(OmemoVersion::Omemo2)?.own_jid.clone()
        };
        let sce_bytes = sce::wrap_envelope(content_xml, to_jid, &own_jid, None)?;
        self.encrypt(recipients, OmemoVersion::Omemo2, &sce_bytes)
    }

    /// Convenience: decrypt an OMEMO 2 `EncryptedEnvelope` and unwrap/verify its SCE envelope.
    pub fn decrypt_sce(
        &self,
        sender_jid: &str,
        expect_to: &[&str],
        env: &EncryptedEnvelope,
    ) -> Result<(DecryptedMessage, SceEnvelope)> {
        if env.version != OmemoVersion::Omemo2 {
            return Err(OmemoError::Sce("SCE requires OMEMO 2".into()));
        }
        let dec = self.decrypt(sender_jid, env)?;
        let sce_env = sce::unwrap_envelope(&dec.plaintext, sender_jid, expect_to)?;
        Ok((dec, sce_env))
    }

    /// Collect OMEMO identity, prekey, and session diagnostics.
    pub fn diagnostics(&self) -> Result<OmemoDiagnostics> {
        let _guard = self.lock()?;
        let own2 = self.load_own_state_locked(OmemoVersion::Omemo2).ok();
        let own1 = self.load_own_state_locked(OmemoVersion::Legacy).ok();
        let own_jid = own2
            .as_ref()
            .or(own1.as_ref())
            .map(|s| s.own_jid.clone())
            .unwrap_or_default();

        let (omemo2_sessions, legacy_sessions) = match self.store.dump() {
            Ok(dump) => {
                let c2 = dump
                    .keys()
                    .filter(|k| k.starts_with("/omemo2/") && k.ends_with("/double_ratchet"))
                    .count();
                let c1 = dump
                    .keys()
                    .filter(|k| k.starts_with("/omemo/") && k.ends_with("/double_ratchet"))
                    .count();
                (c2, c1)
            }
            Err(_) => (0, 0),
        };

        Ok(OmemoDiagnostics {
            own_jid,
            omemo2_device_id: own2.as_ref().map(|s| s.device_id),
            legacy_device_id: own1.as_ref().map(|s| s.device_id),
            omemo2_fingerprint: own2
                .as_ref()
                .map(|s| trust::fingerprint_for_version(OmemoVersion::Omemo2, &s.ik_pub)),
            legacy_fingerprint: own1
                .as_ref()
                .map(|s| trust::fingerprint_for_version(OmemoVersion::Legacy, &s.ik_pub)),
            omemo2_session_count: omemo2_sessions,
            legacy_session_count: legacy_sessions,
            total_session_count: omemo2_sessions + legacy_sessions,
            omemo2_prekey_count: own2.as_ref().map_or(0, |s| s.prekeys.len()),
            legacy_prekey_count: own1.as_ref().map_or(0, |s| s.prekeys.len()),
        })
    }

    /// Export all `VERIFIED` and `DISTRUSTED` trust entries into a passphrase-sealed backup blob.
    pub fn seal_backup(&self, passphrase: &str) -> Result<Vec<u8>> {
        let _guard = self.lock()?;
        let dump = self.store.dump()?;
        let mut entries = Vec::new();
        for (k, raw) in &dump {
            if !k.starts_with("/devices/") || !k.ends_with("/trust") {
                continue;
            }
            let rest = &k["/devices/".len()..k.len() - "/trust".len()];
            let Some((jid, did_str)) = rest.rsplit_once('/') else {
                continue;
            };
            let Ok(did) = did_str.parse::<u32>() else {
                continue;
            };
            let Ok(lvl_str) = serde_json::from_str::<String>(raw) else {
                continue;
            };
            if !matches!(lvl_str.as_str(), "VERIFIED" | "DISTRUSTED") {
                continue;
            }
            if let Some(ik_raw) = dump.get(&key_device_field(jid, did, "identity_key"))
                && let Ok(b64) = serde_json::from_str::<String>(ik_raw)
                    && let Ok(ik) = decode_ik_b64(&b64) {
                        let fp = trust::fingerprint(&ik);
                        if !fp.is_empty() {
                            entries.push(TrustEntry {
                                jid: jid.to_owned(),
                                fingerprint: fp,
                                level: lvl_str,
                            });
                        }
                    }
        }
        trust::export_trust(&entries, passphrase)
    }

    /// Unseal a trust backup blob and apply matching `VERIFIED` / `DISTRUSTED` decisions to known devices.
    pub fn unseal_backup(&self, blob: &[u8], passphrase: &str) -> Result<usize> {
        let entries = trust::import_trust(blob, passphrase)?;
        let _guard = self.lock()?;
        let dump = self.store.dump()?;
        let mut wanted: BTreeMap<(String, String), TrustLevel> = BTreeMap::new();
        for e in entries {
            if let Some(lvl) = TrustLevel::from_stored_str(&e.level) {
                wanted.insert((bare_jid(&e.jid), e.fingerprint.to_ascii_lowercase()), lvl);
            }
        }
        let mut applied = 0usize;
        for (k, raw) in &dump {
            if !k.starts_with("/devices/") || !k.ends_with("/identity_key") {
                continue;
            }
            let rest = &k["/devices/".len()..k.len() - "/identity_key".len()];
            let Some((jid, did_str)) = rest.rsplit_once('/') else {
                continue;
            };
            let Ok(did) = did_str.parse::<u32>() else {
                continue;
            };
            let Ok(b64) = serde_json::from_str::<String>(raw) else {
                continue;
            };
            let Ok(ik) = decode_ik_b64(&b64) else {
                continue;
            };
            let fp = trust::fingerprint(&ik);
            if let Some(&lvl) = wanted.get(&(bare_jid(jid), fp)) {
                self.set_json(
                    &key_device_field(jid, did, "trust"),
                    &lvl.as_stored_str(),
                )?;
                applied += 1;
            }
        }
        Ok(applied)
    }

    /// Seal the full device identity & session store for migration to another computer.
    pub fn seal_device_backup(&self, passphrase: &str) -> Result<Vec<u8>> {
        let _guard = self.lock()?;
        let own = self
            .load_own_state_locked(OmemoVersion::Omemo2)
            .or_else(|_| self.load_own_state_locked(OmemoVersion::Legacy))?;
        let data = self.store.dump()?;
        trust::seal(
            &DeviceBackupPayload {
                jid: own.own_jid.clone(),
                store: data,
            },
            passphrase,
            "device",
        )
    }

    /// Restore a sealed device backup, validating JID ownership and rolling back on error.
    pub fn unseal_device_backup(&self, blob: &[u8], passphrase: &str) -> Result<()> {
        let payload: DeviceBackupPayload = trust::unseal(blob, passphrase, "device")?;
        let _guard = self.lock()?;
        if let Ok(own) = self
            .load_own_state_locked(OmemoVersion::Omemo2)
            .or_else(|_| self.load_own_state_locked(OmemoVersion::Legacy))
            && bare_jid(&payload.jid) != own.own_jid {
                return Err(OmemoError::Storage(
                    "this backup belongs to another account".into(),
                ));
            }
        if payload.store.is_empty() {
            return Err(OmemoError::Storage("backup store is empty".into()));
        }
        let previous = self.store.dump()?;
        self.store.replace_all(&payload.store)?;
        if self
            .load_own_state_locked(OmemoVersion::Omemo2)
            .is_err()
            && self.load_own_state_locked(OmemoVersion::Legacy).is_err()
        {
            let _ = self.store.replace_all(&previous);
            return Err(OmemoError::Storage(
                "backup contains no valid OMEMO identity".into(),
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------------ internal helpers

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.lock
            .lock()
            .map_err(|e| OmemoError::Storage(format!("manager lock poisoned: {e}")))
    }

    fn ensure_own_state_locked(
        &self,
        bare_own_jid: &str,
        version: OmemoVersion,
    ) -> Result<OwnIdentityState> {
        if let Ok(existing) = self.load_own_state_locked(version)
            && existing.own_jid == bare_own_jid {
                return Ok(existing);
            }
        let device_id = random_device_id()?;
        let (ik_priv, ik_ed_pub) = generate_xeddsa_identity()?;
        let ik_pub = match version {
            OmemoVersion::Omemo2 => ik_ed_pub.to_vec(),
            OmemoVersion::Legacy => {
                let mont = ed25519_pub_to_curve25519_pub(&ik_ed_pub)?;
                encode_signal_pubkey(&mont)
            }
        };

        let (spk_priv, spk_pub) = generate_x25519_keypair()?;
        let spk_sig = sign_spk(version, &ik_priv, &spk_pub)?;
        let spk = SignedPreKeyRecord {
            id: 1,
            priv_key: spk_priv,
            pub_key: spk_pub,
            sig: spk_sig,
        };

        let mut prekeys = BTreeMap::new();
        for pid in 1..=(DEFAULT_PREKEY_COUNT as u32) {
            let (pk_priv, pk_pub) = generate_x25519_keypair()?;
            prekeys.insert(
                pid,
                X25519KeyPair {
                    priv_key: pk_priv,
                    pub_key: pk_pub,
                },
            );
        }

        let state = OwnIdentityState {
            own_jid: bare_own_jid.to_owned(),
            device_id,
            ik_priv,
            ik_pub: ik_pub.clone(),
            spk,
            prev_spk: None,
            prekeys,
            next_prekey_id: (DEFAULT_PREKEY_COUNT as u32) + 1,
            label: if version == OmemoVersion::Omemo2 {
                Some("Ward".to_owned())
            } else {
                None
            },
        };
        self.save_own_state_locked(version, &state)?;
        self.register_device_locked(
            bare_own_jid,
            device_id,
            version,
            &ik_pub,
            Some(TrustLevel::Verified),
        )?;
        Ok(state)
    }

    fn load_own_state_locked(&self, version: OmemoVersion) -> Result<OwnIdentityState> {
        let raw = self
            .store
            .get(&key_own(version, "state"))?
            .ok_or_else(|| OmemoError::Storage(format!("{version:?} identity not initialized")))?;
        serde_json::from_str(&raw).map_err(|e| OmemoError::Storage(format!("corrupt own state: {e}")))
    }

    fn save_own_state_locked(&self, version: OmemoVersion, state: &OwnIdentityState) -> Result<()> {
        self.set_json(&key_own(version, "state"), state)?;
        self.set_json(&key_own(version, "device_id"), &state.device_id)
    }

    fn state_to_bundle(&self, version: OmemoVersion, state: &OwnIdentityState) -> PreKeyBundle {
        let (signed_prekey, prekeys) = match version {
            OmemoVersion::Omemo2 => (
                state.spk.pub_key.to_vec(),
                state
                    .prekeys
                    .iter()
                    .map(|(&id, kp)| (id, kp.pub_key.to_vec()))
                    .collect(),
            ),
            OmemoVersion::Legacy => (
                encode_signal_pubkey(&state.spk.pub_key),
                state
                    .prekeys
                    .iter()
                    .map(|(&id, kp)| (id, encode_signal_pubkey(&kp.pub_key)))
                    .collect(),
            ),
        };
        PreKeyBundle {
            version,
            device_id: state.device_id,
            identity_key: state.ik_pub.clone(),
            signed_prekey_id: state.spk.id,
            signed_prekey,
            signed_prekey_sig: state.spk.sig.clone(),
            prekeys,
        }
    }

    fn get_active_map_locked(&self, bare: &str, device_id: u32) -> Result<BTreeMap<String, bool>> {
        let key = key_device_field(bare, device_id, "active");
        let Some(raw) = self.store.get(&key)? else {
            return Ok(BTreeMap::new());
        };
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, bool>>(&raw) {
            return Ok(map);
        }
        if let Ok(flag) = serde_json::from_str::<bool>(&raw) {
            let namespaces: Vec<String> = self
                .get_json(&key_device_field(bare, device_id, "namespaces"))?
                .unwrap_or_default();
            let mut map = BTreeMap::new();
            for ns in namespaces {
                map.insert(ns, flag);
            }
            return Ok(map);
        }
        Ok(BTreeMap::new())
    }

    fn is_device_active_locked(&self, bare: &str, device_id: u32) -> Result<bool> {
        let key = key_device_field(bare, device_id, "active");
        let Some(raw) = self.store.get(&key)? else {
            return Ok(true);
        };
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, bool>>(&raw) {
            return Ok(map.values().any(|&v| v));
        }
        if let Ok(flag) = serde_json::from_str::<bool>(&raw) {
            return Ok(flag);
        }
        Ok(true)
    }

    fn register_device_locked(
        &self,
        bare: &str,
        device_id: u32,
        version: OmemoVersion,
        ik: &[u8],
        force_trust: Option<TrustLevel>,
    ) -> Result<()> {
        let ns_str = namespace_for_version(version);
        let mut list: Vec<u32> = self
            .get_json(&key_device_list(bare))?
            .unwrap_or_default();
        if !list.contains(&device_id) {
            list.push(device_id);
            self.set_json(&key_device_list(bare), &list)?;
        }
        let mut active_map = self.get_active_map_locked(bare, device_id)?;
        active_map.insert(ns_str.to_owned(), true);
        self.set_json(&key_device_field(bare, device_id, "active"), &active_map)?;
        if self
            .store
            .get(&key_device_field(bare, device_id, "label"))?
            .is_none()
        {
            self.set_json(
                &key_device_field(bare, device_id, "label"),
                &Option::<String>::None,
            )?;
        }
        self.set_json(
            &key_device_field(bare, device_id, "identity_key"),
            &B64_URL.encode(ik),
        )?;

        let mut namespaces: Vec<String> = self
            .get_json(&key_device_field(bare, device_id, "namespaces"))?
            .unwrap_or_default();
        if !namespaces.iter().any(|n| n == ns_str) {
            namespaces.push(ns_str.to_owned());
            self.set_json(
                &key_device_field(bare, device_id, "namespaces"),
                &namespaces,
            )?;
        }

        if let Some(lvl) = force_trust {
            self.set_json(
                &key_device_field(bare, device_id, "trust"),
                &lvl.as_stored_str(),
            )?;
        } else if self
            .get_json::<String>(&key_device_field(bare, device_id, "trust"))?
            .is_none()
        {
            let lvl = self.initial_trust_for_device_locked(bare, device_id)?;
            self.set_json(
                &key_device_field(bare, device_id, "trust"),
                &lvl.as_stored_str(),
            )?;
        }
        Ok(())
    }

    fn initial_trust_for_device_locked(&self, bare: &str, device_id: u32) -> Result<TrustLevel> {
        if !self.btbv {
            return Ok(TrustLevel::Undecided);
        }
        let own_jid = self
            .load_own_state_locked(OmemoVersion::Omemo2)
            .or_else(|_| self.load_own_state_locked(OmemoVersion::Legacy))
            .map(|s| s.own_jid.clone())
            .unwrap_or_default();
        if bare == own_jid {
            return Ok(TrustLevel::Blind);
        }
        let list: Vec<u32> = self
            .get_json(&key_device_list(bare))?
            .unwrap_or_default();
        let has_verified = list.iter().any(|&did| {
            did != device_id
                && self
                    .get_trust_locked(bare, did)
                    .is_ok_and(|t| t == TrustLevel::Verified)
        });
        if has_verified {
            Ok(TrustLevel::Undecided)
        } else {
            Ok(TrustLevel::Blind)
        }
    }

    fn get_trust_locked(&self, bare: &str, device_id: u32) -> Result<TrustLevel> {
        let raw = self.get_json::<String>(&key_device_field(bare, device_id, "trust"))?;
        Ok(raw
            .as_deref()
            .and_then(TrustLevel::from_stored_str)
            .unwrap_or(TrustLevel::Undecided))
    }

    fn load_session_locked(
        &self,
        version: OmemoVersion,
        bare: &str,
        device_id: u32,
    ) -> Result<Option<DoubleRatchetSession>> {
        let key = key_double_ratchet(version, bare, device_id);
        let Some(raw) = self.store.get(&key)? else {
            return Ok(None);
        };
        let sess: DoubleRatchetSession =
            serde_json::from_str(&raw).map_err(|e| OmemoError::Storage(e.to_string()))?;
        Ok(Some(sess))
    }

    fn save_session_locked(
        &self,
        version: OmemoVersion,
        bare: &str,
        device_id: u32,
        session: &DoubleRatchetSession,
    ) -> Result<()> {
        debug_assert_eq!(
            session.version,
            match version {
                OmemoVersion::Omemo2 => SESSION_VERSION_OMEMO2,
                OmemoVersion::Legacy => SESSION_VERSION_LEGACY,
            }
        );
        self.set_json(&key_double_ratchet(version, bare, device_id), session)?;
        let ids_key = key_session_device_ids(version, bare);
        let mut ids: Vec<u32> = self.get_json(&ids_key)?.unwrap_or_default();
        if !ids.contains(&device_id) {
            ids.push(device_id);
            self.set_json(&ids_key, &ids)?;
        }
        Ok(())
    }

    fn load_or_init_session_locked(
        &self,
        own: &OwnIdentityState,
        version: OmemoVersion,
        bare: &str,
        device_id: u32,
    ) -> Result<DoubleRatchetSession> {
        if let Some(sess) = self.load_session_locked(version, bare, device_id)? {
            return Ok(sess);
        }
        let bundle_key = key_peer_bundle(version, bare, device_id);
        let mut bundle: PreKeyBundle =
            self.get_json(&bundle_key)?
                .ok_or_else(|| OmemoError::NoSession {
                    jid: bare.to_owned(),
                    device_id,
                })?;

        verify_bundle(&bundle)?;

        let session = match version {
            OmemoVersion::Omemo2 => {
                let remote_ik: [u8; 32] = bundle
                    .identity_key
                    .as_slice()
                    .try_into()
                    .map_err(|_| OmemoError::InvalidKey("invalid OMEMO 2 identity key".into()))?;
                let local_ik_ed: [u8; 32] = own
                    .ik_pub
                    .as_slice()
                    .try_into()
                    .map_err(|_| OmemoError::InvalidKey("invalid local OMEMO 2 ik".into()))?;
                let spk_pub: [u8; 32] = bundle
                    .signed_prekey
                    .as_slice()
                    .try_into()
                    .map_err(|_| OmemoError::InvalidKey("invalid OMEMO 2 spk".into()))?;
                if bundle.prekeys.is_empty() {
                    return Err(OmemoError::InvalidKey(
                        "OMEMO 2 bundle contains no one-time prekeys".into(),
                    ));
                }
                let idx = pick_random_index(bundle.prekeys.len())?;
                let (opk_id, opk_bytes) = bundle.prekeys.remove(idx);
                let opk_pub: [u8; 32] = opk_bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| OmemoError::InvalidKey("invalid OMEMO 2 opk".into()))?;
                DoubleRatchetSession::init_omemo2(
                    &own.ik_priv,
                    &local_ik_ed,
                    &remote_ik,
                    bundle.signed_prekey_id,
                    &spk_pub,
                    opk_id,
                    &opk_pub,
                )?
            }
            OmemoVersion::Legacy => {
                let local_ik_x = decode_signal_pubkey(&own.ik_pub)?;
                let remote_ik_x = decode_signal_pubkey(&bundle.identity_key)?;
                let spk_x = decode_signal_pubkey(&bundle.signed_prekey)?;
                let opk = if !bundle.prekeys.is_empty() {
                    let idx = pick_random_index(bundle.prekeys.len())?;
                    let (pid, pk_bytes) = bundle.prekeys.remove(idx);
                    Some((pid, decode_signal_pubkey(&pk_bytes)?))
                } else {
                    None
                };
                DoubleRatchetSession::init_legacy(
                    &own.ik_priv,
                    &local_ik_x,
                    &remote_ik_x,
                    bundle.signed_prekey_id,
                    &spk_x,
                    opk,
                )?
            }
        };

        // Persist consumed OPK removal from cached peer bundle.
        self.set_json(&bundle_key, &bundle)?;
        debug!(jid = %bare, device_id, ?version, "initialized outbound OMEMO session");
        Ok(session)
    }

    fn decrypt_new_omemo2_kex(
        &self,
        own: &mut OwnIdentityState,
        bare_sender: &str,
        sender_device_id: u32,
        kex: &OmemoKeyExchangeProto,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let local_ik_ed: [u8; 32] = own
            .ik_pub
            .as_slice()
            .try_into()
            .map_err(|_| OmemoError::InvalidKey("invalid local OMEMO 2 ik".into()))?;
        let spk_pair = find_own_spk(own, kex.spk_id)?;
        let opk_pair = own
            .prekeys
            .get(&kex.pk_id)
            .ok_or_else(|| OmemoError::InvalidKey(format!("unknown OMEMO 2 prekey {}", kex.pk_id)))?
            .clone();

        let mut sess = DoubleRatchetSession::respond_omemo2(
            &own.ik_priv,
            &local_ik_ed,
            &spk_pair,
            &opk_pair,
            kex,
        )?;
        // Enforce v4 on all new/replacement OMEMO 2 sessions.
        debug_assert_eq!(sess.version, SESSION_VERSION_OMEMO2);

        let inner_wire = kex.message.encode();
        let pt = sess.decrypt_omemo2_auth(&inner_wire)?;

        // Consume one-time prekey, register device + BTBV trust, and store v4 session only after auth succeeds.
        own.prekeys.remove(&kex.pk_id);
        self.save_own_state_locked(OmemoVersion::Omemo2, own)?;
        self.register_device_locked(
            bare_sender,
            sender_device_id,
            OmemoVersion::Omemo2,
            &kex.ik,
            None,
        )?;
        self.save_session_locked(OmemoVersion::Omemo2, bare_sender, sender_device_id, &sess)?;
        Ok((pt, kex.ik.to_vec()))
    }

    fn decrypt_new_legacy_prekey(
        &self,
        own: &mut OwnIdentityState,
        bare_sender: &str,
        sender_device_id: u32,
        prekey_msg: &PreKeySignalMessageProto,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let local_ik_x = decode_signal_pubkey(&own.ik_pub)?;
        let spk_pair = find_own_spk(own, prekey_msg.signed_prekey_id)?;
        let opk_pair = match prekey_msg.prekey_id {
            Some(pid) => Some(
                own.prekeys
                    .get(&pid)
                    .ok_or_else(|| OmemoError::InvalidKey(format!("unknown legacy prekey {pid}")))?
                    .clone(),
            ),
            None => None,
        };

        let mut sess = DoubleRatchetSession::respond_legacy(
            &own.ik_priv,
            &local_ik_x,
            &spk_pair,
            opk_pair.as_ref(),
            prekey_msg,
        )?;
        let pt = sess.decrypt_legacy_signal(&prekey_msg.message)?;

        if let Some(pid) = prekey_msg.prekey_id {
            own.prekeys.remove(&pid);
            self.save_own_state_locked(OmemoVersion::Legacy, own)?;
        }
        self.register_device_locked(
            bare_sender,
            sender_device_id,
            OmemoVersion::Legacy,
            &prekey_msg.identity_key,
            None,
        )?;
        self.save_session_locked(OmemoVersion::Legacy, bare_sender, sender_device_id, &sess)?;
        Ok((pt, prekey_msg.identity_key.clone()))
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, key: &str) -> Result<Option<T>> {
        let Some(raw) = self.store.get(key)? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| OmemoError::Storage(format!("corrupt JSON at {key}: {e}")))
    }

    fn set_json<T: Serialize>(&self, key: &str, val: &T) -> Result<()> {
        let raw = serde_json::to_string(val).map_err(|e| OmemoError::Storage(e.to_string()))?;
        self.store.set(key, &raw)
    }
}

fn find_own_spk(own: &OwnIdentityState, spk_id: u32) -> Result<X25519KeyPair> {
    if own.spk.id == spk_id {
        return Ok(X25519KeyPair {
            priv_key: own.spk.priv_key,
            pub_key: own.spk.pub_key,
        });
    }
    if let Some(ref prev) = own.prev_spk
        && prev.id == spk_id {
            return Ok(X25519KeyPair {
                priv_key: prev.priv_key,
                pub_key: prev.pub_key,
            });
        }
    Err(OmemoError::InvalidKey(format!("unknown signed prekey {spk_id}")))
}

fn sign_spk(version: OmemoVersion, ik_priv: &[u8; 32], spk_pub: &[u8; 32]) -> Result<Vec<u8>> {
    let sig = match version {
        OmemoVersion::Omemo2 => xeddsa_sign(ik_priv, spk_pub)?,
        OmemoVersion::Legacy => {
            let msg = encode_signal_pubkey(spk_pub);
            xeddsa_sign(ik_priv, &msg)?
        }
    };
    Ok(sig.to_vec())
}

pub fn verify_bundle(bundle: &PreKeyBundle) -> Result<()> {
    let sig: [u8; 64] = bundle
        .signed_prekey_sig
        .as_slice()
        .try_into()
        .map_err(|_| OmemoError::InvalidKey("signed prekey signature must be 64 bytes".into()))?;
    match bundle.version {
        OmemoVersion::Omemo2 => {
            let ik: [u8; 32] = bundle
                .identity_key
                .as_slice()
                .try_into()
                .map_err(|_| OmemoError::InvalidKey("OMEMO 2 identity key must be 32 bytes".into()))?;
            let _ = ed25519_pub_to_curve25519_pub(&ik)?;
            if bundle.signed_prekey.len() != 32 {
                return Err(OmemoError::InvalidKey(
                    "OMEMO 2 signed prekey must be 32 bytes".into(),
                ));
            }
            xeddsa_verify_ed25519(&ik, &bundle.signed_prekey, &sig)
        }
        OmemoVersion::Legacy => {
            let ik_x = decode_signal_pubkey(&bundle.identity_key)?;
            let spk_x = decode_signal_pubkey(&bundle.signed_prekey)?;
            let wire_spk = encode_signal_pubkey(&spk_x);
            xeddsa_verify_montgomery(&ik_x, &wire_spk, &sig)
        }
    }
}

fn namespace_for_version(version: OmemoVersion) -> &'static str {
    match version {
        OmemoVersion::Omemo2 => NS_OMEMO2,
        OmemoVersion::Legacy => NS_OMEMO_LEGACY,
    }
}

fn pick_random_index(len: usize) -> Result<usize> {
    if len == 0 {
        return Err(OmemoError::Crypto("empty slice".into()));
    }
    let bytes = random_bytes::<8>()?;
    Ok((u64::from_le_bytes(bytes) as usize) % len)
}

/// Helper exposing storage prefix for tests/diagnostics.
pub fn storage_prefix(version: OmemoVersion) -> &'static str {
    version_prefix(version)
}
