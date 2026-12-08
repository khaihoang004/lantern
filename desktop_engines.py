"""Manage the Sunshine and Moonlight processes started by Lantern."""

import os
from pathlib import Path
import subprocess
import sys
from threading import Lock

from engine import resolve_engine


def state_directory():
    if sys.platform == "win32":
        base = Path(os.environ.get("LOCALAPPDATA", Path.home() / "AppData" / "Local"))
    elif sys.platform == "darwin":
        base = Path.home() / "Library" / "Application Support"
    else:
        base = Path(os.environ.get("XDG_STATE_HOME", Path.home() / ".local" / "state"))
    return base / "lantern-stream"


class DesktopEngines:
    def __init__(self, mode, binaries=None):
        self.roles = ("host", "client") if mode == "full" else (mode,) if mode in {"host", "client"} else ()
        self.binaries = binaries or {}
        self.processes = {}
        self.host_scope = None
        self.lock = Lock()

    def _executable(self, role):
        return resolve_engine(role, self.binaries.get(role))

    def status(self):
        with self.lock:
            states = {}
            for role in self.roles:
                process = self.processes.get(role)
                exit_code = process.poll() if process is not None else None
                states[role] = {
                    "available": self._executable(role) is not None,
                    "running": process is not None and exit_code is None,
                    "exitCode": exit_code,
                }
                if role == "host" and states[role]["running"]:
                    states[role]["scope"] = self.host_scope
            return states

    def start(self, role, scope="lan"):
        with self.lock:
            process = self.processes.get(role)
            if process is not None and process.poll() is None:
                return
            executable = self._executable(role)
            if executable is None:
                name = "Sunshine" if role == "host" else "Moonlight Qt"
                raise OSError(f"Chưa tìm thấy {name} trên máy này.")

            folder = state_directory()
            folder.mkdir(mode=0o700, parents=True, exist_ok=True)
            environment = dict(os.environ)
            flags = []
            cwd = executable.parent

            if role == "host":
                if sys.platform.startswith("linux"):
                    profile = folder / "host"
                    (profile / "sunshine").mkdir(mode=0o700, parents=True, exist_ok=True)
                    environment["CONFIGURATION_DIRECTORY"] = str(profile)
                    # The upstream AppImage looks for its share directory relative to AppDir.
                    if executable.parent.name == "bin":
                        appdir = executable.parent.parent.parent
                        if (appdir / "AppRun").is_file():
                            cwd = appdir
                flags.append("origin_web_ui_allowed=pc")
                if scope == "internet":
                    flags.extend(("upnp=enabled", "wan_encryption_mode=2", "lan_encryption_mode=2"))
                else:
                    flags.append("upnp=disabled")
                if scope == "local":
                    flags.append("bind_address=127.0.0.1")

            with (folder / f"{role}.log").open("wb") as log:
                self.processes[role] = subprocess.Popen(
                    [str(executable), *flags],
                    cwd=cwd, env=environment, stdin=subprocess.DEVNULL,
                    stdout=log, stderr=subprocess.STDOUT,
                )
            if role == "host":
                self.host_scope = scope

    def stop(self, role):
        with self.lock:
            process = self.processes.get(role)
            if process is None:
                return
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            del self.processes[role]
            if role == "host":
                self.host_scope = None

    def close(self):
        for role in self.roles:
            self.stop(role)
