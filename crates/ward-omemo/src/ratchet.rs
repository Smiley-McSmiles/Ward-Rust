//! X3DH key agreement and Double Ratchet state machine for both
//! OMEMO 2 (XEP-0384, session version = 4) and Legacy OMEMO (0.3 / Signal v3, session version = 3).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::crypto::{
    OMEMO2_MAC_LEN, OmemoAuthenticatedMessageProto, OmemoKeyExchangeProto, OmemoMessageProto,
    PreKeySignalMessageProto, SignalMessageProto, aes_256_cbc_decrypt, aes_256_cbc_encrypt,
    decode_signal_pubkey, ed25519_pub_to_curve25519_pub, encode_signal_pubkey,
    generate_x25519_keypair, hkdf_sha256, hmac_sha256, hmac_sha256_verify_prefix, x25519_dh,
};
use crate::{OmemoError, OmemoVersion, Result};

pub const SESSION_VERSION_LEGACY: u8 = 3;
pub const SESSION_VERSION_OMEMO2: u8 = 4;
pub const MAX_SKIP: u32 = 1000;
pub const MAX_SKIPPED_CACHE: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct X25519KeyPair {
    pub priv_key: [u8; 32],
    pub pub_key: [u8; 32],
}

impl Drop for X25519KeyPair {
    fn drop(&mut self) {
        self.priv_key.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingKeyExchange {
    pub pk_id: Option<u32>,
    pub spk_id: u32,
    /// Sender's identity key (32-byte Ed25519 for OMEMO 2; 33-byte `0x05||pk` for Legacy).
    pub ik: Vec<u8>,
    /// Sender's ephemeral X25519 public key (32 bytes for OMEMO 2; 33-byte `0x05||pk` for Legacy).
    pub ek: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedMessageKey {
    pub dh_pub: [u8; 32],
    pub n: u32,
    pub mk: [u8; 32],
}

impl Drop for SkippedMessageKey {
    fn drop(&mut self) {
        self.mk.zeroize();
    }
}

/// Persistent Double Ratchet session state serialized under `/<ns>/<jid>/<device_id>/double_ratchet`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoubleRatchetSession {
    /// Protocol session version: `4` for OMEMO 2 (XEP-0384), `3` for Legacy OMEMO (0.3 / Signal v3).
    pub version: u8,
    pub local_ik: Vec<u8>,
    pub remote_ik: Vec<u8>,
    /// Fixed X3DH Associated Data (`IK_initiator || IK_responder`, 64 bytes) for OMEMO 2 (XEP-0384).
    /// Unlike Legacy Signal v3, OMEMO 2 keeps `AD` fixed for both directions of the session.
    #[serde(default)]
    pub ad: Vec<u8>,
    pub root_key: [u8; 32],
    pub dhs: X25519KeyPair,
    pub dhr: Option<[u8; 32]>,
    pub cks: Option<[u8; 32]>,
    pub ckr: Option<[u8; 32]>,
    pub ns: u32,
    pub nr: u32,
    pub pn: u32,
    pub skipped: VecDeque<SkippedMessageKey>,
    /// Set by initiator until the responder replies with a new ratchet key.
    pub pending_kex: Option<PendingKeyExchange>,
    /// Ephemeral key from the X3DH handshake that created this session (dedupes multi-msg prekeys).
    pub initial_ek: Option<[u8; 32]>,
}

impl Drop for DoubleRatchetSession {
    fn drop(&mut self) {
        self.root_key.zeroize();
        if let Some(ref mut c) = self.cks {
            c.zeroize();
        }
        if let Some(ref mut c) = self.ckr {
            c.zeroize();
        }
    }
}

impl DoubleRatchetSession {
    pub fn omemo_version(&self) -> Result<OmemoVersion> {
        match self.version {
            SESSION_VERSION_OMEMO2 => Ok(OmemoVersion::Omemo2),
            SESSION_VERSION_LEGACY => Ok(OmemoVersion::Legacy),
            v => Err(OmemoError::Crypto(format!("unsupported session version {v}"))),
        }
    }

    /// Initialize an OMEMO 2 (`version = 4`) initiator session via X3DH.
    pub fn init_omemo2(
        local_ik_priv_x: &[u8; 32],
        local_ik_pub_ed: &[u8; 32],
        remote_ik_pub_ed: &[u8; 32],
        remote_spk_id: u32,
        remote_spk_pub: &[u8; 32],
        remote_opk_id: u32,
        remote_opk_pub: &[u8; 32],
    ) -> Result<Self> {
        let remote_ik_x = ed25519_pub_to_curve25519_pub(remote_ik_pub_ed)?;
        let (mut ek_priv, ek_pub) = generate_x25519_keypair()?;

        let mut dh1 = x25519_dh(local_ik_priv_x, remote_spk_pub)?;
        let mut dh2 = x25519_dh(&ek_priv, &remote_ik_x)?;
        let mut dh3 = x25519_dh(&ek_priv, remote_spk_pub)?;
        let mut dh4 = x25519_dh(&ek_priv, remote_opk_pub)?;
        ek_priv.zeroize();

        let mut km = Vec::with_capacity(32 * 5);
        km.extend_from_slice(&[0xFFu8; 32]);
        km.extend_from_slice(&dh1);
        km.extend_from_slice(&dh2);
        km.extend_from_slice(&dh3);
        km.extend_from_slice(&dh4);
        dh1.zeroize();
        dh2.zeroize();
        dh3.zeroize();
        dh4.zeroize();

        let mut sk = [0u8; 32];
        hkdf_sha256(&[0u8; 32], &km, b"OMEMO X3DH", &mut sk)?;
        km.zeroize();

        let (dhs_priv, dhs_pub) = generate_x25519_keypair()?;
        let dh_out = x25519_dh(&dhs_priv, remote_spk_pub)?;
        let (root_key, cks) = kdf_rk(OmemoVersion::Omemo2, &sk, &dh_out)?;
        sk.zeroize();

        let mut ad = Vec::with_capacity(64);
        ad.extend_from_slice(local_ik_pub_ed);
        ad.extend_from_slice(remote_ik_pub_ed);

        Ok(Self {
            version: SESSION_VERSION_OMEMO2,
            local_ik: local_ik_pub_ed.to_vec(),
            remote_ik: remote_ik_pub_ed.to_vec(),
            ad,
            root_key,
            dhs: X25519KeyPair {
                priv_key: dhs_priv,
                pub_key: dhs_pub,
            },
            dhr: Some(*remote_spk_pub),
            cks: Some(cks),
            ckr: None,
            ns: 0,
            nr: 0,
            pn: 0,
            skipped: VecDeque::new(),
            pending_kex: Some(PendingKeyExchange {
                pk_id: Some(remote_opk_id),
                spk_id: remote_spk_id,
                ik: local_ik_pub_ed.to_vec(),
                ek: ek_pub.to_vec(),
            }),
            initial_ek: Some(ek_pub),
        })
    }

    /// Initialize an OMEMO 2 (`version = 4`) responder session from an incoming `OMEMOKeyExchange`.
    ///
    /// Always explicitly sets `version = 4` (SESSION_VERSION_OMEMO2) so replacement `kex=true`
    /// sessions never fall back to v3.
    pub fn respond_omemo2(
        local_ik_priv_x: &[u8; 32],
        local_ik_pub_ed: &[u8; 32],
        local_spk_pair: &X25519KeyPair,
        local_opk_pair: &X25519KeyPair,
        kex: &OmemoKeyExchangeProto,
    ) -> Result<Self> {
        let remote_ik_x = ed25519_pub_to_curve25519_pub(&kex.ik)?;

        let mut dh1 = x25519_dh(&local_spk_pair.priv_key, &remote_ik_x)?;
        let mut dh2 = x25519_dh(local_ik_priv_x, &kex.ek)?;
        let mut dh3 = x25519_dh(&local_spk_pair.priv_key, &kex.ek)?;
        let mut dh4 = x25519_dh(&local_opk_pair.priv_key, &kex.ek)?;

        let mut km = Vec::with_capacity(32 * 5);
        km.extend_from_slice(&[0xFFu8; 32]);
        km.extend_from_slice(&dh1);
        km.extend_from_slice(&dh2);
        km.extend_from_slice(&dh3);
        km.extend_from_slice(&dh4);
        dh1.zeroize();
        dh2.zeroize();
        dh3.zeroize();
        dh4.zeroize();

        let mut sk = [0u8; 32];
        hkdf_sha256(&[0u8; 32], &km, b"OMEMO X3DH", &mut sk)?;
        km.zeroize();

        let mut ad = Vec::with_capacity(64);
        ad.extend_from_slice(&kex.ik);
        ad.extend_from_slice(local_ik_pub_ed);

        Ok(Self {
            version: SESSION_VERSION_OMEMO2,
            local_ik: local_ik_pub_ed.to_vec(),
            remote_ik: kex.ik.to_vec(),
            ad,
            root_key: sk,
            dhs: local_spk_pair.clone(),
            dhr: None,
            cks: None,
            ckr: None,
            ns: 0,
            nr: 0,
            pn: 0,
            skipped: VecDeque::new(),
            pending_kex: None,
            initial_ek: Some(kex.ek),
        })
    }

    /// Initialize a Legacy OMEMO 0.3 (`version = 3`) initiator session via Signal v3 X3DH.
    pub fn init_legacy(
        local_ik_priv_x: &[u8; 32],
        local_ik_pub_x: &[u8; 32],
        remote_ik_pub_x: &[u8; 32],
        remote_spk_id: u32,
        remote_spk_pub: &[u8; 32],
        remote_opk: Option<(u32, [u8; 32])>,
    ) -> Result<Self> {
        let (mut ek_priv, ek_pub) = generate_x25519_keypair()?;

        let mut dh1 = x25519_dh(local_ik_priv_x, remote_spk_pub)?;
        let mut dh2 = x25519_dh(&ek_priv, remote_ik_pub_x)?;
        let mut dh3 = x25519_dh(&ek_priv, remote_spk_pub)?;
        let mut dh4 = match remote_opk {
            Some((_, opk_pub)) => Some(x25519_dh(&ek_priv, &opk_pub)?),
            None => None,
        };
        ek_priv.zeroize();

        let mut km = Vec::with_capacity(32 * 5);
        km.extend_from_slice(&[0xFFu8; 32]);
        km.extend_from_slice(&dh1);
        km.extend_from_slice(&dh2);
        km.extend_from_slice(&dh3);
        if let Some(ref mut d4) = dh4 {
            km.extend_from_slice(d4);
            d4.zeroize();
        }
        dh1.zeroize();
        dh2.zeroize();
        dh3.zeroize();

        let mut okm = [0u8; 64];
        hkdf_sha256(&[0u8; 32], &km, b"WhisperText", &mut okm)?;
        km.zeroize();
        let mut sk = [0u8; 32];
        sk.copy_from_slice(&okm[..32]);
        okm.zeroize();

        let (dhs_priv, dhs_pub) = generate_x25519_keypair()?;
        let dh_out = x25519_dh(&dhs_priv, remote_spk_pub)?;
        let (root_key, cks) = kdf_rk(OmemoVersion::Legacy, &sk, &dh_out)?;
        sk.zeroize();

        let local_ik_33 = encode_signal_pubkey(local_ik_pub_x);
        let remote_ik_33 = encode_signal_pubkey(remote_ik_pub_x);
        let ek_33 = encode_signal_pubkey(&ek_pub);

        Ok(Self {
            version: SESSION_VERSION_LEGACY,
            local_ik: local_ik_33.clone(),
            remote_ik: remote_ik_33,
            ad: Vec::new(),
            root_key,
            dhs: X25519KeyPair {
                priv_key: dhs_priv,
                pub_key: dhs_pub,
            },
            dhr: Some(*remote_spk_pub),
            cks: Some(cks),
            ckr: None,
            ns: 0,
            nr: 0,
            pn: 0,
            skipped: VecDeque::new(),
            pending_kex: Some(PendingKeyExchange {
                pk_id: remote_opk.map(|(id, _)| id),
                spk_id: remote_spk_id,
                ik: local_ik_33,
                ek: ek_33,
            }),
            initial_ek: Some(ek_pub),
        })
    }

    /// Initialize a Legacy OMEMO 0.3 (`version = 3`) responder session from a `PreKeySignalMessage`.
    pub fn respond_legacy(
        local_ik_priv_x: &[u8; 32],
        local_ik_pub_x: &[u8; 32],
        local_spk_pair: &X25519KeyPair,
        local_opk_pair: Option<&X25519KeyPair>,
        prekey_msg: &PreKeySignalMessageProto,
    ) -> Result<Self> {
        let remote_ik_x = decode_signal_pubkey(&prekey_msg.identity_key)?;
        let ek_x = decode_signal_pubkey(&prekey_msg.base_key)?;

        let mut dh1 = x25519_dh(&local_spk_pair.priv_key, &remote_ik_x)?;
        let mut dh2 = x25519_dh(local_ik_priv_x, &ek_x)?;
        let mut dh3 = x25519_dh(&local_spk_pair.priv_key, &ek_x)?;
        let mut dh4 = match local_opk_pair {
            Some(opk) => Some(x25519_dh(&opk.priv_key, &ek_x)?),
            None => None,
        };

        let mut km = Vec::with_capacity(32 * 5);
        km.extend_from_slice(&[0xFFu8; 32]);
        km.extend_from_slice(&dh1);
        km.extend_from_slice(&dh2);
        km.extend_from_slice(&dh3);
        if let Some(ref mut d4) = dh4 {
            km.extend_from_slice(d4);
            d4.zeroize();
        }
        dh1.zeroize();
        dh2.zeroize();
        dh3.zeroize();

        let mut okm = [0u8; 64];
        hkdf_sha256(&[0u8; 32], &km, b"WhisperText", &mut okm)?;
        km.zeroize();
        let mut sk = [0u8; 32];
        sk.copy_from_slice(&okm[..32]);
        okm.zeroize();

        Ok(Self {
            version: SESSION_VERSION_LEGACY,
            local_ik: encode_signal_pubkey(local_ik_pub_x),
            remote_ik: encode_signal_pubkey(&remote_ik_x),
            ad: Vec::new(),
            root_key: sk,
            dhs: local_spk_pair.clone(),
            dhr: None,
            cks: None,
            ckr: None,
            ns: 0,
            nr: 0,
            pn: 0,
            skipped: VecDeque::new(),
            pending_kex: None,
            initial_ek: Some(ek_x),
        })
    }

    /// Encrypt `plaintext` for the peer, returning `(is_kex_or_prekey, serialized_wire_bytes)`.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<(bool, Vec<u8>)> {
        let ver = self.omemo_version()?;
        let cks = self
            .cks
            .ok_or_else(|| OmemoError::Crypto("sending chain key not initialized".into()))?;
        let (mut mk, next_ck) = kdf_ck(&cks)?;
        let n = self.ns;
        let pn = self.pn;
        let dh_pub = self.dhs.pub_key;

        let wire = match ver {
            OmemoVersion::Omemo2 => {
                let (mut enc_key, mut auth_key, mut iv) = derive_message_key_material(ver, &mk)?;
                let ciphertext = if plaintext.is_empty() {
                    Vec::new()
                } else {
                    aes_256_cbc_encrypt(&enc_key, &iv, plaintext)?
                };
                enc_key.zeroize();
                iv.zeroize();

                let msg_bytes = OmemoMessageProto {
                    n,
                    pn,
                    dh_pub,
                    ciphertext,
                }
                .encode();

                let ad: Vec<u8> = if !self.ad.is_empty() {
                    self.ad.clone()
                } else {
                    let mut fallback = Vec::with_capacity(self.local_ik.len() + self.remote_ik.len());
                    fallback.extend_from_slice(&self.local_ik);
                    fallback.extend_from_slice(&self.remote_ik);
                    fallback
                };
                let mut mac_input = Vec::with_capacity(ad.len() + msg_bytes.len());
                mac_input.extend_from_slice(&ad);
                mac_input.extend_from_slice(&msg_bytes);
                let full_mac = hmac_sha256(&auth_key, &mac_input)?;
                auth_key.zeroize();

                let auth_msg = OmemoAuthenticatedMessageProto {
                    mac: full_mac[..OMEMO2_MAC_LEN].to_vec(),
                    message: msg_bytes,
                };

                if let Some(ref kex) = self.pending_kex {
                    let pk_id = kex
                        .pk_id
                        .ok_or_else(|| OmemoError::Crypto("OMEMO 2 key exchange requires pk_id".into()))?;
                    let ik: [u8; 32] = kex
                        .ik
                        .as_slice()
                        .try_into()
                        .map_err(|_| OmemoError::InvalidKey("invalid local OMEMO 2 ik".into()))?;
                    let ek: [u8; 32] = kex
                        .ek
                        .as_slice()
                        .try_into()
                        .map_err(|_| OmemoError::InvalidKey("invalid OMEMO 2 ek".into()))?;
                    OmemoKeyExchangeProto {
                        pk_id,
                        spk_id: kex.spk_id,
                        ik,
                        ek,
                        message: auth_msg,
                    }
                    .encode()
                } else {
                    auth_msg.encode()
                }
            }
            OmemoVersion::Legacy => {
                let (mut enc_key, mut mac_key, mut iv) = derive_message_key_material(ver, &mk)?;
                let ciphertext = aes_256_cbc_encrypt(&enc_key, &iv, plaintext)?;
                enc_key.zeroize();
                iv.zeroize();

                let sig_msg = SignalMessageProto {
                    ratchet_key: encode_signal_pubkey(&dh_pub),
                    counter: n,
                    previous_counter: pn,
                    ciphertext,
                };
                let wire_sig = sig_msg.encode_with_mac(&mac_key, &self.local_ik, &self.remote_ik)?;
                mac_key.zeroize();

                if let Some(ref kex) = self.pending_kex {
                    PreKeySignalMessageProto {
                        registration_id: 0,
                        prekey_id: kex.pk_id,
                        signed_prekey_id: kex.spk_id,
                        base_key: kex.ek.clone(),
                        identity_key: kex.ik.clone(),
                        message: wire_sig,
                    }
                    .encode()
                } else {
                    wire_sig
                }
            }
        };

        mk.zeroize();
        self.cks = Some(next_ck);
        self.ns = self
            .ns
            .checked_add(1)
            .ok_or_else(|| OmemoError::Crypto("message counter overflow".into()))?;
        Ok((self.pending_kex.is_some(), wire))
    }

    /// Decrypt an incoming OMEMO 2 `OMEMOAuthenticatedMessage` wire payload.
    pub fn decrypt_omemo2_auth(&mut self, wire: &[u8]) -> Result<Vec<u8>> {
        if self.version != SESSION_VERSION_OMEMO2 {
            return Err(OmemoError::Crypto(format!(
                "session version mismatch: expected 4, got {}",
                self.version
            )));
        }
        let auth = OmemoAuthenticatedMessageProto::decode(wire)?;
        if auth.mac.len() != OMEMO2_MAC_LEN {
            return Err(OmemoError::Crypto("invalid OMEMO 2 MAC length".into()));
        }
        let msg = OmemoMessageProto::decode(&auth.message)?;

        let plaintext = if !self.ad.is_empty() {
            let mut ad_and_msg = Vec::with_capacity(self.ad.len() + auth.message.len());
            ad_and_msg.extend_from_slice(&self.ad);
            ad_and_msg.extend_from_slice(&auth.message);
            self.ratchet_decrypt(
                OmemoVersion::Omemo2,
                &msg.dh_pub,
                msg.n,
                msg.pn,
                &msg.ciphertext,
                &ad_and_msg,
                &auth.mac,
            )?
        } else {
            // Backwards-compat for pre-existing persisted v4 sessions without `ad`:
            // if pending_kex is set we were the initiator (`local_ik || remote_ik`),
            // otherwise try responder order first then initiator order, latching `self.ad`.
            let (first_ad, second_ad) = if self.pending_kex.is_some() {
                (
                    [self.local_ik.as_slice(), self.remote_ik.as_slice()].concat(),
                    [self.remote_ik.as_slice(), self.local_ik.as_slice()].concat(),
                )
            } else {
                (
                    [self.remote_ik.as_slice(), self.local_ik.as_slice()].concat(),
                    [self.local_ik.as_slice(), self.remote_ik.as_slice()].concat(),
                )
            };
            let mut try1 = Vec::with_capacity(first_ad.len() + auth.message.len());
            try1.extend_from_slice(&first_ad);
            try1.extend_from_slice(&auth.message);
            match self.ratchet_decrypt(
                OmemoVersion::Omemo2,
                &msg.dh_pub,
                msg.n,
                msg.pn,
                &msg.ciphertext,
                &try1,
                &auth.mac,
            ) {
                Ok(pt) => {
                    self.ad = first_ad;
                    pt
                }
                Err(first_err) => {
                    let mut try2 = Vec::with_capacity(second_ad.len() + auth.message.len());
                    try2.extend_from_slice(&second_ad);
                    try2.extend_from_slice(&auth.message);
                    match self.ratchet_decrypt(
                        OmemoVersion::Omemo2,
                        &msg.dh_pub,
                        msg.n,
                        msg.pn,
                        &msg.ciphertext,
                        &try2,
                        &auth.mac,
                    ) {
                        Ok(pt) => {
                            self.ad = second_ad;
                            pt
                        }
                        Err(_) => return Err(first_err),
                    }
                }
            }
        };
        // Once we have decrypted a message from the peer, our pending kex can be retired.
        self.pending_kex = None;
        Ok(plaintext)
    }

    /// Decrypt an incoming Legacy OMEMO 0.3 `SignalMessage` wire payload.
    pub fn decrypt_legacy_signal(&mut self, wire: &[u8]) -> Result<Vec<u8>> {
        if self.version != SESSION_VERSION_LEGACY {
            return Err(OmemoError::Crypto(format!(
                "session version mismatch: expected 3, got {}",
                self.version
            )));
        }
        let (signed_part, msg, mac8) = SignalMessageProto::decode_wire(wire)?;
        let dh_pub = decode_signal_pubkey(&msg.ratchet_key)?;

        let mut mac_input =
            Vec::with_capacity(self.remote_ik.len() + self.local_ik.len() + signed_part.len());
        mac_input.extend_from_slice(&self.remote_ik);
        mac_input.extend_from_slice(&self.local_ik);
        mac_input.extend_from_slice(signed_part);

        let plaintext = self.ratchet_decrypt(
            OmemoVersion::Legacy,
            &dh_pub,
            msg.counter,
            msg.previous_counter,
            &msg.ciphertext,
            &mac_input,
            &mac8,
        )?;
        self.pending_kex = None;
        Ok(plaintext)
    }

    #[allow(clippy::too_many_arguments)]
    fn ratchet_decrypt(
        &mut self,
        ver: OmemoVersion,
        dh_pub: &[u8; 32],
        n: u32,
        pn: u32,
        ciphertext: &[u8],
        mac_input: &[u8],
        expected_mac: &[u8],
    ) -> Result<Vec<u8>> {
        // 1. Check skipped message key cache first (handles delayed messages across DH ratchets).
        if let Some(pos) = self
            .skipped
            .iter()
            .position(|entry| &entry.dh_pub == dh_pub && entry.n == n)
        {
            let mk = self.skipped[pos].mk;
            let pt = verify_and_decrypt(ver, &mk, ciphertext, mac_input, expected_mac)?;
            self.skipped.remove(pos);
            return Ok(pt);
        }

        // Work on a clone until MAC verification & decryption succeed so forged messages never corrupt state.
        let mut next = self.clone();

        if next.dhr.as_ref() != Some(dh_pub) {
            next.skip_message_keys(pn)?;
            next.dh_ratchet(ver, dh_pub)?;
        }

        if n < next.nr {
            return Err(OmemoError::DuplicateMessage);
        }

        next.skip_message_keys(n)?;

        let ckr = next
            .ckr
            .ok_or_else(|| OmemoError::Crypto("receiving chain key missing".into()))?;
        let (mut mk, next_ckr) = kdf_ck(&ckr)?;
        next.ckr = Some(next_ckr);
        next.nr = n
            .checked_add(1)
            .ok_or_else(|| OmemoError::Crypto("receive counter overflow".into()))?;

        let pt = verify_and_decrypt(ver, &mk, ciphertext, mac_input, expected_mac)?;
        mk.zeroize();

        // Commit state transition on success.
        *self = next;
        Ok(pt)
    }

    fn skip_message_keys(&mut self, until: u32) -> Result<()> {
        if until < self.nr {
            return Ok(());
        }
        let delta = until - self.nr;
        if delta > MAX_SKIP {
            return Err(OmemoError::Crypto(format!(
                "too many skipped messages ({delta} > {MAX_SKIP})"
            )));
        }
        let Some(mut ckr) = self.ckr else {
            return Ok(());
        };
        let Some(dhr) = self.dhr else {
            return Ok(());
        };
        while self.nr < until {
            let (mk, next_ckr) = kdf_ck(&ckr)?;
            ckr = next_ckr;
            if self.skipped.len() >= MAX_SKIPPED_CACHE {
                self.skipped.pop_front();
            }
            self.skipped.push_back(SkippedMessageKey {
                dh_pub: dhr,
                n: self.nr,
                mk,
            });
            self.nr += 1;
        }
        self.ckr = Some(ckr);
        Ok(())
    }

    fn dh_ratchet(&mut self, ver: OmemoVersion, new_dhr: &[u8; 32]) -> Result<()> {
        self.pn = self.ns;
        self.ns = 0;
        self.nr = 0;
        self.dhr = Some(*new_dhr);

        let dh_recv = x25519_dh(&self.dhs.priv_key, new_dhr)?;
        let (rk1, ckr) = kdf_rk(ver, &self.root_key, &dh_recv)?;
        self.root_key = rk1;
        self.ckr = Some(ckr);

        let (new_priv, new_pub) = generate_x25519_keypair()?;
        self.dhs = X25519KeyPair {
            priv_key: new_priv,
            pub_key: new_pub,
        };
        let dh_send = x25519_dh(&self.dhs.priv_key, new_dhr)?;
        let (rk2, cks) = kdf_rk(ver, &self.root_key, &dh_send)?;
        self.root_key = rk2;
        self.cks = Some(cks);
        Ok(())
    }
}

fn kdf_rk(ver: OmemoVersion, rk: &[u8; 32], dh_out: &[u8; 32]) -> Result<([u8; 32], [u8; 32])> {
    let info: &[u8] = match ver {
        OmemoVersion::Omemo2 => b"OMEMO Root Chain",
        OmemoVersion::Legacy => b"WhisperRatchet",
    };
    let mut okm = [0u8; 64];
    hkdf_sha256(rk, dh_out, info, &mut okm)?;
    let mut rk_next = [0u8; 32];
    let mut ck_next = [0u8; 32];
    rk_next.copy_from_slice(&okm[..32]);
    ck_next.copy_from_slice(&okm[32..64]);
    okm.zeroize();
    Ok((rk_next, ck_next))
}

fn kdf_ck(ck: &[u8; 32]) -> Result<([u8; 32], [u8; 32])> {
    let mk = hmac_sha256(ck, &[0x01])?;
    let ck_next = hmac_sha256(ck, &[0x02])?;
    Ok((mk, ck_next))
}

fn derive_message_key_material(
    ver: OmemoVersion,
    mk: &[u8; 32],
) -> Result<([u8; 32], [u8; 32], [u8; 16])> {
    let info: &[u8] = match ver {
        OmemoVersion::Omemo2 => b"OMEMO Message Key Material",
        OmemoVersion::Legacy => b"WhisperMessageKeys",
    };
    let mut okm = [0u8; 80];
    hkdf_sha256(&[0u8; 32], mk, info, &mut okm)?;
    let mut enc_key = [0u8; 32];
    let mut auth_key = [0u8; 32];
    let mut iv = [0u8; 16];
    enc_key.copy_from_slice(&okm[..32]);
    auth_key.copy_from_slice(&okm[32..64]);
    iv.copy_from_slice(&okm[64..80]);
    okm.zeroize();
    Ok((enc_key, auth_key, iv))
}

fn verify_and_decrypt(
    ver: OmemoVersion,
    mk: &[u8; 32],
    ciphertext: &[u8],
    mac_input: &[u8],
    expected_mac: &[u8],
) -> Result<Vec<u8>> {
    let (mut enc_key, mut auth_key, mut iv) = derive_message_key_material(ver, mk)?;
    let mac_res = hmac_sha256_verify_prefix(&auth_key, mac_input, expected_mac);
    auth_key.zeroize();
    if let Err(e) = mac_res {
        enc_key.zeroize();
        iv.zeroize();
        return Err(e);
    }
    let pt = if ver == OmemoVersion::Omemo2 && ciphertext.is_empty() {
        Ok(Vec::new())
    } else {
        aes_256_cbc_decrypt(&enc_key, &iv, ciphertext)
    };
    enc_key.zeroize();
    iv.zeroize();
    pt
}
