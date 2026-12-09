#!/usr/bin/env python3
"""Generate GitHub Releases `latest.json` update manifest compatible with `lantern_app::updater`."""
import argparse
import datetime
import hashlib
import json
import os
import subprocess
import tempfile


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(65536):
            h.update(chunk)
    return h.hexdigest()


def sign_message_ed25519(priv_pem: str, msg: bytes) -> str:
    if not priv_pem.strip():
        return ""
    with tempfile.NamedTemporaryFile("w", delete=False) as kf:
        kf.write(priv_pem)
        key_path = kf.name
    with tempfile.NamedTemporaryFile("wb", delete=False) as mf:
        mf.write(msg)
        msg_path = mf.name
    try:
        proc = subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-inkey", key_path, "-rawin", "-in", msg_path],
            capture_output=True,
            check=True,
        )
        return proc.stdout.hex()
    finally:
        os.unlink(key_path)
        os.unlink(msg_path)


def infer_platform_key(filename: str) -> str | None:
    for key in ("linux-x86_64", "linux-aarch64", "windows-x86_64", "darwin-aarch64", "darwin-x86_64", "android-arm64"):
        if key in filename:
            return key
    return None


def asset_priority(filename: str) -> int:
    lower = filename.lower()
    if lower.endswith(("-setup.exe", ".exe", ".msi")):
        return 3
    if lower.endswith((".appimage", ".dmg", ".deb", ".apk")):
        return 2
    if lower.endswith((".tar.gz", ".zip")):
        return 1
    return 0


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--version", required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--artifacts-dir", required=True)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    priv_pem = os.environ.get("LANTERN_ED25519_PRIVKEY_PEM", "")
    platforms = {}
    best_priority: dict[str, int] = {}
    for name in sorted(os.listdir(args.artifacts_dir)):
        if name == "latest.json" or name.endswith((".sha256", ".sig")):
            continue
        full_path = os.path.join(args.artifacts_dir, name)
        if not os.path.isfile(full_path):
            continue
        plat = infer_platform_key(name)
        if not plat:
            continue
        prio = asset_priority(name)
        if prio <= best_priority.get(plat, -1):
            continue
        digest = sha256_file(full_path)
        url = f"https://github.com/{args.repo}/releases/download/v{args.version}/{name}"
        canonical = f"{args.version}\n{url}\n{digest}".encode("utf-8")
        sig_hex = sign_message_ed25519(priv_pem, canonical)
        platforms[plat] = {
            "url": url,
            "sha256": digest,
            "signature": sig_hex,
        }
        best_priority[plat] = prio

    manifest = {
        "version": args.version,
        "notes": f"Lantern Stream v{args.version} (Windows, Linux, Android · P2P UDP + QR)",
        "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": platforms,
    }
    with open(args.out, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2)
    print(f"Wrote {args.out} with platforms={list(platforms.keys())}")


if __name__ == "__main__":
    main()
