//! PEP device list, bundle, and `<encrypted>` XML stanza builders and parsers
//! for both OMEMO 2 (`urn:xmpp:omemo:2`) and Legacy OMEMO (`eu.siacs.conversations.axolotl`).

use std::io::Cursor;

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use quick_xml::XmlVersion;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{NsReader, Writer};
use serde::{Deserialize, Serialize};

use crate::crypto::{decode_signal_pubkey, encode_signal_pubkey};
use crate::{
    EncryptedEnvelope, EncryptedKeyElement, NS_OMEMO_LEGACY, NS_OMEMO2,
    NS_OMEMO2_DEVICES, OmemoError, OmemoVersion, PreKeyBundle, Result,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceListEntry {
    pub id: u32,
    pub label: Option<String>,
}

/// Serialize a device list for PEP publishing (`<devices xmlns='urn:xmpp:omemo:2'>`
/// per XEP-0384 or `<list xmlns='eu.siacs.conversations.axolotl'>`).
pub fn build_device_list(version: OmemoVersion, devices: &[DeviceListEntry]) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let (root_name, root_ns) = match version {
        OmemoVersion::Omemo2 => ("devices", NS_OMEMO2),
        OmemoVersion::Legacy => ("list", NS_OMEMO_LEGACY),
    };
    let mut root = BytesStart::new(root_name);
    root.push_attribute(("xmlns", root_ns));
    writer
        .write_event(Event::Start(root))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    for d in devices {
        let mut dev = BytesStart::new("device");
        let id_str = d.id.to_string();
        dev.push_attribute(("id", id_str.as_str()));
        if version == OmemoVersion::Omemo2
            && let Some(ref label) = d.label
                && !label.is_empty() {
                    dev.push_attribute(("label", label.as_str()));
                }
        writer
            .write_event(Event::Empty(dev))
            .map_err(|e| OmemoError::Sce(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new(root_name)))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    String::from_utf8(writer.into_inner().into_inner()).map_err(|e| OmemoError::Sce(e.to_string()))
}

/// Parse a PEP device list XML (`<devices>` / `<list>`, optionally wrapped in `<item>`).
pub fn parse_device_list(version: OmemoVersion, xml: &str) -> Result<Vec<DeviceListEntry>> {
    let mut reader = NsReader::from_str(xml);
    let expected_root = match version {
        OmemoVersion::Omemo2 => "devices",
        OmemoVersion::Legacy => "list",
    };

    let mut in_root = false;
    let mut out: Vec<DeviceListEntry> = Vec::new();

    loop {
        let (ns, ev) = reader
            .read_resolved_event()
            .map_err(|e| OmemoError::Sce(format!("invalid device list XML: {e}")))?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let local_name = e.local_name();
                let local = local_name.as_ref();
                let ns_str = bound_ns(&ns);
                let ns_matches = match version {
                    // XEP-0384 specifies `urn:xmpp:omemo:2`; also accept `urn:xmpp:omemo:2:devices`
                    // for backwards compatibility with older Ward-Rust nodes.
                    OmemoVersion::Omemo2 => {
                        ns_str == NS_OMEMO2 || ns_str == NS_OMEMO2_DEVICES || ns_str.is_empty()
                    }
                    OmemoVersion::Legacy => ns_str == NS_OMEMO_LEGACY || ns_str.is_empty(),
                };
                if local == expected_root && ns_matches {
                    if !is_empty {
                        in_root = true;
                    }
                } else if in_root && local == "device"
                    && let Some(id_str) = get_attr(e, "id")
                        && let Ok(id) = id_str.trim().parse::<u32>()
                            && id > 0 && !out.iter().any(|d| d.id == id) {
                                let label = if version == OmemoVersion::Omemo2 {
                                    get_attr(e, "label").filter(|s| !s.is_empty())
                                } else {
                                    None
                                };
                                out.push(DeviceListEntry { id, label });
                            }
            }
            Event::End(ref e) => {
                if e.local_name().as_ref() == expected_root {
                    in_root = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

/// Serialize a `PreKeyBundle` to its PEP XML `<bundle>` element.
pub fn build_bundle(bundle: &PreKeyBundle) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    match bundle.version {
        OmemoVersion::Omemo2 => {
            let mut root = BytesStart::new("bundle");
            root.push_attribute(("xmlns", NS_OMEMO2));
            writer
                .write_event(Event::Start(root))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;

            let mut spk = BytesStart::new("spk");
            let spk_id = bundle.signed_prekey_id.to_string();
            spk.push_attribute(("id", spk_id.as_str()));
            write_text_elem(&mut writer, spk, "spk", &B64.encode(&bundle.signed_prekey))?;

            write_text_elem(
                &mut writer,
                BytesStart::new("spks"),
                "spks",
                &B64.encode(&bundle.signed_prekey_sig),
            )?;
            write_text_elem(
                &mut writer,
                BytesStart::new("ik"),
                "ik",
                &B64.encode(&bundle.identity_key),
            )?;

            writer
                .write_event(Event::Start(BytesStart::new("prekeys")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
            for (pk_id, pk_bytes) in &bundle.prekeys {
                let mut pk = BytesStart::new("pk");
                let id_s = pk_id.to_string();
                pk.push_attribute(("id", id_s.as_str()));
                write_text_elem(&mut writer, pk, "pk", &B64.encode(pk_bytes))?;
            }
            writer
                .write_event(Event::End(BytesEnd::new("prekeys")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("bundle")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
        }
        OmemoVersion::Legacy => {
            let mut root = BytesStart::new("bundle");
            root.push_attribute(("xmlns", NS_OMEMO_LEGACY));
            writer
                .write_event(Event::Start(root))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;

            let spk_wire = encode_signal_pubkey(&decode_signal_pubkey(&bundle.signed_prekey)?);
            let ik_wire = encode_signal_pubkey(&decode_signal_pubkey(&bundle.identity_key)?);

            let mut spk = BytesStart::new("signedPreKeyPublic");
            let spk_id = bundle.signed_prekey_id.to_string();
            spk.push_attribute(("signedPreKeyId", spk_id.as_str()));
            write_text_elem(
                &mut writer,
                spk,
                "signedPreKeyPublic",
                &B64.encode(&spk_wire),
            )?;

            write_text_elem(
                &mut writer,
                BytesStart::new("signedPreKeySignature"),
                "signedPreKeySignature",
                &B64.encode(&bundle.signed_prekey_sig),
            )?;
            write_text_elem(
                &mut writer,
                BytesStart::new("identityKey"),
                "identityKey",
                &B64.encode(&ik_wire),
            )?;

            writer
                .write_event(Event::Start(BytesStart::new("prekeys")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
            for (pk_id, pk_bytes) in &bundle.prekeys {
                let pk_wire = encode_signal_pubkey(&decode_signal_pubkey(pk_bytes)?);
                let mut pk = BytesStart::new("preKeyPublic");
                let id_s = pk_id.to_string();
                pk.push_attribute(("preKeyId", id_s.as_str()));
                write_text_elem(&mut writer, pk, "preKeyPublic", &B64.encode(&pk_wire))?;
            }
            writer
                .write_event(Event::End(BytesEnd::new("prekeys")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
            writer
                .write_event(Event::End(BytesEnd::new("bundle")))
                .map_err(|e| OmemoError::Sce(e.to_string()))?;
        }
    }
    String::from_utf8(writer.into_inner().into_inner()).map_err(|e| OmemoError::Sce(e.to_string()))
}

/// Parse a PEP `<bundle>` XML element into a `PreKeyBundle`.
pub fn parse_bundle(version: OmemoVersion, device_id: u32, xml: &str) -> Result<PreKeyBundle> {
    let mut reader = NsReader::from_str(xml);
    let mut ik: Option<Vec<u8>> = None;
    let mut spk_id: Option<u32> = None;
    let mut spk: Option<Vec<u8>> = None;
    let mut spks: Option<Vec<u8>> = None;
    let mut prekeys: Vec<(u32, Vec<u8>)> = Vec::new();

    let mut cur_tag: Option<(String, Option<u32>, String)> = None;
    let mut in_bundle = false;
    let mut in_prekeys = false;

    loop {
        let (_ns, ev) = reader
            .read_resolved_event()
            .map_err(|e| OmemoError::Sce(format!("invalid bundle XML: {e}")))?;
        match ev {
            Event::Start(ref e) => {
                let local = e.local_name().as_ref().to_owned();
                if local == "bundle" {
                    in_bundle = true;
                } else if in_bundle && local == "prekeys" {
                    in_prekeys = true;
                } else if in_bundle {
                    let id_attr = match (version, local.as_str()) {
                        (OmemoVersion::Omemo2, "spk") | (OmemoVersion::Omemo2, "pk") => {
                            get_attr(e, "id").and_then(|s| s.trim().parse::<u32>().ok())
                        }
                        (OmemoVersion::Legacy, "signedPreKeyPublic") => {
                            get_attr(e, "signedPreKeyId").and_then(|s| s.trim().parse::<u32>().ok())
                        }
                        (OmemoVersion::Legacy, "preKeyPublic") => {
                            get_attr(e, "preKeyId").and_then(|s| s.trim().parse::<u32>().ok())
                        }
                        _ => None,
                    };
                    cur_tag = Some((local, id_attr, String::new()));
                }
            }
            Event::Text(ref e) => {
                if let Some((_, _, ref mut acc)) = cur_tag {
                    acc.push_str(&e.xml10_content());
                }
            }
            Event::End(ref e) => {
                let local_name = e.local_name();
                let local = local_name.as_ref();
                if local == "bundle" {
                    in_bundle = false;
                } else if local == "prekeys" {
                    in_prekeys = false;
                } else if let Some((tag, id_attr, text)) = cur_tag.take() {
                    let decoded = decode_b64_trimmed(&text)?;
                    match (version, tag.as_str()) {
                        (OmemoVersion::Omemo2, "spk") => {
                            spk_id = id_attr;
                            spk = Some(decoded);
                        }
                        (OmemoVersion::Omemo2, "spks") => spks = Some(decoded),
                        (OmemoVersion::Omemo2, "ik") => ik = Some(decoded),
                        (OmemoVersion::Omemo2, "pk") if in_prekeys => {
                            if let Some(pid) = id_attr {
                                prekeys.push((pid, decoded));
                            }
                        }
                        (OmemoVersion::Legacy, "signedPreKeyPublic") => {
                            spk_id = id_attr;
                            spk = Some(decoded);
                        }
                        (OmemoVersion::Legacy, "signedPreKeySignature") => spks = Some(decoded),
                        (OmemoVersion::Legacy, "identityKey") => ik = Some(decoded),
                        (OmemoVersion::Legacy, "preKeyPublic") if in_prekeys => {
                            if let Some(pid) = id_attr {
                                prekeys.push((pid, decoded));
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(PreKeyBundle {
        version,
        device_id,
        identity_key: ik.ok_or_else(|| OmemoError::InvalidKey("bundle missing identity key".into()))?,
        signed_prekey_id: spk_id
            .ok_or_else(|| OmemoError::InvalidKey("bundle missing signed prekey id".into()))?,
        signed_prekey: spk
            .ok_or_else(|| OmemoError::InvalidKey("bundle missing signed prekey".into()))?,
        signed_prekey_sig: spks
            .ok_or_else(|| OmemoError::InvalidKey("bundle missing signed prekey signature".into()))?,
        prekeys,
    })
}

/// Serialize an `EncryptedEnvelope` to its `<encrypted>` XML stanza child element.
pub fn build_encrypted(env: &EncryptedEnvelope) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut root = BytesStart::new("encrypted");
    let ns = match env.version {
        OmemoVersion::Omemo2 => NS_OMEMO2,
        OmemoVersion::Legacy => NS_OMEMO_LEGACY,
    };
    root.push_attribute(("xmlns", ns));
    writer
        .write_event(Event::Start(root))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    let mut header = BytesStart::new("header");
    let sid_s = env.sender_device_id.to_string();
    header.push_attribute(("sid", sid_s.as_str()));
    writer
        .write_event(Event::Start(header))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    match env.version {
        OmemoVersion::Omemo2 => {
            for (jid, elems) in &env.keys {
                let mut keys_el = BytesStart::new("keys");
                keys_el.push_attribute(("jid", jid.as_str()));
                writer
                    .write_event(Event::Start(keys_el))
                    .map_err(|e| OmemoError::Sce(e.to_string()))?;
                for k in elems {
                    let mut key_el = BytesStart::new("key");
                    let rid_s = k.rid.to_string();
                    key_el.push_attribute(("rid", rid_s.as_str()));
                    if k.prekey {
                        key_el.push_attribute(("kex", "true"));
                    }
                    write_text_elem(&mut writer, key_el, "key", &B64.encode(&k.payload))?;
                }
                writer
                    .write_event(Event::End(BytesEnd::new("keys")))
                    .map_err(|e| OmemoError::Sce(e.to_string()))?;
            }
        }
        OmemoVersion::Legacy => {
            for (_jid, elems) in &env.keys {
                for k in elems {
                    let mut key_el = BytesStart::new("key");
                    let rid_s = k.rid.to_string();
                    key_el.push_attribute(("rid", rid_s.as_str()));
                    if k.prekey {
                        key_el.push_attribute(("prekey", "true"));
                    }
                    write_text_elem(&mut writer, key_el, "key", &B64.encode(&k.payload))?;
                }
            }
            if let Some(ref iv) = env.iv {
                write_text_elem(&mut writer, BytesStart::new("iv"), "iv", &B64.encode(iv))?;
            }
        }
    }

    writer
        .write_event(Event::End(BytesEnd::new("header")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    if let Some(ref payload) = env.payload
        && !payload.is_empty() {
            write_text_elem(
                &mut writer,
                BytesStart::new("payload"),
                "payload",
                &B64.encode(payload),
            )?;
        }

    writer
        .write_event(Event::End(BytesEnd::new("encrypted")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    String::from_utf8(writer.into_inner().into_inner()).map_err(|e| OmemoError::Sce(e.to_string()))
}

/// Parse an `<encrypted>` XML stanza child element (auto-detecting OMEMO 2 vs Legacy OMEMO).
pub fn parse_encrypted(xml: &str) -> Result<EncryptedEnvelope> {
    let mut reader = NsReader::from_str(xml);
    let mut version: Option<OmemoVersion> = None;
    let mut sid: Option<u32> = None;
    let mut keys: Vec<(String, Vec<EncryptedKeyElement>)> = Vec::new();
    let mut legacy_keys: Vec<EncryptedKeyElement> = Vec::new();
    let mut iv: Option<Vec<u8>> = None;
    let mut payload: Option<Vec<u8>> = None;

    let mut current_jid: Option<String> = None;
    let mut current_jid_keys: Vec<EncryptedKeyElement> = Vec::new();
    let mut current_key: Option<(u32, bool, String)> = None;
    let mut current_text_tag: Option<(String, String)> = None;

    loop {
        let (ns, ev) = reader
            .read_resolved_event()
            .map_err(|e| OmemoError::Sce(format!("invalid encrypted XML: {e}")))?;
        match ev {
            Event::Start(ref e) => {
                let local_name = e.local_name();
                let local = local_name.as_ref();
                let ns_str = bound_ns(&ns);
                if local == "encrypted" && version.is_none() {
                    version = match ns_str {
                        NS_OMEMO2 => Some(OmemoVersion::Omemo2),
                        NS_OMEMO_LEGACY => Some(OmemoVersion::Legacy),
                        other => {
                            return Err(OmemoError::Sce(format!(
                                "unsupported OMEMO encrypted namespace: {other}"
                            )));
                        }
                    };
                } else if local == "header" {
                    sid = get_attr(e, "sid").and_then(|s| s.trim().parse::<u32>().ok());
                } else if local == "keys" && version == Some(OmemoVersion::Omemo2) {
                    current_jid = Some(get_attr(e, "jid").unwrap_or_default());
                    current_jid_keys.clear();
                } else if local == "key" {
                    let rid = get_attr(e, "rid")
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .ok_or_else(|| OmemoError::Sce("key element missing rid".into()))?;
                    let prekey = match version {
                        Some(OmemoVersion::Omemo2) => is_true_attr(get_attr(e, "kex").as_deref()),
                        Some(OmemoVersion::Legacy) => is_true_attr(get_attr(e, "prekey").as_deref()),
                        None => false,
                    };
                    current_key = Some((rid, prekey, String::new()));
                } else if local == "iv" || local == "payload" {
                    current_text_tag = Some((local.to_owned(), String::new()));
                }
            }
            Event::Text(ref e) => {
                let t = e.xml10_content();
                if let Some((_, _, ref mut acc)) = current_key {
                    acc.push_str(&t);
                } else if let Some((_, ref mut acc)) = current_text_tag {
                    acc.push_str(&t);
                }
            }
            Event::End(ref e) => {
                let local_name = e.local_name();
                let local = local_name.as_ref();
                if local == "key" {
                    if let Some((rid, prekey, b64)) = current_key.take() {
                        let bytes = decode_b64_trimmed(&b64)?;
                        let el = EncryptedKeyElement {
                            rid,
                            prekey,
                            payload: bytes,
                        };
                        if current_jid.is_some() {
                            current_jid_keys.push(el);
                        } else {
                            legacy_keys.push(el);
                        }
                    }
                } else if local == "keys" {
                    if let Some(jid) = current_jid.take() {
                        keys.push((jid, std::mem::take(&mut current_jid_keys)));
                    }
                } else if (local == "iv" || local == "payload")
                    && let Some((tag, b64)) = current_text_tag.take() {
                        let trimmed = b64.trim();
                        if !trimmed.is_empty() {
                            let bytes = decode_b64_trimmed(trimmed)?;
                            if tag == "iv" {
                                iv = Some(bytes);
                            } else {
                                payload = Some(bytes);
                            }
                        }
                    }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    let version = version.ok_or_else(|| OmemoError::Sce("missing <encrypted> root".into()))?;
    let sender_device_id =
        sid.ok_or_else(|| OmemoError::Sce("encrypted <header> missing sid".into()))?;
    if version == OmemoVersion::Legacy && !legacy_keys.is_empty() {
        keys.push((String::new(), legacy_keys));
    }

    Ok(EncryptedEnvelope {
        version,
        sender_device_id,
        keys,
        iv,
        payload,
    })
}

/// Returns `true` if `env` is a key-exchange-only message with no encrypted body/SCE payload.
pub fn is_key_exchange(env: &EncryptedEnvelope) -> bool {
    let empty_payload = env.payload.as_ref().is_none_or(|p| p.is_empty());
    match env.version {
        OmemoVersion::Omemo2 => empty_payload,
        OmemoVersion::Legacy => empty_payload || env.iv.as_ref().is_none_or(|v| v.is_empty()),
    }
}

fn bound_ns<'a>(ns: &'a quick_xml::name::ResolveResult<'a>) -> &'a str {
    match ns {
        quick_xml::name::ResolveResult::Bound(b) => b.as_ref(),
        _ => "",
    }
}

fn get_attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == name {
            return attr
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned());
        }
    }
    None
}

fn is_true_attr(val: Option<&str>) -> bool {
    matches!(val.map(str::trim), Some("true" | "1"))
}

fn decode_b64_trimmed(s: &str) -> Result<Vec<u8>> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    B64.decode(cleaned)
        .map_err(|e| OmemoError::Crypto(format!("invalid base64: {e}")))
}

fn write_text_elem(
    writer: &mut Writer<Cursor<Vec<u8>>>,
    start: BytesStart<'_>,
    tag: &str,
    text: &str,
) -> Result<()> {
    writer
        .write_event(Event::Start(start))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::Text(BytesText::new(text)))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|e| OmemoError::Sce(e.to_string()))
}
