"""Launch Lantern's upstream desktop streaming engines."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys


ENGINES = {
    "host": ("sunshine", "LANTERN_HOST_ENGINE"),
    "client": ("moonlight", "LANTERN_CLIENT_ENGINE"),
}


def resolve_engine(role, binary=None):
    name, variable = ENGINES[role]
    configured = binary or os.environ.get(variable)
    if configured:
        candidate = Path(configured).expanduser().resolve()
        return candidate if candidate.is_file() else None

    discovered = shutil.which(name)
    if discovered:
        return Path(discovered).resolve()

    if sys.platform == "win32":
        program_files = Path(os.environ.get("ProgramFiles", r"C:\Program Files"))
        candidates = {
            "host": [program_files / "Sunshine" / "sunshine.exe"],
            "client": [program_files / "Moonlight Game Streaming Project" / "Moonlight" / "Moonlight.exe"],
        }
    elif sys.platform == "darwin":
        candidates = {
            "host": [Path("/Applications/Sunshine.app/Contents/MacOS/sunshine")],
            "client": [Path("/Applications/Moonlight.app/Contents/MacOS/Moonlight")],
        }
    else:
        return None
    return next((path for path in candidates[role] if path.is_file()), None)


def main(argv=None, allowed_roles=tuple(ENGINES), configured_engines=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, help="Path to the engine executable")
    parser.add_argument("role", choices=allowed_roles)
    parser.add_argument("engine_args", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)

    name, environment = ENGINES[args.role]
    executable = resolve_engine(args.role, args.binary or (configured_engines or {}).get(args.role))
    if executable is None:
        parser.error(f"Set {environment} or pass --binary with the path to {name}")
    flags = args.engine_args[1:] if args.engine_args[:1] == ["--"] else args.engine_args
    try:
        return subprocess.call([str(executable), *flags])
    except OSError as error:
        parser.exit(1, f"Unable to start {name}: {error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
