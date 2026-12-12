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

/// Increases OS UDP socket receive/send buffers (best-effort) so high-bitrate IDR bursts
/// do not overflow the ~64 KiB Windows / ~212 KiB Linux default kernel receive buffers.
pub fn tune_udp_socket(sock: &tokio::net::UdpSocket, rcv_bytes: usize, snd_bytes: usize) {
    let sref = socket2::SockRef::from(sock);
    let _ = sref.set_recv_buffer_size(rcv_bytes);
    let _ = sref.set_send_buffer_size(snd_bytes);
}

/// Disables Nagle's algorithm on signaling/relay TCP sockets for minimal control latency.
pub fn set_tcp_nodelay(stream: &tokio::net::TcpStream) {
    let _ = stream.set_nodelay(true);
}
