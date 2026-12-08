"""Wayland screen capture shared by the Lantern sender and diagnostic probe."""

from contextlib import contextmanager
import os
from uuid import uuid4

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gio, GLib, Gst


RAW_VIDEO_CAPS = (
    "video/x-raw,format=(string){BGRx,BGRA,RGBx,RGBA,NV12,I420},"
    "width=(int)[16,8192],height=(int)[16,8192],framerate=(fraction)[0/1,120/1]"
)


PORTAL = "org.freedesktop.portal.Desktop"
DESKTOP = "/org/freedesktop/portal/desktop"
SCREENCAST = "org.freedesktop.portal.ScreenCast"
REQUEST = "org.freedesktop.portal.Request"
SESSION = "org.freedesktop.portal.Session"
CALL_TIMEOUT_MS = 5_000


def close_portal(connection, path, interface):
    try:
        connection.call_sync(PORTAL, path, interface, "Close", None, None,
                             Gio.DBusCallFlags.NONE, CALL_TIMEOUT_MS, None)
    except GLib.Error:
        pass


def portal_request(connection, method, signature, arguments, options, timeout=5):
    token = "lantern_" + uuid4().hex
    sender = connection.get_unique_name()[1:].replace(".", "_")
    request = f"/org/freedesktop/portal/desktop/request/{sender}/{token}"
    options = {**options, "handle_token": GLib.Variant("s", token)}
    loop = GLib.MainLoop()
    responses = []
    timed_out = False

    def receive(_conn, _sender, _path, _interface, _signal, parameters):
        responses.append(parameters.unpack())
        loop.quit()

    def expire():
        nonlocal timed_out
        timed_out = True
        loop.quit()
        return GLib.SOURCE_REMOVE

    subscriber = connection.signal_subscribe(
        PORTAL, REQUEST, "Response", request, None, Gio.DBusSignalFlags.NONE, receive
    )
    timer = GLib.timeout_add_seconds(timeout, expire)
    try:
        handle, = connection.call_sync(
            PORTAL, DESKTOP, SCREENCAST, method, GLib.Variant(signature, (*arguments, options)),
            GLib.VariantType.new("(o)"), Gio.DBusCallFlags.NONE, CALL_TIMEOUT_MS, None
        ).unpack()
        if handle != request:
            close_portal(connection, handle, REQUEST)
            raise RuntimeError(f"{method} returned an unexpected request path")
        if not responses:
            loop.run()
        if timed_out:
            close_portal(connection, request, REQUEST)
            raise RuntimeError(f"{method} timed out")
        code, result = responses[0]
        if code != 0:
            raise RuntimeError(f"{method} did not complete (portal response {code})")
        return result
    finally:
        if not timed_out:
            GLib.source_remove(timer)
        connection.signal_unsubscribe(subscriber)


def configure_source(source, fd, node_id, serial):
    source.set_property("fd", fd)
    if serial is not None and serial & 0xFFFFFFFF != 0xFFFFFFFF:
        source.set_property("target-object", str(serial))
    else:
        source.set_property("path", str(node_id))
    properties = Gst.Structure.new_empty("props")
    for key, value in (("media.type", "Video"), ("media.category", "Capture"), ("media.role", "Screen")):
        properties.set_value(key, value)
    source.set_property("stream-properties", properties)


@contextmanager
def open_screencast():
    """Hold the compositor's permission and PipeWire descriptor until capture ends."""
    connection = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    session = portal_request(connection, "CreateSession", "(a{sv})", (), {
        "session_handle_token": GLib.Variant("s", "lantern_" + uuid4().hex),
    })["session_handle"]
    fd = None
    try:
        portal_request(connection, "SelectSources", "(oa{sv})", (session,), {
            "types": GLib.Variant("u", 1),
            "multiple": GLib.Variant("b", False),
        })
        streams = portal_request(connection, "Start", "(osa{sv})", (session, ""), {}, timeout=40).get("streams", ())
        if len(streams) != 1:
            raise RuntimeError("Expected exactly one selected screen")
        node_id, properties = streams[0]
        indexes, descriptors = connection.call_with_unix_fd_list_sync(
            PORTAL, DESKTOP, SCREENCAST, "OpenPipeWireRemote",
            GLib.Variant("(oa{sv})", (session, {})), GLib.VariantType.new("(h)"),
            Gio.DBusCallFlags.NONE, CALL_TIMEOUT_MS, None, None,
        )
        fd = descriptors.get(indexes.unpack()[0])
        yield fd, node_id, properties.get("pipewire-serial")
    finally:
        if fd is not None:
            os.close(fd)
        close_portal(connection, session, SESSION)
