//! Ward PQ post-quantum end-to-end encryption (`urn:ward:pq:0`: PQXDH + SPQR).

pub mod service;
pub mod stanzas;
pub mod storage;

pub use service::{DiagnosticsInfo, PqService, SELF_HEAL_COOLDOWN_SECS};
pub use stanzas::{ParsedPqEncrypted, PqKeyEnvelope, NS_PQ, NS_PQ_BUNDLES, NS_PQ_DEVICES};
pub use storage::PqStorage;
