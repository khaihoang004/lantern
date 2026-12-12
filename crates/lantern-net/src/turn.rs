use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::{lookup_host, UdpSocket};
use tokio::time::timeout;

use crate::{NetError, Result};

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;

const MSG_ALLOCATE_REQ: u16 = 0x0003;
const MSG_ALLOCATE_RESP: u16 = 0x0103;
const MSG_ALLOCATE_ERR: u16 = 0x0113;

const MSG_REFRESH_REQ: u16 = 0x0004;
const MSG_REFRESH_RESP: u16 = 0x0104;
const MSG_REFRESH_ERR: u16 = 0x0114;

const MSG_CREATE_PERMISSION_REQ: u16 = 0x0008;
const MSG_CREATE_PERMISSION_RESP: u16 = 0x0108;

const MSG_CHANNEL_BIND_REQ: u16 = 0x0009;
const MSG_CHANNEL_BIND_RESP: u16 = 0x0109;
const MSG_CHANNEL_BIND_ERR: u16 = 0x0119;

const MSG_DATA_IND: u16 = 0x0017;

const ATTR_USERNAME: u16 = 0x0006;
const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
const ATTR_LIFETIME: u16 = 0x000D;
const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
const ATTR_DATA: u16 = 0x0013;
const ATTR_REALM: u16 = 0x0014;
const ATTR_NONCE: u16 = 0x0015;
const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;

const TRANSPORT_UDP: [u8; 4] = [17, 0, 0, 0];

pub const SMART_PROBE_RTT_THRESHOLD_MS: u32 = 60;
pub const DEFAULT_TURN_MAX_BITRATE_KBPS: u32 = 2_500;
const PROBE_MAGIC: &[u8; 6] = b"LNTPRB";
const PROBE_REQ: u8 = 0x01;
const PROBE_RESP: u8 = 0x02;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PathProbeStats {
    pub sent: u8,
    pub received: u8,
    pub loss_pct: f32,
    pub avg_rtt_ms: u32,
    pub jitter_ms: u32,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct TurnCredentials {
    pub udp_urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for TurnCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnCredentials")
            .field("udp_urls", &self.udp_urls)
            .field("username", &self.username)
            .field("credential", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnResolveMode {
    Disabled,
    Direct(TurnCredentials),
    HttpGet { url: String },
    HttpPostBearer {
        url: String,
        bearer_token: String,
        body: &'static [u8],
    },
}

impl TurnCredentials {
    pub fn from_ice_servers_json(raw: &[u8]) -> Option<Self> {
        use serde_json::Value;

        let value: Value = serde_json::from_slice(raw).ok()?;
        let entries = value.get("iceServers").unwrap_or(&value);
        let servers = entries
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(entries));
        servers.iter().find_map(|entry| {
            let username = entry.get("username")?.as_str()?;
            let credential = entry.get("credential")?.as_str()?;
            let urls = entry.get("urls")?;
            let urls = urls
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(urls));
            Self::from_udp_urls(
                urls.iter()
                    .filter_map(Value::as_str)
                    .filter(|url| url.starts_with("turn:")),
                username,
                credential,
            )
        })
    }

    fn from_udp_urls<'a>(
        urls: impl Iterator<Item = &'a str>,
        username: &str,
        credential: &str,
    ) -> Option<Self> {
        let username = username.trim();
        let credential = credential.trim();
        let udp_urls: Vec<_> = urls.filter_map(normalize_turn_host_port).collect();
        if udp_urls.is_empty() || username.is_empty() || credential.is_empty() {
            return None;
        }
        Some(Self {
            udp_urls,
            username: username.to_string(),
            credential: credential.to_string(),
        })
    }
}

fn default_turn_bitrate_kbps() -> u32 {
    DEFAULT_TURN_MAX_BITRATE_KBPS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TurnConfig {
    pub enabled: Option<bool>,
    #[serde(alias = "custom_urls")]
    pub endpoint: String,
    #[serde(alias = "custom_username")]
    pub username: String,
    #[serde(alias = "custom_credential")]
    pub secret: String,
    #[serde(default = "default_turn_bitrate_kbps")]
    pub turn_max_bitrate_kbps: u32,
    pub smart_probe_enabled: bool,
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            endpoint: String::new(),
            username: String::new(),
            secret: String::new(),
            turn_max_bitrate_kbps: DEFAULT_TURN_MAX_BITRATE_KBPS,
            smart_probe_enabled: false,
        }
    }
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(ALPHABET[b0 >> 2] as char);
        out.push(ALPHABET[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

impl TurnConfig {
    pub fn effective_turn_bitrate_cap(&self) -> u32 {
        self.turn_max_bitrate_kbps.clamp(500, 15_000)
    }

    pub fn relay_enabled(&self) -> bool {
        self.enabled.unwrap_or_else(|| !self.endpoint.trim().is_empty())
    }

    pub fn resolve_mode(&self) -> TurnResolveMode {
        if !self.relay_enabled() {
            return TurnResolveMode::Disabled;
        }
        let ep = self.endpoint.trim();
        if ep.is_empty() {
            return TurnResolveMode::Disabled;
        }

        // 1. Raw WebRTC iceServers JSON object or array
        if ep.starts_with('{') || ep.starts_with('[') {
            return TurnCredentials::from_ice_servers_json(ep.as_bytes())
                .map_or(TurnResolveMode::Disabled, TurnResolveMode::Direct);
        }

        // 2. Generic HTTP/HTTPS JSON credential endpoint
        let is_http = ep.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://"))
            || ep.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"));
        if is_http {
            let host_non_empty = ep
                .split_once("://")
                .and_then(|(_, rest)| rest.split('/').next())
                .is_some_and(|h| !h.is_empty());
            if !host_non_empty || ep.chars().any(char::is_whitespace) {
                return TurnResolveMode::Disabled;
            }
            let tok = self.secret.trim();
            return if tok.is_empty() {
                TurnResolveMode::HttpGet { url: ep.to_string() }
            } else {
                TurnResolveMode::HttpPostBearer {
                    url: ep.to_string(),
                    bearer_token: tok.to_string(),
                    body: br#"{"ttl":86400}"#,
                }
            };
        }

        // 3. Shared-secret HMAC-SHA1 TTL URI: turn-secret:SECRET@host:3478
        if ep.get(..12).is_some_and(|s| s.eq_ignore_ascii_case("turn-secret:")) {
            let rest = ep[12..].trim_start_matches("//").trim();
            let (shared_secret, hosts_str) = match rest.rsplit_once('@') {
                Some((s, h)) => (s.trim(), h.trim()),
                None => (self.secret.trim(), rest),
            };
            if shared_secret.is_empty() {
                return TurnResolveMode::Disabled;
            }
            let udp_urls: Vec<String> = hosts_str
                .split(',')
                .filter_map(normalize_turn_host_port)
                .collect();
            if udp_urls.is_empty() {
                return TurnResolveMode::Disabled;
            }
            let expiry = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                + 86_400;
            let tag = if self.username.trim().is_empty() {
                "lantern"
            } else {
                self.username.trim()
            };
            let uname = format!("{expiry}:{tag}");
            let cred = base64_encode(&hmac_sha1(shared_secret.as_bytes(), uname.as_bytes()));
            return TurnResolveMode::Direct(TurnCredentials {
                udp_urls,
                username: uname,
                credential: cred,
            });
        }

        // 4. Direct RFC 5766 UDP TURN URI(s): turn:host:3478 or turn:user:pass@host:3478
        let mut embedded_user: Option<String> = None;
        let mut embedded_pass: Option<String> = None;
        let mut udp_urls = Vec::new();
        for raw_part in ep.split(',') {
            let part = raw_part.trim();
            if part.is_empty() || part.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("turns:")) {
                continue;
            }
            let without_scheme = if part.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("turn:")) {
                &part[5..]
            } else {
                part
            };
            let without_slashes = without_scheme.trim_start_matches("//");
            let host_part = if let Some((creds_part, host_rest)) = without_slashes.rsplit_once('@') {
                if embedded_user.is_none() {
                    if let Some((u, p)) = creds_part.split_once(':') {
                        if !u.trim().is_empty() && !p.trim().is_empty() {
                            embedded_user = Some(u.trim().to_string());
                            embedded_pass = Some(p.trim().to_string());
                        }
                    }
                }
                host_rest
            } else {
                without_slashes
            };
            if let Some(norm) = normalize_turn_host_port(host_part) {
                udp_urls.push(norm);
            }
        }

        let uname = embedded_user.unwrap_or_else(|| self.username.trim().to_string());
        let pass = embedded_pass.unwrap_or_else(|| self.secret.trim().to_string());
        if udp_urls.is_empty() || uname.is_empty() || pass.is_empty() {
            TurnResolveMode::Disabled
        } else {
            TurnResolveMode::Direct(TurnCredentials {
                udp_urls,
                username: uname,
                credential: pass,
            })
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.relay_enabled() || !matches!(self.resolve_mode(), TurnResolveMode::Disabled)
    }

    pub fn connection_failure_message(&self) -> &'static str {
        if self.relay_enabled() {
            "Không kết nối được P2P hoặc TURN đã cấu hình. Kiểm tra lại địa chỉ TURN/API và thông tin truy cập trên cả hai thiết bị."
        } else {
            "Không kết nối trực tiếp được (NAT/tường lửa chặn). Hãy vào Cài đặt → Nhập cấu hình TURN trên cả hai thiết bị."
        }
    }
}

pub struct TurnAllocation {
    pub sock: Arc<UdpSocket>,
    pub server_addr: SocketAddr,
    pub relayed_addr: SocketAddr,
    username: String,
    realm: String,
    nonce: String,
    key: [u8; 16],
    pub lifetime_secs: u32,
}

pub struct TurnBridgeHandle {
    pub app_sock: Arc<UdpSocket>,
    pub bridge_addr: SocketAddr,
}

/// Self-contained RFC 1321 MD5 implementation (zero external crates).
pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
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

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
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

/// Self-contained FIPS 180-4 SHA-1 implementation.
pub fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// RFC 2104 HMAC-SHA1.
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hk = sha1_digest(key);
        k_block[..20].copy_from_slice(&hk);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut i_pad = Vec::with_capacity(64 + data.len());
    let mut o_pad = Vec::with_capacity(64 + 20);
    for b in k_block {
        i_pad.push(b ^ 0x36);
        o_pad.push(b ^ 0x5c);
    }
    i_pad.extend_from_slice(data);
    let inner = sha1_digest(&i_pad);
    o_pad.extend_from_slice(&inner);
    sha1_digest(&o_pad)
}

fn push_attr(buf: &mut Vec<u8>, attr_type: u16, value: &[u8]) {
    buf.extend_from_slice(&attr_type.to_be_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
    buf.extend_from_slice(value);
    let rem = value.len() % 4;
    if rem != 0 {
        buf.extend(std::iter::repeat_n(0u8, 4 - rem));
    }
}

fn encode_xor_addr(addr: SocketAddr, tx_id: &[u8; 12]) -> Vec<u8> {
    let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = addr.port() ^ 0x2112;
    match addr {
        SocketAddr::V4(v4) => {
            let mut v = Vec::with_capacity(8);
            v.push(0);
            v.push(0x01);
            v.extend_from_slice(&xport.to_be_bytes());
            let ip = v4.ip().octets();
            for i in 0..4 {
                v.push(ip[i] ^ cookie[i]);
            }
            v
        }
        SocketAddr::V6(v6) => {
            let mut v = Vec::with_capacity(20);
            v.push(0);
            v.push(0x02);
            v.extend_from_slice(&xport.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&cookie);
            mask[4..16].copy_from_slice(tx_id);
            let ip = v6.ip().octets();
            for i in 0..16 {
                v.push(ip[i] ^ mask[i]);
            }
            v
        }
    }
}

fn decode_xor_addr(val: &[u8], tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if val.len() < 8 {
        return None;
    }
    let family = val[1];
    let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
    let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
    if family == 0x01 {
        let ip = Ipv4Addr::new(
            val[4] ^ cookie[0],
            val[5] ^ cookie[1],
            val[6] ^ cookie[2],
            val[7] ^ cookie[3],
        );
        Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
    } else if family == 0x02 && val.len() >= 20 {
        let mut mask = [0u8; 16];
        mask[..4].copy_from_slice(&cookie);
        mask[4..16].copy_from_slice(tx_id);
        let mut ip = [0u8; 16];
        for i in 0..16 {
            ip[i] = val[4 + i] ^ mask[i];
        }
        Some(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(ip), port, 0, 0)))
    } else {
        None
    }
}

fn build_stun_message(
    msg_type: u16,
    tx_id: &[u8; 12],
    attrs: &[(u16, Vec<u8>)],
    integrity_key: Option<&[u8; 16]>,
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(128);
    pkt.extend_from_slice(&msg_type.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx_id);

    for (t, v) in attrs {
        push_attr(&mut pkt, *t, v);
    }

    if let Some(key) = integrity_key {
        let len_with_mi = (pkt.len() - 20 + 24) as u16;
        pkt[2..4].copy_from_slice(&len_with_mi.to_be_bytes());
        let hmac = hmac_sha1(key, &pkt);
        push_attr(&mut pkt, ATTR_MESSAGE_INTEGRITY, &hmac);
    } else {
        let body_len = (pkt.len() - 20) as u16;
        pkt[2..4].copy_from_slice(&body_len.to_be_bytes());
    }
    pkt
}

#[derive(Debug, Default)]
struct ParsedStunMsg {
    msg_type: u16,
    tx_id: [u8; 12],
    relayed_addr: Option<SocketAddr>,
    realm: Option<String>,
    nonce: Option<String>,
    lifetime: Option<u32>,
    error_code: Option<u16>,
    data: Option<Vec<u8>>,
}

fn parse_stun_message(pkt: &[u8]) -> Option<ParsedStunMsg> {
    if pkt.len() < 20 {
        return None;
    }
    if (pkt[0] & 0xC0) != 0 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if cookie != STUN_MAGIC_COOKIE || pkt.len() < 20 + msg_len {
        return None;
    }
    let mut tx_id = [0u8; 12];
    tx_id.copy_from_slice(&pkt[8..20]);

    let mut out = ParsedStunMsg {
        msg_type,
        tx_id,
        ..Default::default()
    };

    let mut off = 20usize;
    let end = 20 + msg_len;
    while off + 4 <= end {
        let atype = u16::from_be_bytes([pkt[off], pkt[off + 1]]);
        let alen = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        off += 4;
        if off + alen > end {
            break;
        }
        let val = &pkt[off..off + alen];
        match atype {
            ATTR_XOR_RELAYED_ADDRESS => {
                out.relayed_addr = decode_xor_addr(val, &tx_id);
            }
            ATTR_REALM => {
                out.realm = String::from_utf8(val.to_vec()).ok();
            }
            ATTR_NONCE => {
                out.nonce = String::from_utf8(val.to_vec()).ok();
            }
            ATTR_LIFETIME if alen >= 4 => {
                out.lifetime = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
            }
            ATTR_ERROR_CODE if alen >= 4 => {
                let class = (val[2] & 0x07) as u16;
                let number = val[3] as u16;
                out.error_code = Some(class * 100 + number);
            }
            ATTR_DATA => {
                out.data = Some(val.to_vec());
            }
            _ => {}
        }
        off = off.saturating_add((alen + 3) & !3);
    }

    Some(out)
}

fn normalize_turn_host_port(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let endpoint = raw.strip_prefix("turn:").unwrap_or(raw);
    let (host_port, query) = endpoint
        .split_once('?')
        .unwrap_or((endpoint, "transport=udp"));
    if !query.eq_ignore_ascii_case("transport=udp") {
        return None;
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok().filter(|port| *port > 0)?),
        None => (host_port, 3478),
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    {
        return None;
    }
    Some(format!("{host}:{port}"))
}

async fn stun_udp_rpc(
    sock: &UdpSocket,
    server: SocketAddr,
    req_bytes: &[u8],
    expected_tx: &[u8; 12],
    total_timeout: Duration,
) -> Result<ParsedStunMsg> {
    let deadline = Instant::now() + total_timeout;
    let mut attempt = 0u32;
    let mut buf = [0u8; 1500];

    loop {
        if attempt < 3 {
            sock.send_to(req_bytes, server).await?;
            attempt += 1;
        }
        let step_wait = Duration::from_millis(if attempt == 1 { 450 } else { 850 })
            .min(deadline.saturating_duration_since(Instant::now()));
        if step_wait.is_zero() {
            return Err(NetError::NoReachableRoute);
        }

        let slice_end = Instant::now() + step_wait;
        while Instant::now() < slice_end {
            let rem = slice_end.saturating_duration_since(Instant::now());
            match timeout(rem, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    if from != server {
                        continue;
                    }
                    if let Some(parsed) = parse_stun_message(&buf[..n]) {
                        if &parsed.tx_id == expected_tx {
                            return Ok(parsed);
                        }
                    }
                }
                _ => break,
            }
        }
        if Instant::now() >= deadline {
            return Err(NetError::NoReachableRoute);
        }
    }
}

impl TurnAllocation {
    pub async fn allocate(
        udp_urls: &[String],
        username: &str,
        credential: &str,
        per_server_timeout: Duration,
    ) -> Result<Self> {
        Self::allocate_detailed(udp_urls, username, credential, per_server_timeout)
            .await
            .map_err(|_| NetError::NoReachableRoute)
    }

    pub async fn allocate_detailed(
        udp_urls: &[String],
        username: &str,
        credential: &str,
        per_server_timeout: Duration,
    ) -> std::result::Result<Self, String> {
        let mut resolve_set = tokio::task::JoinSet::new();
        for (idx, url) in udp_urls.iter().enumerate() {
            let Some(hp) = normalize_turn_host_port(url) else {
                continue;
            };
            resolve_set.spawn(async move {
                let res = timeout(Duration::from_millis(900), lookup_host(hp.as_str())).await;
                let addr = res
                    .ok()
                    .and_then(|r| r.ok())
                    .and_then(|addrs| addrs.into_iter().find(|a| matches!(a.ip(), IpAddr::V4(_))));
                (idx, addr)
            });
        }
        let mut resolved: Vec<(usize, SocketAddr)> = Vec::new();
        while let Some(res) = resolve_set.join_next().await {
            if let Ok((idx, Some(a))) = res {
                resolved.push((idx, a));
            }
        }
        resolved.sort_by_key(|(idx, _)| *idx);
        let mut candidates: Vec<SocketAddr> = Vec::new();
        for (_, a) in resolved {
            if !candidates.contains(&a) {
                candidates.push(a);
            }
        }
        if candidates.is_empty() {
            return Err("Không phân giải được DNS IPv4 cho máy chủ TURN UDP.".to_string());
        }

        let mut last_err = "Không kết nối được máy chủ TURN qua UDP.".to_string();
        for server_addr in candidates {
            match Self::allocate_on_addr_detailed(server_addr, username, credential, per_server_timeout).await {
                Ok(alloc) => return Ok(alloc),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    async fn allocate_on_addr_detailed(
        server_addr: SocketAddr,
        username: &str,
        credential: &str,
        req_timeout: Duration,
    ) -> std::result::Result<Self, String> {
        let sock = Arc::new(
            UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|e| format!("Không mở được UDP socket: {e}"))?,
        );
        crate::tune_udp_socket(&sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
        let mut tx1 = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut tx1);
        let probe_req = build_stun_message(
            MSG_ALLOCATE_REQ,
            &tx1,
            &[(ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP.to_vec())],
            None,
        );
        let resp1 = stun_udp_rpc(&sock, server_addr, &probe_req, &tx1, req_timeout)
            .await
            .map_err(|_| format!("Hết thời gian chờ phản hồi UDP từ TURN {server_addr} (tường lửa/NAT có thể chặn UDP)."))?;

        if resp1.msg_type == MSG_ALLOCATE_RESP {
            if let Some(relayed_addr) = resp1.relayed_addr {
                return Ok(Self {
                    sock,
                    server_addr,
                    relayed_addr,
                    username: username.to_string(),
                    realm: String::new(),
                    nonce: String::new(),
                    key: [0u8; 16],
                    lifetime_secs: resp1.lifetime.unwrap_or(600),
                });
            }
        }

        if resp1.msg_type != MSG_ALLOCATE_ERR {
            return Err(format!("Phản hồi TURN không hợp lệ từ {server_addr} (0x{:04x}).", resp1.msg_type));
        }
        let realm = resp1.realm.unwrap_or_default();
        let mut nonce = resp1.nonce.unwrap_or_default();
        if realm.is_empty() || nonce.is_empty() {
            return Err(format!(
                "TURN {server_addr} từ chối bước 1 (mã {:?}) và không cấp realm/nonce.",
                resp1.error_code
            ));
        }

        let key_material = format!("{username}:{realm}:{credential}");
        let key = md5_digest(key_material.as_bytes());

        for attempt in 0..2 {
            let mut tx2 = [0u8; 12];
            rand::thread_rng().fill_bytes(&mut tx2);
            let auth_req = build_stun_message(
                MSG_ALLOCATE_REQ,
                &tx2,
                &[
                    (ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP.to_vec()),
                    (ATTR_USERNAME, username.as_bytes().to_vec()),
                    (ATTR_REALM, realm.as_bytes().to_vec()),
                    (ATTR_NONCE, nonce.as_bytes().to_vec()),
                ],
                Some(&key),
            );
            let resp2 = stun_udp_rpc(&sock, server_addr, &auth_req, &tx2, req_timeout)
                .await
                .map_err(|_| format!("Hết thời gian chờ xác thực TURN {server_addr}."))?;
            if resp2.msg_type == MSG_ALLOCATE_RESP {
                let relayed_addr = resp2
                    .relayed_addr
                    .ok_or_else(|| format!("TURN {server_addr} không trả về địa chỉ relay."))?;
                return Ok(Self {
                    sock,
                    server_addr,
                    relayed_addr,
                    username: username.to_string(),
                    realm,
                    nonce,
                    key,
                    lifetime_secs: resp2.lifetime.unwrap_or(600),
                });
            }
            if resp2.error_code == Some(438) && attempt == 0 {
                if let Some(fresh_nonce) = resp2.nonce {
                    nonce = fresh_nonce;
                    continue;
                }
            }
            return Err(match resp2.error_code {
                Some(code) => format!("TURN {server_addr} từ chối xác thực (STUN lỗi {code})."),
                None => format!("TURN {server_addr} từ chối cấp địa chỉ relay."),
            });
        }
        Err(format!("TURN {server_addr} từ chối cấp địa chỉ relay."))
    }

    async fn authed_rpc(
        &mut self,
        msg_type: u16,
        extra_attrs: &[(u16, Vec<u8>)],
        xor_peer_addr: Option<SocketAddr>,
        req_timeout: Duration,
    ) -> Result<ParsedStunMsg> {
        for attempt in 0..2 {
            let mut tx = [0u8; 12];
            rand::thread_rng().fill_bytes(&mut tx);
            let mut attrs = extra_attrs.to_vec();
            if let Some(peer_addr) = xor_peer_addr {
                attrs.push((ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer_addr, &tx)));
            }
            attrs.push((ATTR_USERNAME, self.username.as_bytes().to_vec()));
            if !self.realm.is_empty() {
                attrs.push((ATTR_REALM, self.realm.as_bytes().to_vec()));
            }
            if !self.nonce.is_empty() {
                attrs.push((ATTR_NONCE, self.nonce.as_bytes().to_vec()));
            }
            let key_opt = if self.realm.is_empty() { None } else { Some(&self.key) };
            let req = build_stun_message(msg_type, &tx, &attrs, key_opt);
            let resp = stun_udp_rpc(&self.sock, self.server_addr, &req, &tx, req_timeout).await?;
            if resp.error_code == Some(438) && attempt == 0 {
                if let Some(new_nonce) = resp.nonce {
                    self.nonce = new_nonce;
                    continue;
                }
            }
            return Ok(resp);
        }
        Err(NetError::NoReachableRoute)
    }

    pub async fn bind_peer_channel(
        &mut self,
        peer_addr: SocketAddr,
        channel: u16,
        req_timeout: Duration,
    ) -> Result<()> {
        let mut ch_val = [0u8; 4];
        ch_val[0..2].copy_from_slice(&channel.to_be_bytes());
        // RFC 5766 §11.1 / RFC 8656 §12: ChannelBind implicitly installs peer permission, saving 1 full TURN RTT.
        let resp_bind = self
            .authed_rpc(
                MSG_CHANNEL_BIND_REQ,
                &[(ATTR_CHANNEL_NUMBER, ch_val.to_vec())],
                Some(peer_addr),
                req_timeout,
            )
            .await?;
        if resp_bind.msg_type == MSG_CHANNEL_BIND_RESP {
            return Ok(());
        }
        // Fallback for strict servers requiring explicit CreatePermission first.
        let resp_perm = self
            .authed_rpc(MSG_CREATE_PERMISSION_REQ, &[], Some(peer_addr), req_timeout)
            .await?;
        if resp_perm.msg_type != MSG_CREATE_PERMISSION_RESP {
            return Err(NetError::NoReachableRoute);
        }
        let resp_bind2 = self
            .authed_rpc(
                MSG_CHANNEL_BIND_REQ,
                &[(ATTR_CHANNEL_NUMBER, ch_val.to_vec())],
                Some(peer_addr),
                req_timeout,
            )
            .await?;
        if resp_bind2.msg_type != MSG_CHANNEL_BIND_RESP {
            return Err(NetError::NoReachableRoute);
        }
        Ok(())
    }

    pub fn build_refresh_req(&self, lifetime_secs: u32) -> Vec<u8> {
        let mut tx = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut tx);
        let mut attrs = vec![
            (ATTR_LIFETIME, lifetime_secs.to_be_bytes().to_vec()),
            (ATTR_USERNAME, self.username.as_bytes().to_vec()),
        ];
        if !self.realm.is_empty() {
            attrs.push((ATTR_REALM, self.realm.as_bytes().to_vec()));
        }
        if !self.nonce.is_empty() {
            attrs.push((ATTR_NONCE, self.nonce.as_bytes().to_vec()));
        }
        let key_opt = if self.realm.is_empty() { None } else { Some(&self.key) };
        build_stun_message(MSG_REFRESH_REQ, &tx, &attrs, key_opt)
    }

    pub fn build_channel_bind_req(&self, peer_addr: SocketAddr, channel: u16) -> Vec<u8> {
        let mut tx = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut tx);
        let mut ch_val = [0u8; 4];
        ch_val[0..2].copy_from_slice(&channel.to_be_bytes());
        let mut attrs = vec![
            (ATTR_CHANNEL_NUMBER, ch_val.to_vec()),
            (ATTR_XOR_PEER_ADDRESS, encode_xor_addr(peer_addr, &tx)),
            (ATTR_USERNAME, self.username.as_bytes().to_vec()),
        ];
        if !self.realm.is_empty() {
            attrs.push((ATTR_REALM, self.realm.as_bytes().to_vec()));
        }
        if !self.nonce.is_empty() {
            attrs.push((ATTR_NONCE, self.nonce.as_bytes().to_vec()));
        }
        let key_opt = if self.realm.is_empty() { None } else { Some(&self.key) };
        build_stun_message(MSG_CHANNEL_BIND_REQ, &tx, &attrs, key_opt)
    }
}

/// Spawns a local loopback UDP bridge forwarding app packets over RFC 5766 TURN `ChannelData`.
/// Existing `punch_udp_candidates` and encrypted media/control loops keep working unmodified
/// by talking to `(app_sock, bridge_addr)`.
pub async fn spawn_turn_udp_bridge(
    mut alloc: TurnAllocation,
    peer_relayed_addr: SocketAddr,
    channel: u16,
    cancel: Arc<AtomicBool>,
) -> Result<TurnBridgeHandle> {
    let app_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
    let bridge_sock = UdpSocket::bind("127.0.0.1:0").await?;
    crate::tune_udp_socket(&app_sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
    crate::tune_udp_socket(&bridge_sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
    crate::tune_udp_socket(&alloc.sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
    let app_addr = app_sock.local_addr()?;
    let bridge_addr = bridge_sock.local_addr()?;

    let refresh_secs = (alloc.lifetime_secs / 2).clamp(60, 240) as u64;

    tokio::spawn(async move {
        let mut app_buf = [0u8; 4096];
        let mut turn_buf = [0u8; 4096];
        let mut tx_pkt = Vec::with_capacity(4100);
        let mut refresh_iv = tokio::time::interval(Duration::from_secs(refresh_secs));
        refresh_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        refresh_iv.tick().await;
        let mut cancel_iv = tokio::time::interval(Duration::from_millis(500));

        loop {
            if cancel.load(Ordering::Acquire) {
                let rel = alloc.build_refresh_req(0);
                let _ = alloc.sock.send_to(&rel, alloc.server_addr).await;
                break;
            }
            tokio::select! {
                res = bridge_sock.recv_from(&mut app_buf) => {
                    let Ok((n, from)) = res else { break; };
                    if from != app_addr || n == 0 {
                        continue;
                    }
                    tx_pkt.clear();
                    tx_pkt.extend_from_slice(&channel.to_be_bytes());
                    tx_pkt.extend_from_slice(&(n as u16).to_be_bytes());
                    tx_pkt.extend_from_slice(&app_buf[..n]);
                    let _ = alloc.sock.send_to(&tx_pkt, alloc.server_addr).await;
                }
                res = alloc.sock.recv_from(&mut turn_buf) => {
                    let Ok((n, from)) = res else { break; };
                    if from != alloc.server_addr || n < 4 {
                        continue;
                    }
                    if (turn_buf[0] & 0xC0) == 0x40 {
                        let ch = u16::from_be_bytes([turn_buf[0], turn_buf[1]]);
                        let plen = u16::from_be_bytes([turn_buf[2], turn_buf[3]]) as usize;
                        if ch == channel && n >= 4 + plen {
                            let _ = bridge_sock.send_to(&turn_buf[4..4 + plen], app_addr).await;
                        }
                    } else if let Some(msg) = parse_stun_message(&turn_buf[..n]) {
                        if msg.msg_type == MSG_DATA_IND {
                            if let Some(payload) = msg.data {
                                let _ = bridge_sock.send_to(&payload, app_addr).await;
                            }
                        } else if msg.error_code == Some(438) {
                            if let Some(new_nonce) = msg.nonce {
                                alloc.nonce = new_nonce;
                                // Immediately retransmit refresh/bind with fresh nonce so TURN never silently expires.
                                if msg.msg_type == MSG_REFRESH_ERR {
                                    let rf = alloc.build_refresh_req(600);
                                    let _ = alloc.sock.send_to(&rf, alloc.server_addr).await;
                                } else if msg.msg_type == MSG_CHANNEL_BIND_ERR {
                                    let cb = alloc.build_channel_bind_req(peer_relayed_addr, channel);
                                    let _ = alloc.sock.send_to(&cb, alloc.server_addr).await;
                                }
                            }
                        } else if matches!(msg.msg_type, MSG_REFRESH_RESP | MSG_CHANNEL_BIND_RESP) {
                            if let Some(lt) = msg.lifetime {
                                alloc.lifetime_secs = lt;
                            }
                        } else if matches!(msg.msg_type, MSG_REFRESH_ERR | MSG_CHANNEL_BIND_ERR) {
                            if let Some(new_nonce) = msg.nonce {
                                alloc.nonce = new_nonce;
                            }
                        }
                    }
                }
                _ = refresh_iv.tick() => {
                    let rf = alloc.build_refresh_req(600);
                    let _ = alloc.sock.send_to(&rf, alloc.server_addr).await;
                    let cb = alloc.build_channel_bind_req(peer_relayed_addr, channel);
                    let _ = alloc.sock.send_to(&cb, alloc.server_addr).await;
                }
                _ = cancel_iv.tick() => {}
            }
        }
    });

    Ok(TurnBridgeHandle { app_sock, bridge_addr })
}

fn build_probe_pkt(kind: u8, seq: u8, token: &[u8; 16], echo_id: u16) -> [u8; 26] {
    let mut pkt = [0u8; 26];
    pkt[..6].copy_from_slice(PROBE_MAGIC);
    pkt[6] = kind;
    pkt[7] = seq;
    pkt[8..24].copy_from_slice(token);
    pkt[24..26].copy_from_slice(&echo_id.to_be_bytes());
    pkt
}

/// Probes an active UDP path (Direct P2P or TURN bridge) by sending `count` lightweight
/// echo packets while simultaneously answering incoming probes from the remote peer.
pub async fn probe_udp_path(
    sock: &UdpSocket,
    peer_addr: SocketAddr,
    token: &[u8; 16],
    count: u8,
    spacing: Duration,
    tail_wait: Duration,
) -> PathProbeStats {
    let count = count.max(1);
    let mut rnd = [0u8; 2];
    rand::thread_rng().fill_bytes(&mut rnd);
    let echo_id = u16::from_be_bytes(rnd);

    let mut sent_at: Vec<Option<Instant>> = vec![None; count as usize];
    let mut rtts: Vec<Option<u32>> = vec![None; count as usize];
    let mut next_seq = 0u8;
    let mut next_send = Instant::now();
    let mut finish_at = Instant::now() + tail_wait;
    let mut buf = [0u8; 256];

    let mut recv_count = 0u8;
    loop {
        if next_seq >= count && recv_count >= count {
            break;
        }
        let now = Instant::now();
        if next_seq < count && now >= next_send {
            let pkt = build_probe_pkt(PROBE_REQ, next_seq, token, echo_id);
            let _ = sock.send_to(&pkt, peer_addr).await;
            sent_at[next_seq as usize] = Some(now);
            next_seq += 1;
            if next_seq < count {
                next_send = now + spacing;
            } else {
                finish_at = now + tail_wait;
            }
        }

        let wait_until = if next_seq < count {
            next_send.min(finish_at)
        } else {
            finish_at
        };
        let now2 = Instant::now();
        if next_seq >= count && now2 >= finish_at {
            break;
        }
        let rem = wait_until.saturating_duration_since(now2);
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) => {
                if n == 26 && &buf[..6] == PROBE_MAGIC && &buf[8..24] == token {
                    let kind = buf[6];
                    let seq = buf[7];
                    let pkt_id = u16::from_be_bytes([buf[24], buf[25]]);
                    if kind == PROBE_REQ {
                        let resp = build_probe_pkt(PROBE_RESP, seq, token, pkt_id);
                        let _ = sock.send_to(&resp, from).await;
                    } else if kind == PROBE_RESP
                        && pkt_id == echo_id
                        && (seq as usize) < (count as usize)
                    {
                        if let Some(t0) = sent_at[seq as usize] {
                            if rtts[seq as usize].is_none() {
                                let rtt = t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
                                rtts[seq as usize] = Some(rtt);
                                recv_count = recv_count.saturating_add(1);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut samples: Vec<u32> = Vec::with_capacity(count as usize);
    for r in rtts.into_iter().flatten() {
        samples.push(r);
    }
    let received = samples.len() as u8;
    let loss_pct = ((count.saturating_sub(received)) as f32 / count as f32) * 100.0;
    let avg_rtt_ms = if samples.is_empty() {
        0
    } else {
        (samples.iter().map(|&x| x as u64).sum::<u64>() / samples.len() as u64) as u32
    };
    let jitter_ms = if samples.len() < 2 {
        0
    } else {
        let mut diffs = 0u64;
        for w in samples.windows(2) {
            diffs += w[0].abs_diff(w[1]) as u64;
        }
        (diffs / (samples.len() - 1) as u64) as u32
    };

    PathProbeStats {
        sent: count,
        received,
        loss_pct,
        avg_rtt_ms,
        jitter_ms,
    }
}

/// Decides whether a TURN relay should replace Direct P2P for cross-region paths.
pub fn should_prefer_turn(p2p: &PathProbeStats, turn: &PathProbeStats) -> bool {
    if turn.received == 0 {
        return false;
    }
    if p2p.received == 0 {
        return true;
    }
    if p2p.loss_pct > 2.0 && turn.loss_pct + 1.0 < p2p.loss_pct {
        return true;
    }
    if turn.avg_rtt_ms + 12 <= p2p.avg_rtt_ms && turn.loss_pct <= p2p.loss_pct + 1.0 {
        return true;
    }
    if p2p.jitter_ms > 30
        && turn.jitter_ms.saturating_mul(2) < p2p.jitter_ms
        && turn.avg_rtt_ms <= p2p.avg_rtt_ms + 25
        && turn.loss_pct <= p2p.loss_pct + 1.0
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::punch::punch_udp_candidates;
    use std::collections::HashMap;

    fn to_hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    #[test]
    fn md5_rfc1321_vectors() {
        assert_eq!(to_hex(&md5_digest(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(to_hex(&md5_digest(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            to_hex(&md5_digest(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn hmac_sha1_rfc2202_vectors() {
        assert_eq!(
            to_hex(&hmac_sha1(&[0x0b; 20], b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            to_hex(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    fn verify_stun_integrity(pkt: &[u8], expected_key: &[u8; 16]) -> bool {
        if pkt.len() < 44 {
            return false;
        }
        let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
        if pkt.len() < 20 + msg_len {
            return false;
        }
        let mi_start = 20 + msg_len - 24;
        if u16::from_be_bytes([pkt[mi_start], pkt[mi_start + 1]]) != ATTR_MESSAGE_INTEGRITY {
            return false;
        }
        let expected_hmac = hmac_sha1(expected_key, &pkt[..mi_start]);
        &pkt[mi_start + 4..mi_start + 24] == expected_hmac
    }

    #[tokio::test]
    async fn turn_allocate_channel_bind_and_bridge_roundtrip_with_mock_server() {
        let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let server_addr = server_sock.local_addr().unwrap();

        let username = "u-test";
        let credential = "p-secret";
        let realm = "lantern.test";
        let nonce = "nonce-123";
        let expected_key = md5_digest(format!("{username}:{realm}:{credential}").as_bytes());
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_server);
        let srv_bg = Arc::clone(&server_sock);

        let srv_task = tokio::spawn(async move {
            let mut client_to_relay: HashMap<SocketAddr, SocketAddr> = HashMap::new();
            let mut relay_to_client: HashMap<SocketAddr, SocketAddr> = HashMap::new();
            let mut channels: HashMap<(SocketAddr, u16), SocketAddr> = HashMap::new();
            let mut next_port = 50001u16;
            let mut buf = [0u8; 4096];

            while !stop_bg.load(Ordering::Acquire) {
                let Ok(Ok((n, from))) =
                    timeout(Duration::from_millis(50), srv_bg.recv_from(&mut buf)).await
                else {
                    continue;
                };
                if n >= 4 && (buf[0] & 0xC0) == 0x40 {
                    let ch = u16::from_be_bytes([buf[0], buf[1]]);
                    let plen = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                    if n >= 4 + plen {
                        if let Some(&peer_rel) = channels.get(&(from, ch)) {
                            if let Some(&peer_client) = relay_to_client.get(&peer_rel) {
                                let _ = srv_bg.send_to(&buf[..4 + plen], peer_client).await;
                            }
                        }
                    }
                    continue;
                }
                let Some(parsed) = parse_stun_message(&buf[..n]) else {
                    continue;
                };
                match parsed.msg_type {
                    MSG_ALLOCATE_REQ => {
                        if parsed.nonce.as_deref() != Some(nonce) {
                            let mut err_val = vec![0, 0, 4, 1];
                            err_val.extend_from_slice(b"Unauthorized");
                            let resp = build_stun_message(
                                MSG_ALLOCATE_ERR,
                                &parsed.tx_id,
                                &[
                                    (ATTR_ERROR_CODE, err_val),
                                    (ATTR_REALM, realm.as_bytes().to_vec()),
                                    (ATTR_NONCE, nonce.as_bytes().to_vec()),
                                ],
                                None,
                            );
                            let _ = srv_bg.send_to(&resp, from).await;
                        } else {
                            assert!(verify_stun_integrity(&buf[..n], &expected_key));
                            let rel = *client_to_relay.entry(from).or_insert_with(|| {
                                let p = next_port;
                                next_port += 1;
                                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p)
                            });
                            relay_to_client.insert(rel, from);
                            let resp = build_stun_message(
                                MSG_ALLOCATE_RESP,
                                &parsed.tx_id,
                                &[
                                    (ATTR_XOR_RELAYED_ADDRESS, encode_xor_addr(rel, &parsed.tx_id)),
                                    (ATTR_LIFETIME, 600u32.to_be_bytes().to_vec()),
                                ],
                                Some(&expected_key),
                            );
                            let _ = srv_bg.send_to(&resp, from).await;
                        }
                    }
                    MSG_CREATE_PERMISSION_REQ => {
                        assert!(verify_stun_integrity(&buf[..n], &expected_key));
                        let resp = build_stun_message(
                            MSG_CREATE_PERMISSION_RESP,
                            &parsed.tx_id,
                            &[],
                            Some(&expected_key),
                        );
                        let _ = srv_bg.send_to(&resp, from).await;
                    }
                    MSG_CHANNEL_BIND_REQ => {
                        assert!(verify_stun_integrity(&buf[..n], &expected_key));
                        // Extract channel & peer addr directly from raw attrs
                        let mut ch_num = 0u16;
                        let mut peer_rel: Option<SocketAddr> = None;
                        let mut off = 20usize;
                        let end = 20 + u16::from_be_bytes([buf[2], buf[3]]) as usize;
                        while off + 4 <= end {
                            let at = u16::from_be_bytes([buf[off], buf[off + 1]]);
                            let al = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
                            let val = &buf[off + 4..off + 4 + al];
                            if at == ATTR_CHANNEL_NUMBER && al >= 2 {
                                ch_num = u16::from_be_bytes([val[0], val[1]]);
                            } else if at == ATTR_XOR_PEER_ADDRESS {
                                peer_rel = decode_xor_addr(val, &parsed.tx_id);
                            }
                            off += 4 + ((al + 3) & !3);
                        }
                        if let Some(pr) = peer_rel {
                            channels.insert((from, ch_num), pr);
                        }
                        let resp = build_stun_message(
                            MSG_CHANNEL_BIND_RESP,
                            &parsed.tx_id,
                            &[],
                            Some(&expected_key),
                        );
                        let _ = srv_bg.send_to(&resp, from).await;
                    }
                    MSG_REFRESH_REQ => {
                        let lt = parsed.lifetime.unwrap_or(600);
                        let resp = build_stun_message(
                            MSG_REFRESH_RESP,
                            &parsed.tx_id,
                            &[(ATTR_LIFETIME, lt.to_be_bytes().to_vec())],
                            Some(&expected_key),
                        );
                        let _ = srv_bg.send_to(&resp, from).await;
                    }
                    _ => {}
                }
            }
        });

        let urls = vec![format!("turn:{server_addr}?transport=udp")];
        let mut alloc_a = TurnAllocation::allocate(&urls, username, credential, Duration::from_secs(2))
            .await
            .expect("peer A allocates");
        let mut alloc_b = TurnAllocation::allocate(&urls, username, credential, Duration::from_secs(2))
            .await
            .expect("peer B allocates");
        assert_ne!(alloc_a.relayed_addr, alloc_b.relayed_addr);

        let rel_a = alloc_a.relayed_addr;
        let rel_b = alloc_b.relayed_addr;
        alloc_a
            .bind_peer_channel(rel_b, 0x4000, Duration::from_secs(2))
            .await
            .expect("bind A->B");
        alloc_b
            .bind_peer_channel(rel_a, 0x4000, Duration::from_secs(2))
            .await
            .expect("bind B->A");

        let cancel = Arc::new(AtomicBool::new(false));
        let bridge_a = spawn_turn_udp_bridge(alloc_a, rel_b, 0x4000, Arc::clone(&cancel))
            .await
            .unwrap();
        let bridge_b = spawn_turn_udp_bridge(alloc_b, rel_a, 0x4000, Arc::clone(&cancel))
            .await
            .unwrap();

        let token = [0x5Au8; 16];
        let cand_a = [bridge_a.bridge_addr];
        let cand_b = [bridge_b.bridge_addr];
        let (pa, pb) = tokio::join!(
            punch_udp_candidates(
                &bridge_a.app_sock,
                &cand_a,
                &token,
                Duration::from_secs(2),
            ),
            punch_udp_candidates(
                &bridge_b.app_sock,
                &cand_b,
                &token,
                Duration::from_secs(2),
            ),
        );
        assert!(pa.is_ok() && pb.is_ok(), "punch over TURN bridge succeeds");

        bridge_a
            .app_sock
            .send_to(b"ENCRYPTED_FRAME_01", bridge_a.bridge_addr)
            .await
            .unwrap();
        let mut rx_buf = [0u8; 128];
        let mut got = Vec::new();
        for _ in 0..8 {
            let (rn, _) = timeout(Duration::from_secs(1), bridge_b.app_sock.recv_from(&mut rx_buf))
                .await
                .unwrap()
                .unwrap();
            if rx_buf[..rn].starts_with(b"LNTPUNCH") {
                continue;
            }
            got = rx_buf[..rn].to_vec();
            break;
        }
        assert_eq!(got.as_slice(), b"ENCRYPTED_FRAME_01");

        cancel.store(true, Ordering::Release);
        stop_server.store(true, Ordering::Release);
        let _ = srv_task.await;
    }

    #[test]
    fn smart_probe_decision_prefers_turn_on_loss_rtt_or_jitter() {
        let clean_p2p = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 190,
            jitter_ms: 8,
        };
        let slightly_slower_turn = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 198,
            jitter_ms: 5,
        };
        assert!(!should_prefer_turn(&clean_p2p, &slightly_slower_turn));

        let lossy_p2p = PathProbeStats {
            sent: 5,
            received: 4,
            loss_pct: 20.0,
            avg_rtt_ms: 185,
            jitter_ms: 12,
        };
        assert!(should_prefer_turn(&lossy_p2p, &slightly_slower_turn));

        let slow_p2p = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 235,
            jitter_ms: 10,
        };
        let faster_turn = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 175,
            jitter_ms: 5,
        };
        assert!(should_prefer_turn(&slow_p2p, &faster_turn));

        let jittery_p2p = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 190,
            jitter_ms: 48,
        };
        let steady_turn = PathProbeStats {
            sent: 5,
            received: 5,
            loss_pct: 0.0,
            avg_rtt_ms: 205,
            jitter_ms: 6,
        };
        assert!(should_prefer_turn(&jittery_p2p, &steady_turn));

        let dead_turn = PathProbeStats {
            sent: 5,
            received: 0,
            loss_pct: 100.0,
            avg_rtt_ms: 0,
            jitter_ms: 0,
        };
        assert!(!should_prefer_turn(&lossy_p2p, &dead_turn));
    }

    #[tokio::test]
    async fn probe_udp_path_measures_rtt_and_zero_loss_on_loopback() {
        let sa = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sb = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = sa.local_addr().unwrap();
        let addr_b = sb.local_addr().unwrap();
        let token = [0x33u8; 16];

        let (ra, rb) = tokio::join!(
            probe_udp_path(&sa, addr_b, &token, 5, Duration::from_millis(20), Duration::from_millis(120)),
            probe_udp_path(&sb, addr_a, &token, 5, Duration::from_millis(20), Duration::from_millis(120)),
        );
        assert_eq!(ra.sent, 5);
        assert_eq!(ra.received, 5);
        assert_eq!(ra.loss_pct, 0.0);
        assert!(ra.avg_rtt_ms < 50);
        assert_eq!(rb.received, 5);
        assert_eq!(rb.loss_pct, 0.0);
    }

    #[test]
    fn direct_mode_skips_turn_and_resolves_vendor_agnostic_inputs() {
        let default = TurnConfig::default();
        assert!(!default.relay_enabled());
        assert!(default.is_valid());
        assert_eq!(default.resolve_mode(), TurnResolveMode::Disabled);

        // Legacy fields still deserialize cleanly via serde aliases
        let legacy = r#"{
            "custom_urls":"relay.example.com:3478",
            "custom_username":"alice",
            "custom_credential":"password"
        }"#;
        let mut config: TurnConfig = serde_json::from_str(legacy).unwrap();
        assert!(config.relay_enabled());
        assert!(config.is_valid());
        assert_eq!(
            config.resolve_mode(),
            TurnResolveMode::Direct(TurnCredentials {
                udp_urls: vec!["relay.example.com:3478".to_string()],
                username: "alice".to_string(),
                credential: "password".to_string(),
            })
        );

        config.enabled = Some(false);
        assert!(config.is_valid());
        assert_eq!(config.resolve_mode(), TurnResolveMode::Disabled);

        // turn:user:pass@host:port inline URI
        let inline_uri = TurnConfig {
            enabled: Some(true),
            endpoint: "turn:alice:s3cr3t@relay.example.com:3478?transport=udp".to_string(),
            ..Default::default()
        };
        assert!(inline_uri.is_valid());
        assert_eq!(
            inline_uri.resolve_mode(),
            TurnResolveMode::Direct(TurnCredentials {
                udp_urls: vec!["relay.example.com:3478".to_string()],
                username: "alice".to_string(),
                credential: "s3cr3t".to_string(),
            })
        );

        // turn-secret:SECRET@host:port generates valid HMAC-SHA1 TTL credentials
        let shared_secret = TurnConfig {
            enabled: Some(true),
            endpoint: "turn-secret:mysecret@relay.example.com:3478".to_string(),
            username: "pc1".to_string(),
            ..Default::default()
        };
        assert!(shared_secret.is_valid());
        match shared_secret.resolve_mode() {
            TurnResolveMode::Direct(creds) => {
                assert_eq!(creds.udp_urls, ["relay.example.com:3478"]);
                assert!(creds.username.ends_with(":pc1"));
                assert_eq!(creds.credential.len(), 28); // 20-byte SHA1 base64 encoded
                assert!(creds.credential.ends_with('='));
            }
            other => panic!("expected Direct HMAC credentials, got {other:?}"),
        }

        // Direct JSON iceServers pasted into endpoint
        let raw_json = TurnConfig {
            enabled: Some(true),
            endpoint: r#"{"iceServers":[{"urls":["turn:relay.example.com:3478"],"username":"u1","credential":"p1"}]}"#.to_string(),
            ..Default::default()
        };
        assert!(raw_json.is_valid());
        assert_eq!(
            raw_json.resolve_mode(),
            TurnResolveMode::Direct(TurnCredentials {
                udp_urls: vec!["relay.example.com:3478".to_string()],
                username: "u1".to_string(),
                credential: "p1".to_string(),
            })
        );

        // Generic HTTP URL: GET when secret empty, POST+Bearer when secret present
        let http_get = TurnConfig {
            enabled: Some(true),
            endpoint: "https://turn.example.com/ice?apiKey=abc".to_string(),
            ..Default::default()
        };
        assert!(http_get.is_valid());
        assert_eq!(
            http_get.resolve_mode(),
            TurnResolveMode::HttpGet {
                url: "https://turn.example.com/ice?apiKey=abc".to_string(),
            }
        );

        let http_post = TurnConfig {
            enabled: Some(true),
            endpoint: "https://turn.example.com/keys/123/generate-ice-servers".to_string(),
            secret: "tok_xyz".to_string(),
            ..Default::default()
        };
        assert!(http_post.is_valid());
        assert_eq!(
            http_post.resolve_mode(),
            TurnResolveMode::HttpPostBearer {
                url: "https://turn.example.com/keys/123/generate-ice-servers".to_string(),
                bearer_token: "tok_xyz".to_string(),
                body: br#"{"ttl":86400}"#,
            }
        );

        // Missing credentials for static host should fail validation
        let incomplete = TurnConfig {
            enabled: Some(true),
            endpoint: "relay.example.com:3478".to_string(),
            ..Default::default()
        };
        assert!(!incomplete.is_valid());
    }

    #[test]
    fn paste_keeps_udp_turn_urls_and_their_credentials() {
        let pasted = br#"{"iceServers": [
            {"urls": "stun:stun.example.com:3478"},
            {"urls": ["turns:relay.example.com:5349", "turn:relay.example.com:80?transport=tcp"],
             "username": "wrong", "credential": "wrong"},
            {"urls": ["turn:relay.example.com:3478?transport=udp", "turn:backup.example.com"],
             "username": "alice", "credential": "password"}
        ]}"#;
        let imported = TurnCredentials::from_ice_servers_json(pasted).unwrap();
        assert_eq!(
            imported.udp_urls,
            ["relay.example.com:3478", "backup.example.com:3478"]
        );
        assert_eq!(imported.username, "alice");
        assert_eq!(imported.credential, "password");

        let entry =
            br#"{"urls":"turn:relay.example.com:3478","username":"alice","credential":"password"}"#;
        assert!(TurnCredentials::from_ice_servers_json(entry).is_some());
        let array = format!("[{}]", std::str::from_utf8(entry).unwrap());
        assert!(TurnCredentials::from_ice_servers_json(array.as_bytes()).is_some());
        assert!(TurnCredentials::from_ice_servers_json(
            br#"{"urls":"turn:example.com","username":"missing-password"}"#
        )
        .is_none());
        assert!(TurnCredentials::from_ice_servers_json(
            br#"{"urls":"turns:example.com","username":"u","credential":"p"}"#
        )
        .is_none());
    }
}
