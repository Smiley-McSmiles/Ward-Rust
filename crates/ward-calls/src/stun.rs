//! RFC 5389/8489 STUN and RFC 5766/8656 TURN wire codec and async UDP/TCP client.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use crate::{CallError, IceServer, Result};

/// RFC 5389 magic cookie (`0x2112A442`).
pub const MAGIC_COOKIE: u32 = 0x2112_A442;
pub const MAGIC_COOKIE_BYTES: [u8; 4] = MAGIC_COOKIE.to_be_bytes();

/// STUN / TURN message types.
pub const BINDING_REQUEST: u16 = 0x0001;
pub const BINDING_INDICATION: u16 = 0x0011;
pub const BINDING_SUCCESS: u16 = 0x0101;
pub const BINDING_ERROR: u16 = 0x0111;

pub const ALLOCATE_REQUEST: u16 = 0x0003;
pub const ALLOCATE_SUCCESS: u16 = 0x0103;
pub const ALLOCATE_ERROR: u16 = 0x0113;

pub const REFRESH_REQUEST: u16 = 0x0004;
pub const REFRESH_SUCCESS: u16 = 0x0104;
pub const REFRESH_ERROR: u16 = 0x0114;

pub const SEND_INDICATION: u16 = 0x0016;
pub const DATA_INDICATION: u16 = 0x0017;

pub const CREATE_PERMISSION_REQUEST: u16 = 0x0008;
pub const CREATE_PERMISSION_SUCCESS: u16 = 0x0108;
pub const CREATE_PERMISSION_ERROR: u16 = 0x0118;

pub const CHANNEL_BIND_REQUEST: u16 = 0x0009;
pub const CHANNEL_BIND_SUCCESS: u16 = 0x0109;
pub const CHANNEL_BIND_ERROR: u16 = 0x0119;

/// STUN / TURN attribute types.
pub const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_SOFTWARE: u16 = 0x8022;
pub const ATTR_FINGERPRINT: u16 = 0x8028;

/// IANA protocol number for UDP in REQUESTED-TRANSPORT.
pub const TURN_TRANSPORT_UDP: u8 = 17;

/// XOR mask applied to CRC-32 for the FINGERPRINT attribute (RFC 5389 §15.5).
const FINGERPRINT_XOR: u32 = 0x5354_554E;

type HmacSha1 = Hmac<Sha1>;

/// Parsed STUN/TURN wire message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunMessage {
    pub msg_type: u16,
    pub txid: [u8; 12],
    pub attributes: Vec<(u16, Vec<u8>)>,
}

/// Result of a STUN Binding test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingResult {
    pub ok: bool,
    pub address: Option<SocketAddr>,
    pub message: String,
}

/// Result of a TURN Allocation test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocationResult {
    pub ok: bool,
    pub auth: bool,
    pub realm: String,
    pub has_nonce: bool,
    pub relay: Option<SocketAddr>,
    pub lifetime: u32,
    pub message: String,
}

/// Generate a random 96-bit STUN transaction ID.
pub fn random_txid() -> [u8; 12] {
    let bytes = *Uuid::new_v4().as_bytes();
    let mut txid = [0u8; 12];
    txid.copy_from_slice(&bytes[..12]);
    txid
}

impl StunMessage {
    /// Construct an empty STUN message with the given type and transaction ID.
    pub fn new(msg_type: u16, txid: [u8; 12]) -> Self {
        Self {
            msg_type,
            txid,
            attributes: Vec::new(),
        }
    }

    /// Append a raw attribute.
    pub fn push_attr(&mut self, attr_type: u16, value: impl Into<Vec<u8>>) -> &mut Self {
        self.attributes.push((attr_type, value.into()));
        self
    }

    /// Return the first value for `attr_type`, if present.
    pub fn first(&self, attr_type: u16) -> Option<&[u8]> {
        self.attributes
            .iter()
            .find(|(k, _)| *k == attr_type)
            .map(|(_, v)| v.as_slice())
    }

    /// Return all values for `attr_type`.
    pub fn all(&self, attr_type: u16) -> Vec<&[u8]> {
        self.attributes
            .iter()
            .filter(|(k, _)| *k == attr_type)
            .map(|(_, v)| v.as_slice())
            .collect()
    }

    /// Decode a UTF-8 text attribute (e.g. `REALM` or `SOFTWARE`).
    pub fn text(&self, attr_type: u16) -> Option<String> {
        self.first(attr_type)
            .map(|v| String::from_utf8_lossy(v).into_owned())
    }

    /// Decode the `ERROR-CODE` attribute `(code, reason)`.
    pub fn error_code(&self) -> Option<(u16, String)> {
        let val = self.first(ATTR_ERROR_CODE)?;
        if val.len() < 4 {
            return None;
        }
        let class = u16::from(val[2] & 0x07);
        let number = u16::from(val[3]);
        let reason = String::from_utf8_lossy(&val[4..]).into_owned();
        Some((class * 100 + number, reason))
    }

    /// Decode the `LIFETIME` attribute in seconds.
    pub fn lifetime(&self) -> Option<u32> {
        let val = self.first(ATTR_LIFETIME)?;
        if val.len() < 4 {
            return None;
        }
        Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]))
    }

    /// Decode `XOR-MAPPED-ADDRESS`.
    pub fn xor_mapped_address(&self) -> Option<SocketAddr> {
        self.first(ATTR_XOR_MAPPED_ADDRESS)
            .and_then(|v| decode_xor_address(v, &self.txid))
    }

    /// Decode `MAPPED-ADDRESS`.
    pub fn mapped_address(&self) -> Option<SocketAddr> {
        self.first(ATTR_MAPPED_ADDRESS)
            .and_then(decode_mapped_address)
    }

    /// Decode `XOR-RELAYED-ADDRESS`.
    pub fn xor_relayed_address(&self) -> Option<SocketAddr> {
        self.first(ATTR_XOR_RELAYED_ADDRESS)
            .and_then(|v| decode_xor_address(v, &self.txid))
    }

    /// Decode `XOR-PEER-ADDRESS`.
    pub fn xor_peer_address(&self) -> Option<SocketAddr> {
        self.first(ATTR_XOR_PEER_ADDRESS)
            .and_then(|v| decode_xor_address(v, &self.txid))
    }

    /// Encode this message to wire bytes, optionally appending `MESSAGE-INTEGRITY`
    /// (HMAC-SHA1) and/or `FINGERPRINT` (CRC-32 XOR `0x5354554E`).
    pub fn encode(&self, integrity_key: Option<&[u8]>, with_fingerprint: bool) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, val) in &self.attributes {
            if *kind == ATTR_MESSAGE_INTEGRITY || *kind == ATTR_FINGERPRINT {
                continue;
            }
            append_attribute(&mut body, *kind, val);
        }

        if let Some(key) = integrity_key {
            // Header length covers body + 24-byte MESSAGE-INTEGRITY attribute.
            let len_with_mi = (body.len() + 24) as u16;
            let mut unsigned = Vec::with_capacity(20 + body.len());
            write_header(&mut unsigned, self.msg_type, len_with_mi, &self.txid);
            unsigned.extend_from_slice(&body);

            let mut mac =
                HmacSha1::new_from_slice(key).expect("HMAC-SHA1 accepts any key length");
            mac.update(&unsigned);
            let digest = mac.finalize().into_bytes();
            append_attribute(&mut body, ATTR_MESSAGE_INTEGRITY, &digest);
        }

        if with_fingerprint {
            // Header length covers body + 8-byte FINGERPRINT attribute.
            let len_with_fp = (body.len() + 8) as u16;
            let mut framed = Vec::with_capacity(20 + body.len());
            write_header(&mut framed, self.msg_type, len_with_fp, &self.txid);
            framed.extend_from_slice(&body);

            let fp = crc32_ieee(&framed) ^ FINGERPRINT_XOR;
            append_attribute(&mut body, ATTR_FINGERPRINT, &fp.to_be_bytes());
        }

        let mut packet = Vec::with_capacity(20 + body.len());
        write_header(&mut packet, self.msg_type, body.len() as u16, &self.txid);
        packet.extend_from_slice(&body);
        packet
    }

    /// Decode a STUN/TURN message from raw bytes.
    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < 20 {
            return Err(CallError::Ice("short STUN message".into()));
        }
        if data[0] & 0xC0 != 0 {
            return Err(CallError::Ice("invalid STUN leading bits".into()));
        }
        let msg_type = u16::from_be_bytes([data[0], data[1]]);
        let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
        let magic = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        if magic != MAGIC_COOKIE {
            return Err(CallError::Ice("bad STUN magic cookie".into()));
        }
        if !length.is_multiple_of(4) || data.len() < 20 + length {
            return Err(CallError::Ice("truncated STUN message".into()));
        }

        let mut txid = [0u8; 12];
        txid.copy_from_slice(&data[8..20]);

        let body = &data[20..20 + length];
        let mut attributes = Vec::new();
        let mut pos = 0;
        while pos < body.len() {
            if pos + 4 > body.len() {
                return Err(CallError::Ice("truncated STUN attribute header".into()));
            }
            let atype = u16::from_be_bytes([body[pos], body[pos + 1]]);
            let alen = usize::from(u16::from_be_bytes([body[pos + 2], body[pos + 3]]));
            let start = pos + 4;
            let end = start + alen;
            if end > body.len() {
                return Err(CallError::Ice("truncated STUN attribute value".into()));
            }
            attributes.push((atype, body[start..end].to_vec()));
            let pad = (4 - (alen % 4)) % 4;
            pos = end + pad;
        }

        Ok(Self {
            msg_type,
            txid,
            attributes,
        })
    }

    /// Decode and validate that the transaction ID matches `expected_txid`.
    pub fn decode_with_txid(data: &[u8], expected_txid: &[u8; 12]) -> Result<Self> {
        let msg = Self::decode(data)?;
        if &msg.txid != expected_txid {
            return Err(CallError::Ice("STUN transaction ID mismatch".into()));
        }
        Ok(msg)
    }
}

fn write_header(out: &mut Vec<u8>, msg_type: u16, length: u16, txid: &[u8; 12]) {
    out.extend_from_slice(&msg_type.to_be_bytes());
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&MAGIC_COOKIE_BYTES);
    out.extend_from_slice(txid);
}

fn append_attribute(out: &mut Vec<u8>, kind: u16, val: &[u8]) {
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&(val.len() as u16).to_be_bytes());
    out.extend_from_slice(val);
    let pad = (4 - (val.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
}

/// Verify the `FINGERPRINT` attribute in a raw STUN packet, if present.
pub fn verify_fingerprint(data: &[u8]) -> bool {
    if data.len() < 28 || data[0] & 0xC0 != 0 {
        return false;
    }
    let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
    if data.len() < 20 + length || length < 8 {
        return false;
    }
    let total = 20 + length;
    let fp_attr = &data[total - 8..total];
    let atype = u16::from_be_bytes([fp_attr[0], fp_attr[1]]);
    let alen = u16::from_be_bytes([fp_attr[2], fp_attr[3]]);
    if atype != ATTR_FINGERPRINT || alen != 4 {
        return false;
    }
    let expected = u32::from_be_bytes([fp_attr[4], fp_attr[5], fp_attr[6], fp_attr[7]]);
    let computed = crc32_ieee(&data[..total - 8]) ^ FINGERPRINT_XOR;
    expected == computed
}

/// Verify the `MESSAGE-INTEGRITY` attribute in a raw STUN packet using `key`.
pub fn verify_message_integrity(data: &[u8], key: &[u8]) -> bool {
    if data.len() < 20 || data[0] & 0xC0 != 0 {
        return false;
    }
    let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
    if !length.is_multiple_of(4) || data.len() < 20 + length {
        return false;
    }
    let mut pos = 20;
    let end_body = 20 + length;
    while pos + 4 <= end_body {
        let atype = u16::from_be_bytes([data[pos], data[pos + 1]]);
        let alen = usize::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
        let val_start = pos + 4;
        let val_end = val_start + alen;
        if val_end > end_body {
            return false;
        }
        if atype == ATTR_MESSAGE_INTEGRITY {
            if alen != 20 {
                return false;
            }
            // Length up to and including MESSAGE-INTEGRITY (excluding header's 20 bytes).
            let adjusted_len = (val_end - 20) as u16;
            let mut signed = Vec::with_capacity(pos);
            signed.extend_from_slice(&data[..2]);
            signed.extend_from_slice(&adjusted_len.to_be_bytes());
            signed.extend_from_slice(&data[4..pos]);

            let mut mac =
                HmacSha1::new_from_slice(key).expect("HMAC-SHA1 accepts any key length");
            mac.update(&signed);
            return mac.verify_slice(&data[val_start..val_end]).is_ok();
        }
        let pad = (4 - (alen % 4)) % 4;
        pos = val_end + pad;
    }
    false
}

/// Derive the RFC 5389 long-term credential key: `MD5(username ":" realm ":" password)`.
pub fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
    let input = format!("{username}:{realm}:{password}");
    md5_digest(input.as_bytes())
}

/// Encode an IPv4 or IPv6 `SocketAddr` in `XOR-MAPPED-ADDRESS` / `XOR-PEER-ADDRESS` / `XOR-RELAYED-ADDRESS` format.
pub fn encode_xor_address(addr: SocketAddr, txid: &[u8; 12]) -> Vec<u8> {
    let xport = addr.port() ^ ((MAGIC_COOKIE >> 16) as u16);
    match addr.ip() {
        IpAddr::V4(ip) => {
            let mut out = Vec::with_capacity(8);
            out.push(0);
            out.push(0x01);
            out.extend_from_slice(&xport.to_be_bytes());
            for (b, m) in ip.octets().iter().zip(MAGIC_COOKIE_BYTES.iter()) {
                out.push(b ^ m);
            }
            out
        }
        IpAddr::V6(ip) => {
            let mut out = Vec::with_capacity(20);
            out.push(0);
            out.push(0x02);
            out.extend_from_slice(&xport.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE_BYTES);
            mask[4..16].copy_from_slice(txid);
            for (b, m) in ip.octets().iter().zip(mask.iter()) {
                out.push(b ^ m);
            }
            out
        }
    }
}

/// Decode an `XOR-*-ADDRESS` attribute.
pub fn decode_xor_address(value: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let port = u16::from_be_bytes([value[2], value[3]]) ^ ((MAGIC_COOKIE >> 16) as u16);
    match family {
        0x01 if value.len() >= 8 => {
            let ip = Ipv4Addr::new(
                value[4] ^ MAGIC_COOKIE_BYTES[0],
                value[5] ^ MAGIC_COOKIE_BYTES[1],
                value[6] ^ MAGIC_COOKIE_BYTES[2],
                value[7] ^ MAGIC_COOKIE_BYTES[3],
            );
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if value.len() >= 20 => {
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE_BYTES);
            mask[4..16].copy_from_slice(txid);
            let mut octets = [0u8; 16];
            for (i, o) in octets.iter_mut().enumerate() {
                *o = value[4 + i] ^ mask[i];
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// Decode a `MAPPED-ADDRESS` attribute.
pub fn decode_mapped_address(value: &[u8]) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let port = u16::from_be_bytes([value[2], value[3]]);
    match family {
        0x01 if value.len() >= 8 => {
            let ip = Ipv4Addr::new(value[4], value[5], value[6], value[7]);
            Some(SocketAddr::new(IpAddr::V4(ip), port))
        }
        0x02 if value.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&value[4..20]);
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// Build a STUN Binding Request.
pub fn binding_request(txid: [u8; 12]) -> StunMessage {
    StunMessage::new(BINDING_REQUEST, txid)
}

/// Build a TURN Allocate Request.
pub fn allocate_request(
    txid: [u8; 12],
    username: Option<&str>,
    realm: Option<&str>,
    nonce: Option<&[u8]>,
    lifetime: Option<u32>,
) -> StunMessage {
    let mut msg = StunMessage::new(ALLOCATE_REQUEST, txid);
    if let Some(u) = username {
        msg.push_attr(ATTR_USERNAME, u.as_bytes().to_vec());
    }
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.to_vec());
    }
    msg.push_attr(ATTR_REQUESTED_TRANSPORT, vec![TURN_TRANSPORT_UDP, 0, 0, 0]);
    if let Some(secs) = lifetime {
        msg.push_attr(ATTR_LIFETIME, secs.to_be_bytes().to_vec());
    }
    msg
}

/// Build a TURN Refresh Request (`lifetime == 0` deallocates).
pub fn refresh_request(
    txid: [u8; 12],
    lifetime: u32,
    username: Option<&str>,
    realm: Option<&str>,
    nonce: Option<&[u8]>,
) -> StunMessage {
    let mut msg = StunMessage::new(REFRESH_REQUEST, txid);
    msg.push_attr(ATTR_LIFETIME, lifetime.to_be_bytes().to_vec());
    if let Some(u) = username {
        msg.push_attr(ATTR_USERNAME, u.as_bytes().to_vec());
    }
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.to_vec());
    }
    msg
}

/// Build a TURN CreatePermission Request for `peer`.
pub fn create_permission_request(
    txid: [u8; 12],
    peer: SocketAddr,
    username: Option<&str>,
    realm: Option<&str>,
    nonce: Option<&[u8]>,
) -> StunMessage {
    let mut msg = StunMessage::new(CREATE_PERMISSION_REQUEST, txid);
    msg.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_address(peer, &txid));
    if let Some(u) = username {
        msg.push_attr(ATTR_USERNAME, u.as_bytes().to_vec());
    }
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.to_vec());
    }
    msg
}

/// Build a TURN ChannelBind Request (`channel` in `0x4000..=0x7FFE`).
pub fn channel_bind_request(
    txid: [u8; 12],
    channel: u16,
    peer: SocketAddr,
    username: Option<&str>,
    realm: Option<&str>,
    nonce: Option<&[u8]>,
) -> StunMessage {
    let mut msg = StunMessage::new(CHANNEL_BIND_REQUEST, txid);
    let mut chan_val = Vec::with_capacity(4);
    chan_val.extend_from_slice(&channel.to_be_bytes());
    chan_val.extend_from_slice(&[0u8, 0u8]);
    msg.push_attr(ATTR_CHANNEL_NUMBER, chan_val);
    msg.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_address(peer, &txid));
    if let Some(u) = username {
        msg.push_attr(ATTR_USERNAME, u.as_bytes().to_vec());
    }
    if let Some(r) = realm {
        msg.push_attr(ATTR_REALM, r.as_bytes().to_vec());
    }
    if let Some(n) = nonce {
        msg.push_attr(ATTR_NONCE, n.to_vec());
    }
    msg
}

/// Build a TURN Send Indication wrapping `data` for `peer`.
pub fn send_indication(peer: SocketAddr, data: &[u8]) -> StunMessage {
    let txid = random_txid();
    let mut msg = StunMessage::new(SEND_INDICATION, txid);
    msg.push_attr(ATTR_XOR_PEER_ADDRESS, encode_xor_address(peer, &txid));
    msg.push_attr(ATTR_DATA, data.to_vec());
    msg
}

/// Encode a RFC 5766 ChannelData frame (UDP framing: 4-byte header + payload).
pub fn encode_channel_data(channel: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&channel.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode a RFC 5766 ChannelData frame. Returns `(channel_number, payload)` if valid.
pub fn decode_channel_data(buf: &[u8]) -> Option<(u16, &[u8])> {
    if buf.len() < 4 {
        return None;
    }
    let channel = u16::from_be_bytes([buf[0], buf[1]]);
    if !(0x4000..=0x7FFF).contains(&channel) {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    if buf.len() < 4 + len {
        return None;
    }
    Some((channel, &buf[4..4 + len]))
}

/// Discover our server-reflexive socket address using a STUN Binding request
/// on an already-bound `tokio::net::UdpSocket`.
pub async fn discover_reflexive_on_socket(
    socket: &UdpSocket,
    server_addr: SocketAddr,
    total_timeout: Duration,
) -> Result<SocketAddr> {
    let txid = random_txid();
    let req = binding_request(txid).encode(None, false);
    let resp = exchange_on_udp_socket(socket, server_addr, &req, &txid, total_timeout).await?;
    if resp.msg_type != BINDING_SUCCESS {
        let detail = resp
            .error_code()
            .map(|(c, r)| format!("{c} {r}"))
            .unwrap_or_else(|| format!("msg_type=0x{:04x}", resp.msg_type));
        return Err(CallError::Ice(format!("STUN Binding failed: {detail}")));
    }
    resp.xor_mapped_address()
        .or_else(|| resp.mapped_address())
        .ok_or_else(|| CallError::Ice("STUN Binding response missing mapped address".into()))
}

/// Discover our server-reflexive address against an `IceServer` (STUN or TURN server).
pub async fn discover_reflexive(server: &IceServer) -> Result<SocketAddr> {
    discover_reflexive_timeout(server, Duration::from_secs(5)).await
}

/// Discover our server-reflexive address against an `IceServer` with a custom timeout.
pub async fn discover_reflexive_timeout(
    server: &IceServer,
    total_timeout: Duration,
) -> Result<SocketAddr> {
    let txid = random_txid();
    let packet = binding_request(txid).encode(None, false);
    let resp = exchange_with_server(server, &packet, &txid, total_timeout).await?;
    if resp.msg_type != BINDING_SUCCESS {
        let (code, reason) = resp.error_code().unwrap_or((0, String::new()));
        return Err(CallError::Ice(format!(
            "STUN Binding error {code}: {reason}"
        )));
    }
    resp.xor_mapped_address()
        .or_else(|| resp.mapped_address())
        .ok_or_else(|| CallError::Ice("STUN response missing XOR-MAPPED-ADDRESS".into()))
}

/// Run a STUN Binding test against `server` (matching Python `stun.binding`).
pub async fn binding(server: &IceServer, total_timeout: Duration) -> BindingResult {
    match discover_reflexive_timeout(server, total_timeout).await {
        Ok(addr) => BindingResult {
            ok: true,
            address: Some(addr),
            message: "STUN request succeeded".into(),
        },
        Err(e) => BindingResult {
            ok: false,
            address: None,
            message: e.to_string(),
        },
    }
}

/// Run a TURN Allocate test against `server` (matching Python `stun.allocate`).
pub async fn allocate(
    server: &IceServer,
    username: &str,
    password: &str,
    total_timeout: Duration,
) -> AllocationResult {
    let txid1 = random_txid();
    let pkt1 = allocate_request(txid1, None, None, None, None).encode(None, false);
    let first = match exchange_with_server(server, &pkt1, &txid1, total_timeout).await {
        Ok(r) => r,
        Err(e) => {
            return AllocationResult {
                ok: false,
                auth: false,
                realm: String::new(),
                has_nonce: false,
                relay: None,
                lifetime: 0,
                message: format!("TURN request failed: {e}"),
            };
        }
    };

    if first.msg_type == ALLOCATE_SUCCESS {
        return AllocationResult {
            ok: true,
            auth: false,
            realm: String::new(),
            has_nonce: false,
            relay: first.xor_relayed_address(),
            lifetime: first.lifetime().unwrap_or(0),
            message: "TURN answered without authentication".into(),
        };
    }

    if first.msg_type != ALLOCATE_ERROR {
        return AllocationResult {
            ok: false,
            auth: false,
            realm: String::new(),
            has_nonce: false,
            relay: None,
            lifetime: 0,
            message: "Unexpected TURN response".into(),
        };
    }

    let realm = first.text(ATTR_REALM).unwrap_or_default();
    let nonce = first.first(ATTR_NONCE).unwrap_or(&[]).to_vec();
    if realm.is_empty() || nonce.is_empty() {
        return AllocationResult {
            ok: false,
            auth: false,
            realm,
            has_nonce: !nonce.is_empty(),
            relay: None,
            lifetime: 0,
            message: "Authentication is not enabled: no realm/nonce in 401 response".into(),
        };
    }

    if username.is_empty() {
        return AllocationResult {
            ok: false,
            auth: true,
            realm,
            has_nonce: true,
            relay: None,
            lifetime: 0,
            message: "TURN requires authentication, but no username is configured".into(),
        };
    }

    let key = long_term_key(username, &realm, password);
    let txid2 = random_txid();
    let pkt2 = allocate_request(txid2, Some(username), Some(&realm), Some(&nonce), None)
        .encode(Some(&key), false);
    let mut second = match exchange_with_server(server, &pkt2, &txid2, total_timeout).await {
        Ok(r) => r,
        Err(e) => {
            return AllocationResult {
                ok: false,
                auth: true,
                realm,
                has_nonce: true,
                relay: None,
                lifetime: 0,
                message: format!("Authenticated TURN request failed: {e}"),
            };
        }
    };

    if second.msg_type == ALLOCATE_SUCCESS {
        return AllocationResult {
            ok: true,
            auth: true,
            realm,
            has_nonce: true,
            relay: second.xor_relayed_address(),
            lifetime: second.lifetime().unwrap_or(0),
            message: "TURN allocation succeeded".into(),
        };
    }

    let (mut code, mut reason) = second.error_code().unwrap_or((0, String::new()));
    if code == 438 {
        // Stale nonce: retry once with fresh nonce.
        let fresh_nonce = second.first(ATTR_NONCE).unwrap_or(&nonce).to_vec();
        let txid3 = random_txid();
        let pkt3 = allocate_request(
            txid3,
            Some(username),
            Some(&realm),
            Some(&fresh_nonce),
            None,
        )
        .encode(Some(&key), false);
        if let Ok(retry) = exchange_with_server(server, &pkt3, &txid3, total_timeout).await {
            if retry.msg_type == ALLOCATE_SUCCESS {
                return AllocationResult {
                    ok: true,
                    auth: true,
                    realm,
                    has_nonce: true,
                    relay: retry.xor_relayed_address(),
                    lifetime: retry.lifetime().unwrap_or(0),
                    message: "TURN allocation succeeded".into(),
                };
            }
            second = retry;
            (code, reason) = second.error_code().unwrap_or((code, reason));
        }
    }

    let message = if code == 401 || code == 403 {
        let detail = if reason.is_empty() {
            "check username/password or shared secret"
        } else {
            &reason
        };
        format!("TURN authentication failed: {detail}")
    } else if reason.is_empty() {
        format!("TURN allocation failed: error {code}")
    } else {
        format!("TURN allocation failed: {reason}")
    };

    AllocationResult {
        ok: false,
        auth: true,
        realm,
        has_nonce: true,
        relay: None,
        lifetime: 0,
        message,
    }
}

pub(crate) async fn resolve_server_addr(server: &IceServer) -> Result<SocketAddr> {
    let mut addrs = lookup_host((server.host.as_str(), server.port))
        .await
        .map_err(|e| CallError::Ice(format!("DNS resolve {}:{}: {e}", server.host, server.port)))?;
    addrs.next().ok_or_else(|| {
        CallError::Ice(format!("no addresses resolved for {}:{}", server.host, server.port))
    })
}

async fn exchange_with_server(
    server: &IceServer,
    packet: &[u8],
    txid: &[u8; 12],
    total_timeout: Duration,
) -> Result<StunMessage> {
    let server_addr = resolve_server_addr(server).await?;
    if server.transport.eq_ignore_ascii_case("tcp") {
        let mut stream = timeout(total_timeout, TcpStream::connect(server_addr))
            .await
            .map_err(|_| CallError::Ice("STUN TCP connect timed out".into()))??;
        timeout(total_timeout, async {
            stream.write_all(packet).await?;
            stream.flush().await?;
            let mut hdr = [0u8; 20];
            stream.read_exact(&mut hdr).await?;
            let length = usize::from(u16::from_be_bytes([hdr[2], hdr[3]]));
            if !length.is_multiple_of(4) || length > 65535 {
                return Err(CallError::Ice("invalid STUN TCP frame length".into()));
            }
            let mut full = Vec::with_capacity(20 + length);
            full.extend_from_slice(&hdr);
            full.resize(20 + length, 0);
            stream.read_exact(&mut full[20..]).await?;
            StunMessage::decode_with_txid(&full, txid)
        })
        .await
        .map_err(|_| CallError::Ice("STUN TCP exchange timed out".into()))?
    } else {
        let bind_addr: SocketAddr = if server_addr.is_ipv6() {
            "[::]:0".parse().expect("valid v6 unspecified")
        } else {
            "0.0.0.0:0".parse().expect("valid v4 unspecified")
        };
        let socket = UdpSocket::bind(bind_addr).await?;
        exchange_on_udp_socket(&socket, server_addr, packet, txid, total_timeout).await
    }
}

pub(crate) async fn exchange_on_udp_socket(
    socket: &UdpSocket,
    server_addr: SocketAddr,
    packet: &[u8],
    txid: &[u8; 12],
    total_timeout: Duration,
) -> Result<StunMessage> {
    let deadline = Instant::now() + total_timeout;
    let mut rto = Duration::from_millis(500);
    let mut buf = vec![0u8; 4096];

    loop {
        socket.send_to(packet, server_addr).await?;
        let now = Instant::now();
        if now >= deadline {
            return Err(CallError::Ice("STUN UDP request timed out".into()));
        }
        let step_deadline = (now + rto).min(deadline);
        loop {
            let remaining = step_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match timeout(remaining, socket.recv_from(&mut buf)).await {
                Ok(Ok((n, _from))) => {
                    if let Ok(msg) = StunMessage::decode_with_txid(&buf[..n], txid) {
                        return Ok(msg);
                    }
                }
                Ok(Err(e)) => return Err(CallError::Io(e)),
                Err(_) => break,
            }
        }
        if Instant::now() >= deadline {
            return Err(CallError::Ice("STUN UDP request timed out".into()));
        }
        rto = (rto * 2).min(Duration::from_secs(4));
    }
}

/// IEEE 802.3 CRC-32 (polynomial `0xEDB88320`).
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// RFC 1321 MD5 digest (used for TURN long-term credential key derivation).
pub(crate) fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let base = i * 4;
            *word = u32::from_le_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_rfc1321_vectors() {
        assert_eq!(
            hex::encode(md5_digest(b"")),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            hex::encode(md5_digest(b"abc")),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            hex::encode(md5_digest(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn stun_binding_integrity_and_fingerprint_roundtrip() {
        let txid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut msg = binding_request(txid);
        msg.push_attr(ATTR_USERNAME, b"alice".to_vec());
        msg.push_attr(ATTR_SOFTWARE, b"Ward/1.0".to_vec());

        let key = long_term_key("alice", "example.org", "secret");
        let wire = msg.encode(Some(&key), true);

        assert!(verify_fingerprint(&wire));
        assert!(verify_message_integrity(&wire, &key));
        assert!(!verify_message_integrity(&wire, b"wrong-key"));

        let decoded = StunMessage::decode_with_txid(&wire, &txid).unwrap();
        assert_eq!(decoded.msg_type, BINDING_REQUEST);
        assert_eq!(decoded.text(ATTR_USERNAME).as_deref(), Some("alice"));
        assert_eq!(decoded.text(ATTR_SOFTWARE).as_deref(), Some("Ward/1.0"));
    }

    #[test]
    fn xor_mapped_address_v4_and_v6_roundtrip() {
        let txid = [0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4, 5, 6, 7, 8];
        let v4: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::42]:40000".parse().unwrap();

        let enc4 = encode_xor_address(v4, &txid);
        let enc6 = encode_xor_address(v6, &txid);

        assert_eq!(decode_xor_address(&enc4, &txid), Some(v4));
        assert_eq!(decode_xor_address(&enc6, &txid), Some(v6));
    }

    #[test]
    fn turn_allocate_permission_channel_bind_codec() {
        let txid = [9; 12];
        let peer: SocketAddr = "198.51.100.7:5004".parse().unwrap();
        let key = long_term_key("user", "realm.test", "pass");

        let alloc = allocate_request(
            txid,
            Some("user"),
            Some("realm.test"),
            Some(b"nonce1"),
            Some(600),
        );
        let alloc_wire = alloc.encode(Some(&key), true);
        let alloc_dec = StunMessage::decode_with_txid(&alloc_wire, &txid).unwrap();
        assert_eq!(alloc_dec.msg_type, ALLOCATE_REQUEST);
        assert_eq!(alloc_dec.lifetime(), Some(600));
        assert_eq!(
            alloc_dec.first(ATTR_REQUESTED_TRANSPORT),
            Some(&[TURN_TRANSPORT_UDP, 0, 0, 0][..])
        );

        let perm = create_permission_request(txid, peer, Some("user"), Some("realm.test"), Some(b"n"));
        let perm_wire = perm.encode(Some(&key), false);
        let perm_dec = StunMessage::decode(&perm_wire).unwrap();
        assert_eq!(perm_dec.msg_type, CREATE_PERMISSION_REQUEST);
        assert_eq!(perm_dec.xor_peer_address(), Some(peer));

        let bind = channel_bind_request(
            txid,
            0x4001,
            peer,
            Some("user"),
            Some("realm.test"),
            Some(b"n"),
        );
        let bind_wire = bind.encode(Some(&key), true);
        let bind_dec = StunMessage::decode(&bind_wire).unwrap();
        assert_eq!(bind_dec.msg_type, CHANNEL_BIND_REQUEST);
        assert_eq!(bind_dec.xor_peer_address(), Some(peer));
        assert_eq!(
            bind_dec.first(ATTR_CHANNEL_NUMBER),
            Some(&[0x40, 0x01, 0x00, 0x00][..])
        );

        let frame = encode_channel_data(0x4001, b"rtp-payload");
        assert_eq!(decode_channel_data(&frame), Some((0x4001, &b"rtp-payload"[..])));
    }

    #[tokio::test]
    async fn async_udp_stun_discover_reflexive_loopback() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            let req = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(req.msg_type, BINDING_REQUEST);

            let mut resp = StunMessage::new(BINDING_SUCCESS, req.txid);
            resp.push_attr(ATTR_XOR_MAPPED_ADDRESS, encode_xor_address(peer, &req.txid));
            let wire = resp.encode(None, true);
            server.send_to(&wire, peer).await.unwrap();
        });

        let ice = IceServer {
            kind: "stun".into(),
            host: server_addr.ip().to_string(),
            port: server_addr.port(),
            transport: "udp".into(),
            username: None,
            password: None,
        };
        let mapped = discover_reflexive(&ice).await.unwrap();
        assert_eq!(mapped.ip(), "127.0.0.1".parse::<IpAddr>().unwrap());
        assert_ne!(mapped.port(), 0);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn async_turn_allocate_handles_401_and_438_stale_nonce() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let relay: SocketAddr = "203.0.113.99:55555".parse().unwrap();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let realm = "turn.ward.test";
            let key = long_term_key("alice", realm, "pw");

            // 1. Unauthenticated -> 401
            let (n, cli) = server.recv_from(&mut buf).await.unwrap();
            let m1 = StunMessage::decode(&buf[..n]).unwrap();
            let mut r1 = StunMessage::new(ALLOCATE_ERROR, m1.txid);
            r1.push_attr(ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
            r1.push_attr(ATTR_REALM, realm.as_bytes().to_vec());
            r1.push_attr(ATTR_NONCE, b"old-nonce".to_vec());
            server.send_to(&r1.encode(None, false), cli).await.unwrap();

            // 2. Old nonce -> 438 Stale Nonce
            let (n, cli) = server.recv_from(&mut buf).await.unwrap();
            assert!(verify_message_integrity(&buf[..n], &key));
            let m2 = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(m2.first(ATTR_NONCE), Some(&b"old-nonce"[..]));
            let mut r2 = StunMessage::new(ALLOCATE_ERROR, m2.txid);
            r2.push_attr(ATTR_ERROR_CODE, vec![0, 0, 4, 38]);
            r2.push_attr(ATTR_REALM, realm.as_bytes().to_vec());
            r2.push_attr(ATTR_NONCE, b"fresh-nonce".to_vec());
            server.send_to(&r2.encode(Some(&key), false), cli).await.unwrap();

            // 3. Fresh nonce -> 200 Success
            let (n, cli) = server.recv_from(&mut buf).await.unwrap();
            assert!(verify_message_integrity(&buf[..n], &key));
            let m3 = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(m3.first(ATTR_NONCE), Some(&b"fresh-nonce"[..]));
            let mut r3 = StunMessage::new(ALLOCATE_SUCCESS, m3.txid);
            r3.push_attr(ATTR_XOR_RELAYED_ADDRESS, encode_xor_address(relay, &m3.txid));
            r3.push_attr(ATTR_LIFETIME, 300u32.to_be_bytes().to_vec());
            server.send_to(&r3.encode(Some(&key), false), cli).await.unwrap();
        });

        let ice = IceServer {
            kind: "turn".into(),
            host: server_addr.ip().to_string(),
            port: server_addr.port(),
            transport: "udp".into(),
            username: Some("alice".into()),
            password: Some("pw".into()),
        };
        let res = allocate(&ice, "alice", "pw", Duration::from_secs(3)).await;
        assert!(res.ok);
        assert!(res.auth);
        assert_eq!(res.relay, Some(relay));
        assert_eq!(res.lifetime, 300);
        task.await.unwrap();
    }
}
