package com.lanternstream.android

interface LanternCallback {
    fun onMediaFrame(kind: Int, flags: Int, codec: Int, tsUs: Long, data: ByteArray)
    fun onEventJson(json: String)
}

object LanternNative {
    init {
        System.loadLibrary("lantern_mobile")
    }

    external fun init()

    external fun smartJoin(
        coordUrl: String,
        code: String,
        pin: String,
        displayName: String,
        publicStun: Boolean,
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        callback: LanternCallback,
    )

    external fun createRoom(
        coordUrl: String,
        title: String,
        roomMode: String,
        pin: String,
        displayName: String,
        publicStun: Boolean,
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        callback: LanternCallback,
    )

    external fun sendJson(json: String): Boolean

    external fun sendMediaFrame(
        kind: Int,
        flags: Int,
        codec: Int,
        tsUs: Long,
        data: ByteArray,
    ): Boolean

    external fun disconnect()

    external fun setTurnConfig(
        cfKeyId: String,
        cfApiToken: String,
        customUrls: String,
        customUser: String,
        customCred: String,
        turnMaxBitrateKbps: Int,
        smartProbeEnabled: Boolean,
    )
}
