use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let ml_root = workspace_root
        .join("upstream")
        .join("moonlight-qt")
        .join("moonlight-common-c")
        .join("moonlight-common-c");

    assert!(
        ml_root.join("src").join("Limelight.h").is_file(),
        "moonlight-common-c not found at {}; run scripts/fetch-engines.sh client",
        ml_root.display()
    );

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let openssl = pkg_config::Config::new()
        .atleast_version("1.1")
        .cargo_metadata(false)
        .probe("libcrypto")
        .expect("libcrypto (OpenSSL dev headers) required");
    let avcodec = pkg_config::Config::new().cargo_metadata(false).probe("libavcodec").expect("libavcodec-dev required");
    let avutil = pkg_config::Config::new().cargo_metadata(false).probe("libavutil").expect("libavutil-dev required");
    let swscale = pkg_config::Config::new().cargo_metadata(false).probe("libswscale").expect("libswscale-dev required");
    let sdl2 = pkg_config::Config::new().cargo_metadata(false).probe("sdl2").expect("libsdl2-dev required");
    let opus = pkg_config::Config::new().cargo_metadata(false).probe("opus").expect("libopus-dev required");
    let (egl, gl, drm) = if target_os == "linux" {
        (
            Some(pkg_config::Config::new().cargo_metadata(false).probe("egl").expect("libegl-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("gl").expect("libgl-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("libdrm").expect("libdrm-dev required")),
        )
    } else {
        (None, None, None)
    };

    // 1. Compile moonlight-common-c + enet + nanors
    let mut ml_build = cc::Build::new();
    ml_build
        .std("gnu11")
        .warnings(false)
        .include(ml_root.join("src"))
        .include(ml_root.join("enet").join("include"))
        .include(ml_root.join("nanors"))
        .include(ml_root.join("nanors").join("deps"))
        .include(ml_root.join("nanors").join("deps").join("obl"))
        .includes(&openssl.include_paths)
        .define("NDEBUG", None)
        .define("HAS_SOCKLEN_T", "1");

    if target_os != "windows" {
        ml_build
            .define("HAS_FCNTL", "1")
            .define("HAS_IOCTL", "1")
            .define("HAS_POLL", "1")
            .define("HAS_GETNAMEINFO", "1")
            .define("HAS_GETADDRINFO", "1")
            .define("HAS_INET_PTON", "1")
            .define("HAS_INET_NTOP", "1")
            .define("HAS_MSGHDR_FLAGS", "1");
    } else {
        ml_build
            .define("WIN32_LEAN_AND_MEAN", None)
            .define("HAS_QOS_FLOWID", "1")
            .define("HAS_PQOS_FLOWID", "1")
            .define("HAS_GETNAMEINFO", "1")
            .define("HAS_GETADDRINFO", "1")
            .define("HAS_INET_PTON", "1")
            .define("HAS_INET_NTOP", "1");
    }

    if target_os == "linux" {
        ml_build.define("_GNU_SOURCE", None);
    }

    for entry in std::fs::read_dir(ml_root.join("src")).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().and_then(|n| n.to_str()) == Some("VideoStream.c") {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("c") {
            ml_build.file(&path);
        }
    }
    ml_build.file(manifest_dir.join("csrc").join("lantern_video_stream.c"));
    for name in [
        "callbacks.c",
        "compress.c",
        "host.c",
        "list.c",
        "packet.c",
        "peer.c",
        "protocol.c",
        "unix.c",
        "win32.c",
    ] {
        ml_build.file(ml_root.join("enet").join(name));
    }
    ml_build.file(ml_root.join("nanors").join("rs.c"));
    ml_build.file(ml_root.join("nanors").join("deps").join("obl").join("oblas_common.c"));
    ml_build.file(ml_root.join("nanors").join("deps").join("obl").join("oblas_lite.c"));
    // Configure Lantern media + SDL2/FFmpeg/Opus bridge, then compile BEFORE moonlight_common_c
    // and pkg-config libs so single-pass GNU ld resolves dependencies left-to-right.
    let mut media_build = cc::Build::new();
    media_build
        .std("gnu11")
        .include(manifest_dir.join("csrc"))
        .include(workspace_root.join("csrc"))
        .include(ml_root.join("src"))
        .includes(&avcodec.include_paths)
        .includes(&avutil.include_paths)
        .includes(&swscale.include_paths)
        .includes(&sdl2.include_paths)
        .includes(&opus.include_paths);
    if let (Some(e), Some(g), Some(d)) = (&egl, &gl, &drm) {
        media_build
            .includes(&e.include_paths)
            .includes(&g.include_paths)
            .includes(&d.include_paths);
    }
    media_build.file(manifest_dir.join("csrc").join("lantern_media.c"));
    media_build.file(manifest_dir.join("csrc").join("lantern_meeting_media.c"));
    media_build.compile("lantern_media");
    ml_build.compile("moonlight_common_c");

    pkg_config::probe_library("libavcodec").expect("libavcodec-dev required");
    pkg_config::probe_library("libavutil").expect("libavutil-dev required");
    pkg_config::probe_library("libswscale").expect("libswscale-dev required");
    pkg_config::probe_library("sdl2").expect("libsdl2-dev required");
    pkg_config::probe_library("opus").expect("libopus-dev required");
    pkg_config::Config::new()
        .atleast_version("1.1")
        .probe("libcrypto")
        .expect("libcrypto (OpenSSL dev headers) required");
    if target_os == "linux" {
        pkg_config::probe_library("egl").expect("libegl-dev required");
        pkg_config::probe_library("gl").expect("libgl-dev required");
        pkg_config::probe_library("libdrm").expect("libdrm-dev required");
    }

    if target_os == "linux" {
        println!("cargo:rustc-link-lib=dl");
    }
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=opengl32");
        println!("cargo:rustc-link-lib=ws2_32");
        println!("cargo:rustc-link-lib=winmm");
        println!("cargo:rustc-link-lib=gdi32");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=mfplat");
        println!("cargo:rustc-link-lib=mf");
        println!("cargo:rustc-link-lib=mfreadwrite");
        println!("cargo:rustc-link-lib=mfuuid");
        if target_env == "gnu" {
            println!("cargo:rustc-link-lib=pthread");
        }
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=OpenGL");
        println!("cargo:rustc-link-lib=framework=VideoToolbox");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
    println!("cargo:rerun-if-changed=../../csrc/lantern_cuda_dl.h");
    println!("cargo:rerun-if-changed=csrc/lantern_media.h");
    println!("cargo:rerun-if-changed=csrc/lantern_media.c");
    println!("cargo:rerun-if-changed=csrc/lantern_meeting_media.h");
    println!("cargo:rerun-if-changed=csrc/lantern_meeting_media.c");
}
