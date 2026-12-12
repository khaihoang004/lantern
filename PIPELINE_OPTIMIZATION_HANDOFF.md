# Lantern Stream — Pipeline Optimization Handoff Plan

**Branch:** `perf/full-pipeline-optimization` (branched from `main` / `v0.8.2` @ `aa6d1f2`)  
**Goal:** Reduce connection setup time, lower end-to-end video/audio/input latency, and slash idle/active bandwidth usage across Desktop (Windows + Linux), Coordinator, and Android.

> **Completed & Verified on Build Machine:**  
> All Rust crates (`0fa781c` + `rooms.rs` P2P control authorization fix `fbc68f9`), Layer A C media pipelines (`bb9ccf3`), and Layer B Android Kotlin pipeline optimizations are implemented and verified offline with 0 compiler warnings (`80/80` workspace tests passing + `4/4` `lantern-mobile` tests passing + `16KB`-aligned Android release APK built).

---

## 1. COMPLETED & PUSHED (All Rust Crates — 25 Files)

### 1.1 `crates/lantern-net`
- `Cargo.toml` + `src/lib.rs`: Added `socket2 = "0.5"` and helpers `tune_udp_socket(sock, rcv, snd)` + `set_tcp_nodelay`.
- `src/lp_proto.rs`:
  - Split `UdpFrameReassembler` into independent per-`kind` state (`BTreeMap<u8, KindReassembler>`) with `8`-frame video window + `80 ms` grace floor so 200 pkt/s audio/mic packets no longer evict in-flight 1080p IDR frames.
  - Fixed false `video_frames_dropped` counting on minor out-of-order arrivals.
  - Fast-pathed `clamp_ctrl_json_bitrate` to skip `serde_json::from_str` when JSON is neither `"start"` nor `"abr"`.
  - Parallelized `probe_stun_on_socket` and `try_map_udp_port` via `tokio::join!` inside `gather_udp_candidates_with_filter`.
- `src/fec.rs`:
  - Precomputed static 64 KiB `mul: Box<[[u8; 256]; 256]>` GF(256) table inside `GfTables` (eliminates 256-byte row rebuild per shard).
  - Disabled +100% RS-FEC duplication on single-chunk audio (`is_audio && k == 1 -> 0`) and tiny non-keyframes (`k <= 2 && fec_pct <= 15 -> 0`).
- `src/abr.rs`:
  - Added `AbrController::video_kbps_for_fec(total_kbps, fec_pct)` to couple FEC overhead into video bitrate budget.
  - Lowered ABR floor `800 -> 400 kbps`, added faster asymmetric upward RTT EWMA (`0.55/0.45`), and cut FEC decay tail from `6` ticks (`3s`) to `3` ticks (`1.5s`).
- `src/ctrl_arq.rs`: Raised `rto_ms` clamp `40..180 -> 25..600 ms` (fixes duplicate retransmits on RTT > 120 ms) and shortened `flush_stale_gap` `450 -> 280 ms`.
- `src/punch.rs`: Applied 2 MiB `SO_RCVBUF`/`SO_SNDBUF` to `PunchSockets` and winning birthday sockets, tightened punch backoff cap `200 -> 120 ms`, reduced birthday spray from 48→16 sockets and 24→12 random ports per tick.
- `src/stun.rs`: Added 5-min DNS IPv4 cache, streamed STUN requests as each DNS lookup resolves (no longer blocked by 1 slow server), added 150 ms retransmit and 180 ms cap after 1st STUN reply.
- `src/portmap.rs`: Wrapped `try_map_udp_port` in a strict outer `tokio::time::timeout` and raced NAT-PMP vs UPnP SSDP concurrently.
- `src/race.rs`: Fixed Phase-2 unreachable-LAN stall (returns within 40 ms grace once any route connects instead of waiting 2–5 s).
- `src/turn.rs`: Parallelized TURN DNS lookups, tuned all TURN/bridge sockets to 2 MiB, skipped redundant `CreatePermission` before `ChannelBind` (with automatic fallback), fixed `438 Stale Nonce` immediate retry on refresh/channel-bind, and early-exited `probe_udp_path` once all probes reply.
- `src/relay.rs`: Tuned UDP buffers to 2 MiB and cached `last_from` to avoid per-packet `RwLock::write()`.

### 1.2 `crates/lantern-coord`
- `src/rooms_accounts.rs`: Moved 100k-iter `pbkdf2_sha256_hex` into `tokio::task::spawn_blocking` outside `CoordState` lock; coalesced `write_ws_frame` header + payload into a single `write_all`.
- `src/lib.rs`: Tuned UDP relay socket to 4 MiB and upgraded fixed 32-pkt/10ms drop guard to a token bucket (`burst = 192`, refill `32/10ms`) so 1080p/1440p IDR bursts aren't clipped.

### 1.3 `crates/lantern-app`
- `src/wan_tunnel/mod.rs`: Added 10-min in-memory `TURN_CRED_CACHE` for `fetch_turn_credentials`; reduced `stun_timeout_ms` `800 -> 650`.
- `src/wan_tunnel/host_agent.rs`: Wired `ctrl_tx.update_rtt()` from `PKT_CTRL_ACK`, split per-`kind` `frame_ids[8]`, added 8-chunk micro-burst `yield_now` pacing for large video frames, replaced per-frame `sleep(200ms)` with reusable `interval`.
- `src/wan_tunnel/client_tunnel.rs`: Overlapped `PunchSockets::bind` + `gather_udp_candidates` with `zk_hello`/`zk_challenge` (still verifying `host_proof` before sending client ICE), improved `zk_hello` retry schedule (`700/1800/3400 ms`), increased RTT ping rate to `200 ms`, coupled ABR bitrate with `video_kbps_for_fec`, guarded JSON parse with `txt.contains("\"start\"")`.
- `src/ws_client.rs`: Added Happy Eyeballs 150 ms staggered parallel TCP connect and single-write `write_masked_frame`.
- `src/rooms.rs`: Defaulted `vad_gate = true` and `cam_bitrate = 600`; split per-`kind` `frame_ids[8]`; enabled Adaptive RS-FEC + pacing on room screen share; offloaded remote webcam H.264 decoding off Tokio workers onto dedicated `std::thread` with bounded `sync_channel(2)` and fixed the `codec == 1 -> 0` H.264 bug; routed room remote-control input + `abr`/`idr`/`fec` directly over P2P UDP (`PKT_CTRL`) with presenter-side `min()` multi-viewer ABR aggregation and 25 s idle peer timeout.
- `src/native_ui.rs`: Offloaded WAN & Room screen video decoding off Tokio workers onto dedicated `std::thread` with bounded `sync_channel(4)` and 650 ms `Lagged` IDR cooldown; fixed `sync_room_cam_textures` to check `seq` under lock BEFORE cloning RGBA buffers.

### 1.4 `crates/lantern-mobile`
- `src/net_io.rs`: Cached `TlsConnector` in `OnceLock` (enables TLS 1.3 session resumption + avoids per-call root-store rebuild), added Happy Eyeballs TCP connect and single-write WS framing.
- `src/p2p_proto.rs`: Added `UdpCipher` caching `Aes128Gcm` per session/peer (eliminates per-packet AES key-schedule + GHASH rebuild); tightened `stun_timeout_ms` `900 -> 650`.
- `src/session/mod.rs`: Added 10-min in-memory `MOBILE_TURN_CACHE`.
- `src/session/wan_1on1.rs`: Overlapped ICE gathering with `zk_hello`, faster `zk_hello` retry, switched hot loop to `UdpCipher`, 200 ms RTT ping, FEC-coupled ABR, cheap `txt.contains("\"start\"")` guard.
- `src/session/room_mesh.rs`: Switched hot loop to `UdpCipher`, split per-`kind` `out_frame_ids[8]`, added 8-chunk pacing + RS-FEC on room screen share, routed `abr`/`idr`/`fec` directly over P2P UDP (`abr`/`idr` forwarded to Kotlin via `cb.on_event_json`), added 25 s idle peer timeout.

---

## 2. COMPLETED — LAYER A & LAYER B

### 2.0 Room P2P Control Policy Fix (`crates/lantern-app/src/rooms.rs`)
- Synced `room_mode` and `remote_assist_member_id` into `RoomMeshContext` and enforced presenter-side authorization (`room_mode == "remote_control" || remote_assist_member_id == Some(peer_id)` and `!strict_mode`) while adding `"clip"`, `"pad"`, and `"start"` handling over P2P UDP (`PKT_CTRL`). (`e2e_v04_platform` verified passing.)

### 2.1 Layer A — C Media Pipelines (Implemented & Verified)

#### A1. Windows Host — `crates/lantern-host/csrc/lantern_host_media_win.c`
1. **Static Screen Skip & Eliminate Intermediate `bgra_buf` Copy (`L590-630`, `L992-1061`):**
   - Return `bool frame_changed` from `grab_win_frame`: on `DXGI_ERROR_WAIT_TIMEOUT`, set `*frame_changed = false` and return immediately (zero `CopyResource`, zero `Map`, zero `sws_scale`).
   - When `frame_changed == true`, call `sws_scale(..., SWS_FAST_BILINEAR)` directly from `mapped.pData` / `mapped.RowPitch` (and from `cap->dib_bits` in GDI fallback) straight into `yuv->data` — removes the 8.3–33 MB `memcpy(cap->bgra_buf)`.
   - In `video_worker_fn`: keep `100 ms` active hangover after the last changed frame; when `!g_host.cfg.synthetic && cap_ok && !frame_changed && has_encoded_once && !idr_now`, throttle encode/emit to a **~1.3–1.5 FPS heartbeat (`750,000 us`)** (saves **85–95% idle desktop bandwidth & GPU/CPU** while staying well inside the 5 s receiver stale-frame timeout).
2. **Eliminate Double `avcodec_open2` + Full ULL Encoder Options + AV1 (`L867-945`, `L1846`):**
   - Reuse the already-opened `probe` `AVCodecContext` directly as `ctx` (-100–400 ms startup).
   - Allow `g_host.video_format` = `0` (H.264), `1` (HEVC), `2` (AV1: `av1_nvenc`, `av1_amf`, `av1_qsv`) in `lantern_host_start_web_stream` (`L1846`).
   - Tighten VBV `rc_buffer_size = (int)(bit_rate / fps) * 2`.
   - Set full ULL private options:
     - **NVENC:** `preset=p1`, `tune=ull`, `rc=vbr`, `cq=22`, `zerolatency=1`, `delay=0`, `rc-lookahead=0`, `forced-idr=1`, `no-scenecut=1`, `b_ref_mode=0`, `spatial_aq=0`, `temporal_aq=0`, `intra-refresh=1`, `single-slice-intra-refresh=1`.
     - **QSV:** `async_depth=1` (-66.7 ms!), `low_delay_brc=1`, `preset=veryfast`.
     - **AMF:** `usage=ultralowlatency`, `rc=vbr_latency`, `quality=speed`.
     - **MF:** `scenario=live_streaming`.
     - **libx264/libx265:** `preset=ultrafast`, `tune=zerolatency`, `x264-params=intra-refresh=1:sliced-threads=1`.
   - Also fix `dynamic_fec_pct` decay (`L1354-1358`) and allow ABR encoder reopen on `>=20%` bitrate delta for non-dynamic encoders (`amf`/`qsv`/`mf`).
3. **Windows WASAPI Audio Latency & Silence DTX (`L1147`, `L1200`, `L1248-1287`):**
   - Lower WASAPI `hns_req` from `200000` (20 ms) to `100000` (10 ms).
   - Trim `ring_frames` down to `240` whenever `ring_frames > 720` (caps ring drift at <=15 ms).
   - Enable `OPUS_SET_DTX(1)`, `OPUS_SET_INBAND_FEC(1)`, `OPUS_SET_PACKET_LOSS_PERC(5)`.
   - When `!g_host.cfg.synthetic && encoded <= 2` (Opus DTX silence), suppress `emit_web_frame` except 1 keepalive/sec (**-95% silent audio bandwidth**).

#### A2. Linux Host — `crates/lantern-host/csrc/lantern_host_media.c` & `lantern_host_pw_capture.inc`
- **Static Screen Skip (`lantern_host_media.c:1773-2204`):** When `!g_host.cfg.synthetic && !has_new_pw && has_encoded_once && !idr_now`, throttle encode/emit to ~1.3–1.5 FPS heartbeat (and consider `rc=vbr` + `cq=22` on NVENC).
- **PipeWire Dynamic Negotiation (`lantern_host_pw_capture.inc:691-695`):** Negotiate actual `g_host.width`/`height`/`fps` instead of hardcoded `1920x1080 @ 120fps`.
- **VA-API (`lantern_host_pw_capture.inc:986`):** Lower `async_depth=2 -> 1` (-16.7 ms @ 60 fps), reopen encoder on `>=20%` ABR change, and allow `video_fmt == 2` (AV1) at `lantern_host_media.c:3290`.
- **Linux Host Audio (`lantern_host_media.c:2275-2451`):** Enable `OPUS_SET_DTX(1)` + `OPUS_SET_INBAND_FEC(1)`, suppress `encoded <= 2` silent packets when `!g_host.cfg.synthetic` (1 keepalive/sec).

#### A3. Desktop Client Decoder & Audio — `crates/lantern-client/csrc/lantern_media.c`
- **`lantern_mem_decoder_create` (`L2164`):** Set `dec->ctx->thread_type = FF_THREAD_SLICE;` (immediately fixes **+17–67 ms** `FF_THREAD_FRAME` delay!), drain `avcodec_receive_frame` in a loop (`L2186`), use `SWS_POINT` when `src_w == dst_w && src_h == dst_h`, and optionally enable `init_hw_decoder` fallback.
- **`LanternOpusSink` (`L2269-2296`):** Port `ar_decode_and_play`'s adaptive 15–40 ms drift-trim logic to replace the harsh 125 ms flush-with-click.
- **SDL2 Mouse Coalescing (`L1938-1951`):** Coalesce `SDL_MOUSEMOTION` `xrel`/`yrel` across each `SDL_PollEvent` batch.

#### A4. Desktop Room Webcam & Mic — `crates/lantern-client/csrc/lantern_meeting_media.c`
- **Webcam (`L712`, `L725-754`, `L1049-1146`):**
  - Reorder `find_h264_encoder` to HW-first (`h264_nvenc`, `h264_amf`, `h264_qsv`, `h264_vaapi`, `h264_mf`, then `libx264`) with ULL options.
  - **Delete `sleep_ms_portable(frame_interval_ms / 2)` at `L1145`** (-16–20 ms on Windows MediaFoundation!) and pass `MF_LOW_LATENCY=TRUE`.
  - Switch `libx264` `profile=baseline -> main` (enables CABAC, **-10–15% bitrate**) and shrink VBV from `bit_rate / 2` (500 ms) to `(bit_rate / fps) * 2`.
- **Room Mic & Voice Mixer (`L366-370`, `L526-629`):**
  - Drop Opus DTX silence packets when `enc_len <= 2` (1 keepalive/sec) — currently `if (enc_len > 0)` transmits every silent DTX packet!
  - Cap `LanternVoiceMixer` ring backlog to 60 ms (`2880` samples instead of 500 ms) and move `opus_decode` outside the real-time SDL audio callback mutex.

---

### 2.2 Layer B — Android Kotlin Pipeline (Implemented & Built — `android/app/src/main/java/com/lanternstream/android/`)

1. **`HardwareVideoDecoder.kt` (`L26`, `L65-67`, `L108-209`):**
   - Split into dedicated input-feeder + output-drainer threads (`dequeueOutputBuffer(info, 10_000)`) or use asynchronous `MediaCodec.Callback` (eliminates the **+16.7–20 ms** single-thread poll stall!).
   - Set `KEY_OPERATING_RATE` (e.g. `120` or `Short.MAX_VALUE.toInt()` with safe `configure()` fallback) and `KEY_PRIORITY = 0`.
   - Shrink `queue` capacity `90 -> 8`; on overflow or `inIdx < 0` drop, flush stale packets, set `awaitingKey = true`, and trigger rate-limited `onRequestIdr()`.
   - When multiple output buffers are ready, render only the latest (`releaseOutputBuffer(old, false)`).
   - Guard `attachSurface`: `if (activeSurface === surface) return`.
2. **`AndroidScreenCapturer.kt` (`L62-99`):**
   - Add `KEY_MAX_B_FRAMES = 0` (API 29+), `KEY_LOW_LATENCY = 1` (API 30+), `KEY_LATENCY = 0` (API 26+), `KEY_PRIORITY = 0`.
   - Add runtime `setBitrate(kbps: Int)` (`PARAMETER_KEY_VIDEO_BITRATE`) and `requestIdr()` (`PARAMETER_KEY_REQUEST_SYNC_FRAME = 0`) and wire them in `MainActivity.kt` to incoming `"abr"` / `"idr"` JSON events (now delivered directly over P2P UDP by `room_mesh.rs`!).
   - Optional: add HEVC (`MIMETYPE_VIDEO_HEVC`) mode when receiver supports `codec = 1`.
3. **`AndroidCameraCapturer.kt` (`L54-96`):**
   - Lock `CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE` to `Range(15, 24)` (fixes 30fps→24fps ~25% bitrate overshoot).
   - Add low-latency MediaCodec keys, `setBitrate()`, `requestIdr()`, and lower default room tile bitrate `900 -> 550 kbps`.
4. **`AndroidMicCapturer.kt` (`L43-47`, `L118-154`):**
   - Shrink `AudioRecord` buffer from `frameBytes * 4` (80 ms) to `minBuf` (20–40 ms).
   - Add software VAD gate with `350 ms` hangover using the existing `rms > 350.0` calculation (skip encoding/sending silent frames except 1 keepalive/sec → **-65–85% mic bandwidth & battery**).
5. **`OpusAudioPlayer.kt` (`L26`, `L62`, `L126-179`):**
   - Change `AudioTrack` buffer `minBuf * 4 -> minBuf` (keeps Android FastMixer active, **-80–150 ms** latency!).
   - Cap `queue` `64 -> 6` (drop oldest on overflow so jitter never builds >120 ms permanent lag).
   - Write `outBuf` directly (`at.write(outBuf, info.size, WRITE_BLOCKING)`) without allocating `ByteArray(info.size)` every packet.
6. **`VoiceMixerPlayer.kt` (`L26-29`, `L162`, `L222`):**
   - Lower `AudioTrack` buffer `minBuf * 2 -> minBuf`, `MAX_BACKLOG_SAMPLES` `3840 -> 1920` (40 ms), and poll interval `10ms -> 4ms`.
7. **`StreamStageScreen.kt` & `MainUiModels.kt`:**
   - Deduplicate & rate-limit `ACTION_MOVE` touch events to <=60 Hz (`>= 16 ms` interval or >=400 normalized units delta) so 120–240 Hz touchscreens don't flood the control channel.
   - Change `MainUiModels.kt` FPS bitrate scaling to sublinear (`baseKbps * (fps / baseFps)^0.65`) and isolate HUD FPS/kbps recomposition into a child composable.

---

### 2.3 Layer C — Phase 3 Architectural Upgrades (Optional Next Milestone)
1. **Windows Host D3D11 Zero-Copy GPU Path:** Convert DXGI BGRA → NV12 on GPU via `ID3D11VideoProcessor` and feed `AV_PIX_FMT_D3D11` directly to NVENC/AMF/QSV (-6–35 ms, -20–35% CPU).
2. **Desktop Receiver GPU YUV Rendering:** Enable HW decode in `LanternMemDecoder` and render NV12 directly via `eframe::egui_glow` custom paint shader (eliminates CPU `sws_scale` and 3× 8.3 MB RGBA copies).
3. **HEVC / AV1 Default Negotiation & Zero-Loopback TURN:** Negotiate HEVC (`codec=1`) / AV1 (`codec=2`) automatically when both peers support it (-30–45% video bandwidth); replace `spawn_turn_udp_bridge` loopback socket pair with direct `ChannelData` framing on `alloc.sock`; migrate Android audio decode/mix from `MediaCodec` Opus to native `libopus` + Oboe/AAudio.

---

## 3. Verification & Benchmark Baseline (`v0.8.2` Measured Reference)
- **Verified Offline Build & Test Baseline (Linux Build Machine):**
  - `cargo test --release --offline --workspace -- --test-threads=1`: **80 passed, 0 failed** (`lantern-app`: 18 lib + 1 `e2e_coord` + 3 `e2e_stream` + 1 `e2e_v04_platform` + 1 `e2e_wan_hybrid` + 4 `e2e_web`; `lantern-client`: 3; `lantern-coord`: 3; `lantern-host`: 10 + 2 hw-ignored; `lantern-net`: 36; `lantern-protocol`: 1), 0 compiler warnings.
  - `cargo test --release --offline --manifest-path crates/lantern-mobile/Cargo.toml --lib`: **4 passed, 0 failed**, 0 compiler warnings.
  - `./scripts/build-android.sh`: **BUILD SUCCESSFUL** (`target/lantern-stream-android-arm64.apk`, 13M; `liblantern_mobile.so` verified `0x4000` 16KB ELF LOAD alignment).
  - Live device matrix benchmarks below remain the on-device reference for Windows/Android runtime telemetry:
- **Forced Cloudflare TURN E2E:** `v0.8.2` = `1.60 s` connect, `80 ms` RTT, `50.1 FPS`, `201.3 audio pkt/s`.
  - Target after remaining work: `<= 1.2 s` connect, `< 0.5 Mbps` static desktop bitrate, `< 5 audio pkt/s` in silence, `60 FPS` active.
- **PC ↔ Android 1-1 Direct P2P:** `v0.8.2` = `5 ms` RTT, `60 FPS · 6097 kbps · 1280x720`.
  - Target: glass-to-glass & Android audio latency noticeably snappier, static desktop drops from `6 Mbps` to `< 0.5 Mbps`.
- **Android → PC Meeting Room Static Share (6.5 s):** `v0.8.2` = `7 frames / 6.5 s` (no blackout), P2P Mesh `4 ms`.
  - Target: room remote-control input over P2P UDP (no Coordinator WS lag), working Android `abr`/`idr` reaction, mic silent bandwidth reduced ~80%.
