pub mod error;
pub mod ffi;
pub mod keys;
pub mod pqxdh;
pub mod ratchet;
pub mod types;

pub fn version() -> &'static str {
    "0.1.0"
}
