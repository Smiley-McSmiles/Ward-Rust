//! SASL authentication mechanisms for XMPP (RFC 6120 §6, RFC 5802, RFC 7677, RFC 4616).
//!
//! Supports:
//! - `SCRAM-SHA-256-PLUS` (with `tls-exporter` / `tls-server-end-point` channel binding)
//! - `SCRAM-SHA-256`
//! - `SCRAM-SHA-1-PLUS` (with `tls-exporter` / `tls-server-end-point` channel binding)
//! - `SCRAM-SHA-1`
//! - `PLAIN`
//! - `EXTERNAL`

use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use uuid::Uuid;

use crate::{Result, XmppError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaslMechanism {
    ScramSha256Plus,
    ScramSha256,
    ScramSha1Plus,
    ScramSha1,
    Plain,
    External,
}

impl SaslMechanism {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ScramSha256Plus => "SCRAM-SHA-256-PLUS",
            Self::ScramSha256 => "SCRAM-SHA-256",
            Self::ScramSha1Plus => "SCRAM-SHA-1-PLUS",
            Self::ScramSha1 => "SCRAM-SHA-1",
            Self::Plain => "PLAIN",
            Self::External => "EXTERNAL",
        }
    }

    pub fn from_wire(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "SCRAM-SHA-256-PLUS" => Some(Self::ScramSha256Plus),
            "SCRAM-SHA-256" => Some(Self::ScramSha256),
            "SCRAM-SHA-1-PLUS" => Some(Self::ScramSha1Plus),
            "SCRAM-SHA-1" => Some(Self::ScramSha1),
            "PLAIN" => Some(Self::Plain),
            "EXTERNAL" => Some(Self::External),
            _ => None,
        }
    }
}

/// Select the strongest mutually supported SASL mechanism.
pub fn select_mechanism(
    offered: &[String],
    has_tls: bool,
    has_channel_binding: bool,
    allow_plain: bool,
    use_external: bool,
) -> Option<SaslMechanism> {
    let has = |m: SaslMechanism| {
        offered
            .iter()
            .any(|o| SaslMechanism::from_wire(o) == Some(m))
    };

    if use_external && has_tls && has(SaslMechanism::External) {
        return Some(SaslMechanism::External);
    }
    if has_tls && has_channel_binding && has(SaslMechanism::ScramSha256Plus) {
        return Some(SaslMechanism::ScramSha256Plus);
    }
    if has(SaslMechanism::ScramSha256) {
        return Some(SaslMechanism::ScramSha256);
    }
    if has_tls && has_channel_binding && has(SaslMechanism::ScramSha1Plus) {
        return Some(SaslMechanism::ScramSha1Plus);
    }
    if has(SaslMechanism::ScramSha1) {
        return Some(SaslMechanism::ScramSha1);
    }
    if has_tls && allow_plain && has(SaslMechanism::Plain) {
        return Some(SaslMechanism::Plain);
    }
    None
}

/// Channel binding input for SCRAM-*-PLUS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelBinding {
    None,
    TlsServerEndPoint(Vec<u8>),
    TlsExporter(Vec<u8>),
}

/// Compute `tls-server-end-point` channel-binding data (RFC 5929 §4.1) from a DER-encoded
/// X.509 leaf certificate.
///
/// Uses SHA-256 for MD5/SHA-1/SHA-256/unknown signature algorithms, and the certificate's own
/// hash algorithm for SHA-384 / SHA-512 signatures.
pub fn tls_server_end_point_from_der(cert_der: &[u8]) -> Vec<u8> {
    // OIDs in DER:
    // sha384WithRSAEncryption: 1.2.840.113549.1.1.12 -> 06 09 2a 86 48 86 f7 0d 01 01 0c
    // sha512WithRSAEncryption: 1.2.840.113549.1.1.13 -> 06 09 2a 86 48 86 f7 0d 01 01 0d
    // ecdsa-with-SHA384:       1.2.840.10045.4.3.3   -> 06 08 2a 86 48 ce 3d 04 03 03
    // ecdsa-with-SHA512:       1.2.840.10045.4.3.4   -> 06 08 2a 86 48 ce 3d 04 03 04
    const SHA384_OIDS: &[&[u8]] = &[
        &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c],
        &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03],
    ];
    const SHA512_OIDS: &[&[u8]] = &[
        &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d],
        &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04],
    ];

    if let Some(sig_alg) = extract_cert_sig_alg_slice(cert_der) {
        if SHA384_OIDS.iter().any(|oid| contains_subslice(sig_alg, oid)) {
            return Sha384::digest(cert_der).to_vec();
        }
        if SHA512_OIDS.iter().any(|oid| contains_subslice(sig_alg, oid)) {
            return Sha512::digest(cert_der).to_vec();
        }
    }
    Sha256::digest(cert_der).to_vec()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn extract_cert_sig_alg_slice(der: &[u8]) -> Option<&[u8]> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let (_, cert_body) = read_der_tlv(der)?;
    let (tbs_len, _) = read_der_tlv_with_len(cert_body)?;
    let rest = cert_body.get(tbs_len..)?;
    let (alg_total_len, _) = read_der_tlv_with_len(rest)?;
    rest.get(..alg_total_len)
}

fn read_der_tlv(data: &[u8]) -> Option<(u8, &[u8])> {
    let (_, body) = read_der_tlv_with_len(data)?;
    Some((data[0], body))
}

fn read_der_tlv_with_len(data: &[u8]) -> Option<(usize, &[u8])> {
    if data.len() < 2 {
        return None;
    }
    let len_byte = data[1];
    let (hdr_len, len) = if len_byte & 0x80 == 0 {
        (2usize, usize::from(len_byte))
    } else {
        let num_bytes = usize::from(len_byte & 0x7f);
        if num_bytes == 0 || num_bytes > 4 || data.len() < 2 + num_bytes {
            return None;
        }
        let mut l = 0usize;
        for &b in &data[2..2 + num_bytes] {
            l = (l << 8) | usize::from(b);
        }
        (2 + num_bytes, l)
    };
    let end = hdr_len.checked_add(len)?;
    let body = data.get(hdr_len..end)?;
    Some((end, body))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScramState {
    Initial,
    SentFirst,
    SentFinal,
    Verified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScramHash {
    Sha1,
    Sha256,
}

/// Stateful SASL authenticator for a single XMPP authentication exchange.
#[derive(Debug)]
pub struct SaslSession {
    mechanism: SaslMechanism,
    authzid: Option<String>,
    username: String,
    password: String,
    channel_binding: ChannelBinding,
    client_nonce: String,
    client_first_bare: String,
    server_signature: Option<Vec<u8>>,
    scram_state: ScramState,
    server_supported_plus: bool,
}

impl SaslSession {
    pub fn new(
        mechanism: SaslMechanism,
        authzid: Option<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        channel_binding: ChannelBinding,
        server_supported_plus: bool,
    ) -> Self {
        let nonce = BASE64.encode(Uuid::new_v4().as_bytes());
        Self::with_nonce(
            mechanism,
            authzid,
            username,
            password,
            channel_binding,
            server_supported_plus,
            nonce,
        )
    }

    /// Constructor with an explicit client nonce (for deterministic RFC 5802 / 7677 vectors).
    pub fn with_nonce(
        mechanism: SaslMechanism,
        authzid: Option<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        channel_binding: ChannelBinding,
        server_supported_plus: bool,
        client_nonce: impl Into<String>,
    ) -> Self {
        Self {
            mechanism,
            authzid,
            username: username.into(),
            password: password.into(),
            channel_binding,
            client_nonce: client_nonce.into(),
            client_first_bare: String::new(),
            server_signature: None,
            scram_state: ScramState::Initial,
            server_supported_plus,
        }
    }

    pub fn mechanism(&self) -> SaslMechanism {
        self.mechanism
    }

    /// Generate the initial response bytes for `<auth mechanism='...'>...</auth>`.
    pub fn initial_response(&mut self) -> Result<Option<Vec<u8>>> {
        match self.mechanism {
            SaslMechanism::External => {
                let id = self.authzid.as_deref().unwrap_or("");
                Ok(Some(id.as_bytes().to_vec()))
            }
            SaslMechanism::Plain => {
                let mut buf = Vec::new();
                if let Some(ref az) = self.authzid {
                    buf.extend_from_slice(az.as_bytes());
                }
                buf.push(0);
                buf.extend_from_slice(self.username.as_bytes());
                buf.push(0);
                buf.extend_from_slice(self.password.as_bytes());
                Ok(Some(buf))
            }
            SaslMechanism::ScramSha256Plus
            | SaslMechanism::ScramSha256
            | SaslMechanism::ScramSha1Plus
            | SaslMechanism::ScramSha1 => {
                let gs2 = self.gs2_header()?;
                let escaped_user = escape_scram_username(&self.username);
                self.client_first_bare = format!("n={escaped_user},r={}", self.client_nonce);
                let msg = format!("{gs2}{}", self.client_first_bare);
                self.scram_state = ScramState::SentFirst;
                Ok(Some(msg.into_bytes()))
            }
        }
    }

    /// Process a `<challenge>` payload and produce the `<response>` payload (if any).
    pub fn step(&mut self, challenge: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.mechanism {
            SaslMechanism::Plain | SaslMechanism::External => Ok(None),
            SaslMechanism::ScramSha256Plus
            | SaslMechanism::ScramSha256
            | SaslMechanism::ScramSha1Plus
            | SaslMechanism::ScramSha1 => {
                if self.scram_state != ScramState::SentFirst {
                    return Err(XmppError::Auth("unexpected SCRAM challenge state".into()));
                }
                let server_first = std::str::from_utf8(challenge)
                    .map_err(|_| XmppError::Auth("invalid UTF-8 in SCRAM challenge".into()))?;
                let attrs = parse_scram_attrs(server_first)?;

                let server_nonce = attrs
                    .get("r")
                    .ok_or_else(|| XmppError::Auth("missing SCRAM nonce 'r'".into()))?;
                if !server_nonce.starts_with(&self.client_nonce)
                    || server_nonce.len() <= self.client_nonce.len()
                {
                    return Err(XmppError::Auth("server SCRAM nonce did not extend client nonce".into()));
                }

                let salt_b64 = attrs
                    .get("s")
                    .ok_or_else(|| XmppError::Auth("missing SCRAM salt 's'".into()))?;
                let salt = BASE64
                    .decode(salt_b64.as_bytes())
                    .map_err(|_| XmppError::Auth("invalid base64 SCRAM salt".into()))?;

                let iter_str = attrs
                    .get("i")
                    .ok_or_else(|| XmppError::Auth("missing SCRAM iteration count 'i'".into()))?;
                let iterations: u32 = iter_str
                    .parse()
                    .map_err(|_| XmppError::Auth("invalid SCRAM iteration count".into()))?;
                if iterations == 0 {
                    return Err(XmppError::Auth("SCRAM iteration count cannot be 0".into()));
                }

                let cb_input = self.channel_binding_input()?;
                let c_attr = BASE64.encode(cb_input);
                let client_final_without_proof = format!("c={c_attr},r={server_nonce}");

                let auth_message = format!(
                    "{},{server_first},{client_final_without_proof}",
                    self.client_first_bare
                );

                let hash_alg = match self.mechanism {
                    SaslMechanism::ScramSha1 | SaslMechanism::ScramSha1Plus => ScramHash::Sha1,
                    SaslMechanism::ScramSha256 | SaslMechanism::ScramSha256Plus => ScramHash::Sha256,
                    _ => unreachable!(),
                };

                let (proof, server_sig) = compute_scram_proof(
                    hash_alg,
                    self.password.as_bytes(),
                    &salt,
                    iterations,
                    auth_message.as_bytes(),
                )?;
                self.server_signature = Some(server_sig);
                self.scram_state = ScramState::SentFinal;

                let proof_b64 = BASE64.encode(proof);
                let final_msg = format!("{client_final_without_proof},p={proof_b64}");
                Ok(Some(final_msg.into_bytes()))
            }
        }
    }

    /// Verify `<success>` additional data (SCRAM `v=<server-signature>`).
    pub fn verify_success(&mut self, additional_data: Option<&[u8]>) -> Result<()> {
        match self.mechanism {
            SaslMechanism::Plain | SaslMechanism::External => Ok(()),
            SaslMechanism::ScramSha256Plus
            | SaslMechanism::ScramSha256
            | SaslMechanism::ScramSha1Plus
            | SaslMechanism::ScramSha1 => {
                if self.scram_state != ScramState::SentFinal {
                    return Err(XmppError::Auth("SCRAM completed before final step".into()));
                }
                let expected = self
                    .server_signature
                    .as_ref()
                    .ok_or_else(|| XmppError::Auth("missing expected SCRAM server signature".into()))?;
                let data = additional_data
                    .ok_or_else(|| XmppError::Auth("server omitted SCRAM verifier in <success>".into()))?;
                let text = std::str::from_utf8(data)
                    .map_err(|_| XmppError::Auth("invalid UTF-8 in SCRAM <success>".into()))?;
                let attrs = parse_scram_attrs(text)?;
                if let Some(err) = attrs.get("e") {
                    return Err(XmppError::Auth(format!("SCRAM server error: {err}")));
                }
                let v_b64 = attrs
                    .get("v")
                    .ok_or_else(|| XmppError::Auth("missing SCRAM verifier 'v'".into()))?;
                let got = BASE64
                    .decode(v_b64.as_bytes())
                    .map_err(|_| XmppError::Auth("invalid base64 in SCRAM verifier".into()))?;
                if !constant_time_eq(&got, expected) {
                    return Err(XmppError::Auth("SCRAM server signature mismatch".into()));
                }
                self.scram_state = ScramState::Verified;
                Ok(())
            }
        }
    }

    fn gs2_header(&self) -> Result<String> {
        let authzid_part = match &self.authzid {
            Some(az) if !az.is_empty() => format!("a={}", escape_scram_username(az)),
            _ => String::new(),
        };
        let cb_flag = match self.mechanism {
            SaslMechanism::ScramSha256Plus | SaslMechanism::ScramSha1Plus => {
                match &self.channel_binding {
                    ChannelBinding::TlsExporter(_) => "p=tls-exporter",
                    ChannelBinding::TlsServerEndPoint(_) => "p=tls-server-end-point",
                    ChannelBinding::None => {
                        return Err(XmppError::Auth(format!(
                            "{} selected without channel-binding data",
                            self.mechanism.wire_name()
                        )));
                    }
                }
            }
            SaslMechanism::ScramSha256 | SaslMechanism::ScramSha1
                if self.channel_binding != ChannelBinding::None && !self.server_supported_plus =>
            {
                "y"
            }
            _ => "n",
        };
        Ok(format!("{cb_flag},{authzid_part},"))
    }

    fn channel_binding_input(&self) -> Result<Vec<u8>> {
        let mut out = self.gs2_header()?.into_bytes();
        if matches!(
            self.mechanism,
            SaslMechanism::ScramSha256Plus | SaslMechanism::ScramSha1Plus
        ) {
            match &self.channel_binding {
                ChannelBinding::TlsExporter(cb) | ChannelBinding::TlsServerEndPoint(cb) => {
                    out.extend_from_slice(cb);
                }
                ChannelBinding::None => {}
            }
        }
        Ok(out)
    }
}

fn escape_scram_username(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '=' => out.push_str("=3D"),
            ',' => out.push_str("=2C"),
            other => out.push(other),
        }
    }
    out
}

fn parse_scram_attrs(s: &str) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for part in s.split(',') {
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| XmppError::Auth(format!("malformed SCRAM attribute: {part}")))?;
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

fn compute_scram_proof(
    alg: ScramHash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    auth_message: &[u8],
) -> Result<(Vec<u8>, Vec<u8>)> {
    match alg {
        ScramHash::Sha256 => {
            let salted = pbkdf2_hmac_sha256(password, salt, iterations);
            let client_key = hmac_sha256(&salted, b"Client Key");
            let stored_key = Sha256::digest(client_key);
            let client_sig = hmac_sha256(&stored_key, auth_message);
            let proof: Vec<u8> = client_key
                .iter()
                .zip(client_sig.iter())
                .map(|(a, b)| a ^ b)
                .collect();
            let server_key = hmac_sha256(&salted, b"Server Key");
            let server_sig = hmac_sha256(&server_key, auth_message);
            Ok((proof, server_sig.to_vec()))
        }
        ScramHash::Sha1 => {
            let salted = pbkdf2_hmac_sha1(password, salt, iterations);
            let client_key = hmac_sha1(&salted, b"Client Key");
            let stored_key = Sha1::digest(client_key);
            let client_sig = hmac_sha1(&stored_key, auth_message);
            let proof: Vec<u8> = client_key
                .iter()
                .zip(client_sig.iter())
                .map(|(a, b)| a ^ b)
                .collect();
            let server_key = hmac_sha1(&salted, b"Server Key");
            let server_sig = hmac_sha1(&server_key, auth_message);
            Ok((proof, server_sig.to_vec()))
        }
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (a, b) in acc.iter_mut().zip(u.iter()) {
            *a ^= *b;
        }
    }
    acc
}

fn pbkdf2_hmac_sha1(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 20] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha1(password, &salt_block);
    let mut acc = u;
    for _ in 1..iterations {
        u = hmac_sha1(password, &u);
        for (a, b) in acc.iter_mut().zip(u.iter()) {
            *a ^= *b;
        }
    }
    acc
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
