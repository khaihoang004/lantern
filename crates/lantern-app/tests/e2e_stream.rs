use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use lantern_client::{
    launch_query_params, run_stream_session, stop_stream_session, telemetry_snapshot, CodecChoice,
    StreamRequest,
};
use lantern_host::{HostOptions, LanternHostService};
use lantern_protocol::identity::{set_state_dir_override, ClientIdentity};
use lantern_protocol::nvhttp::NvHttpClient;
use lantern_protocol::pairing::pair_with_pin;
use rand::RngCore;

#[test]
fn end_to_end_host_pair_and_stream_1080p60() {
    let tmp = std::env::temp_dir().join(format!("lantern-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp state dir");
    set_state_dir_override(tmp.clone());

    // Use dummy SDL drivers when running automated test in sandbox/headless CI
    if std::env::var_os("SDL_VIDEODRIVER").is_none() {
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
    }
    if std::env::var_os("SDL_AUDIODRIVER").is_none() {
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
    }

    let host = LanternHostService::start(HostOptions {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        base_port: 48989,
        synthetic: true,
        fec_percentage: 20,
        advertise_mdns: false,
        capture_source: 0,
    })
    .expect("start LanternHostService");
    host.set_pin("4242".into(), 60);

    let identity = ClientIdentity::load_or_create().expect("client identity");
    let mut client = NvHttpClient::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 48989, identity);
    let info = client.server_info(Duration::from_secs(3)).expect("server_info");
    assert!(!info.paired);

    let server_cert = pair_with_pin(&mut client, &info.app_version, "4242").expect("5-stage pair");
    client = client.with_pinned_cert(server_cert, info.https_port);

    let authed_info = client.server_info(Duration::from_secs(3)).expect("authed server_info");
    assert!(authed_info.paired);

    let apps = client.app_list(Duration::from_secs(3)).expect("app_list");
    assert!(!apps.is_empty());

    let mut ri_key = [0u8; 16];
    let mut ri_iv = [0u8; 16];
    let mut id_bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut ri_key);
    rand::thread_rng().fill_bytes(&mut id_bytes);
    ri_iv[..4].copy_from_slice(&id_bytes);
    let ri_key_id = i32::from_be_bytes(id_bytes);

    let rtsp_url = client
        .start_or_resume_app(
            apps[0].id,
            authed_info.current_game,
            1920,
            1080,
            60,
            (0x3 << 16) | 2,
            &hex::encode(ri_key),
            ri_key_id,
            &launch_query_params(),
        )
        .expect("launch Desktop");

    let stop_handle = std::thread::spawn(|| {
        for _ in 0..100 {
            if telemetry_snapshot().connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(4));
        let client_snap = telemetry_snapshot();
        eprintln!("CLIENT TELEMETRY: {:?}", client_snap);
        stop_stream_session();
        client_snap
    });

    let stream_res = run_stream_session(&StreamRequest {
        address: "127.0.0.1".into(),
        app_version: authed_info.app_version,
        gfe_version: authed_info.gfe_version,
        rtsp_session_url: rtsp_url,
        server_codec_mode_support: authed_info.server_codec_mode_support,
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_kbps: 20_000,
        packet_size: 1024,
        codec: CodecChoice::H264,
        vsync: false,
        fullscreen: false,
        ri_key,
        ri_iv,
    });

    let client_snap = stop_handle.join().expect("stop thread");
    let host_snap = host.telemetry();
    eprintln!("HOST TELEMETRY: {:?}", host_snap);

    let _ = client.cancel();
    drop(host);
    let _ = std::fs::remove_dir_all(&tmp);

    assert!(stream_res.is_ok(), "stream failed: {:?}", stream_res);
    assert!(client_snap.connected, "client did not reach connected state");
    assert!(host_snap.sent_frames >= 120, "host sent too few frames: {}", host_snap.sent_frames);
    assert!(client_snap.decode_fps >= 30, "decode fps too low: {}", client_snap.decode_fps);
}

#[test]
fn end_to_end_host_pair_and_stream_1080p120_hevc() {
    let tmp = std::env::temp_dir().join(format!("lantern-e2e-120-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp state dir");
    set_state_dir_override(tmp.clone());

    if std::env::var_os("SDL_VIDEODRIVER").is_none() {
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
    }
    if std::env::var_os("SDL_AUDIODRIVER").is_none() {
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
    }

    let host = LanternHostService::start(HostOptions {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        base_port: 49989,
        synthetic: true,
        fec_percentage: 20,
        advertise_mdns: false,
        capture_source: 0,
    })
    .expect("start LanternHostService");
    host.set_pin("7373".into(), 60);

    let identity = ClientIdentity::load_or_create().expect("client identity");
    let mut client = NvHttpClient::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 49989, identity);
    let info = client.server_info(Duration::from_secs(3)).expect("server_info");
    let server_cert = pair_with_pin(&mut client, &info.app_version, "7373").expect("5-stage pair");
    client = client.with_pinned_cert(server_cert, info.https_port);
    let authed_info = client.server_info(Duration::from_secs(3)).expect("authed server_info");
    let apps = client.app_list(Duration::from_secs(3)).expect("app_list");

    let mut ri_key = [0u8; 16];
    let mut ri_iv = [0u8; 16];
    let mut id_bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut ri_key);
    rand::thread_rng().fill_bytes(&mut id_bytes);
    ri_iv[..4].copy_from_slice(&id_bytes);
    let ri_key_id = i32::from_be_bytes(id_bytes);

    let rtsp_url = client
        .start_or_resume_app(
            apps[0].id,
            authed_info.current_game,
            1920,
            1080,
            120,
            (0x3 << 16) | 2,
            &hex::encode(ri_key),
            ri_key_id,
            &launch_query_params(),
        )
        .expect("launch Desktop");

    let stop_handle = std::thread::spawn(|| {
        for _ in 0..100 {
            if telemetry_snapshot().connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(3));
        let client_snap = telemetry_snapshot();
        eprintln!("CLIENT 120FPS HEVC TELEMETRY: {:?}", client_snap);
        stop_stream_session();
        client_snap
    });

    let stream_res = run_stream_session(&StreamRequest {
        address: "127.0.0.1".into(),
        app_version: authed_info.app_version,
        gfe_version: authed_info.gfe_version,
        rtsp_session_url: rtsp_url,
        server_codec_mode_support: authed_info.server_codec_mode_support,
        width: 1920,
        height: 1080,
        fps: 120,
        bitrate_kbps: 35_000,
        packet_size: 1024,
        codec: CodecChoice::Hevc,
        vsync: false,
        fullscreen: false,
        ri_key,
        ri_iv,
    });

    let client_snap = stop_handle.join().expect("stop thread");
    let host_snap = host.telemetry();
    eprintln!("HOST 120FPS HEVC TELEMETRY: {:?}", host_snap);

    let _ = client.cancel();
    drop(host);
    let _ = std::fs::remove_dir_all(&tmp);

    assert!(stream_res.is_ok(), "120fps stream failed: {:?}", stream_res);
    assert!(client_snap.connected, "client did not reach connected state");
    assert!(host_snap.sent_frames >= 240, "host sent too few frames at 120fps: {}", host_snap.sent_frames);
    assert!(client_snap.decode_fps >= 90, "120fps decode too low: {}", client_snap.decode_fps);
}

#[test]
fn end_to_end_host_pair_and_stream_1080p180_hevc() {
    let tmp = std::env::temp_dir().join(format!("lantern-e2e-180-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp state dir");
    set_state_dir_override(tmp.clone());

    if std::env::var_os("SDL_VIDEODRIVER").is_none() {
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
    }
    if std::env::var_os("SDL_AUDIODRIVER").is_none() {
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
    }

    let host = LanternHostService::start(HostOptions {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        base_port: 50989,
        synthetic: true,
        fec_percentage: 20,
        advertise_mdns: false,
        capture_source: 0,
    })
    .expect("start LanternHostService");
    host.set_pin("8484".into(), 60);

    let identity = ClientIdentity::load_or_create().expect("client identity");
    let mut client = NvHttpClient::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50989, identity);
    let info = client.server_info(Duration::from_secs(3)).expect("server_info");
    let server_cert = pair_with_pin(&mut client, &info.app_version, "8484").expect("5-stage pair");
    client = client.with_pinned_cert(server_cert, info.https_port);
    let authed_info = client.server_info(Duration::from_secs(3)).expect("authed server_info");
    let apps = client.app_list(Duration::from_secs(3)).expect("app_list");

    let mut ri_key = [0u8; 16];
    let mut ri_iv = [0u8; 16];
    let mut id_bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut ri_key);
    rand::thread_rng().fill_bytes(&mut id_bytes);
    ri_iv[..4].copy_from_slice(&id_bytes);
    let ri_key_id = i32::from_be_bytes(id_bytes);

    let rtsp_url = client
        .start_or_resume_app(
            apps[0].id,
            authed_info.current_game,
            1920,
            1080,
            180,
            (0x3 << 16) | 2,
            &hex::encode(ri_key),
            ri_key_id,
            &launch_query_params(),
        )
        .expect("launch Desktop");

    let stop_handle = std::thread::spawn(|| {
        for _ in 0..100 {
            if telemetry_snapshot().connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(3));
        let client_snap = telemetry_snapshot();
        eprintln!("CLIENT 180FPS HEVC TELEMETRY: {:?}", client_snap);
        stop_stream_session();
        client_snap
    });

    let stream_res = run_stream_session(&StreamRequest {
        address: "127.0.0.1".into(),
        app_version: authed_info.app_version,
        gfe_version: authed_info.gfe_version,
        rtsp_session_url: rtsp_url,
        server_codec_mode_support: authed_info.server_codec_mode_support,
        width: 1920,
        height: 1080,
        fps: 180,
        bitrate_kbps: 45_000,
        packet_size: 1024,
        codec: CodecChoice::Hevc,
        vsync: false,
        fullscreen: false,
        ri_key,
        ri_iv,
    });

    let client_snap = stop_handle.join().expect("stop thread");
    let host_snap = host.telemetry();
    eprintln!("HOST 180FPS HEVC TELEMETRY: {:?}", host_snap);

    let _ = client.cancel();
    drop(host);
    let _ = std::fs::remove_dir_all(&tmp);

    assert!(stream_res.is_ok(), "180fps stream failed: {:?}", stream_res);
    assert!(client_snap.connected, "client did not reach connected state");
    assert!(host_snap.sent_frames >= 360, "host sent too few frames at 180fps: {}", host_snap.sent_frames);
    assert!(client_snap.decode_fps >= 140, "180fps decode below 2.3x target: {}", client_snap.decode_fps);
}
