pub mod abr;
pub mod ctrl_arq;
pub mod discovery;
pub mod fec;
pub mod interfaces;
pub mod lp_proto;
pub mod portmap;
pub mod punch;
pub mod race;
pub mod relay;
pub mod stun;
pub mod turn;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("mDNS discovery failed: {0}")]
    Mdns(String),
    #[error("No reachable network route to host")]
    NoReachableRoute,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, NetError>;
