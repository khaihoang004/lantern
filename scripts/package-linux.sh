#!/usr/bin/env bash
set -euo pipefail

LOCAL_DEB=0
if [ "${1:-}" = "--local-deb" ]; then
  LOCAL_DEB=1
  shift
fi

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  echo "Usage: $0 [--local-deb] <version> <bin_dir> [out_dir]" >&2
  exit 2
fi

VERSION="$1"
BIN_DIR="$2"
OUT_DIR="${3:-.}"

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/lantern-pkg-XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

DIST_DIR="${STAGE_DIR}/dist"
DEB_ROOT="${STAGE_DIR}/deb-pkg"
BINS=(lantern-app lantern-host lantern lantern-coord)

mkdir -p \
  "${DEB_ROOT}/DEBIAN" \
  "${DEB_ROOT}/usr/bin" \
  "${DEB_ROOT}/usr/share/applications" \
  "${OUT_DIR}"

if [ "${LOCAL_DEB}" -eq 1 ]; then
  for b in "${BINS[@]}"; do
    cp "${BIN_DIR}/${b}" "${DEB_ROOT}/usr/bin/${b}"
    chmod 0755 "${DEB_ROOT}/usr/bin/${b}"
    if ldd "${DEB_ROOT}/usr/bin/${b}" | grep -q "not found"; then
      echo "ERROR: Unresolved shared libraries in ${DEB_ROOT}/usr/bin/${b}:" >&2
      ldd "${DEB_ROOT}/usr/bin/${b}" >&2
      exit 1
    fi
  done
else
  mkdir -p "${DIST_DIR}/lib" "${DEB_ROOT}/usr/lib/lantern-stream"
  for b in "${BINS[@]}"; do
    cp "${BIN_DIR}/${b}" "${DIST_DIR}/${b}"
    cp "${BIN_DIR}/${b}" "${DEB_ROOT}/usr/bin/${b}"
    chmod 0755 "${DIST_DIR}/${b}" "${DEB_ROOT}/usr/bin/${b}"
  done

  python3 - "${DIST_DIR}" "${DEB_ROOT}" "${BINS[@]}" <<'PY'
import collections
import os
import re
import shutil
import stat
import subprocess
import sys

dist_dir = sys.argv[1]
deb_root = sys.argv[2]
bins = [os.path.join(dist_dir, b) for b in sys.argv[3:]]
dist_lib = os.path.join(dist_dir, "lib")
deb_lib = os.path.join(deb_root, "usr", "lib", "lantern-stream")

EXCLUDE_PREFIXES = (
    "linux-vdso.so",
    "ld-linux-",
    "libc.so",
    "libm.so",
    "libmvec.so",
    "libdl.so",
    "librt.so",
    "libpthread.so",
    "libresolv.so",
    "libutil.so",
    "libnsl.so",
    "libnss_",
    "libanl.so",
    "libcrypt.so",
    "libgcc_s.so",
    "libstdc++.so",
    "libz.so",
    "libzstd.so",
    "libbz2.so",
    "liblzma.so",
    "liblz4.so",
    "libexpat.so",
    "libffi.so",
    "libpcre2-",
    "libuuid.so",
    "libmount.so",
    "libblkid.so",
    "libselinux.so",
    "libapparmor.so",
    "libcap.so",
    "libsystemd.so",
    "libudev.so",
    "libgcrypt.so",
    "libgpg-error.so",
    "libgmp.so",
    "libGL",
    "libEGL",
    "libGLES",
    "libOpenGL.so",
    "libdrm",
    "libgbm.so",
    "libva.so",
    "libva-",
    "libvdpau.so",
    "libvulkan.so",
    "libOpenCL.so",
    "libwayland-",
    "libX11",
    "libXext.so",
    "libXrender.so",
    "libXfixes.so",
    "libXrandr.so",
    "libXcursor.so",
    "libXi.so",
    "libXss.so",
    "libXau.so",
    "libXdmcp.so",
    "libxcb",
    "libxkbcommon.so",
    "libfontconfig.so",
    "libfreetype.so",
    "libpipewire-",
    "libspa-",
    "libpulse",
    "libasound.so",
    "libdbus-1.so",
    "libssl.so",
    "libcrypto.so",
    "libasyncns.so",
    "libglib-2.0.so",
    "libgobject-2.0.so",
    "libgio-2.0.so",
    "libgmodule-2.0.so",
    "libgthread-2.0.so",
    "libcairo",
    "libpango",
    "libharfbuzz.so",
    "libgdk_pixbuf",
    "libpixman-",
    "libpng16.so",
    "libfribidi.so",
    "libthai.so",
    "libdatrie.so",
    "libgraphite2.so",
    "libbrotli",
)


def is_excluded(soname: str) -> bool:
    return any(soname.startswith(prefix) for prefix in EXCLUDE_PREFIXES)


LDD_LINE_RE = re.compile(r"^\s*([^\s=>]+)\s*=>\s*(\S+)\s+\(")
NEEDED_RE = re.compile(r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]")

soname_paths: dict[str, str] = {}


def scan_ldd(elf_path: str) -> None:
    out = subprocess.check_output(["ldd", elf_path], text=True, stderr=subprocess.STDOUT)
    for line in out.splitlines():
        m = LDD_LINE_RE.match(line)
        if m:
            soname, resolved = m.group(1), m.group(2)
            if resolved != "not" and os.path.exists(resolved):
                soname_paths.setdefault(soname, os.path.realpath(resolved))


def read_needed(elf_path: str) -> list[str]:
    out = subprocess.check_output(["readelf", "-d", elf_path], text=True)
    return NEEDED_RE.findall(out)


for b in bins:
    scan_ldd(b)

queue: collections.deque[str] = collections.deque()
seen_sonames: set[str] = set()

for b in bins:
    for dep in read_needed(b):
        if dep not in seen_sonames:
            queue.append(dep)

bundled: list[str] = []

while queue:
    soname = queue.popleft()
    if soname in seen_sonames or is_excluded(soname):
        seen_sonames.add(soname)
        continue
    seen_sonames.add(soname)

    src = soname_paths.get(soname)
    if not src:
        raise RuntimeError(f"Could not resolve shared library path for DT_NEEDED '{soname}'")

    scan_ldd(src)
    for target_dir in (dist_lib, deb_lib):
        dst = os.path.join(target_dir, soname)
        shutil.copy2(src, dst)
        os.chmod(dst, stat.S_IRUSR | stat.S_IWUSR | stat.S_IRGRP | stat.S_IROTH)

    bundled.append(soname)
    for sub_dep in read_needed(src):
        if sub_dep not in seen_sonames and not is_excluded(sub_dep):
            queue.append(sub_dep)

print(f"Bundled {len(bundled)} shared libraries: {', '.join(sorted(bundled))}")
PY

  for b in "${BINS[@]}"; do
    patchelf --set-rpath '$ORIGIN/lib' "${DIST_DIR}/${b}"
    patchelf --set-rpath '$ORIGIN/../lib/lantern-stream' "${DEB_ROOT}/usr/bin/${b}"
  done

  for so in "${DIST_DIR}/lib/"*; do
    [ -f "$so" ] && patchelf --set-rpath '$ORIGIN' "$so"
  done
  for so in "${DEB_ROOT}/usr/lib/lantern-stream/"*; do
    [ -f "$so" ] && patchelf --set-rpath '$ORIGIN' "$so"
  done

  for b in "${BINS[@]}"; do
    for check_path in "${DIST_DIR}/${b}" "${DEB_ROOT}/usr/bin/${b}"; do
      if ldd "$check_path" | grep -q "not found"; then
        echo "ERROR: Unresolved shared libraries in ${check_path}:" >&2
        ldd "$check_path" >&2
        exit 1
      fi
    done
  done

  cp "${ROOT_DIR}/packaging/linux/lantern-stream.desktop" "${DIST_DIR}/"
fi

cp "${ROOT_DIR}/packaging/linux/lantern-stream.desktop" "${DEB_ROOT}/usr/share/applications/"

cat > "${DEB_ROOT}/DEBIAN/control" <<EOF
Package: lantern-stream
Version: ${VERSION}
Section: net
Priority: optional
Architecture: amd64
Depends: libc6, libstdc++6, libdbus-1-3, libpulse0
Maintainer: Lantern Stream <https://github.com/khaihoang004/lantern>
Description: Lantern Stream low-latency remote desktop, screen sharing & meeting suite
EOF

if [ "${LOCAL_DEB}" -eq 1 ]; then
  DEB_FILE="${OUT_DIR}/lantern-stream-${VERSION}-local-amd64.deb"
  dpkg-deb --build "${DEB_ROOT}" "${DEB_FILE}"
  echo "Built local Linux package:"
  ls -lh "${DEB_FILE}"
else
  ARCHIVE="${OUT_DIR}/lantern-stream-${VERSION}-linux-x86_64.tar.gz"
  DEB_FILE="${OUT_DIR}/lantern-stream-${VERSION}-linux-x86_64.deb"

  tar -czf "${ARCHIVE}" -C "${DIST_DIR}" .
  dpkg-deb --build "${DEB_ROOT}" "${DEB_FILE}"

  echo "Built Linux packages:"
  ls -lh "${ARCHIVE}" "${DEB_FILE}"
fi
