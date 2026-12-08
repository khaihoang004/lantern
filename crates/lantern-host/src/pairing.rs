use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openssl::hash::MessageDigest;
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use openssl::x509::X509;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::identity::{HostIdentity, PairedClientBook};
use crate::{HostError, Result};

#[derive(Clone)]
struct PendingPair {
    aes_key: [u8; 16],
    client_cert: X509,
    server_secret: [u8; 16],
    server_challenge: [u8; 16],
    client_response_hash: Vec<u8>,
    created_at: Instant,
}

pub struct PairingState {
    host: HostIdentity,
    active_pin: Mutex<Option<(String, Instant)>>,
    pending: Mutex<HashMap<String, PendingPair>>,
    failed_attempts: AtomicU32,
    pub book: Arc<Mutex<PairedClientBook>>,
}

impl PairingState {
    pub fn new(host: HostIdentity, book: Arc<Mutex<PairedClientBook>>) -> Self {
        Self {
            host,
            active_pin: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            failed_attempts: AtomicU32::new(0),
            book,
        }
    }

    pub fn set_pin(&self, pin: String, ttl: Duration) {
        let mut guard = self.active_pin.lock().unwrap();
        *guard = Some((pin, Instant::now() + ttl));
        self.failed_attempts.store(0, Ordering::Release);
    }

    pub fn clear_pin(&self) {
        let mut guard = self.active_pin.lock().unwrap();
        *guard = None;
        self.pending.lock().unwrap().clear();
    }

    fn record_pair_failure(&self, unique_id: &str) -> String {
        self.pending.lock().unwrap().remove(unique_id);
        let fails = self.failed_attempts.fetch_add(1, Ordering::AcqRel) + 1;
        if fails >= 3 {
            self.clear_pin();
        }
        xml_pair_fail()
    }

    fn current_pin(&self) -> Option<String> {
        let mut guard = self.active_pin.lock().unwrap();
        if let Some((pin, exp)) = guard.as_ref() {
            if Instant::now() <= *exp {
                return Some(pin.clone());
            }
            *guard = None;
        }
        None
    }

    pub fn handle_http_pair(&self, unique_id: &str, params: &HashMap<String, String>) -> String {
        if unique_id.trim().is_empty() {
            return xml_pair_fail();
        }
        if let Some(phrase) = params.get("phrase").map(String::as_str) {
            if phrase == "getservercert" {
                return self.stage1_get_server_cert(unique_id, params);
            }
        }
        if let Some(challenge_hex) = params.get("clientchallenge") {
            return self.stage2_client_challenge(unique_id, challenge_hex);
        }
        if let Some(resp_hex) = params.get("serverchallengeresp") {
            return self.stage3_server_challenge_resp(unique_id, resp_hex);
        }
        if let Some(secret_hex) = params.get("clientpairingsecret") {
            return self.stage4_client_pairing_secret(unique_id, secret_hex);
        }
        xml_pair_fail()
    }

    pub fn handle_unpair(&self, unique_id: &str) -> String {
        self.pending.lock().unwrap().remove(unique_id);
        r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>0</paired></root>"#
            .to_string()
    }

    fn stage1_get_server_cert(&self, unique_id: &str, params: &HashMap<String, String>) -> String {
        let Some(pin) = self.current_pin() else {
            return xml_pair_fail();
        };
        let Some(salt_hex) = params.get("salt") else {
            return xml_pair_fail();
        };
        let Some(client_cert_hex) = params.get("clientcert") else {
            return xml_pair_fail();
        };

        let Ok(salt) = hex::decode(salt_hex) else {
            return xml_pair_fail();
        };
        let Ok(client_cert_pem) = hex::decode(client_cert_hex) else {
            return xml_pair_fail();
        };
        let Ok(client_cert) = X509::from_pem(&client_cert_pem) else {
            return xml_pair_fail();
        };

        let mut salted_pin = Vec::with_capacity(salt.len() + pin.len());
        salted_pin.extend_from_slice(&salt);
        salted_pin.extend_from_slice(pin.as_bytes());
        let hash = Sha256::digest(&salted_pin);
        let mut aes_key = [0u8; 16];
        aes_key.copy_from_slice(&hash[..16]);

        let mut guard = self.pending.lock().unwrap();
        guard.retain(|_, v| v.created_at.elapsed() < Duration::from_secs(120));
        if guard.len() >= 16 && !guard.contains_key(unique_id) {
            return xml_pair_fail();
        }
        guard.insert(
            unique_id.to_string(),
            PendingPair {
                aes_key,
                client_cert,
                server_secret: [0u8; 16],
                server_challenge: [0u8; 16],
                client_response_hash: Vec::new(),
                created_at: Instant::now(),
            },
        );

        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>1</paired><plaincert>{}</plaincert></root>"#,
            hex::encode(&self.host.cert_pem)
        )
    }

    fn stage2_client_challenge(&self, unique_id: &str, challenge_hex: &str) -> String {
        let Ok(enc_challenge) = hex::decode(challenge_hex) else {
            return self.record_pair_failure(unique_id);
        };
        let mut guard = self.pending.lock().unwrap();
        let Some(pending) = guard.get_mut(unique_id) else {
            return xml_pair_fail();
        };

        let Ok(client_challenge) = aes128_ecb(Mode::Decrypt, &pending.aes_key, &enc_challenge) else {
            drop(guard);
            return self.record_pair_failure(unique_id);
        };

        rand::thread_rng().fill_bytes(&mut pending.server_secret);
        rand::thread_rng().fill_bytes(&mut pending.server_challenge);

        let mut resp_in = Vec::new();
        resp_in.extend_from_slice(&client_challenge);
        resp_in.extend_from_slice(self.host.cert.signature().as_slice());
        resp_in.extend_from_slice(&pending.server_secret);
        let server_response = Sha256::digest(&resp_in);

        let mut plain = Vec::with_capacity(48);
        plain.extend_from_slice(&server_response);
        plain.extend_from_slice(&pending.server_challenge);

        let Ok(enc_resp) = aes128_ecb(Mode::Encrypt, &pending.aes_key, &plain) else {
            return xml_pair_fail();
        };

        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>1</paired><challengeresponse>{}</challengeresponse></root>"#,
            hex::encode(enc_resp)
        )
    }

    fn stage3_server_challenge_resp(&self, unique_id: &str, resp_hex: &str) -> String {
        let Ok(enc_resp) = hex::decode(resp_hex) else {
            return self.record_pair_failure(unique_id);
        };
        let mut guard = self.pending.lock().unwrap();
        let Some(pending) = guard.get_mut(unique_id) else {
            return xml_pair_fail();
        };

        let Ok(client_hash) = aes128_ecb(Mode::Decrypt, &pending.aes_key, &enc_resp) else {
            drop(guard);
            return self.record_pair_failure(unique_id);
        };
        pending.client_response_hash = client_hash;

        let Ok(mut signer) = Signer::new(MessageDigest::sha256(), &self.host.pkey) else {
            return xml_pair_fail();
        };
        if signer.update(&pending.server_secret).is_err() {
            return xml_pair_fail();
        }
        let Ok(sig) = signer.sign_to_vec() else {
            return xml_pair_fail();
        };

        let mut secret = Vec::with_capacity(16 + sig.len());
        secret.extend_from_slice(&pending.server_secret);
        secret.extend_from_slice(&sig);

        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>1</paired><pairingsecret>{}</pairingsecret></root>"#,
            hex::encode(secret)
        )
    }

    fn stage4_client_pairing_secret(&self, unique_id: &str, secret_hex: &str) -> String {
        let Ok(secret_bytes) = hex::decode(secret_hex) else {
            return self.record_pair_failure(unique_id);
        };
        if secret_bytes.len() <= 16 {
            return self.record_pair_failure(unique_id);
        }
        let pending = {
            let mut guard = self.pending.lock().unwrap();
            let Some(p) = guard.remove(unique_id) else {
                return xml_pair_fail();
            };
            p
        };

        let client_secret = &secret_bytes[..16];
        let client_sig = &secret_bytes[16..];

        let Ok(client_pub) = pending.client_cert.public_key() else {
            return self.record_pair_failure(unique_id);
        };
        let Ok(mut verifier) = Verifier::new(MessageDigest::sha256(), &client_pub) else {
            return self.record_pair_failure(unique_id);
        };
        if verifier.update(client_secret).is_err() || !verifier.verify(client_sig).unwrap_or(false) {
            return self.record_pair_failure(unique_id);
        }

        let mut expected = Vec::new();
        expected.extend_from_slice(&pending.server_challenge);
        expected.extend_from_slice(pending.client_cert.signature().as_slice());
        expected.extend_from_slice(client_secret);
        if Sha256::digest(&expected).as_slice() != pending.client_response_hash.as_slice() {
            return self.record_pair_failure(unique_id);
        }

        let mut book = self.book.lock().unwrap();
        if book.upsert(unique_id.to_string(), &pending.client_cert).is_err() || book.save().is_err() {
            return xml_pair_fail();
        }
        self.failed_attempts.store(0, Ordering::Release);
        self.clear_pin();

        r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>1</paired></root>"#
            .to_string()
    }
}

fn xml_pair_fail() -> String {
    r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>0</paired></root>"#
        .to_string()
}

fn aes128_ecb(mode: Mode, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut crypter = Crypter::new(Cipher::aes_128_ecb(), mode, key, None)?;
    crypter.pad(false);
    let mut out = vec![0u8; data.len() + Cipher::aes_128_ecb().block_size()];
    let mut count = crypter.update(data, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    if out.is_empty() && !data.is_empty() {
        return Err(HostError::Crypto("AES-ECB produced empty output".into()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lantern_protocol::identity::set_state_dir_override;

    #[test]
    fn pin_is_invalidated_after_three_failed_pairing_attempts() {
        let tmp = std::env::temp_dir().join(format!("lantern-pair-lockout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        set_state_dir_override(tmp.clone());

        let host = HostIdentity::load_or_create().unwrap();
        let book = Arc::new(Mutex::new(PairedClientBook::load().unwrap()));
        let pairing = PairingState::new(host.clone(), book);
        pairing.set_pin("1234".into(), Duration::from_secs(60));
        assert!(pairing.current_pin().is_some());

        let client_hex = hex::encode(&host.cert_pem);
        for attempt in 0..3 {
            let mut s1 = HashMap::new();
            s1.insert("phrase".into(), "getservercert".into());
            s1.insert("salt".into(), "00112233445566778899aabbccddeeff".into());
            s1.insert("clientcert".into(), client_hex.clone());
            let r1 = pairing.handle_http_pair("attacker-uid", &s1);
            assert!(r1.contains("<paired>1</paired>"), "stage1 failed on attempt {attempt}");

            let mut s2 = HashMap::new();
            s2.insert("clientchallenge".into(), "not-valid-hex".into());
            let r2 = pairing.handle_http_pair("attacker-uid", &s2);
            assert!(r2.contains("<paired>0</paired>"));
        }

        assert!(pairing.current_pin().is_none(), "PIN must clear after 3 failed pairing attempts");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
