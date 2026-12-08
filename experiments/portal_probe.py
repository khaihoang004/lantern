#!/usr/bin/env python3
"""Measure the local XDG ScreenCast/PipeWire source without encoding or sending it."""

import argparse
from time import monotonic

import gi

gi.require_version("Gst", "1.0")
from gi.repository import GLib, Gst

from linux_capture import RAW_VIDEO_CAPS, configure_source, open_screencast


def inspect_source(fd, node_id, serial, duration):
    pipeline = Gst.parse_launch(
        f"pipewiresrc name=capture ! {RAW_VIDEO_CAPS} ! "
        "fakesink name=discard sync=false signal-handoffs=true"
    )
    configure_source(pipeline.get_by_name("capture"), fd, node_id, serial)
    print(f"PipeWire target: node {node_id}, serial {serial}", flush=True)
    discard = pipeline.get_by_name("discard")
    loop = GLib.MainLoop()
    errors = []
    count = 0
    first = last = None
    negotiated_caps = ""
    memory_types = set()

    def handoff(_sink, buffer, pad):
        nonlocal count, first, last, negotiated_caps
        last = monotonic()
        if first is None:
            first = last
        count += 1
        if not negotiated_caps:
            caps = pad.get_current_caps()
            if caps:
                negotiated_caps = caps.to_string()
        for index in range(buffer.n_memory()):
            memory = buffer.peek_memory(index)
            memory_types.add(next(
                (kind for kind in ("dmabuf", "fd", "SystemMemory") if memory.is_type(kind)),
                "other",
            ))

    def failed(_bus, message):
        error, _details = message.parse_error()
        errors.append(error.message)
        loop.quit()

    def finish():
        loop.quit()
        return GLib.SOURCE_CONTINUE

    discard.connect("handoff", handoff)
    bus = pipeline.get_bus()
    bus.add_signal_watch()
    bus.connect("message::error", failed)
    timer = GLib.timeout_add_seconds(duration, finish)
    try:
        if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            message = bus.pop_filtered(Gst.MessageType.ERROR)
            detail = message.parse_error()[0].message if message else "no GStreamer error available"
            raise RuntimeError("Could not start PipeWire capture: " + detail)
        loop.run()
    finally:
        GLib.source_remove(timer)
        pipeline.set_state(Gst.State.NULL)
        bus.remove_signal_watch()

    if errors:
        raise RuntimeError(errors[0])
    if not count:
        raise RuntimeError("PipeWire produced no frames")
    print(f"Frames: {count}")
    print(f"Caps: {negotiated_caps or 'unknown'}")
    print(f"GStreamer memory: {', '.join(sorted(memory_types)) or 'unknown'}")
    if last > first:
        print(f"Observed capture rate: {(count - 1) / (last - first):.1f} frames/s")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=8, choices=range(1, 61), metavar="1..60")
    args = parser.parse_args()
    Gst.init(None)
    if Gst.ElementFactory.find("pipewiresrc") is None:
        parser.error("The GStreamer pipewiresrc plugin is required")

    try:
        print("Choose one screen in the XDG Portal dialog.", flush=True)
        with open_screencast() as (fd, node_id, serial):
            inspect_source(fd, node_id, serial, args.seconds)
    except (GLib.Error, RuntimeError) as error:
        parser.exit(1, f"Portal probe: {error}\n")


if __name__ == "__main__":
    main()
