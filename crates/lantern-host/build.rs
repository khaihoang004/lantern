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
        ml_root.join("src").join("Rtsp.h").is_file(),
        "moonlight-common-c not found at {}",
        ml_root.display()
    );

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    let openssl = pkg_config::Config::new()
        .atleast_version("1.1")
        .cargo_metadata(false)
        .probe("libcrypto")
        .expect("libcrypto required");
    let avcodec = pkg_config::Config::new().cargo_metadata(false).probe("libavcodec").expect("libavcodec-dev required");
    let avutil = pkg_config::Config::new().cargo_metadata(false).probe("libavutil").expect("libavutil-dev required");
    let swscale = pkg_config::Config::new().cargo_metadata(false).probe("libswscale").expect("libswscale-dev required");
    let opus = pkg_config::Config::new().cargo_metadata(false).probe("opus").expect("libopus-dev required");
    let (pipewire, dbus, pulse, egl, gles, gbm, drm) = if target_os == "linux" {
        (
            Some(pkg_config::Config::new().cargo_metadata(false).probe("libpipewire-0.3").expect("libpipewire-0.3-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("dbus-1").expect("libdbus-1-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("libpulse-simple").expect("libpulse-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("egl").expect("libegl-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("glesv2").expect("libgles2-mesa-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("gbm").expect("libgbm-dev required")),
            Some(pkg_config::Config::new().cargo_metadata(false).probe("libdrm").expect("libdrm-dev required")),
        )
    } else {
        (None, None, None, None, None, None, None)
    };

    // 1. Compile RTSP parser, ENet, and nanors FEC from upstream moonlight-common-c
    let mut proto_build = cc::Build::new();
    proto_build
        .std("gnu11")
        .warnings(false)
        .include(ml_root.join("src"))
        .include(ml_root.join("enet").join("include"))
        .include(ml_root.join("nanors"))
        .include(ml_root.join("nanors").join("deps"))
        .include(ml_root.join("nanors").join("deps").join("obl"))
        .define("NDEBUG", None)
        .define("HAS_SOCKLEN_T", "1");
    if target_os != "windows" {
        proto_build
            .define("HAS_FCNTL", "1")
            .define("HAS_IOCTL", "1")
            .define("HAS_POLL", "1")
            .define("HAS_GETNAMEINFO", "1")
            .define("HAS_GETADDRINFO", "1")
            .define("HAS_INET_PTON", "1")
            .define("HAS_INET_NTOP", "1")
            .define("HAS_MSGHDR_FLAGS", "1");
    } else {
        proto_build
            .define("WIN32_LEAN_AND_MEAN", None)
            .define("HAS_QOS_FLOWID", "1")
            .define("HAS_PQOS_FLOWID", "1")
            .define("HAS_GETNAMEINFO", "1")
            .define("HAS_GETADDRINFO", "1")
            .define("HAS_INET_PTON", "1")
            .define("HAS_INET_NTOP", "1");
    }

    proto_build.file(ml_root.join("src").join("RtspParser.c"));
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
        proto_build.file(ml_root.join("enet").join(name));
    }
    proto_build.file(ml_root.join("nanors").join("rs.c"));
    proto_build.file(ml_root.join("nanors").join("deps").join("obl").join("oblas_common.c"));
    proto_build.file(ml_root.join("nanors").join("deps").join("obl").join("oblas_lite.c"));
    // Configure Lantern Host media engine, then compile BEFORE lantern_host_proto
    // and pkg-config libs so single-pass GNU ld resolves dependencies left-to-right.
    let mut host_build = cc::Build::new();
    host_build
        .std("gnu11")
        .include(manifest_dir.join("csrc"))
        .include(workspace_root.join("csrc"))
        .include(ml_root.join("src"))
        .include(ml_root.join("enet").join("include"))
        .include(ml_root.join("nanors"))
        .include(ml_root.join("nanors").join("deps"))
        .include(ml_root.join("nanors").join("deps").join("obl"))
        .includes(&openssl.include_paths)
        .includes(&avcodec.include_paths)
        .includes(&avutil.include_paths)
        .includes(&swscale.include_paths)
        .includes(&opus.include_paths);
    if target_os == "linux" {
        if let (Some(pw), Some(db), Some(pa), Some(eg), Some(gl), Some(gb), Some(dr)) =
            (&pipewire, &dbus, &pulse, &egl, &gles, &gbm, &drm)
        {
            host_build
                .includes(&pw.include_paths)
                .includes(&db.include_paths)
                .includes(&pa.include_paths)
                .includes(&eg.include_paths)
                .includes(&gl.include_paths)
                .includes(&gb.include_paths)
                .includes(&dr.include_paths);
        }
        host_build.file(manifest_dir.join("csrc").join("lantern_host_media.c"));
    } else if target_os == "windows" {
        host_build.define("LANTERN_HAS_WIN_DXGI", "1");
        host_build.file(manifest_dir.join("csrc").join("lantern_host_media_win.c"));
    } else {
        host_build.file(manifest_dir.join("csrc").join("lantern_host_media.c"));
    }
    host_build.compile("lantern_host_media");
    proto_build.compile("lantern_host_proto");

    pkg_config::probe_library("libavcodec").expect("libavcodec-dev required");
    pkg_config::probe_library("libavutil").expect("libavutil-dev required");
    pkg_config::probe_library("libswscale").expect("libswscale-dev required");
    pkg_config::probe_library("opus").expect("libopus-dev required");
    pkg_config::Config::new()
        .atleast_version("1.1")
        .probe("libcrypto")
        .expect("libcrypto required");
    if target_os == "linux" {
        pkg_config::probe_library("libpipewire-0.3").expect("libpipewire-0.3-dev required");
        pkg_config::probe_library("dbus-1").expect("libdbus-1-dev required");
        pkg_config::probe_library("libpulse-simple").expect("libpulse-dev required");
        pkg_config::probe_library("egl").expect("libegl-dev required");
        pkg_config::probe_library("glesv2").expect("libgles2-mesa-dev required");
        pkg_config::probe_library("gbm").expect("libgbm-dev required");
        pkg_config::probe_library("libdrm").expect("libdrm-dev required");
    }

    if target_os != "windows" {
        println!("cargo:rustc-link-lib=m");
        println!("cargo:rustc-link-lib=pthread");
    }
    if target_os == "linux" {
        println!("cargo:rustc-link-lib=dl");
    }
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=d3d11");
        println!("cargo:rustc-link-lib=dxgi");
        println!("cargo:rustc-link-lib=gdi32");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=dwmapi");
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=uuid");
        println!("cargo:rustc-link-lib=ws2_32");
        println!("cargo:rustc-link-lib=winmm");
        if target_env == "gnu" {
            println!("cargo:rustc-link-lib=pthread");
        }
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=VideoToolbox");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
    println!("cargo:rerun-if-changed=../../csrc/lantern_cuda_dl.h");
    println!("cargo:rerun-if-changed=csrc/lantern_host_media.h");
    println!("cargo:rerun-if-changed=csrc/lantern_host_media.c");
    println!("cargo:rerun-if-changed=csrc/lantern_host_pw_capture.inc");
    println!("cargo:rerun-if-changed=csrc/lantern_host_cuda_egl.inc");
    println!("cargo:rerun-if-changed=csrc/lantern_host_vaapi_egl.inc");
    println!("cargo:rerun-if-changed=csrc/lantern_host_selftests.inc");
    println!("cargo:rerun-if-changed=csrc/lantern_host_media_win.c");
}
