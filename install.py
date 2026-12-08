"""Install one Lantern Stream role with its launcher and optional client engine."""

import argparse
from hashlib import sha256
import os
import platform
from pathlib import Path
import shutil
import shlex
import subprocess
import sys
from tempfile import TemporaryDirectory
import zipapp
from zipfile import ZipFile
from urllib.request import urlopen


ROLES = {
    "full": "Đầy đủ",
    "host": "Máy phát",
    "client": "Máy nhận",
}
SOURCE_ROOT = Path(__file__).resolve().parent
MOONLIGHT_RELEASE = "https://github.com/moonlight-stream/moonlight-qt/releases/download/v6.2.0/"
MOONLIGHT_ASSETS = {
    "appimage": (
        "Moonlight-6.2.0-x86_64.AppImage",
        "787b0dcbd42ae90620e76fb8d77d7c441ba6473a91c2d7fc3a0fc2466f992437",
    ),
    "dmg": (
        "Moonlight-6.2.0.dmg",
        "43617e5210d53968fcfb4a46526d1625a9056c6fe97e731673c31193dae776fc",
    ),
    "x64": (
        "MoonlightPortable-x64-6.2.0.zip",
        "6f91d268b41ed5ca8066d9d7578dc403b8db190991ff48f00b1700465f8f7ebf",
    ),
    "arm64": (
        "MoonlightPortable-arm64-6.2.0.zip",
        "8f7f24fc0bc54871c01484387c3e480d6f21c599a86632b14dc65a8439182c6a",
    ),
}


def choose_role():
    for index, (mode, label) in enumerate(ROLES.items(), 1):
        print(f"{index}. {label} ({mode})")
    answer = input("Chọn chế độ [1]: ").strip() or "1"
    if answer not in {"1", "2", "3"}:
        raise ValueError("Chọn 1, 2 hoặc 3")
    return list(ROLES)[int(answer) - 1]


def package(mode, target, binaries):
    with TemporaryDirectory() as staging:
        build = Path(staging)
        modules = ["app.py", "engine.py", "desktop_engines.py", "signal_store.py", "native_session.py"]
        if mode != "client":
            modules.extend(["linux_capture.py", "native_sender.py"])
        for name in modules:
            shutil.copy2(SOURCE_ROOT / name, build)
        shutil.copytree(SOURCE_ROOT / "web", build / "web", ignore=shutil.ignore_patterns("__pycache__"))
        (build / "__main__.py").write_text(
            f"from app import main\nmain(default_mode={mode!r}, installed_engines={binaries!r})\n", encoding="utf-8"
        )
        zipapp.create_archive(build, target, interpreter="/usr/bin/env python3", compressed=True)


def desktop_entry(executable, mode):
    escaped = str(executable).replace("\\", "\\\\").replace('"', '\\"').replace("`", "\\`").replace("$", "\\$").replace("%", "%%")
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        f"Name=Lantern Stream · {ROLES[mode]}\n"
        f'Exec="{escaped}" --open\n'
        "Icon=video-display\n"
        "Terminal=false\n"
        "Categories=Network;AudioVideo;\n"
    )


def matches_checksum(path, checksum):
    digest = sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest() == checksum

def download_moonlight(target, checksum):
    print("Đang tải Moonlight Qt từ GitHub…", flush=True)
    with urlopen(MOONLIGHT_RELEASE + target.name, timeout=30) as response, target.open("wb") as output:
        shutil.copyfileobj(response, output)
    if not matches_checksum(target, checksum):
        raise ValueError("Checksum Moonlight Qt không khớp.")


def install_linux_moonlight(directory):
    name, checksum = MOONLIGHT_ASSETS["appimage"]
    image = directory / name
    if not image.is_file() or not matches_checksum(image, checksum):
        with TemporaryDirectory(dir=directory) as temporary:
            candidate = Path(temporary) / name
            download_moonlight(candidate, checksum)
            candidate.chmod(0o755)
            os.replace(candidate, image)

    launcher = directory / "moonlight"
    launcher.write_text(
        "#!/bin/sh\nAPPIMAGE_EXTRACT_AND_RUN=1 exec " + shlex.quote(str(image)) + ' "$@"\n',
        encoding="utf-8",
    )
    launcher.chmod(0o755)
    return str(launcher)


def install_desktop_moonlight(directory, kind):
    name, checksum = MOONLIGHT_ASSETS[kind]
    destination = directory / Path(name).stem
    relative = Path("Moonlight.app/Contents/MacOS/Moonlight" if kind == "dmg" else "Moonlight.exe")
    executable = destination / relative
    if executable.is_file():
        return str(executable)
    with TemporaryDirectory(dir=directory) as temporary:
        root = Path(temporary)
        archive = root / name
        download_moonlight(archive, checksum)
        staging = root / "engine"
        staging.mkdir()
        if kind == "dmg":
            mount = root / "volume"
            mount.mkdir()
            subprocess.run(
                ["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", str(mount), str(archive)],
                check=True,
            )
            try:
                subprocess.run(["ditto", str(mount / "Moonlight.app"), str(staging / "Moonlight.app")], check=True)
            finally:
                subprocess.run(["hdiutil", "detach", str(mount)], check=True)
        else:
            with ZipFile(archive) as package:
                package.extractall(staging)
        if not (staging / relative).is_file():
            raise ValueError(f"Không tìm thấy {relative} trong gói Moonlight Qt.")
        try:
            staging.rename(destination)
        except OSError:
            if not executable.is_file():
                raise
    return str(executable)


def install_moonlight(prefix):
    directory = prefix / "lib" / "lantern-stream" / "moonlight"
    directory.mkdir(parents=True, exist_ok=True)
    machine = platform.machine().lower()
    if sys.platform == "darwin":
        return install_desktop_moonlight(directory, "dmg")
    if sys.platform == "win32":
        if machine in {"arm64", "aarch64"}:
            return install_desktop_moonlight(directory, "arm64")
        if machine in {"amd64", "x86_64"}:
            return install_desktop_moonlight(directory, "x64")
    if sys.platform.startswith("linux") and machine in {"x86_64", "amd64"}:
        return install_linux_moonlight(directory)
    raise ValueError("Tải tự động hỗ trợ Linux x86_64, Windows x64/ARM64 và macOS. Có thể chỉ định --moonlight.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=ROLES, help="full, host, or client")
    parser.add_argument("--prefix", type=Path)
    parser.add_argument("--sunshine", type=Path, help="Register an existing Sunshine executable")
    client_engine = parser.add_mutually_exclusive_group()
    client_engine.add_argument("--moonlight", type=Path, help="Register an existing Moonlight Qt executable")
    client_engine.add_argument("--download-moonlight", action="store_true", help="Install Moonlight Qt for this platform")
    args = parser.parse_args()
    try:
        mode = args.mode or choose_role()
    except (ValueError, EOFError) as error:
        parser.error(str(error) or "Use --mode when installing without a terminal")

    binaries = {}
    for role, option in (("host", args.sunshine), ("client", args.moonlight)):
        if option is not None:
            path = option.expanduser().resolve()
            if mode not in {"full", role} or not path.is_file():
                parser.error(f"Invalid engine path for {role}: {path}")
            binaries[role] = str(path)
    if sys.platform == "win32":
        default_prefix = Path(os.environ.get("LOCALAPPDATA", Path.home())) / "Lantern Stream"
    elif sys.platform == "darwin":
        default_prefix = Path.home() / "Library" / "Application Support" / "Lantern Stream"
    else:
        default_prefix = Path.home() / ".local"
    prefix = (args.prefix or default_prefix).expanduser().resolve()
    if args.download_moonlight:
        if mode == "host":
            parser.error("--download-moonlight requires client or full mode")
        try:
            binaries["client"] = install_moonlight(prefix)
        except (ValueError, OSError, subprocess.CalledProcessError) as error:
            parser.error(str(error))
    bin_dir = prefix / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    name = "lantern-stream.pyz" if sys.platform in {"win32", "darwin"} else "lantern-stream"
    executable = bin_dir / name
    with TemporaryDirectory(dir=bin_dir) as temporary:
        candidate = Path(temporary) / executable.name
        package(mode, candidate, binaries)
        os.replace(candidate, executable)

    if sys.platform == "win32":
        launcher = bin_dir / "Lantern Stream.cmd"
        launcher.write_text('@echo off\npy -3 "%~dp0lantern-stream.pyz" --open\n', encoding="utf-8")
    elif sys.platform == "darwin":
        launcher = bin_dir / "Lantern Stream.command"
        command = shlex.quote(str(executable))
        launcher.write_text(f"#!/bin/sh\nexec /usr/bin/env python3 {command} --open\n", encoding="utf-8")
        launcher.chmod(0o755)
    else:
        desktop_dir = prefix / "share" / "applications"
        desktop_dir.mkdir(parents=True, exist_ok=True)
        launcher = desktop_dir / "lantern-stream.desktop"
        launcher.write_text(desktop_entry(executable, mode), encoding="utf-8")

    print(f"Đã cài {ROLES[mode]} tại {executable}")
    print(f"Launcher: {launcher}")

if __name__ == "__main__":
    main()
