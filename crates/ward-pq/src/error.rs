use core::fmt;

#[derive(Debug, Clone)]
pub enum PqError {
    InvalidInput(String),
    InvalidKey(String),
    InvalidSignature(String),
    CryptoFailure(String),
    Protocol(String),
    Internal(String),
}

impl fmt::Display for PqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PqError::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            PqError::InvalidKey(msg) => write!(f, "invalid key: {msg}"),
            PqError::InvalidSignature(msg) => write!(f, "invalid signature: {msg}"),
            PqError::CryptoFailure(msg) => write!(f, "crypto failure: {msg}"),
            PqError::Protocol(msg) => write!(f, "protocol error: {msg}"),
            PqError::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl std::error::Error for PqError {}

pub type PqResult<T> = Result<T, PqError>;
