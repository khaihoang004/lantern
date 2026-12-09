#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export JAVA_HOME="${JAVA_HOME:-/home/kah/Android/jdk-17}"
export ANDROID_HOME="${ANDROID_HOME:-/home/kah/Android/Sdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-${ANDROID_HOME}/ndk/27.2.12479018}"

TOOLCHAIN="${ANDROID_NDK_HOME}/toolchains/llvm/prebuilt/linux-x86_64/bin"
export CC_aarch64_linux_android="${TOOLCHAIN}/aarch64-linux-android26-clang"
export CXX_aarch64_linux_android="${TOOLCHAIN}/aarch64-linux-android26-clang++"
export AR_aarch64_linux_android="${TOOLCHAIN}/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="${TOOLCHAIN}/aarch64-linux-android26-clang"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384"
export PATH="${JAVA_HOME}/bin:${ANDROID_HOME}/platform-tools:${PATH}"

echo "[1/3] Cross-compiling liblantern_mobile.so (aarch64-linux-android)..."
/home/kah/.cargo/bin/cargo build \
  --manifest-path "${ROOT_DIR}/crates/lantern-mobile/Cargo.toml" \
  --target aarch64-linux-android \
  --release

JNI_OUT="${ROOT_DIR}/android/app/src/main/jniLibs/arm64-v8a"
mkdir -p "${JNI_OUT}"
cp "${ROOT_DIR}/crates/lantern-mobile/target/aarch64-linux-android/release/liblantern_mobile.so" "${JNI_OUT}/liblantern_mobile.so"
file "${JNI_OUT}/liblantern_mobile.so"
if readelf -lW "${JNI_OUT}/liblantern_mobile.so" | grep "LOAD" | grep -q "0x1000$"; then
  echo "ERROR: liblantern_mobile.so still has 4KB LOAD alignment (0x1000)" >&2
  exit 1
fi

echo "[2/3] Building Android APK (arm64-v8a release)..."
if [ -x "/home/kah/Android/gradle-8.9/bin/gradle" ]; then
  (cd "${ROOT_DIR}/android" && /home/kah/Android/gradle-8.9/bin/gradle assembleRelease --no-daemon)
else
  (cd "${ROOT_DIR}/android" && ./gradlew assembleRelease --no-daemon)
fi

APK_OUT="${ROOT_DIR}/target/lantern-stream-android-arm64.apk"
mkdir -p "${ROOT_DIR}/target"
cp "${ROOT_DIR}/android/app/build/outputs/apk/release/app-release.apk" "${APK_OUT}"

echo "[3/3] Built Android APK:"
ls -lh "${APK_OUT}"
