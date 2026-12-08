use std::time::Duration;

use openssl::hash::MessageDigest;
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use openssl::x509::X509;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::identity::{parse_cert_pem, x509_signature_bytes};
use crate::nvhttp::NvHttpClient;
use crate::xml::{verify_status, xml_hex_bytes, xml_tag};
use crate::{ProtocolError, Result};

const PAIR_TIMEOUT: Duration = Duration::from_secs(10);

fn aes128_ecb_no_pad(mode: Mode, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut crypter = Crypter::new(Cipher::aes_128_ecb(), mode, key, None)?;
    crypter.pad(false);
    let mut out = vec![0u8; data.len() + Cipher::aes_128_ecb().block_size()];
    let mut count = crypter.update(data, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    Ok(out)
}

fn sha256_bytes(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// Execute the 5-stage Sunshine/GameStream mutual-TLS PIN pairing handshake and return the pinned host X.509 cert.
pub fn pair_with_pin(client: &mut NvHttpClient, app_version: &str, pin: &str) -> Result<X509> {
    let major: u32 = app_version
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7);
    if major < 7 {
        return Err(ProtocolError::Pairing(
            "Only Sunshine / Gen 7+ GameStream hosts (SHA-256) are supported".into(),
        ));
    }

    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);

    let mut salted_pin = Vec::with_capacity(16 + pin.len());
    salted_pin.extend_from_slice(&salt);
    salted_pin.extend_from_slice(pin.as_bytes());
    let aes_key = &sha256_bytes(&salted_pin)[..16];

    // Stage 1: Exchange client certificate and retrieve server plaincert
    let q1 = format!(
        "devicename=roth&updateState=1&phrase=getservercert&salt={}&clientcert={}",
        hex::encode(salt),
        hex::encode(&client.identity.cert_pem)
    );
    let stage1 = client.get_http("pair", &q1, Duration::from_secs(120))?;
    verify_status(&stage1)?;
    if xml_tag(&stage1, "paired").as_deref() != Some("1") {
        return Err(ProtocolError::Pairing("Pairing rejected at stage 1".into()));
    }

    let server_cert_pem = xml_hex_bytes(&stage1, "plaincert")
        .ok_or_else(|| ProtocolError::Pairing("Server already pairing or missing plaincert".into()))?;
    let server_cert = parse_cert_pem(&server_cert_pem)?;
    client.server_cert = Some(server_cert.clone());

    let result = (|| -> Result<X509> {
        // Stage 2: Send encrypted random challenge
        let mut random_challenge = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut random_challenge);
        let enc_challenge = aes128_ecb_no_pad(Mode::Encrypt, aes_key, &random_challenge)?;
        let q2 = format!(
            "devicename=roth&updateState=1&clientchallenge={}",
            hex::encode(enc_challenge)
        );
        let stage2 = client.get_http("pair", &q2, PAIR_TIMEOUT)?;
        verify_status(&stage2)?;
        if xml_tag(&stage2, "paired").as_deref() != Some("1") {
            return Err(ProtocolError::Pairing("Pairing failed at stage 2".into()));
        }

        let enc_resp = xml_hex_bytes(&stage2, "challengeresponse")
            .ok_or_else(|| ProtocolError::Pairing("Missing challengeresponse".into()))?;
        let resp_plain = aes128_ecb_no_pad(Mode::Decrypt, aes_key, &enc_resp)?;
        if resp_plain.len() < 48 {
            return Err(ProtocolError::Pairing("Invalid challengeresponse length".into()));
        }
        let server_response = &resp_plain[..32];
        let server_challenge = &resp_plain[32..48];

        // Stage 3: Answer server challenge & verify server secret + signature
        let mut client_secret = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut client_secret);

        let mut resp_input = Vec::new();
        resp_input.extend_from_slice(server_challenge);
        resp_input.extend_from_slice(client.identity.cert_signature_bytes());
        resp_input.extend_from_slice(&client_secret);

        let resp_hash = sha256_bytes(&resp_input);
        let enc_resp_hash = aes128_ecb_no_pad(Mode::Encrypt, aes_key, &resp_hash)?;
        let q3 = format!(
            "devicename=roth&updateState=1&serverchallengeresp={}",
            hex::encode(enc_resp_hash)
        );
        let stage3 = client.get_http("pair", &q3, PAIR_TIMEOUT)?;
        verify_status(&stage3)?;
        if xml_tag(&stage3, "paired").as_deref() != Some("1") {
            return Err(ProtocolError::Pairing("Pairing failed at stage 3".into()));
        }

        let pairing_secret = xml_hex_bytes(&stage3, "pairingsecret")
            .ok_or_else(|| ProtocolError::Pairing("Missing pairingsecret".into()))?;
        if pairing_secret.len() <= 16 {
            return Err(ProtocolError::Pairing("Invalid pairingsecret".into()));
        }
        let server_secret = &pairing_secret[..16];
        let server_sig = &pairing_secret[16..];

        let server_pubkey = server_cert.public_key()?;
        let mut verifier = Verifier::new(MessageDigest::sha256(), &server_pubkey)?;
        verifier.update(server_secret)?;
        if !verifier.verify(server_sig)? {
            return Err(ProtocolError::Pairing("Host signature verification failed (MITM check)".into()));
        }

        let mut expected = Vec::new();
        expected.extend_from_slice(&random_challenge);
        expected.extend_from_slice(&x509_signature_bytes(&server_cert));
        expected.extend_from_slice(server_secret);
        if sha256_bytes(&expected) != server_response {
            return Err(ProtocolError::WrongPin);
        }

        // Stage 4: Send client pairing secret + RSA-SHA256 signature
        let mut signer = Signer::new(MessageDigest::sha256(), &client.identity.pkey)?;
        signer.update(&client_secret)?;
        let client_sig = signer.sign_to_vec()?;

        let mut client_pairing_secret = Vec::with_capacity(16 + client_sig.len());
        client_pairing_secret.extend_from_slice(&client_secret);
        client_pairing_secret.extend_from_slice(&client_sig);

        let q4 = format!(
            "devicename=roth&updateState=1&clientpairingsecret={}",
            hex::encode(client_pairing_secret)
        );
        let stage4 = client.get_http("pair", &q4, PAIR_TIMEOUT)?;
        verify_status(&stage4)?;
        if xml_tag(&stage4, "paired").as_deref() != Some("1") {
            return Err(ProtocolError::Pairing("Pairing failed at stage 4".into()));
        }

        // Stage 5: Mutual-TLS verification challenge over HTTPS
        let stage5 = client.get_https(
            "pair",
            "devicename=roth&updateState=1&phrase=pairchallenge",
            PAIR_TIMEOUT,
        )?;
        verify_status(&stage5)?;
        if xml_tag(&stage5, "paired").as_deref() != Some("1") {
            return Err(ProtocolError::Pairing("Mutual-TLS pairchallenge failed".into()));
        }

        Ok(server_cert)
    })();

    if result.is_err() {
        let _ = client.get_http("unpair", "", Duration::from_secs(3));
        client.server_cert = None;
    }
    result
}
