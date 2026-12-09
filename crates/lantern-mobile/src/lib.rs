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
        build_lp_packet, decrypt_udp_packet, derive_wan_key, encrypt_udp_packet,
        UdpFrameReassembler, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, PKT_CTRL,
        PKT_MEDIA,
    };
    use crate::session::{JoinParams, MobileEngine, SessionCallback};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    #[derive(Default)]
    struct TestSink {
        frames: Mutex<Vec<(u8, u8, Vec<u8>)>>,
        events: Mutex<Vec<String>>,
    }

    impl SessionCallback for TestSink {
        fn on_media_frame(&self, kind: u8, flags: u8, _codec: u8, _ts_us: u64, data: &[u8]) {
            self.frames.lock().unwrap().push((kind, flags, data.to_vec()));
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

                    // Read masked client WS frame (wan_hello)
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
                    let hello: serde_json::Value = serde_json::from_slice(&pl).unwrap();
                    let tok_hex = hello["session_token_hex"].as_str().unwrap().to_string();
                    let client_cands: Vec<SocketAddr> =
                        serde_json::from_value(hello["udp_candidates"].clone()).unwrap();

                    // Send wan_offer
                    let offer = serde_json::json!({
                        "type": "wan_offer",
                        "session_token_hex": tok_hex,
                        "udp_candidates": [host_udp_addr],
                    })
                    .to_string();
                    write_unmasked_text(&mut tcp, &offer).await;

                    // Perform bidirectional LNTPUNCH on host_udp_clone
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

                    let ready = r#"{"type":"wan_ready","transport":"p2p-udp","rtt_ms":1}"#;
                    write_unmasked_text(&mut tcp, ready).await;

                    let key = derive_wan_key("123456789", "4633", &tok_hex);
                    // Send a synthetic H.264 Annex-B IDR frame over encrypted P2P UDP
                    let lp = build_lp_packet(PKT_MEDIA, 1, 1, 0, 1, 1, 0, 1234, &[0, 0, 0, 1, 0x65, 0x88]);
                    let enc = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, 1, &lp).unwrap();
                    let _ = host_udp_clone.send_to(&enc, peer_addr).await;

                    // Read encrypted control commands from MobileEngine over UDP
                    let mut buf = [0u8; 2048];
                    let dl = tokio::time::Instant::now() + Duration::from_secs(2);
                    while tokio::time::Instant::now() < dl {
                        if let Ok(Ok((rn, _))) =
                            tokio::time::timeout(Duration::from_millis(300), host_udp_clone.recv_from(&mut buf)).await
                        {
                            if let Some(pt) = decrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, &buf[..rn]) {
                                if pt.len() >= LP_HEADER_LEN && pt[2] == PKT_CTRL {
                                    let _ = seen_tx.send(String::from_utf8_lossy(&pt[LP_HEADER_LEN..]).into_owned()).await;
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
                pin: "4633".to_string(),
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
        assert_eq!(frames[0].0, 1);
        assert_eq!(frames[0].1, 1);
        assert_eq!(frames[0].2, vec![0, 0, 0, 1, 0x65, 0x88]);
        assert!(got_btn, "Host must receive mobile mouse button event over encrypted UDP");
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
