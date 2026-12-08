"""Run the Linux PipeWire/NVENC sender as a separate process."""

from contextlib import nullcontext
import json
import re
import signal
import subprocess
import sys
from time import monotonic
from urllib.request import Request, urlopen

import gi

gi.require_version("Gst", "1.0")
gi.require_version("GstSdp", "1.0")
gi.require_version("GstWebRTC", "1.0")
from gi.repository import GLib, Gst, GstSdp, GstWebRTC

from linux_capture import RAW_VIDEO_CAPS, configure_source, open_screencast


VIDEO = (
    "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! "
    "videorate drop-only=true max-rate=60 ! video/x-raw,framerate=60/1 ! "
    "nvh264enc name=encoder preset=p1 tune=ultra-low-latency rc-mode=cbr bitrate=12000 "
    "vbv-buffer-size=200 gop-size=60 bframes=0 rc-lookahead=0 zerolatency=true ! "
    "video/x-h264,profile=constrained-baseline ! h264parse ! "
    "rtph264pay pt=96 config-interval=-1 aggregate-mode=zero-latency ! "
    "application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 ! peer."
)
AUDIO = (
    "queue max-size-buffers=4 max-size-bytes=0 max-size-time=0 leaky=downstream ! "
    "audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! "
    "opusenc bitrate=96000 frame-size=10 ! rtpopuspay pt=97 ! "
    "application/x-rtp,media=audio,encoding-name=OPUS,payload=97,clock-rate=48000 ! peer."
)


def report(state, message, metrics=None):
    data = {"state": state, "message": message}
    if metrics is not None:
        data["metrics"] = metrics
    print(json.dumps(data, ensure_ascii=False), flush=True)


def monitor_device():
    result = subprocess.run(
        ["wpctl", "inspect", "@DEFAULT_AUDIO_SINK@"],
        check=True, capture_output=True, text=True, timeout=3,
    )
    match = re.search(r'^\s*\*?\s*node\.name = "([^"]+)"', result.stdout, re.MULTILINE)
    if not match:
        raise RuntimeError("Không tìm được nguồn âm thanh hệ thống. Hãy chọn Micro hoặc Tắt tiếng.")
    return match[1] + ".monitor"


def check_plugins(audio, synthetic):
    plugins = ["webrtcbin", "nicesrc", "nvh264enc", "h264parse", "rtph264pay", "videorate"]
    if not synthetic:
        plugins.append("pipewiresrc")
    if audio != "none":
        plugins.extend(["opusenc", "rtpopuspay", "audiotestsrc" if synthetic else "pulsesrc"])
    missing = [name for name in plugins if not Gst.ElementFactory.find(name)]
    if missing:
        raise RuntimeError("Thiếu plugin GStreamer hoặc driver GPU: " + ", ".join(missing))


class NativeSender:
    def __init__(self, room, audio, capture, synthetic=False, scope="local"):
        self.room = room
        self.audio = audio
        self.capture = capture
        self.synthetic = synthetic
        self.join_timeout = 120 if scope == "lan" else 25
        self.loop = GLib.MainLoop()
        self.pipeline = None
        self.peer = None
        self.bus = None
        self.viewer_id = None
        self.offer_started = False
        self.offer_sent = False
        self.answer_started = False
        self.cursor = 0
        self.error = None
        self.deadline = monotonic() + self.join_timeout
        self.captured = 0
        self.encoded = 0
        self.sample = None
        self.monitor = monitor_device() if audio == "display" and not synthetic else None

    def request(self, path, **payload):
        request = Request(
            self.room["origin"] + "/api/" + path,
            data=json.dumps({"token": self.room["hostToken"], **payload}).encode(),
            headers={"Content-Type": "application/json", "Origin": self.room["origin"]},
        )
        with urlopen(request, timeout=2) as response:
            return json.load(response)

    def send(self, event, **payload):
        self.request("send", message={"type": event, **payload})

    def run(self):
        timer = GLib.timeout_add(140, self.poll)
        stats_timer = GLib.timeout_add_seconds(1, self.report_rates)
        shutdown = GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGTERM, self.quit)
        report("ready", "Đã mở nguồn native. Đang kết nối máy nhận…")
        try:
            self.loop.run()
        finally:
            GLib.source_remove(timer)
            GLib.source_remove(stats_timer)
            GLib.source_remove(shutdown)
            self.stop_peer()
            try:
                self.send("end")
            except OSError:
                pass
        if self.error:
            raise RuntimeError(self.error)

    def quit(self):
        self.loop.quit()
        return GLib.SOURCE_CONTINUE

    def fail(self, error):
        self.error = str(error)
        self.loop.quit()

    def poll(self):
        try:
            batch = self.request("poll", cursor=self.cursor)
            self.cursor = batch["cursor"]
            for message in batch["messages"]:
                self.handle(message)
            if self.deadline is not None and monotonic() >= self.deadline:
                self.fail("Hết thời gian chờ máy nhận native.")
        except (OSError, RuntimeError, GLib.Error, ValueError) as error:
            self.fail(error)
        return GLib.SOURCE_CONTINUE

    def handle(self, message):
        viewer_id = message["viewerId"]
        match message["type"]:
            case "join":
                if self.viewer_id is None:
                    self.start_peer(viewer_id)
                elif self.viewer_id != viewer_id:
                    self.send("busy", viewerId=viewer_id)
            case "leave" if viewer_id == self.viewer_id:
                self.stop_peer()
                self.deadline = monotonic() + self.join_timeout
                report("ready", "Máy nhận đã ngắt. Đang chờ kết nối lại.")
            case "answer" if viewer_id == self.viewer_id and not self.answer_started:
                self.answer_started = True
                result, sdp = GstSdp.SDPMessage.new_from_text(message["description"]["sdp"])
                if result != GstSdp.SDPResult.OK:
                    raise RuntimeError("Máy nhận trả về SDP không hợp lệ.")
                description = GstWebRTC.WebRTCSessionDescription.new(GstWebRTC.WebRTCSDPType.ANSWER, sdp)
                promise = Gst.Promise.new_with_change_func(self.description_set, self.peer)
                self.peer.emit("set-remote-description", description, promise)

    def start_peer(self, viewer_id):
        self.viewer_id = viewer_id
        self.deadline = monotonic() + 20
        if self.synthetic:
            video_source = "videotestsrc name=capture is-live=true pattern=ball ! video/x-raw,format=BGRx,width=1920,height=1080,framerate=60/1"
        else:
            video_source = f"pipewiresrc name=capture ! {RAW_VIDEO_CAPS}"
        audio_source = ""
        if self.audio != "none":
            source = "audiotestsrc is-live=true freq=440" if self.synthetic else "pulsesrc name=sound buffer-time=20000 latency-time=10000"
            audio_source = f" {source} ! {AUDIO}"

        self.pipeline = Gst.parse_launch(
            f"webrtcbin name=peer bundle-policy=max-bundle latency=20 {video_source} ! {VIDEO}{audio_source}"
        )
        if self.capture:
            configure_source(self.pipeline.get_by_name("capture"), *self.capture)
        if self.monitor:
            self.pipeline.get_by_name("sound").set_property("device", self.monitor)
        self.captured = self.encoded = 0
        self.pipeline.get_by_name("capture").get_static_pad("src").add_probe(
            Gst.PadProbeType.BUFFER, self.count_frame, "captured"
        )
        self.pipeline.get_by_name("encoder").get_static_pad("src").add_probe(
            Gst.PadProbeType.BUFFER, self.count_frame, "encoded"
        )
        self.peer = self.pipeline.get_by_name("peer")
        for pad in self.peer.sinkpads:
            pad.get_property("transceiver").set_property(
                "direction", GstWebRTC.WebRTCRTPTransceiverDirection.SENDONLY
            )
        self.peer.connect("on-negotiation-needed", self.negotiation_needed)
        self.peer.connect("notify::ice-gathering-state", self.ice_updated)
        self.peer.connect("notify::connection-state", self.connection_updated)
        self.bus = self.pipeline.get_bus()
        self.bus.add_signal_watch()
        self.bus.connect("message::error", self.gst_error)
        self.bus.connect("message::eos", self.gst_eos)
        if self.pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            error = self.bus.pop_filtered(Gst.MessageType.ERROR)
            detail = error.parse_error()[0].message if error else "kiểm tra driver và nguồn hình/tiếng"
            raise RuntimeError("Không khởi động được máy phát NVENC: " + detail)

    def stop_peer(self):
        self.viewer_id = None
        self.peer = None
        self.offer_started = False
        self.offer_sent = False
        self.answer_started = False
        self.sample = None
        if self.pipeline is not None:
            self.pipeline.set_state(Gst.State.NULL)
            self.bus.remove_signal_watch()
        self.pipeline = None
        self.bus = None

    def count_frame(self, _pad, _info, counter):
        setattr(self, counter, getattr(self, counter) + 1)
        return Gst.PadProbeReturn.OK

    def report_rates(self):
        if self.sample is None:
            return GLib.SOURCE_CONTINUE
        now, captured, encoded = monotonic(), self.captured, self.encoded
        before, captured_before, encoded_before = self.sample
        self.sample = now, captured, encoded
        report("connected", "Đang phát native bằng PipeWire và NVIDIA NVENC.", {
            "captureFps": round((captured - captured_before) / (now - before), 1),
            "encodeFps": round((encoded - encoded_before) / (now - before), 1),
        })
        return GLib.SOURCE_CONTINUE

    def gst_error(self, _bus, message):
        self.fail(message.parse_error()[0].message)

    def gst_eos(self, *_):
        self.fail("Nguồn bắt màn hình đã dừng.")

    def negotiation_needed(self, peer):
        GLib.idle_add(self.create_offer, peer)

    def create_offer(self, peer):
        if peer is not self.peer or self.offer_started:
            return
        self.offer_started = True
        promise = Gst.Promise.new_with_change_func(self.offer_created, peer)
        peer.emit("create-offer", None, promise)

    def offer_created(self, promise, peer):
        reply = promise.get_reply()
        offer = reply.get_value("offer") if reply and reply.has_field("offer") else None
        # The promise owns the boxed offer. Copy its text before the callback returns.
        offer_sdp = offer.sdp.as_text() if offer is not None else None
        GLib.idle_add(self.set_offer, peer, offer_sdp)

    def set_offer(self, peer, offer_sdp):
        if peer is not self.peer:
            return
        if offer_sdp is None:
            self.fail("GStreamer chưa tạo được SDP cho máy nhận.")
            return
        result, sdp = GstSdp.SDPMessage.new_from_text(offer_sdp)
        if result != GstSdp.SDPResult.OK:
            self.fail("GStreamer tạo SDP không hợp lệ.")
            return
        offer = GstWebRTC.WebRTCSessionDescription.new(GstWebRTC.WebRTCSDPType.OFFER, sdp)
        promise = Gst.Promise.new_with_change_func(self.description_set, peer)
        peer.emit("set-local-description", offer, promise)

    def description_set(self, promise, peer):
        reply = promise.get_reply()
        if reply and reply.has_field("error"):
            GLib.idle_add(self.description_error, peer, str(reply.get_value("error")))

    def description_error(self, peer, error):
        if peer is self.peer:
            self.fail(error)

    def ice_updated(self, peer, _property):
        GLib.idle_add(self.publish_offer, peer)

    def publish_offer(self, peer):
        if peer is not self.peer or self.offer_sent:
            return
        if peer.get_property("ice-gathering-state") != GstWebRTC.WebRTCICEGatheringState.COMPLETE:
            return
        offer = peer.get_property("local-description")
        if offer is None:
            return
        try:
            self.send("offer", viewerId=self.viewer_id, description={"type": "offer", "sdp": offer.sdp.as_text()})
            self.offer_sent = True
        except OSError as error:
            self.fail(error)

    def connection_updated(self, peer, _property):
        GLib.idle_add(self.update_status, peer)

    def update_status(self, peer):
        if peer is not self.peer:
            return
        state = peer.get_property("connection-state")
        if state == GstWebRTC.WebRTCPeerConnectionState.CONNECTED:
            self.deadline = None
            self.sample = monotonic(), self.captured, self.encoded
            report("connected", "Đang phát native bằng PipeWire và NVIDIA NVENC.")
        if state == GstWebRTC.WebRTCPeerConnectionState.FAILED:
            self.fail("Kết nối WebRTC native bị lỗi.")


def worker_main():
    config = json.load(sys.stdin)
    Gst.init(None)
    try:
        synthetic = config.get("synthetic", False)
        audio = config["audio"]
        check_plugins(audio, synthetic)
        with nullcontext(None) if synthetic else open_screencast() as capture:
            NativeSender(config["room"], audio, capture, synthetic, config.get("scope", "local")).run()
    except (RuntimeError, GLib.Error, OSError, subprocess.SubprocessError, ValueError) as error:
        report("error", str(error))
        return 1
    return 0
