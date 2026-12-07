//! OpenPGP for XMPP (XEP-0373 + XEP-0374) via system GnuPG.

pub mod gnupg;
pub mod service;

pub use service::{PgpService, NS_OPENPGP, NS_OPENPGP_KEYS, NS_OPENPGP_PK_NOTIFY};
