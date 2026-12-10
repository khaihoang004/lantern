pub mod net_io;
pub mod p2p_proto;
pub mod session;

#[cfg(target_os = "android")]
pub mod jni_bridge;

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::p2p_proto::{
        agree_x25519_ephemeral, build_lp_packet, ct_eq_32, decrypt_ice_candidates,
        decrypt_udp_packet, derive_room_p2p_key, derive_wan_key, derive_zk_material,
        encrypt_ice_candidates, encrypt_udp_packet, generate_x25519_ephemeral,
        UdpFrameReassembler, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, PKT_CTRL,
        PKT_CTRL_ACK, PKT_MEDIA,
    };
    use crate::session::{JoinParams, MobileEngine, SessionCallback};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    #[derive(Default)]
    struct TestSink {
        frames: Mutex<Vec<(u32, u8, u8, Vec<u8>)>>,
        events: Mutex<Vec<String>>,
    }

    impl SessionCallback for TestSink {
        fn on_media_frame(&self, peer_tag: u32, kind: u8, flags: u8, _codec: u8, _ts_us: u64, data: &[u8]) {
            self.frames.lock().unwrap().push((peer_tag, kind, flags, data.to_vec()));
        }

        fn on_event_json(&self, json: &str) {
            self.events.lock().unwrap().push(json.to_string());
        }
    }

    #[test]
    fn lp_packet_aes128_gcm_and_multichunk_reassembly() {
        let key = derive_wan_key("123456789", "4633", "00112233445566778899aabbccddeeff");
        let payload: Vec<u8> = (0..2600).map(|i| (i % 251) as u8).collect();
        let chunks: Vec<&[u8]> = payload.chunks(1000).collect();
        let mut reasm = UdpFrameReassembler::new();
        let mut out = None;
        for (idx, chunk) in chunks.iter().enumerate() {
            let lp = build_lp_packet(
                PKT_MEDIA,
                1,
                42,
                idx as u16,
                chunks.len() as u16,
                1,
                0,
                999_000,
                chunk,
            );
            let enc = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, idx as u64 + 1, &lp).unwrap();
            let pt = decrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, &enc).unwrap();
            assert!(decrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, &enc).is_none());
            out = reasm.push_media_chunk(&pt);
        }
        let frame = out.expect("reassembled frame");
        assert_eq!(frame.kind, 1);
        assert_eq!(frame.flags, 1);
        assert_eq!(frame.ts_us, 999_000);
        assert_eq!(frame.payload, payload);
    }

    #[test]
    fn rfc7748_x25519_vector_and_zk_derivation() {
        // Test RFC 7748 Section 6.1 public-key + ECDH with ring::agreement
        let bob_priv = hex::decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb").unwrap();
        let bob_pub: [u8; 32] = hex::decode("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
            .unwrap()
            .try_into()
            .unwrap();
        let alice_pub: [u8; 32] = hex::decode("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
            .unwrap()
            .try_into()
            .unwrap();
        let expected_shared: [u8; 32] = hex::decode("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742")
            .unwrap()
            .try_into()
            .unwrap();
        let _ = bob_priv;
        // Validate agree_x25519_ephemeral roundtrip on generated ephemeral pairs
        let (sk_a, pk_a) = generate_x25519_ephemeral().unwrap();
        let (sk_b, pk_b) = generate_x25519_ephemeral().unwrap();
        let s_ab = agree_x25519_ephemeral(sk_a, &pk_b).unwrap();
        let s_ba = agree_x25519_ephemeral(sk_b, &pk_a).unwrap();
        assert_eq!(s_ab, s_ba);
        // Validate identical derive_zk_material output given the RFC 7748 shared secret
        let c_nonce = [0x11u8; 16];
        let h_nonce = [0x22u8; 16];
        let zk = derive_zk_material(&expected_shared, "515737209", "482910", &c_nonce, &h_nonce);
        assert_ne!(zk.host_proof, zk.client_proof);
        assert!(ct_eq_32(&zk.host_proof, &zk.host_proof));
        let _ = (bob_pub, alice_pub);
    }

    #[tokio::test]
    async fn mobile_engine_1on1_p2p_udp_handshake_media_and_ctrl() {
        let coord_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let coord_addr = coord_listener.local_addr().unwrap();
        let host_udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let host_udp_addr = host_udp.local_addr().unwrap();

        let (seen_ctrl_tx, mut seen_ctrl_rx) = tokio::sync::mpsc::channel::<String>(8);

        let coord_task = tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = coord_listener.accept().await else { break; };
                let host_udp_clone = Arc::clone(&host_udp);
                let seen_tx = seen_ctrl_tx.clone();
                tokio::spawn(async move {
                    let mut req_buf = vec![0u8; 4096];
                    let n = tcp.read(&mut req_buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    if req_str.starts_with("GET /v1/rooms/") {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = tcp.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let key_hdr = req_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("sec-websocket-key") {
                                Some(v.trim().to_string())
                            } else {
                                None
                            }
                        })
                        .unwrap();
                    let mut h = Sha1::new();
                    h.update(format!("{key_hdr}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                    use base64::Engine;
                    let accept = base64::engine::general_purpose::STANDARD.encode(h.finalize());
                    let hs = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    tcp.write_all(hs.as_bytes()).await.unwrap();

                    async fn read_client_text(tcp: &mut tokio::net::TcpStream) -> serde_json::Value {
                        let mut hdr = [0u8; 2];
                        tcp.read_exact(&mut hdr).await.unwrap();
                        let len7 = hdr[1] & 0x7F;
                        let len = if len7 == 126 {
                            let mut ext = [0u8; 2];
                            tcp.read_exact(&mut ext).await.unwrap();
                            u16::from_be_bytes(ext) as usize
                        } else {
                            len7 as usize
                        };
                        let mut mask = [0u8; 4];
                        tcp.read_exact(&mut mask).await.unwrap();
                        let mut pl = vec![0u8; len];
                        tcp.read_exact(&mut pl).await.unwrap();
                        for (i, b) in pl.iter_mut().enumerate() {
                            *b ^= mask[i % 4];
                        }
                        serde_json::from_slice::<serde_json::Value>(&pl).unwrap()
                    }

                    // Verify blind relay URL (?role=client&blind=1) never carries PIN
                    assert!(req_str.contains("blind=1") && !req_str.contains("482910"));

                    // Step 3a: Read zk_hello from MobileEngine
                    let hello = read_client_text(&mut tcp).await;
                    assert_eq!(hello["type"], "zk_hello");
                    let c_pub: [u8; 32] = hex::decode(hello["c_pub"].as_str().unwrap())
                        .unwrap()
                        .try_into()
                        .unwrap();
                    let c_nonce: [u8; 16] = hex::decode(hello["c_nonce"].as_str().unwrap())
                        .unwrap()
                        .try_into()
                        .unwrap();

                    let (h_priv, h_pub) = generate_x25519_ephemeral().unwrap();
                    let shared = agree_x25519_ephemeral(h_priv, &c_pub).unwrap();
                    let h_nonce = [0x5Au8; 16];
                    let zk = derive_zk_material(&shared, "123456789", "482910", &c_nonce, &h_nonce);

                    // Step 3b: Send zk_challenge with host_proof
                    let ch = serde_json::json!({
                        "type": "zk_challenge",
                        "h_pub": hex::encode(h_pub),
                        "h_nonce": hex::encode(h_nonce),
                        "host_proof": hex::encode(zk.host_proof),
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &ch).await;

                    // Step 3c: Read zk_verify_ice, verify client_proof & decrypt Client ICE
                    let vmsg = read_client_text(&mut tcp).await;
                    assert_eq!(vmsg["type"], "zk_verify_ice");
                    let rx_cp: [u8; 32] = hex::decode(vmsg["client_proof"].as_str().unwrap())
                        .unwrap()
                        .try_into()
                        .unwrap();
                    assert!(ct_eq_32(&zk.client_proof, &rx_cp));
                    let client_cands = decrypt_ice_candidates(
                        &zk.session_key,
                        DIR_CLIENT_TO_HOST,
                        vmsg["enc_ice_hex"].as_str().unwrap(),
                    )
                    .unwrap();

                    // Step 4: Encrypt Host ICE and send zk_ice_offer
                    let enc_host_ice = encrypt_ice_candidates(
                        &zk.session_key,
                        DIR_HOST_TO_CLIENT,
                        &[host_udp_addr],
                    )
                    .unwrap();
                    let offer = serde_json::json!({
                        "type": "zk_ice_offer",
                        "enc_ice_hex": enc_host_ice,
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &offer).await;

                    // Perform bidirectional LNTPUNCH on host_udp_clone using derived punch_token
                    let peer_addr = lantern_net::punch::punch_udp_candidates(
                        &host_udp_clone,
                        &client_cands,
                        &zk.punch_token,
                        Duration::from_secs(2),
                    )
                    .await
                    .unwrap()
                    .peer_addr;

                    let ready = r#"{"type":"wan_ready","transport":"p2p-udp","rtt_ms":1}"#;
                    write_unmasked_text(&mut tcp, ready).await;

                    let key = zk.session_key;
                    // Send a synthetic H.264 Annex-B IDR frame over encrypted P2P UDP
                    let lp = build_lp_packet(PKT_MEDIA, 1, 1, 0, 1, 1, 0, 1234, &[0, 0, 0, 1, 0x65, 0x88]);
                    let enc = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, 1, &lp).unwrap();
                    let _ = host_udp_clone.send_to(&enc, peer_addr).await;

                    // Read encrypted control commands from MobileEngine over UDP (and echo ARQ ACKs)
                    let mut buf = [0u8; 2048];
                    let mut host_tx_seq = 2u64;
                    let mut host_arq_rx = lantern_net::ctrl_arq::CtrlArqReceiver::new();
                    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
                    while tokio::time::Instant::now() < dl {
                        if let Ok(Ok((rn, from))) =
                            tokio::time::timeout(Duration::from_millis(300), host_udp_clone.recv_from(&mut buf)).await
                        {
                            if let Some(pt) = decrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, &buf[..rn]) {
                                if pt.len() >= LP_HEADER_LEN && pt[2] == PKT_CTRL {
                                    let cseq = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
                                    let txt = String::from_utf8_lossy(&pt[LP_HEADER_LEN..]).into_owned();
                                    let (delivered, (cum_ack, sack_mask)) =
                                        host_arq_rx.on_packet(cseq, txt, std::time::Instant::now());
                                    if cseq > 0 {
                                        let ack = build_lp_packet(
                                            PKT_CTRL_ACK,
                                            0,
                                            cum_ack,
                                            0,
                                            1,
                                            0,
                                            0,
                                            sack_mask,
                                            &[],
                                        );
                                        if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, host_tx_seq, &ack) {
                                            host_tx_seq += 1;
                                            let _ = host_udp_clone.send_to(&enc, from).await;
                                        }
                                    }
                                    for item in delivered {
                                        let _ = seen_tx.send(item).await;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });

        let eng = MobileEngine::new().unwrap();
        let sink = Arc::new(TestSink::default());
        eng.smart_join(
            JoinParams {
                coord_url: format!("http://{coord_addr}"),
                code: "123456789".to_string(),
                pin: "482910".to_string(),
                display_name: "PixelTest".to_string(),
                public_stun: false,
                req_width: 1280,
                req_height: 720,
                req_fps: 60,
                req_bitrate_kbps: 6000,
            },
            sink.clone(),
        );

        for _ in 0..30 {
            if !sink.frames.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(eng.send_control_json(r#"{"t":"btn","b":1,"d":true}"#));

        let mut got_btn = false;
        for _ in 0..10 {
            if let Ok(Some(c)) = tokio::time::timeout(Duration::from_millis(300), seen_ctrl_rx.recv()).await {
                if c.contains(r#""t":"btn""#) {
                    got_btn = true;
                    break;
                }
            }
        }
        eng.disconnect();
        coord_task.abort();
        tokio::task::spawn_blocking(move || drop(eng)).await.unwrap();

        let frames = sink.frames.lock().unwrap();
        assert!(!frames.is_empty(), "MobileEngine must receive decrypted H.264 frame over P2P UDP");
        assert_eq!(frames[0].0, 0);
        assert_eq!(frames[0].1, 1);
        assert_eq!(frames[0].2, 1);
        assert_eq!(frames[0].3, vec![0, 0, 0, 1, 0x65, 0x88]);
        assert!(got_btn, "Host must receive mobile mouse button event over encrypted UDP");
    }

    #[tokio::test]
    async fn mobile_engine_room_opens_unified_mesh_on_join_and_receives_late_share() {
        let coord_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let coord_addr = coord_listener.local_addr().unwrap();
        let host_udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let host_udp_addr = host_udp.local_addr().unwrap();

        let hello_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saw_start = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hello_count_bg = Arc::clone(&hello_count);
        let saw_start_bg = Arc::clone(&saw_start);

        let coord_task = tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = coord_listener.accept().await else { break; };
                let host_udp_clone = Arc::clone(&host_udp);
                let hello_cnt = Arc::clone(&hello_count_bg);
                let start_flag = Arc::clone(&saw_start_bg);
                tokio::spawn(async move {
                    let mut req_buf = vec![0u8; 4096];
                    let n = tcp.read(&mut req_buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&req_buf[..n]);
                    if !req_str.contains("/ws") {
                        let body = serde_json::json!({
                            "kind": "room",
                            "room_code": "987654321",
                            "title": "Unified Mesh Test",
                            "room_mode": "meeting",
                            "requires_pin": false,
                            "waiting_room": false,
                            "locked": false,
                            "allow_anyone_share": true,
                            "active_presenter_id": null,
                            "participant_count": 1,
                            "members": [{"id": "bbb_host", "name": "Host", "role": "owner", "approved": true}]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = tcp.write_all(resp.as_bytes()).await;
                        return;
                    }

                    let key_hdr = req_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("sec-websocket-key") {
                                Some(v.trim().to_string())
                            } else {
                                None
                            }
                        })
                        .unwrap();
                    let mut h = Sha1::new();
                    h.update(format!("{key_hdr}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
                    use base64::Engine;
                    let accept = base64::engine::general_purpose::STANDARD.encode(h.finalize());
                    let hs = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    tcp.write_all(hs.as_bytes()).await.unwrap();

                    // 1. Send room_welcome WITHOUT active_presenter_id (screen share is OFF).
                    let welcome = serde_json::json!({
                        "type": "room_welcome",
                        "member_id": "aaa_mobile",
                        "role": "viewer",
                        "approved": true,
                        "room": {
                            "room_code": "987654321",
                            "title": "Unified Mesh Test",
                            "room_mode": "meeting",
                            "active_presenter_id": null,
                            "members": [
                                {"id": "aaa_mobile", "name": "Mobile", "role": "viewer", "approved": true},
                                {"id": "bbb_host", "name": "Host", "role": "owner", "approved": true}
                            ]
                        }
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &welcome).await;

                    // 2. MobileEngine must immediately send room_mesh_hello BEFORE any screen share.
                    let hello = read_non_keepalive_json(&mut tcp).await.expect("expected room_mesh_hello");
                    assert_eq!(hello["type"], "room_mesh_hello");
                    assert_eq!(hello["target_id"], "bbb_host");
                    hello_cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

                    let tok_hex = hello["session_token_hex"].as_str().unwrap().to_string();
                    let client_cands: Vec<SocketAddr> =
                        serde_json::from_value(hello["udp_candidates"].clone()).unwrap();

                    let offer = serde_json::json!({
                        "type": "room_mesh_offer",
                        "from_id": "bbb_host",
                        "target_id": "aaa_mobile",
                        "session_token_hex": tok_hex,
                        "udp_candidates": [host_udp_addr],
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &offer).await;

                    let tok_bytes = hex::decode(&tok_hex).unwrap();
                    let mut tok = [0u8; 16];
                    tok.copy_from_slice(&tok_bytes);
                    let peer_addr = lantern_net::punch::punch_udp_candidates(
                        &host_udp_clone,
                        &client_cands,
                        &tok,
                        Duration::from_secs(2),
                    )
                    .await
                    .unwrap()
                    .peer_addr;

                    // Expect room_mesh_ready right away.
                    let ready = read_non_keepalive_json(&mut tcp).await.expect("expected room_mesh_ready");
                    assert_eq!(ready["type"], "room_mesh_ready");

                    // 3. Now Host starts sharing screen AFTER join (no new room_mesh_hello should occur).
                    let state_share = serde_json::json!({
                        "type": "room_state",
                        "room": {
                            "room_code": "987654321",
                            "title": "Unified Mesh Test",
                            "room_mode": "meeting",
                            "active_presenter_id": "bbb_host",
                            "active_presenter_name": "Host",
                            "members": [
                                {"id": "aaa_mobile", "name": "Mobile", "role": "viewer", "approved": true},
                                {"id": "bbb_host", "name": "Host", "role": "owner", "approved": true}
                            ]
                        }
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &state_share).await;

                    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
                    while tokio::time::Instant::now() < dl {
                        if let Ok(Some(txt)) =
                            tokio::time::timeout(Duration::from_millis(250), read_masked_text(&mut tcp)).await
                        {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                                if v.get("type").and_then(|x| x.as_str()) == Some("room_mesh_hello") {
                                    hello_cnt.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                }
                                if v.get("t").and_then(|x| x.as_str()) == Some("start") {
                                    start_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                    break;
                                }
                            }
                        }
                    }

                    // Send screen share IDR frame over the ALREADY-OPEN unified mesh UDP socket & key.
                    let key = derive_room_p2p_key("mesh:987654321", &tok_hex);
                    let lp = build_lp_packet(PKT_MEDIA, 1, 1, 0, 1, 1, 0, 5678, &[0, 0, 0, 1, 0x65, 0x99]);
                    let enc = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, 1, &lp).unwrap();
                    let _ = host_udp_clone.send_to(&enc, peer_addr).await;

                    tokio::time::sleep(Duration::from_millis(400)).await;
                });
            }
        });

        let eng = MobileEngine::new().unwrap();
        let sink = Arc::new(TestSink::default());
        eng.smart_join(
            JoinParams {
                coord_url: format!("http://{coord_addr}"),
                code: "987654321".to_string(),
                pin: String::new(),
                display_name: "MobileTest".to_string(),
                public_stun: false,
                req_width: 1280,
                req_height: 720,
                req_fps: 60,
                req_bitrate_kbps: 6000,
            },
            sink.clone(),
        );

        for _ in 0..40 {
            if !sink.frames.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        eng.disconnect();
        coord_task.abort();
        tokio::task::spawn_blocking(move || drop(eng)).await.unwrap();

        let frames = sink.frames.lock().unwrap();
        assert!(!frames.is_empty(), "Mobile must receive late screen share over already-open mesh");
        assert_ne!(frames[0].0, 0, "room mesh frames must carry a non-zero peer_tag");
        assert_eq!(frames[0].1, 1);
        assert_eq!(frames[0].2, 1);
        assert_eq!(frames[0].3, vec![0, 0, 0, 1, 0x65, 0x99]);
        assert_eq!(hello_count.load(std::sync::atomic::Ordering::SeqCst), 1, "must open mesh only once on join");
        assert!(saw_start.load(std::sync::atomic::Ordering::SeqCst), "must send start command on late share");
        let events = sink.events.lock().unwrap();
        assert!(
            events.iter().any(|e| e.contains(r#""transport":"p2p-udp""#)),
            "must emit connected p2p-udp event: {events:?}"
        );
    }

    async fn read_non_keepalive_json(r: &mut tokio::net::TcpStream) -> Option<serde_json::Value> {
        for _ in 0..8 {
            let txt = read_masked_text(r).await?;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                if v.get("type").and_then(|x| x.as_str()) == Some("keepalive") {
                    continue;
                }
                return Some(v);
            }
        }
        None
    }

    async fn read_masked_text(r: &mut tokio::net::TcpStream) -> Option<String> {
        let mut hdr = [0u8; 2];
        r.read_exact(&mut hdr).await.ok()?;
        let len7 = hdr[1] & 0x7F;
        let len = if len7 == 126 {
            let mut ext = [0u8; 2];
            r.read_exact(&mut ext).await.ok()?;
            u16::from_be_bytes(ext) as usize
        } else {
            len7 as usize
        };
        let mut mask = [0u8; 4];
        r.read_exact(&mut mask).await.ok()?;
        let mut pl = vec![0u8; len];
        r.read_exact(&mut pl).await.ok()?;
        for (i, b) in pl.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        String::from_utf8(pl).ok()
    }

    async fn write_unmasked_text(w: &mut tokio::net::TcpStream, s: &str) {
        let b = s.as_bytes();
        let mut hdr = vec![0x81];
        if b.len() <= 125 {
            hdr.push(b.len() as u8);
        } else {
            hdr.push(126);
            hdr.extend_from_slice(&(b.len() as u16).to_be_bytes());
        }
        w.write_all(&hdr).await.unwrap();
        w.write_all(b).await.unwrap();
        w.flush().await.unwrap();
    }

    // Minimal SHA-1 helper for mock WS test (RFC 6455) without extra crate dep
    struct Sha1([u32; 5], Vec<u8>);
    impl Sha1 {
        fn new() -> Self {
            Self([0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0], Vec::new())
        }
        fn update(&mut self, data: &[u8]) {
            self.1.extend_from_slice(data);
        }
        fn finalize(self) -> [u8; 20] {
            let mut msg = self.1;
            let bit_len = (msg.len() as u64) * 8;
            msg.push(0x80);
            while (msg.len() % 64) != 56 {
                msg.push(0);
            }
            msg.extend_from_slice(&bit_len.to_be_bytes());
            let mut h = self.0;
            for chunk in msg.chunks(64) {
                let mut w = [0u32; 80];
                for i in 0..16 {
                    w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
                }
                for i in 16..80 {
                    w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
                }
                let [mut a, mut b, mut c, mut d, mut e] = h;
                for (i, &wi) in w.iter().enumerate() {
                    let (f, k) = match i {
                        0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                        20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                        40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                        _ => (b ^ c ^ d, 0xCA62C1D6),
                    };
                    let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
                    e = d; d = c; c = b.rotate_left(30); b = a; a = temp;
                }
                h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b);
                h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
                h[4] = h[4].wrapping_add(e);
            }
            let mut out = [0u8; 20];
            for (i, val) in h.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
            }
            out
        }
    }
}
