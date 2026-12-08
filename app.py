"""Run Lantern Stream's local console, LAN viewer and optional HTTPS relay."""

import argparse
from ipaddress import IPv4Address
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from importlib.resources import files
import json
import os
import re
import sys
import secrets
import socket
from threading import Lock, Thread, Timer
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen
import webbrowser

from desktop_engines import DesktopEngines
from native_session import NativeSessions
from signal_store import SignalStore


LOCALHOST = "127.0.0.1"
PORT = 4173
ASSETS = {
    "/": ("index.html", "text/html; charset=utf-8"),
    "/browser": ("index.html", "text/html; charset=utf-8"),
    "/desktop.js": ("desktop.js", "text/javascript; charset=utf-8"),
    "/watch": ("index.html", "text/html; charset=utf-8"),
    "/connect": ("index.html", "text/html; charset=utf-8"),
    "/styles.css": ("styles.css", "text/css; charset=utf-8"),
    "/app.js": ("app.js", "text/javascript; charset=utf-8"),
    "/transport.js": ("transport.js", "text/javascript; charset=utf-8"),
}


def lan_address():
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as route:
        try:
            route.connect(("192.0.2.1", 9))
            address = route.getsockname()[0]
            return address if not address.startswith("127.") else None
        except OSError:
            return None


class Runtime:
    def __init__(self, mode, port, relay, relay_key, ice_servers, publisher_port, binaries=None):
        self.mode = mode
        self.port = port
        self.relay = relay
        self.relay_key = relay_key
        self.ice_servers = ice_servers
        self.store = SignalStore()
        self.native = NativeSessions(self)
        self.desktop = DesktopEngines(mode, binaries)
        self.lan = None
        self.lock = Lock()
        self.local_url = f"http://{LOCALHOST}:{port}"
        self.publisher_origin = f"http://{LOCALHOST}:{publisher_port}"

    def start_lan(self):
        with self.lock:
            if self.lan is None:
                address = lan_address()
                if address is None:
                    raise OSError("Không tìm thấy địa chỉ IPv4 của mạng LAN")
                origin = f"http://{address}:{self.port}"
                handler = partial(Handler, runtime=self, origin=origin, audience="lan")
                self.lan = ThreadingHTTPServer((address, self.port), handler)
                Thread(target=self.lan.serve_forever, daemon=True).start()
            return f"http://{self.lan.server_address[0]}:{self.port}"

    def create_room(self, scope, origin, waiting=False):
        if scope == "internet":
            if not self.relay or not self.relay_key:
                raise ValueError("Chưa có máy chủ Internet")
            request = Request(
                self.relay + "/api/room",
                data=json.dumps({"waiting": waiting}).encode(),
                headers={"Content-Type": "application/json", "Authorization": f"Bearer {self.relay_key}"},
            )
            try:
                with urlopen(request, timeout=6) as response:
                    return json.load(response)
            except (HTTPError, URLError, TimeoutError) as error:
                raise OSError("Không tạo được phiên trên máy chủ Internet") from error

        viewer_origin = self.start_lan() if scope == "lan" else origin
        ice_servers = self.ice_servers if self.mode == "relay" else []
        room = self.store.create(ice_servers, waiting)
        return {
            "hostToken": room.host_token,
            "viewerUrl": viewer_origin + "/watch#" + room.viewer_token,
            "origin": origin,
            "iceServers": ice_servers,
        }


class Handler(BaseHTTPRequestHandler):
    def __init__(self, *args, runtime, origin, audience, **kwargs):
        self.runtime = runtime
        self.origin = origin
        self.audience = audience
        super().__init__(*args, **kwargs)

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        if not self._valid_host():
            return
        path = urlsplit(self.path).path
        if path == "/api/desktop":
            if self.audience != "local":
                self.send_error(404)
                return
            self._json(self.runtime.desktop.status())
            return
        if path == "/" and self.audience == "local":
            self._respond(files("web").joinpath("desktop.html").read_bytes(), "text/html; charset=utf-8")
            return
        if path == "/api/options":
            mode = self.runtime.mode if self.audience == "local" else "viewer"
            self._json({
                "mode": mode, "internet": bool(self.runtime.relay),
                "native": mode in {"full", "host"} and sys.platform.startswith("linux"),
            })
            return
        asset = ASSETS.get(path)
        if asset is None:
            self.send_error(404)
            return
        name, media_type = asset
        self._respond(files("web").joinpath(name).read_bytes(), media_type)

    def do_OPTIONS(self):
        if not self._valid_host():
            return
        if self.audience != "relay" or self.headers.get("Origin") != self.runtime.publisher_origin:
            self.send_error(403)
            return
        self.send_response(204)
        self.send_header("Access-Control-Allow-Origin", self.runtime.publisher_origin)
        self.send_header("Access-Control-Allow-Methods", "POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type")
        self.send_header("Vary", "Origin")
        self.end_headers()

    def do_POST(self):
        if not self._valid_host():
            return
        if (
            self.audience == "local" and self.runtime.mode == "client"
            and urlsplit(self.path).path != "/api/desktop"
        ):
            self._json({"error": "Máy này chỉ nhận stream"}, 403)
            return
        origin = self.headers.get("Origin")
        allowed = {self.origin}
        if self.audience == "relay":
            allowed.add(self.runtime.publisher_origin)
        path = urlsplit(self.path).path
        relay_admin = self.audience == "relay" and path == "/api/room" and origin is None
        if origin not in allowed and not relay_admin:
            self._json({"error": "Nguồn yêu cầu không hợp lệ"}, 403)
            return
        if self.headers.get_content_type() != "application/json":
            self._json({"error": "Cần dữ liệu JSON"}, 415)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 65536:
                raise ValueError("Kích thước yêu cầu không hợp lệ")
            data = json.loads(self.rfile.read(size))
            if not isinstance(data, dict):
                raise ValueError("Dữ liệu không hợp lệ")
            if path == "/api/desktop":
                self._control_desktop(data)
            elif path == "/api/room":
                self._create(data)
            elif path.startswith("/api/native/"):
                self._handle_native(path, data)
            elif path in {"/api/send", "/api/poll"}:
                self._signal(path, data)
            else:
                self._json({"error": "Không tìm thấy"}, 404)
        except (ValueError, KeyError, TypeError, UnicodeError):
            self._json({"error": "Dữ liệu kết nối không hợp lệ"}, 400)
        except LookupError:
            self._json({"error": "Phiên phát đã hết hạn hoặc link không hợp lệ"}, 404)
        except OverflowError as error:
            self._json({"error": str(error)}, 503)
        except OSError as error:
            self._json({"error": str(error)}, 502)

    def _control_desktop(self, data):
        desktop = self.runtime.desktop
        role, action = data.get("role"), data.get("action")
        if self.audience != "local" or role not in desktop.roles:
            self._json({"error": "Vai trò này không khả dụng"}, 403)
            return
        if action == "start":
            scope = data.get("scope", "lan")
            if scope not in ("local", "lan", "internet"):
                raise ValueError("Phạm vi không hợp lệ")
            desktop.start(role, scope)
        elif action == "stop":
            desktop.stop(role)
        elif action == "public-address" and role == "host":
            if desktop.status()["host"].get("scope") != "internet":
                self._json({"error": "Hãy bật Máy phát ở chế độ Internet trước"}, 409)
                return
            try:
                with urlopen("https://api.ipify.org/", timeout=5) as response:
                    address = IPv4Address(response.read(64).decode("ascii").strip())
                if not address.is_global or address.is_multicast:
                    raise ValueError("Expected public IPv4")
            except (OSError, ValueError) as error:
                raise OSError("Không lấy được IPv4 công khai từ ipify.") from error
            self._json({"address": str(address)})
            return
        else:
            raise ValueError("Lệnh engine không hợp lệ")
        self._json(desktop.status())

    def _handle_native(self, path, data):
        if path == "/api/native/pair":
            if self.audience != "lan":
                self._json({"error": "Ghép đôi chỉ dùng địa chỉ LAN của Máy phát"}, 403)
                return
            pin = data.get("pin")
            if not isinstance(pin, str) or not re.fullmatch(r"[0-9]{8}", pin):
                self._json({"error": "Nhập PIN gồm 8 chữ số"}, 400)
                return
            try:
                self._json(self.runtime.native.pair(self.client_address[0], pin))
            except LookupError as error:
                self._json({"error": str(error)}, 404)
            return
        if self.audience != "local" or self.runtime.mode not in {"host", "full"}:
            self._json({"error": "Máy phát native chỉ nhận lệnh cục bộ"}, 403)
            return
        session_id = data.get("id")
        if not isinstance(session_id, str) or not re.fullmatch(r"[a-f0-9-]{36}", session_id):
            raise ValueError("Phiên native không hợp lệ")
        if path == "/api/native/start":
            audio = data.get("audio")
            if audio not in {"display", "mic", "none"}:
                raise ValueError("Nguồn âm thanh không hợp lệ")
            scope = data.get("scope", "local")
            if scope not in {"local", "lan"}:
                raise ValueError("Phạm vi native không hợp lệ")
            self._json(self.runtime.native.start(session_id, audio, scope))
        elif path == "/api/native/status":
            self._json(self.runtime.native.status(session_id))
        elif path == "/api/native/stop":
            self._json(self.runtime.native.stop(session_id))
        else:
            self._json({"error": "Không tìm thấy"}, 404)

    def _create(self, data):
        if self.audience == "relay":
            expected = "Bearer " + self.runtime.relay_key
            if not secrets.compare_digest(self.headers.get("Authorization", "").encode(), expected.encode()):
                self._json({"error": "Máy phát chưa được cấp quyền"}, 403)
                return
            self._json(self.runtime.create_room("local", self.origin, data.get("waiting") is True))
            return
        if self.audience != "local" or self.runtime.mode == "client":
            self._json({"error": "Máy này chỉ nhận stream"}, 403)
            return
        scope = data.get("scope", "local")
        if scope not in {"local", "lan", "internet"}:
            raise ValueError("Phạm vi phát không hợp lệ")
        self._json(self.runtime.create_room(scope, self.origin, data.get("waiting") is True))

    def _signal(self, path, data):
        token = data["token"]
        viewer_id = data.get("viewerId", "")
        if (
            not isinstance(token, str) or not 40 <= len(token) <= 48 or not token.isascii()
            or not isinstance(viewer_id, str) or len(viewer_id) > 32
        ):
            raise ValueError("Phiên không hợp lệ")
        cursor = data.get("cursor", 0) if path == "/api/poll" else None
        message = data.get("message") if path == "/api/send" else None
        if cursor is not None and (not isinstance(cursor, int) or cursor < 0):
            raise ValueError("Vị trí không hợp lệ")
        if path == "/api/send" and not isinstance(message, dict):
            raise ValueError("Tín hiệu không hợp lệ")
        self._json(self.runtime.store.exchange(token, viewer_id, cursor, message, self.audience == "lan"))

    def _valid_host(self):
        if self.headers.get("Host") == urlsplit(self.origin).netloc:
            return True
        self.send_error(403, "Open Lantern Stream using its displayed address")
        return False

    def _json(self, data, status=200):
        self._respond(json.dumps(data, ensure_ascii=False).encode(), "application/json", status)

    def _respond(self, body, media_type, status=200):
        self.send_response(status)
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header(
            "Content-Security-Policy",
            "default-src 'self'; connect-src 'self' https:; frame-ancestors 'none'; object-src 'none'",
        )
        if self.audience == "relay" and self.headers.get("Origin") == self.runtime.publisher_origin:
            self.send_header("Access-Control-Allow-Origin", self.runtime.publisher_origin)
            self.send_header("Vary", "Origin")
        self.end_headers()
        if self.command != "HEAD":
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

    def log_message(self, format, *args):
        if self.command not in {"POST", "OPTIONS"}:
            super().log_message(format, *args)


def parse_origin(value):
    url = urlsplit(value)
    if url.scheme != "https" or not url.hostname or url.username or url.password or url.path not in {"", "/"} or url.query or url.fragment:
        raise ValueError("Máy chủ Internet cần một địa chỉ HTTPS, không có đường dẫn")
    return f"https://{url.netloc}"


def main(default_mode=None, installed_engines=None):
    if sys.argv[1:2] == ["engine"]:
        from engine import main as launch_engine

        roles = (default_mode,) if default_mode in {"host", "client"} else ("host", "client")
        raise SystemExit(launch_engine(sys.argv[2:], roles, installed_engines))
    if sys.argv[1:] == ["--native-worker"] and default_mode != "client":
        try:
            from native_sender import worker_main
        except (ImportError, ValueError) as error:
            print(json.dumps({"state": "error", "message": f"Thiếu Python GI hoặc plugin WebRTC: {error}"}), flush=True)
            raise SystemExit(1)
        raise SystemExit(worker_main())
    parser = argparse.ArgumentParser(description=__doc__)
    if default_mode is None:
        parser.add_argument("--mode", choices=("full", "host", "client", "relay"), default="full")
    else:
        parser.set_defaults(mode=default_mode)
        if default_mode != "client":
            parser.add_argument("--relay-server", action="store_true", help="Serve an Internet signaling relay")
    parser.add_argument("--sunshine", help="Path to the Sunshine executable")
    parser.add_argument("--moonlight", help="Path to the Moonlight Qt executable")
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--open", action="store_true", help="Open the interface in the browser")
    parser.add_argument("--publisher-port", type=int, default=PORT, help="Local publisher port allowed by the relay")
    parser.add_argument("--relay", default=os.environ.get("LANTERN_RELAY"), help="Public HTTPS URL for Internet sharing")
    parser.add_argument("--public-origin", default=os.environ.get("LANTERN_PUBLIC_ORIGIN"))
    args = parser.parse_args()
    if getattr(args, "relay_server", False):
        args.mode = "relay"
    if not (1 <= args.port <= 65535 and 1 <= args.publisher_port <= 65535):
        parser.error("Port must be between 1 and 65535")

    key = os.environ.get("LANTERN_RELAY_KEY")
    ice = []
    try:
        relay = parse_origin(args.relay) if args.relay else None
        if args.mode == "relay":
            if not args.public_origin or not key or len(key) < 24:
                parser.error("Relay requires --public-origin and LANTERN_RELAY_KEY (at least 24 characters)")
            origin = parse_origin(args.public_origin)
            ice = json.loads(os.environ.get("LANTERN_ICE_SERVERS", "[]"))
            if not isinstance(ice, list) or not all(isinstance(server, dict) and "urls" in server for server in ice):
                parser.error("LANTERN_ICE_SERVERS must be a JSON list of RTCIceServer objects")
    except ValueError as error:
        parser.error(str(error))

    binaries = dict(installed_engines or {})
    binaries.update({role: path for role, path in (
        ("host", args.sunshine), ("client", args.moonlight),
    ) if path})
    app = Runtime(args.mode, args.port, relay if key else None, key, ice, args.publisher_port, binaries)
    audience = "relay" if args.mode == "relay" else "local"
    if audience != "relay":
        origin = app.local_url
    handler = partial(Handler, runtime=app, origin=origin, audience=audience)
    with ThreadingHTTPServer((LOCALHOST, args.port), handler) as server:
        print(f"Lantern Stream ({args.mode}): {app.local_url}", flush=True)
        if args.open and audience == "local":
            Timer(0.1, webbrowser.open, [app.local_url]).start()
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            app.desktop.close()
            app.native.stop(wait=True)
            if app.lan:
                app.lan.shutdown()
                app.lan.server_close()


if __name__ == "__main__":
    main()
