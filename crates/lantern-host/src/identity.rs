use std::fs;
use std::path::PathBuf;

use lantern_protocol::identity::lantern_state_dir;
use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::x509::{X509Builder, X509NameBuilder, X509};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::{HostError, Result};

#[derive(Clone)]
pub struct HostIdentity {
    pub unique_id: String,
    pub hostname: String,
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
    pub cert: X509,
    pub pkey: PKey<Private>,
}

impl std::fmt::Debug for HostIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostIdentity")
            .field("unique_id", &self.unique_id)
            .field("hostname", &self.hostname)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
struct HostMeta {
    unique_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedClient {
    pub unique_id: String,
    pub cert_pem: String,
    pub cert_der_sha256: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct PairedClientBook {
    pub clients: Vec<PairedClient>,
}

pub fn host_state_dir() -> PathBuf {
    lantern_state_dir().join("host")
}

fn system_hostname() -> String {
    #[cfg(target_os = "windows")]
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Lantern-Host".to_string())
}

impl HostIdentity {
    pub fn load_or_create() -> Result<Self> {
        let dir = host_state_dir();
        fs::create_dir_all(&dir)?;

        let cert_path = dir.join("host_cert.pem");
        let key_path = dir.join("host_key.pem");
        let meta_path = dir.join("host_identity.json");
        let hostname = system_hostname();

        if cert_path.is_file() && key_path.is_file() && meta_path.is_file() {
            let cert_pem = fs::read(&cert_path)?;
            let key_pem = fs::read(&key_path)?;
            let meta: HostMeta = serde_json::from_slice(&fs::read(&meta_path)?)?;
            let cert = X509::from_pem(&cert_pem)?;
            let pkey = PKey::private_key_from_pem(&key_pem)?;
            return Ok(Self {
                unique_id: meta.unique_id,
                hostname,
                cert_pem,
                key_pem,
                cert,
                pkey,
            });
        }

        let mut uid_bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut uid_bytes);
        let unique_id = format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            u32::from_be_bytes([uid_bytes[0], uid_bytes[1], uid_bytes[2], uid_bytes[3]]),
            u16::from_be_bytes([uid_bytes[4], uid_bytes[5]]),
            u16::from_be_bytes([uid_bytes[6], uid_bytes[7]]),
            u16::from_be_bytes([uid_bytes[8], uid_bytes[9]]),
            u64::from_be_bytes([
                0, 0, uid_bytes[10], uid_bytes[11], uid_bytes[12], uid_bytes[13], uid_bytes[14],
                uid_bytes[15],
            ])
        );

        let rsa = Rsa::generate(2048)?;
        let pkey = PKey::from_rsa(rsa)?;

        let mut name_builder = X509NameBuilder::new()?;
        name_builder.append_entry_by_nid(Nid::COMMONNAME, "Lantern Stream Host")?;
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
        let meta_bytes = serde_json::to_vec_pretty(&HostMeta {
            unique_id: unique_id.clone(),
        })?;

        fs::write(&cert_path, &cert_pem)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&key_path)?;
            f.write_all(&key_pem)?;
        }
        #[cfg(not(unix))]
        fs::write(&key_path, &key_pem)?;
        fs::write(&meta_path, meta_bytes)?;

        Ok(Self {
            unique_id,
            hostname,
            cert_pem,
            key_pem,
            cert,
            pkey,
        })
    }
}

impl PairedClientBook {
    fn path() -> PathBuf {
        host_state_dir().join("paired_clients.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        if !path.is_file() {
            return Ok(Self::default());
        }
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    pub fn save(&self) -> Result<()> {
        let dir = host_state_dir();
        fs::create_dir_all(&dir)?;
        fs::write(Self::path(), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn is_trusted_der(&self, der: &[u8]) -> bool {
        use sha2::{Digest, Sha256};
        let fp = hex::encode(Sha256::digest(der));
        self.clients.iter().any(|c| c.cert_der_sha256 == fp)
    }

    pub fn upsert(&mut self, unique_id: String, cert: &X509) -> Result<()> {
        use sha2::{Digest, Sha256};
        let cert_pem = String::from_utf8(cert.to_pem()?)
            .map_err(|e| HostError::Crypto(e.to_string()))?;
        let der = cert.to_der()?;
        let cert_der_sha256 = hex::encode(Sha256::digest(&der));
        if let Some(existing) = self
            .clients
            .iter_mut()
            .find(|c| c.unique_id == unique_id || c.cert_der_sha256 == cert_der_sha256)
        {
            existing.cert_pem = cert_pem;
            existing.cert_der_sha256 = cert_der_sha256;
        } else {
            self.clients.push(PairedClient {
                unique_id,
                cert_pem,
                cert_der_sha256,
            });
        }
        Ok(())
    }
}
