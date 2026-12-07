//! Pure-Rust async XMPP client library for Ward.
//!
//! Covers RFC 6120/6121 streams, DNS SRV + Direct TLS / STARTTLS, SASL
//! (SCRAM-SHA-256-PLUS, SCRAM-SHA-256, SCRAM-SHA-1, PLAIN, EXTERNAL),
//! XEP-0198 Stream Management, XEP-0199 Ping, XEP-0280 Carbons, XEP-0313 MAM,
//! XEP-0045 MUC, XEP-0060/0163 PEP, XEP-0363 HTTP File Upload, XEP-0030/0115
//! Service Discovery & Caps, XEP-0077 Registration, XEP-0191 Blocking,
//! XEP-0004 Data Forms, XEP-0050 Ad-Hoc Commands, and RFC 5122 `xmpp:` URIs.

pub mod admin;
pub mod client;
pub mod disco;
pub mod forms;
pub mod jid;
pub mod pep;
pub mod proxy;
pub mod register;
pub mod resolver;
pub mod sasl;
pub mod stanzas;
pub mod uri;
pub mod xml;

use thiserror::Error;

pub use client::{
    parse_sm_element, sm_ack, sm_enable, sm_request, sm_resume, CertInfo, CertPinDecision,
    ConnectConfig, PinPromptCallback, SmPacket, SmState, StreamEvent, XmppClient,
};
pub use jid::Jid;
pub use xml::{Element, Node, StreamFrame, StreamFramer};

pub const NS_CLIENT: &str = "jabber:client";
pub const NS_STREAM: &str = "http://etherx.jabber.org/streams";
pub const NS_TLS: &str = "urn:ietf:params:xml:ns:xmpp-tls";
pub const NS_SASL: &str = "urn:ietf:params:xml:ns:xmpp-sasl";
pub const NS_BIND: &str = "urn:ietf:params:xml:ns:xmpp-bind";
pub const NS_SM: &str = "urn:xmpp:sm:3";
pub const NS_PING: &str = "urn:xmpp:ping";
pub const NS_ROSTER: &str = "jabber:iq:roster";
pub const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
pub const NS_DISCO_ITEMS: &str = "http://jabber.org/protocol/disco#items";
pub const NS_CAPS: &str = "http://jabber.org/protocol/caps";
pub const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
pub const NS_PUBSUB_EVENT: &str = "http://jabber.org/protocol/pubsub#event";
pub const NS_MUC: &str = "http://jabber.org/protocol/muc";
pub const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
pub const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
pub const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
pub const NS_MAM: &str = "urn:xmpp:mam:2";
pub const NS_CARBONS: &str = "urn:xmpp:carbons:2";
pub const NS_FORWARD: &str = "urn:xmpp:forward:0";
pub const NS_DELAY: &str = "urn:xmpp:delay";
pub const NS_HTTP_UPLOAD: &str = "urn:xmpp:http:upload:0";
pub const NS_BLOCKING: &str = "urn:xmpp:blocking";
pub const NS_BOOKMARKS2: &str = "urn:xmpp:bookmarks:1";
pub const NS_REGISTER: &str = "jabber:iq:register";
pub const NS_DATA_FORMS: &str = "jabber:x:data";

#[derive(Debug, Error)]
pub enum XmppError {
    #[error("invalid JID: {0}")]
    InvalidJid(String),
    #[error("DNS resolution failed: {0}")]
    Dns(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("stream error: {0}")]
    Stream(String),
    #[error("stanza error ({condition}): {text}")]
    Stanza { condition: String, text: String },
    #[error("XML parse error: {0}")]
    Xml(String),
    #[error("request timed out")]
    Timeout,
    #[error("disconnected")]
    Disconnected,
}

pub type Result<T> = std::result::Result<T, XmppError>;
