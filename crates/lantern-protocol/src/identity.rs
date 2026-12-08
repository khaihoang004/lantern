use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::x509::{X509Builder, X509NameBuilder, X509};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::{ProtocolError, Result};

/// Client identity used to authenticate with Sunshine / Lantern hosts via mutual TLS.
#[derive(Clone)]
pub struct ClientIdentity {
    pub unique_id: String,
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    pub cert: X509,
    pub pkey: PKey<Private>,
}

impl std::fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("unique_id", &self.unique_id)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
struct IdentityMeta {
    unique_id: String,
}

static STATE_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

pub fn set_state_dir_override(path: PathBuf) {
    let _ = STATE_DIR_OVERRIDE.set(path);
}

pub fn lantern_state_dir() -> PathBuf {
    if let Some(dir) = STATE_DIR_OVERRIDE.get() {
        return dir.clone();
    }
    if let Ok(dir) = std::env::var("LANTERN_STATE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local).join("lantern-stream");
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.is_empty() {
                return PathBuf::from(profile).join("AppData").join("Local").join("lantern-stream");
            }
        }
        return std::env::temp_dir().join("lantern-stream");
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("lantern-stream");
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local).join("lantern-stream");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("lantern-stream")
    }
}

impl ClientIdentity {
    /// Load existing client identity from disk or generate a fresh 2048-bit RSA identity.
    pub fn load_or_create() -> Result<Self> {
        let dir = lantern_state_dir();
        fs::create_dir_all(&dir)?;

        let cert_path = dir.join("client_cert.pem");
        let key_path = dir.join("client_key.pem");
        let meta_path = dir.join("identity.json");

        if cert_path.is_file() && key_path.is_file() && meta_path.is_file() {
            let cert_pem = fs::read(&cert_path)?;
            let key_pem = fs::read(&key_path)?;
            let meta: IdentityMeta = serde_json::from_slice(&fs::read(&meta_path)?)?;
            let cert = X509::from_pem(&cert_pem)?;
            let pkey = PKey::private_key_from_pem(&key_pem)?;
            return Ok(Self {
                unique_id: meta.unique_id,
                cert_pem,
                key_pem,
                cert,
                pkey,
            });
        }

        let mut uid_bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut uid_bytes);
        let unique_id = hex::encode(uid_bytes);

        let rsa = Rsa::generate(2048)?;
        let pkey = PKey::from_rsa(rsa)?;

        let mut name_builder = X509NameBuilder::new()?;
        name_builder.append_entry_by_nid(Nid::COMMONNAME, "Lantern Stream Client")?;
        let name = name_builder.build();

        let mut serial_bn = BigNum::new()?;
        serial_bn.rand(64, MsbOption::MAYBE_ZERO, false)?;
        let serial = serial_bn.to_asn1_integer()?;

        let mut builder = X509Builder::new()?;
        builder.set_version(2)?;
        builder.set_serial_number(&serial)?;
        builder.set_subject_name(&name)?;
        builder.set_issuer_name(&name)?;
        builder.set_pubkey(&pkey)?;

        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(3650 * 2)?;
        builder.set_not_before(&not_before)?;
        builder.set_not_after(&not_after)?;
        builder.sign(&pkey, MessageDigest::sha256())?;
        let cert = builder.build();

        let cert_pem = cert.to_pem()?;
        let key_pem = pkey.private_key_to_pem_pkcs8()?;
        let meta_bytes = serde_json::to_vec_pretty(&IdentityMeta {
            unique_id: unique_id.clone(),
        })?;

        fs::write(&cert_path, &cert_pem)?;
        fs::write(&key_path, &key_pem)?;
        fs::write(&meta_path, meta_bytes)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            unique_id,
            cert_pem,
            key_pem,
            cert,
            pkey,
        })
    }

    /// Extract the raw signature bytes from our client X.509 certificate (used in pairing stage 3).
    pub fn cert_signature_bytes(&self) -> &[u8] {
        self.cert.signature().as_slice()
    }
}

/// Extract raw signature bytes from an arbitrary X.509 certificate.
pub fn x509_signature_bytes(cert: &X509) -> Vec<u8> {
    cert.signature().as_slice().to_vec()
}

pub fn parse_cert_pem(pem: &[u8]) -> Result<X509> {
    X509::from_pem(pem).map_err(|e| ProtocolError::Crypto(format!("invalid X509 PEM: {e}")))
}
