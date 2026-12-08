"""Supervise one native sender for the local Lantern host."""

import json
import os
import secrets
import subprocess
import sys
from threading import Lock, Thread
from time import monotonic
from urllib.parse import urlsplit


class NativeSessions:
    def __init__(self, runtime):
        self.runtime = runtime
        self.lock = Lock()
        self.active = None
        self.pair_attempts = {}

    def start(self, session_id, audio, scope):
        with self.lock:
            if self.active is not None and self.active["process"].poll() is None:
                raise OverflowError("Lantern đang chạy một phiên phát native.")
            room = self.runtime.create_room(scope, self.runtime.local_url)
            config = {
                "room": room,
                "audio": audio,
                "scope": scope,
                "synthetic": os.environ.get("LANTERN_NATIVE_TEST_SOURCE") == "1",
            }
            process = subprocess.Popen(
                [sys.executable, sys.argv[0], "--native-worker"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                text=True, encoding="utf-8",
            )
            active = {
                "id": session_id, "room": room, "process": process,
                "state": "permission", "message": "Chọn màn hình trong hộp thoại GNOME.",
            }
            if scope == "lan":
                active["pin"] = f"{secrets.randbelow(100_000_000):08d}"
                active["address"] = urlsplit(room["viewerUrl"]).netloc
                active["pinExpires"] = None
            self.active = active
            self.pair_attempts.clear()
            Thread(target=self._read, args=(active,), daemon=True).start()
            with process.stdin:
                json.dump(config, process.stdin)
            return self._status(active)

    def _read(self, active):
        process = active["process"]
        with process.stdout:
            for line in process.stdout:
                try:
                    data = json.loads(line)
                    state, message = data["state"], data["message"]
                except (ValueError, KeyError, TypeError):
                    continue
                if state not in {"ready", "connected", "error"} or not isinstance(message, str):
                    continue
                with self.lock:
                    if active["state"] != "stopped":
                        active["state"], active["message"] = state, message
                        active["metrics"] = data.get("metrics")
                        if "pin" in active and state in {"ready", "connected"} and active["pinExpires"] is None:
                            active["pinExpires"] = monotonic() + 120
        result = process.wait()
        with self.lock:
            if active["state"] not in {"stopped", "error"}:
                active["state"] = "error"
                active["message"] = f"Máy phát native đã thoát (mã {result})."
        try:
            self.runtime.store.exchange(
                active["room"]["hostToken"], "", message={"type": "end"},
            )
        except LookupError:
            pass

    def _status(self, active):
        status = {
            "id": active["id"], "state": active["state"], "message": active["message"],
            "metrics": active.get("metrics"),
        }
        if "pin" in active:
            status["pairing"] = {"address": active["address"], "pin": active["pin"]}
        else:
            status["viewerToken"] = urlsplit(active["room"]["viewerUrl"]).fragment
        return status

    def pair(self, address, pin):
        with self.lock:
            active = self.active
            now = monotonic()
            self.pair_attempts = {
                ip: attempts for ip, attempts in self.pair_attempts.items()
                if attempts[-1] > now - 60
            }
            if address not in self.pair_attempts and len(self.pair_attempts) >= 64:
                raise OverflowError("Quá nhiều yêu cầu ghép đôi. Thử lại sau một phút.")
            attempts = self.pair_attempts.setdefault(address, [])
            attempts[:] = [attempt for attempt in attempts if attempt > now - 60]
            if len(attempts) >= 8:
                raise OverflowError("Quá nhiều lần nhập mã. Thử lại sau một phút.")
            attempts.append(now)
            if (
                active is None or active["state"] not in {"ready", "connected"}
                or (active.get("pinExpires") or 0) <= now
                or not secrets.compare_digest(active.get("pin", ""), pin)
            ):
                raise LookupError("PIN không đúng hoặc phiên phát đã hết hạn.")
            return {"viewerToken": urlsplit(active["room"]["viewerUrl"]).fragment}

    def status(self, session_id):
        with self.lock:
            if self.active is None or self.active["id"] != session_id:
                raise LookupError("Phiên máy phát không tồn tại")
            return self._status(self.active)

    def stop(self, session_id=None, wait=False):
        with self.lock:
            active = self.active
            if active is None or (session_id is not None and active["id"] != session_id):
                return {"ok": True}
            active["state"] = "stopped"
            active["message"] = "Đã dừng máy phát native."
            process = active["process"]
            if process.poll() is None:
                process.terminate()
        if wait:
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        return {"ok": True}
