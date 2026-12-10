package com.lanternstream.android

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

internal enum class QualityPreset(val label: String, val w: Int, val h: Int, val fps: Int, val bitrate: Int) {
    MOBILE_4G("480p · 30fps · 2 Mbps (Tiết kiệm 4G)", 854, 480, 30, 2000),
    BALANCED("720p · 60fps · 6 Mbps (Khuyên dùng)", 1280, 720, 60, 6000),
    HIGH_WIFI("1080p · 60fps · 10 Mbps (Wi-Fi nhanh)", 1920, 1080, 60, 10000),
    QUAD_HD_2K("2K · 60fps · 25 Mbps (Wi-Fi siêu nhanh)", 2560, 1440, 60, 25000),
}
