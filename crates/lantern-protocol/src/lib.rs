pub mod identity;
pub mod nvhttp;
pub mod pairing;
pub mod store;
pub mod xml;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("OpenSSL error: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
    #[error("Crypto error: {0}")]
    Crypto(String),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("Host HTTP {code}: {message}")]
    HostHttp { code: i32, message: String },
    #[error("Invalid host response: {0}")]
    InvalidResponse(String),
    #[error("Pairing failed: {0}")]
    Pairing(String),
    #[error("Incorrect PIN")]
    WrongPin,
}

pub type Result<T> = std::result::Result<T, ProtocolError>;
