package com.lanternstream.android

import kotlin.math.pow

internal data class RoomMemberUi(
    val id: String,
    val name: String,
    val role: String,
    val approved: Boolean,
    val micOn: Boolean,
    val camOn: Boolean,
    val handRaised: Boolean,
)

internal data class PendingPreJoin(
    val coordUrl: String,
    val title: String,
    val mode: String,
    val pin: String,
    val publicStun: Boolean,
    val preset: QualityPreset,
)

internal enum class ConsoleTab { CONNECT, ROOM, SETTINGS }

internal enum class VideoResolution(val w: Int, val h: Int, val baseFps: Int, val baseKbps: Int) {
    SD(854, 480, 30, 2000),
    HD(1280, 720, 60, 6000),
    FULL_HD(1920, 1080, 60, 10000),
    QUAD_HD(2560, 1440, 60, 25000),
}

internal data class QualityPreset(
    val resolution: VideoResolution = VideoResolution.HD,
    val fps: Int = 60,
) {
    val w get() = resolution.w
    val h get() = resolution.h
    val bitrate get() = (resolution.baseKbps * (fps.toDouble() / resolution.baseFps.toDouble()).pow(0.65)).toInt()
}
