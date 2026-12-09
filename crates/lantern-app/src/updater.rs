use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream as StdTcpStream, ToSocketAddrs};
use std::time::Duration;

use openssl::pkey::{Id, PKey};
use openssl::sign::{Signer, Verifier};
use openssl::ssl::{SslConnector, SslMethod, SslOptions};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_UPDATE_MANIFEST_URL: &str =
    "https://github.com/khaihoang004/lantern/releases/latest/download/latest.json";

pub const DEFAULT_UPDATE_PUBKEY_HEX: &str =
    "43cf7c70df27f455ffc0e83cc06917c283bec6e2fc5998128513d834cc1f5554";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleasePlatformAsset {
    pub url: String,
    pub signature: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub pub_date: String,
    pub platforms: HashMap<String, ReleasePlatformAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub platform: String,
    pub update_available: bool,
    pub signature_verified: bool,
    pub notes: String,
    pub pub_date: String,
    pub asset: Option<ReleasePlatformAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInstallResult {
    pub version: String,
    pub saved_path: String,
    pub sha256: String,
    pub launched: bool,
    pub bytes: usize,
}

/// Canonical target key used inside `latest.json` (`<os>-<arch>`).
pub fn current_platform_key() -> &'static str {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    match (os, arch) {
        ("windows", "aarch64") => "windows-aarch64",
        ("windows", _) => "windows-x86_64",
        ("darwin", "aarch64") => "darwin-aarch64",
        ("darwin", _) => "darwin-x86_64",
        (_, "aarch64") => "linux-aarch64",
        _ => "linux-x86_64",
    }
}

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

/// Returns true only when `candidate` is strictly newer than `current` semver.
pub fn is_newer_semver(current: &str, candidate: &str) -> bool {
    match (parse_semver_tuple(current), parse_semver_tuple(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Canonical payload signed by release CI (`{version}\n{url}\n{sha256}`).
pub fn canonical_asset_message(version: &str, url: &str, sha256: &str) -> Vec<u8> {
    format!("{version}\n{url}\n{sha256}").into_bytes()
}

/// Generate a fresh raw Ed25519 `(priv_hex, pub_hex)` keypair (32-byte keys).
pub fn generate_ed25519_keypair_hex() -> Result<(String, String), String> {
    let pkey = PKey::generate_ed25519().map_err(|e| format!("Ed25519 keygen error: {e}"))?;
    let priv_raw = pkey
        .raw_private_key()
        .map_err(|e| format!("raw_private_key error: {e}"))?;
    let pub_raw = pkey
        .raw_public_key()
        .map_err(|e| format!("raw_public_key error: {e}"))?;
    Ok((hex::encode(priv_raw), hex::encode(pub_raw)))
}

/// Sign `msg` with a hex-encoded 32-byte raw Ed25519 private key.
pub fn sign_ed25519_hex(privkey_raw32_hex: &str, msg: &[u8]) -> Result<String, String> {
    let key_bytes = hex::decode(privkey_raw32_hex.trim())
        .map_err(|e| format!("Invalid private key hex: {e}"))?;
    let pkey = PKey::private_key_from_raw_bytes(&key_bytes, Id::ED25519)
        .map_err(|e| format!("Invalid Ed25519 private key: {e}"))?;
    let mut signer = Signer::new_without_digest(&pkey)
        .map_err(|e| format!("Ed25519 signer init error: {e}"))?;
    let sig = signer
        .sign_oneshot_to_vec(msg)
        .map_err(|e| format!("Ed25519 sign error: {e}"))?;
    Ok(hex::encode(sig))
}

/// Verify an Ed25519 hex signature against a hex-encoded 32-byte raw public key.
pub fn verify_ed25519_hex(pubkey_raw32_hex: &str, msg: &[u8], sig_hex: &str) -> bool {
    let Ok(pk_bytes) = hex::decode(pubkey_raw32_hex.trim()) else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
        return false;
    };
    if pk_bytes.len() != 32 || sig_bytes.len() != 64 {
        return false;
    }
    let Ok(pkey) = PKey::public_key_from_raw_bytes(&pk_bytes, Id::ED25519) else {
        return false;
    };
    let Ok(mut verifier) = Verifier::new_without_digest(&pkey) else {
        return false;
    };
    verifier.verify_oneshot(&sig_bytes, msg).unwrap_or(false)
}

#[derive(Clone)]
struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let trimmed = url.trim();
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("URL phải bắt đầu bằng http:// hoặc https://".to_string());
    };
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let default_port = if is_https { 443 } else { 80 };
    let (host, port) = if host_port.starts_with('[') {
        if let Some(end_br) = host_port.find(']') {
            let h = host_port[1..end_br].to_string();
            let p = host_port[end_br + 1..]
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h, p)
        } else {
            return Err("IPv6 URL không hợp lệ".to_string());
        }
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        (
            h.to_string(),
            p.parse::<u16>().map_err(|_| "Port URL không hợp lệ".to_string())?,
        )
    } else {
        (host_port.to_string(), default_port)
    };
    Ok(ParsedUrl {
        is_https,
        host,
        port,
        host_header: host_port.to_string(),
        path,
    })
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_line = String::from_utf8_lossy(&raw[pos..pos + rel_crlf]);
        let hex_len = len_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex_len, 16) else {
            break;
        };
        pos += rel_crlf + 2;
        if chunk_len == 0 || pos + chunk_len > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len + 2;
    }
    out
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Option<String>, Vec<u8>), String> {
    let split_pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "Phản hồi HTTP không hợp lệ".to_string())?;
    let head = String::from_utf8_lossy(&raw[..split_pos]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "Không đọc được HTTP status code".to_string())?;

    let mut location = None;
    let mut is_chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let lname = name.trim().to_ascii_lowercase();
            if lname == "location" {
                location = Some(val.trim().to_string());
            } else if lname == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }
    let body_slice = &raw[split_pos + 4..];
    let body = if is_chunked {
        decode_chunked_body(body_slice)
    } else {
        body_slice.to_vec()
    };
    Ok((status, location, body))
}

fn build_http_request(
    method: &str,
    parsed: &ParsedUrl,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Vec<u8> {
    let payload = body.unwrap_or(&[]);
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: LanternStream/0.4\r\nAccept: */*\r\nConnection: close\r\n",
        parsed.path, parsed.host_header
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(payload);
    out
}

/// Fetch HTTP or HTTPS endpoints (supporting up to 4 redirects, e.g. GitHub Releases CDN).
pub async fn http_fetch_raw(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    http_fetch_with_headers(method, url, &[], body, timeout).await
}

fn connect_tcp_prefer_ipv4(target: &str, timeout: Duration) -> Result<StdTcpStream, String> {
    let mut addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .map_err(|e| format!("DNS lỗi ({target}): {e}"))?
        .collect();
    addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });
    let per_addr = timeout.min(Duration::from_millis(1500));
    let mut last_err = "không có địa chỉ".to_string();
    for addr in addrs {
        match StdTcpStream::connect_timeout(&addr, per_addr) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("Không kết nối được {target}: {last_err}"))
}

/// Fetch HTTP or HTTPS endpoints with custom headers and up to 4 redirects.
pub async fn http_fetch_with_headers(
    method: &str,
    url: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut current_url = url.trim().to_string();
    for _hop in 0..5 {
        let parsed = parse_url(&current_url)?;
        let req_bytes = build_http_request(method, &parsed, extra_headers, body);
        let connect_target = format!("{}:{}", parsed.host, parsed.port);

        let raw = if parsed.is_https {
            let sni_host = parsed.host.clone();
            tokio::time::timeout(
                timeout,
                tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
                    let mut builder = SslConnector::builder(SslMethod::tls())
                        .map_err(|e| format!("TLS builder error: {e}"))?;
                    builder.set_options(SslOptions::IGNORE_UNEXPECTED_EOF);
                    let connector = builder.build();
                    let tcp = connect_tcp_prefer_ipv4(&connect_target, timeout)?;
                    let _ = tcp.set_read_timeout(Some(timeout));
                    let _ = tcp.set_write_timeout(Some(timeout));
                    let mut ssl = connector
                        .connect(&sni_host, tcp)
                        .map_err(|e| format!("TLS handshake thất bại ({sni_host}): {e}"))?;
                    ssl.write_all(&req_bytes)
                        .map_err(|e| format!("TLS write error: {e}"))?;
                    ssl.flush().map_err(|e| format!("TLS flush error: {e}"))?;
                    let mut resp = Vec::with_capacity(8192);
                    let _ = ssl.read_to_end(&mut resp);
                    Ok(resp)
                }),
            )
            .await
            .map_err(|_| format!("HTTPS timeout ({})", parsed.host_header))?
            .map_err(|e| format!("Task join error: {e}"))??
        } else {
            let target_owned = connect_target.clone();
            let std_tcp = tokio::time::timeout(
                timeout,
                tokio::task::spawn_blocking(move || connect_tcp_prefer_ipv4(&target_owned, timeout)),
            )
            .await
            .map_err(|_| format!("HTTP timeout ({connect_target})"))?
            .map_err(|e| format!("Task join error: {e}"))??;
            let _ = std_tcp.set_nonblocking(true);
            let mut stream = TcpStream::from_std(std_tcp)
                .map_err(|e| format!("Không kết nối được {connect_target}: {e}"))?;
            tokio::time::timeout(timeout, async {
                stream.write_all(&req_bytes).await?;
                stream.flush().await?;
                let mut resp = Vec::with_capacity(8192);
                stream.read_to_end(&mut resp).await?;
                Ok::<_, std::io::Error>(resp)
            })
            .await
            .map_err(|_| format!("HTTP timeout ({connect_target})"))?
            .map_err(|e| format!("Không kết nối được {connect_target}: {e}"))?
        };

        let (status, location, resp_body) = parse_http_response(&raw)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = location {
                current_url = if loc.starts_with("http://") || loc.starts_with("https://") {
                    loc
                } else {
                    let scheme = if parsed.is_https { "https" } else { "http" };
                    let rel = if loc.starts_with('/') {
                        loc
                    } else {
                        format!("/{loc}")
                    };
                    format!("{scheme}://{}{}", parsed.host_header, rel)
                };
                continue;
            }
        }
        return Ok((status, resp_body));
    }
    Err("Quá nhiều HTTP redirect".to_string())
}

/// Download `latest.json`, compare semver against `CARGO_PKG_VERSION`, and verify Ed25519 signature.
pub async fn check_for_updates(
    manifest_url: &str,
    pubkey_hex: &str,
) -> Result<UpdateCheckResult, String> {
    let target_url = if manifest_url.trim().is_empty() {
        DEFAULT_UPDATE_MANIFEST_URL
    } else {
        manifest_url.trim()
    };
    let (status, body) = http_fetch_raw("GET", target_url, None, Duration::from_secs(6)).await?;
    if !(200..300).contains(&status) {
        return Err(format!("Máy chủ cập nhật trả về HTTP {status}"));
    }
    let manifest: ReleaseManifest = serde_json::from_slice(&body)
        .map_err(|e| format!("Manifest latest.json không hợp lệ: {e}"))?;

    let platform = current_platform_key().to_string();
    let asset = manifest.platforms.get(&platform).cloned();
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let update_available = is_newer_semver(&current_version, &manifest.version);

    let effective_pk = if pubkey_hex.trim().is_empty() {
        DEFAULT_UPDATE_PUBKEY_HEX
    } else {
        pubkey_hex.trim()
    };

    let signature_verified = if let Some(ref a) = asset {
        let msg = canonical_asset_message(&manifest.version, &a.url, &a.sha256);
        verify_ed25519_hex(effective_pk, &msg, &a.signature)
    } else {
        false
    };

    Ok(UpdateCheckResult {
        current_version,
        latest_version: manifest.version,
        platform,
        update_available,
        signature_verified,
        notes: manifest.notes,
        pub_date: manifest.pub_date,
        asset,
    })
}

/// Download the platform update asset, verify BOTH Ed25519 manifest signature and SHA-256 digest,
/// save it under `lantern_state_dir()/updates/`, and optionally launch the Windows `.exe` installer.
pub async fn download_and_verify_update(
    manifest_url: &str,
    pubkey_hex: &str,
    launch_installer: bool,
) -> Result<UpdateInstallResult, String> {
    let check = check_for_updates(manifest_url, pubkey_hex).await?;
    let asset = check
        .asset
        .ok_or_else(|| format!("Không có gói cập nhật cho nền tảng {}", check.platform))?;
    if !check.signature_verified {
        return Err("Chữ ký Ed25519 của bản cập nhật không hợp lệ — đã từ chối tải".to_string());
    }
    let (status, bytes) =
        http_fetch_with_headers("GET", &asset.url, &[], None, Duration::from_secs(120)).await?;
    if !(200..300).contains(&status) {
        return Err(format!("Tải gói cập nhật thất bại (HTTP {status})"));
    }
    let actual_sha = hex::encode(openssl::sha::sha256(&bytes));
    if !asset.sha256.trim().is_empty() && !actual_sha.eq_ignore_ascii_case(asset.sha256.trim()) {
        return Err(format!(
            "SHA-256 gói cập nhật không khớp (expected {}, got {actual_sha})",
            asset.sha256
        ));
    }

    let raw_name = asset
        .url
        .split('?')
        .next()
        .unwrap_or(&asset.url)
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("lantern-update.bin");
    let safe_name: String = raw_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    let updates_dir = lantern_protocol::identity::lantern_state_dir().join("updates");
    std::fs::create_dir_all(&updates_dir)
        .map_err(|e| format!("Không tạo được thư mục updates: {e}"))?;
    let saved_path = updates_dir.join(safe_name);
    std::fs::write(&saved_path, &bytes)
        .map_err(|e| format!("Không lưu được file cập nhật: {e}"))?;

    #[allow(unused_mut)]
    let mut launched = false;
    if launch_installer {
        #[cfg(target_os = "windows")]
        if saved_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("exe"))
            .unwrap_or(false)
        {
            if std::process::Command::new(&saved_path).spawn().is_ok() {
                launched = true;
            }
        }
    }

    Ok(UpdateInstallResult {
        version: check.latest_version,
        saved_path: saved_path.to_string_lossy().to_string(),
        sha256: actual_sha,
        launched,
        bytes: bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn semver_comparison_handles_prefixes_and_downgrades() {
        assert!(is_newer_semver("0.2.0", "0.3.0"));
        assert!(is_newer_semver("0.2.0", "v0.2.1"));
        assert!(!is_newer_semver("0.2.0", "0.2.0"));
        assert!(!is_newer_semver("0.2.0", "0.1.9"));
    }

    #[tokio::test]
    async fn updater_follows_redirect_and_verifies_ed25519_signature() {
        let (priv_hex, pub_hex) = generate_ed25519_keypair_hex().unwrap();
        let platform = current_platform_key().to_string();
        let next_ver = "9.9.9";
        let asset_url = "https://github.com/lantern-stream/lantern-stream/releases/download/v9.9.9/lantern.AppImage";
        let asset_sha = "deadbeef";
        let sig = sign_ed25519_hex(&priv_hex, &canonical_asset_message(next_ver, asset_url, asset_sha)).unwrap();

        let mut platforms = HashMap::new();
        platforms.insert(
            platform.clone(),
            ReleasePlatformAsset {
                url: asset_url.to_string(),
                signature: sig.clone(),
                sha256: asset_sha.to_string(),
            },
        );
        let manifest_json = serde_json::to_vec(&ReleaseManifest {
            version: next_ver.to_string(),
            notes: "Dual-mode P2P + Quick UI".to_string(),
            pub_date: "2026-12-08T00:00:00Z".to_string(),
            platforms: platforms.clone(),
        })
        .unwrap();

        let tampered_url = "https://evil.example/malware.AppImage";
        let mut tampered_platforms = HashMap::new();
        tampered_platforms.insert(
            platform,
            ReleasePlatformAsset {
                url: tampered_url.to_string(),
                signature: sig,
                sha256: asset_sha.to_string(),
            },
        );
        let tampered_json = serde_json::to_vec(&ReleaseManifest {
            version: next_ver.to_string(),
            notes: "Tampered".to_string(),
            pub_date: "2026-12-08T00:00:00Z".to_string(),
            platforms: tampered_platforms,
        })
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /latest.json") {
                    b"HTTP/1.1 302 Found\r\nLocation: /cdn/latest.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else if req.starts_with("GET /cdn/latest.json") {
                    let mut h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        manifest_json.len()
                    )
                    .into_bytes();
                    h.extend_from_slice(&manifest_json);
                    h
                } else {
                    let mut h = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        tampered_json.len()
                    )
                    .into_bytes();
                    h.extend_from_slice(&tampered_json);
                    h
                };
                s.write_all(&resp).await.unwrap();
            }
        });

        let ok_res = check_for_updates(&format!("http://{addr}/latest.json"), &pub_hex)
            .await
            .expect("valid manifest check should pass");
        assert!(ok_res.update_available);
        assert!(ok_res.signature_verified);
        assert_eq!(ok_res.latest_version, "9.9.9");

        let bad_res = check_for_updates(&format!("http://{addr}/tampered.json"), &pub_hex)
            .await
            .expect("tampered manifest parses");
        assert!(bad_res.update_available);
        assert!(!bad_res.signature_verified, "tampered URL must fail Ed25519 check");

        srv.await.unwrap();
    }
}
