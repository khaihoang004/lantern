"""Build the cross-platform Lantern receiver installer ZIP."""

import argparse
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]
MODULES = ("app.py", "install.py", "engine.py", "desktop_engines.py", "signal_store.py", "native_session.py")
POSIX_LAUNCHER = (
    '#!/bin/sh\ncd "$(dirname "$0")" || exit 1\n'
    'exec python3 install.py --mode client --download-moonlight "$@"\n'
)
LAUNCHERS = {
    "install-receiver-linux.sh": POSIX_LAUNCHER,
    "Install Lantern Receiver.command": POSIX_LAUNCHER,
    "Install Lantern Receiver.cmd": (
        '@echo off\r\n'
        'py -3 "%~dp0install.py" --mode client --download-moonlight %*\r\n'
        'set "LANTERN_INSTALL_STATUS=%ERRORLEVEL%"\r\n'
        'pause\r\n'
        'exit /b %LANTERN_INSTALL_STATUS%\r\n'
    ),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    output = parser.parse_args().output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    sources = [ROOT / module for module in MODULES]
    sources.extend(sorted(path for path in (ROOT / "web").iterdir() if path.is_file()))
    with TemporaryDirectory(dir=output.parent) as temporary:
        candidate = Path(temporary) / output.name
        with ZipFile(candidate, "w", compression=ZIP_DEFLATED) as package:
            for path in sources:
                package.write(path, "Lantern-Receiver/" + path.relative_to(ROOT).as_posix())
            for name, launcher in LAUNCHERS.items():
                entry = ZipInfo("Lantern-Receiver/" + name)
                entry.create_system = 3
                entry.external_attr = 0o100755 << 16
                package.writestr(entry, launcher, compress_type=ZIP_DEFLATED)
        candidate.replace(output)
    print(output)


if __name__ == "__main__":
    main()
