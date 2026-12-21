//! Megolm v1 (`m.megolm.v1.aes-sha2`) group encryption/decryption, automatic
//! rotation on timer/count/membership change, and fail-closed encrypted-room checks.

use crate::crypto::olm::OlmMachine;
use crate::crypto::store::{
    CryptoStore, StoredInboundMegolm, StoredOutboundMegolm, StoredRoomEncryption, TrustLevel,
};
use crate::types::MatrixEvent;
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use vodozemac::megolm::{
    ExportedSessionKey, GroupSession, GroupSessionPickle, InboundGroupSession,
    InboundGroupSessionPickle, MegolmMessage, SessionConfig, SessionKey,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecryptedRoomEvent {
    pub event_type: String,
    pub content: Value,
    pub session_id: String,
    pub sender_key: String,
    pub message_index: u32,
}

pub struct MegolmMachine {
    pickle_key: [u8; 32],
    store: Arc<dyn CryptoStore>,
}

impl MegolmMachine {
    pub fn new(pickle_key: [u8; 32], store: Arc<dyn CryptoStore>) -> Self {
        Self { pickle_key, store }
    }

    pub fn is_room_encrypted(&self, room_id: &str) -> bool {
        self.store
            .get_room_encryption(room_id)
            .map(|c| c.encrypted)
            .unwrap_or(false)
    }

    pub fn set_room_encrypted(
        &self,
        room_id: &str,
        rotation_ms: u64,
        rotation_msgs: u64,
    ) -> Result<()> {
        self.store.set_room_encryption(
            room_id,
            &StoredRoomEncryption {
                encrypted: true,
                algorithm: "m.megolm.v1.aes-sha2".to_string(),
                rotation_ms: if rotation_ms == 0 {
                    604_800_000
                } else {
                    rotation_ms
                },
                rotation_msgs: if rotation_msgs == 0 {
                    100
                } else {
                    rotation_msgs
                },
            },
        )
    }

    /// Force-rotate the outbound Megolm session for `room_id` (e.g., on member leave/kick/ban
    /// or device removal).
    pub fn rotate_room_session(&self, room_id: &str) -> Result<()> {
        self.store.delete_outbound_megolm(room_id)
    }

    /// Ensure an active, non-expired outbound Megolm session exists for `room_id`.
    /// Returns `(GroupSession, StoredOutboundMegolm, is_new)`.
    fn get_or_create_outbound(
        &self,
        room_id: &str,
        own_curve25519_key: &str,
    ) -> Result<(GroupSession, StoredOutboundMegolm)> {
        let cfg = self.store.get_room_encryption(room_id)?;
        let now_ms = chrono::Utc::now().timestamp_millis();

        if let Some(existing) = self.store.get_outbound_megolm(room_id)? {
            let age_ms = (now_ms - existing.created_at).max(0) as u64;
            let max_ms = if cfg.rotation_ms == 0 {
                604_800_000
            } else {
                cfg.rotation_ms
            };
            let max_msgs = if cfg.rotation_msgs == 0 {
                100
            } else {
                cfg.rotation_msgs
            };
            if age_ms < max_ms && existing.message_count < max_msgs {
                let gsp = GroupSessionPickle::from_encrypted(&existing.pickle, &self.pickle_key)
                    .map_err(|e| {
                        MatrixError::Crypto(format!("unpickle outbound Megolm failed: {e}"))
                    })?;
                let gs = GroupSession::from_pickle(gsp);
                return Ok((gs, existing));
            }
        }

        let gs = GroupSession::new(SessionConfig::version_1());
        let sid = gs.session_id();
        let stored = StoredOutboundMegolm {
            room_id: room_id.to_string(),
            session_id: sid.clone(),
            pickle: gs.pickle().encrypt(&self.pickle_key),
            created_at: now_ms,
            message_count: 0,
            shared_devices: BTreeMap::new(),
        };
        self.store.save_outbound_megolm(&stored)?;

        // Also store inbound copy so we can decrypt our own sent messages
        let inbound = InboundGroupSession::new(&gs.session_key(), SessionConfig::version_1());
        self.store.save_inbound_megolm(&StoredInboundMegolm {
            room_id: room_id.to_string(),
            sender_key: own_curve25519_key.to_string(),
            session_id: sid,
            pickle: inbound.pickle().encrypt(&self.pickle_key),
            forwarding_chain: Vec::new(),
            backed_up: false,
        })?;

        Ok((gs, stored))
    }

    /// Build `m.room_key` to-device Olm payloads for any recipient devices that
    /// have not yet received the current outbound Megolm session.
    pub fn prepare_room_key_shares(
        &self,
        olm: &OlmMachine,
        room_id: &str,
        recipient_user_ids: &[String],
    ) -> Result<BTreeMap<String, BTreeMap<String, Value>>> {
        let (gs, mut stored) = self.get_or_create_outbound(room_id, &olm.curve25519_key_b64())?;
        let session_key_b64 = gs.session_key().to_base64();
        let session_id = gs.session_id();

        let room_key_content = json!({
            "algorithm": "m.megolm.v1.aes-sha2",
            "room_id": room_id,
            "session_id": session_id,
            "session_key": session_key_b64,
        });

        let mut messages: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for uid in recipient_user_ids {
            let devices = self.store.list_user_devices(uid)?;
            for dev in devices {
                if (dev.user_id == olm.user_id && dev.device_id == olm.device_id)
                    || dev.trust == TrustLevel::Blacklisted
                {
                    continue;
                }
                let already = stored
                    .shared_devices
                    .get(&dev.user_id)
                    .map(|list| list.contains(&dev.device_id))
                    .unwrap_or(false);
                if already {
                    continue;
                }

                if let Ok(enc) =
                    olm.encrypt_to_device(&dev.user_id, &dev, "m.room_key", &room_key_content)
                {
                    messages
                        .entry(dev.user_id.clone())
                        .or_default()
                        .insert(dev.device_id.clone(), enc);
                    stored
                        .shared_devices
                        .entry(dev.user_id.clone())
                        .or_default()
                        .push(dev.device_id.clone());
                }
            }
        }

        self.store.save_outbound_megolm(&stored)?;
        Ok(messages)
    }

    /// Encrypt a room event into an `m.room.encrypted` (`m.megolm.v1.aes-sha2`) payload.
    pub fn encrypt_room_event(
        &self,
        olm: &OlmMachine,
        room_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<Value> {
        let (mut gs, mut stored) =
            self.get_or_create_outbound(room_id, &olm.curve25519_key_b64())?;

        let inner = json!({
            "type": event_type,
            "content": content,
            "room_id": room_id,
        });

        let msg = gs.encrypt(inner.to_string());
        let session_id = gs.session_id();
        stored.pickle = gs.pickle().encrypt(&self.pickle_key);
        stored.message_count += 1;
        self.store.save_outbound_megolm(&stored)?;

        let mut encrypted = json!({
            "algorithm": "m.megolm.v1.aes-sha2",
            "sender_key": olm.curve25519_key_b64(),
            "device_id": olm.device_id,
            "session_id": session_id,
            "ciphertext": msg.to_base64(),
        });
        // Per Matrix CS spec §13.2.1 (Relationships in encrypted rooms), `m.relates_to` must be
        // present on the outer `m.room.encrypted` event so homeservers and clients (Element /
        // Element X / Synapse) can index threads, edits, replies, and poll references.
        if let Some(rel) = content.get("m.relates_to")
            && !rel.is_null()
        {
            encrypted["m.relates_to"] = rel.clone();
        }
        Ok(encrypted)
    }

    /// Merge and persist an inbound Megolm session so a lower `first_known_index`
    /// ratchet is never overwritten by a higher-index copy.
    pub(crate) fn save_or_merge_inbound(
        store: &dyn CryptoStore,
        pickle_key: &[u8; 32],
        room_id: &str,
        sender_key: &str,
        session_id: &str,
        mut inbound: InboundGroupSession,
        forwarding_chain: Vec<String>,
        backed_up: bool,
    ) -> Result<()> {
        if let Some(existing) = store.get_inbound_megolm(room_id, sender_key, session_id)?
            && let Ok(igp) = InboundGroupSessionPickle::from_encrypted(&existing.pickle, pickle_key)
        {
            let mut prev = InboundGroupSession::from_pickle(igp);
            let prev_idx = prev.first_known_index();
            let merged = match prev.merge(&mut inbound) {
                Some(m) => m,
                None => prev,
            };
            let improved = merged.first_known_index() < prev_idx;
            let chain = if improved && !forwarding_chain.is_empty() {
                forwarding_chain
            } else {
                existing.forwarding_chain
            };
            return store.save_inbound_megolm(&StoredInboundMegolm {
                room_id: room_id.to_string(),
                sender_key: sender_key.to_string(),
                session_id: session_id.to_string(),
                pickle: merged.pickle().encrypt(pickle_key),
                forwarding_chain: chain,
                backed_up: if improved { backed_up } else { existing.backed_up || backed_up },
            });
        }

        store.save_inbound_megolm(&StoredInboundMegolm {
            room_id: room_id.to_string(),
            sender_key: sender_key.to_string(),
            session_id: session_id.to_string(),
            pickle: inbound.pickle().encrypt(pickle_key),
            forwarding_chain,
            backed_up,
        })
    }

    /// Import an inbound Megolm session key (from `m.room_key` or `m.forwarded_room_key`).
    /// Accepts both full `SessionKey` (`m.room_key`) and `ExportedSessionKey` (`m.forwarded_room_key`).
    pub fn import_room_key(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
        session_key_b64: &str,
        forwarding_chain: Vec<String>,
    ) -> Result<()> {
        let inbound = if let Ok(key) = SessionKey::from_base64(session_key_b64) {
            InboundGroupSession::new(&key, SessionConfig::version_1())
        } else if let Ok(exp) = ExportedSessionKey::from_base64(session_key_b64) {
            InboundGroupSession::import(&exp, SessionConfig::version_1())
        } else {
            return Err(MatrixError::Crypto(
                "invalid Megolm session_key (neither SessionKey nor ExportedSessionKey)".into(),
            ));
        };
        if inbound.session_id() != session_id {
            return Err(MatrixError::Crypto(
                "Megolm session_id mismatch on import".into(),
            ));
        }

        Self::save_or_merge_inbound(
            self.store.as_ref(),
            &self.pickle_key,
            room_id,
            sender_key,
            session_id,
            inbound,
            forwarding_chain,
            false,
        )
    }

    /// Decrypt an `m.room.encrypted` (`m.megolm.v1.aes-sha2`) room event.
    pub fn decrypt_room_event(
        &self,
        room_id: &str,
        ev: &MatrixEvent,
    ) -> Result<DecryptedRoomEvent> {
        let algo = ev.content["algorithm"].as_str().unwrap_or("");
        if algo != "m.megolm.v1.aes-sha2" {
            return Err(MatrixError::Crypto(format!(
                "unsupported room encryption algorithm: {algo}"
            )));
        }
        let sender_key = ev.content["sender_key"]
            .as_str()
            .ok_or_else(|| MatrixError::Crypto("missing sender_key".into()))?;
        let session_id = ev.content["session_id"]
            .as_str()
            .ok_or_else(|| MatrixError::Crypto("missing session_id".into()))?;
        let ct_b64 = ev.content["ciphertext"]
            .as_str()
            .ok_or_else(|| MatrixError::Crypto("missing ciphertext".into()))?;

        let stored = self
            .store
            .get_inbound_megolm(room_id, sender_key, session_id)?
            .ok_or_else(|| {
                MatrixError::Crypto(format!("missing Megolm inbound key for session {session_id}"))
            })?;

        let igp = InboundGroupSessionPickle::from_encrypted(&stored.pickle, &self.pickle_key)
            .map_err(|e| MatrixError::Crypto(format!("unpickle inbound Megolm failed: {e}")))?;
        let mut inbound = InboundGroupSession::from_pickle(igp);

        let msg = MegolmMessage::from_base64(ct_b64)
            .map_err(|e| MatrixError::Crypto(format!("invalid MegolmMessage: {e}")))?;
        let res = inbound
            .decrypt(&msg)
            .map_err(|e| MatrixError::Crypto(format!("Megolm decrypt failed: {e}")))?;

        let payload: Value = serde_json::from_slice(&res.plaintext)
            .map_err(|e| MatrixError::Serialization(format!("invalid Megolm JSON: {e}")))?;

        if let Some(inner_room) = payload["room_id"].as_str()
            && inner_room != room_id
        {
            return Err(MatrixError::Crypto(
                "Megolm inner room_id mismatch (possible replay across rooms)".into(),
            ));
        }

        let mut dec_content = payload["content"].clone();
        // Per Matrix CS spec §13.2.1, clients like Element / Element X place `m.relates_to` only
        // on the outer `m.room.encrypted` event. Merge it back into decrypted content if absent.
        if let Some(outer_rel) = ev.content.get("m.relates_to")
            && !outer_rel.is_null()
            && let Some(obj) = dec_content.as_object_mut()
            && !obj.contains_key("m.relates_to")
        {
            obj.insert("m.relates_to".to_string(), outer_rel.clone());
        }

        Ok(DecryptedRoomEvent {
            event_type: payload["type"].as_str().unwrap_or("").to_string(),
            content: dec_content,
            session_id: session_id.to_string(),
            sender_key: sender_key.to_string(),
            message_index: res.message_index,
        })
    }
}
