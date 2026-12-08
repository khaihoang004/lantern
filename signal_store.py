"""Small, bounded signaling mailbox. Media never passes through this store."""

from collections import deque
from dataclasses import dataclass, field
import re
import secrets
from threading import Lock
from time import monotonic


ROOM_TTL = 120
MAX_ROOMS = 32
HOST_EVENTS = {"offer", "busy", "stop", "candidate"}
VIEWER_EVENTS = {"join", "answer", "leave", "candidate"}
VIEWER_ID = re.compile(r"[a-f0-9]{32}\Z")


@dataclass
class Room:
    host_token: str
    viewer_token: str
    expires_at: float
    ice_servers: list
    waiting: bool = False
    sequence: int = 0
    ended: bool = False
    events: deque = field(default_factory=lambda: deque(maxlen=128))


class SignalStore:
    def __init__(self):
        self.lock = Lock()
        self.rooms = {}

    def _prune(self):
        now = monotonic()
        self.rooms = {
            token: room for token, room in self.rooms.items() if room.expires_at > now
        }

    def create(self, ice_servers, waiting=False):
        with self.lock:
            self._prune()
            if len(self.rooms) >= MAX_ROOMS:
                raise OverflowError("Đã đạt giới hạn phiên phát")
            room = Room(secrets.token_urlsafe(32), secrets.token_urlsafe(32), monotonic() + ROOM_TTL, ice_servers, waiting)
            self.rooms[room.viewer_token] = room
            return room

    def exchange(self, token, viewer_id, cursor=None, message=None, viewer_only=False):
        with self.lock:
            self._prune()
            room = self.rooms.get(token)
            is_host = False
            if room is None and not viewer_only:
                room = next((r for r in self.rooms.values() if secrets.compare_digest(token, r.host_token)), None)
                is_host = room is not None
            if room is None:
                raise LookupError("Phiên phát đã hết hạn hoặc link không hợp lệ")
            if is_host and not room.ended:
                room.expires_at = monotonic() + ROOM_TTL
            if not is_host and not VIEWER_ID.fullmatch(viewer_id):
                raise ValueError("Máy nhận không hợp lệ")

            if message is not None:
                event = message.get("type")
                if is_host and event == "publish" and not room.ended:
                    room.waiting = False
                    return {"ok": True}
                if is_host and event == "end":
                    room.ended = True
                    room.expires_at = monotonic() + 30
                    return {"ok": True}
                if room.ended and event == "join":
                    raise LookupError("Phiên phát đã kết thúc")
                allowed = HOST_EVENTS if is_host else VIEWER_EVENTS
                target = message.get("viewerId") if is_host else viewer_id
                if event not in allowed or not isinstance(target, str) or not VIEWER_ID.fullmatch(target):
                    raise ValueError("Tín hiệu không hợp lệ")
                payload = {"type": event, "viewerId": target}
                if event in {"join", "offer"} and message.get("trickle") is True:
                    payload["trickle"] = True
                if event == "candidate":
                    candidate = message.get("candidate")
                    if not isinstance(candidate, dict):
                        raise ValueError("Ứng viên ICE không hợp lệ")
                    value = candidate.get("candidate")
                    mid = candidate.get("sdpMid")
                    index = candidate.get("sdpMLineIndex")
                    if (
                        not isinstance(value, str) or len(value) > 2048
                        or (value and not value.startswith("candidate:"))
                        or (mid is not None and (not isinstance(mid, str) or len(mid) > 64))
                        or (index is not None and (type(index) is not int or not 0 <= index <= 255))
                        or (mid is None and index is None)
                    ):
                        raise ValueError("Ứng viên ICE không hợp lệ")
                    payload["candidate"] = {"candidate": value, "sdpMid": mid, "sdpMLineIndex": index}
                if event in {"offer", "answer"}:
                    sdp = message.get("description")
                    if (
                        not isinstance(sdp, dict)
                        or sdp.get("type") != event
                        or not isinstance(sdp.get("sdp"), str)
                    ):
                        raise ValueError("Mô tả WebRTC không hợp lệ")
                    payload["description"] = {"type": event, "sdp": sdp["sdp"]}
                room.sequence += 1
                room.events.append((room.sequence, is_host, target, payload))

            if cursor is None:
                return {"iceServers": room.ice_servers, "waiting": room.waiting} if message.get("type") == "join" else {"ok": True}
            return {
                "cursor": room.sequence,
                "ended": room.ended,
                "waiting": room.waiting,
                "messages": [
                    payload
                    for number, from_host, target, payload in room.events
                    if number > cursor and from_host != is_host and (is_host or target == viewer_id)
                ],
            }
