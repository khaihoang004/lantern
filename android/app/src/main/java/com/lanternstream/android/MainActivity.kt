package com.lanternstream.android

import android.Manifest
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs

private data class RoomMemberUi(
    val id: String,
    val name: String,
    val role: String,
    val approved: Boolean,
    val micOn: Boolean,
    val camOn: Boolean,
    val handRaised: Boolean,
)

private data class PendingPreJoin(
    val coordUrl: String,
    val title: String,
    val mode: String,
    val pin: String,
    val publicStun: Boolean,
    val preset: QualityPreset,
)

private enum class ConsoleTab { CONNECT, ROOM, SETTINGS }
private enum class QualityPreset(val label: String, val w: Int, val h: Int, val fps: Int, val bitrate: Int) {
    MOBILE_4G("480p · 30fps · 2 Mbps (Tiết kiệm 4G)", 854, 480, 30, 2000),
    BALANCED("720p · 60fps · 6 Mbps (Khuyên dùng)", 1280, 720, 60, 6000),
    HIGH_WIFI("1080p · 60fps · 10 Mbps (Wi-Fi nhanh)", 1920, 1080, 60, 10000),
    QUAD_HD_2K("2K · 60fps · 25 Mbps (Wi-Fi siêu nhanh)", 2560, 1440, 60, 25000),
}

class MainActivity : ComponentActivity() {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val bytesCounter = AtomicLong(0)

    private lateinit var videoDecoder: HardwareVideoDecoder
    private lateinit var audioPlayer: OpusAudioPlayer
    private lateinit var voicePlayer: OpusAudioPlayer
    private val micCapturer = AndroidMicCapturer()
    private val cameraCapturer = AndroidCameraCapturer()
    private val screenCapturer = AndroidScreenCapturer()

    private val isStreamingState = mutableStateOf(false)
    private val statusTextState = mutableStateOf("Sẵn sàng kết nối P2P UDP (0 media qua Coordinator)")
    private val transportState = mutableStateOf("Chưa kết nối")
    private val roomCodeState = mutableStateOf<String?>(null)
    private val roomTitleState = mutableStateOf("")
    private val roomModeState = mutableStateOf("meeting")
    private val myRoomRoleState = mutableStateOf("viewer")
    private val waitingRoomState = mutableStateOf(false)
    private val viewOnlyState = mutableStateOf(true)
    private val myMemberIdState = mutableStateOf<String?>(null)
    private val activePresenterIdState = mutableStateOf<String?>(null)
    private val activePresenterNameState = mutableStateOf<String?>(null)
    private val allowAnyoneShareState = mutableStateOf(true)
    private val roomWaitingEnabledState = mutableStateOf(false)
    private val roomLockedState = mutableStateOf(false)
    private val audioMutedState = mutableStateOf(false)
    private val micOnState = mutableStateOf(false)
    private val camOnState = mutableStateOf(false)
    private val camFrontState = mutableStateOf(true)
    private val screenShareOnState = mutableStateOf(false)
    private val handRaisedState = mutableStateOf(false)
    private val remoteCamActiveState = mutableStateOf(false)
    private val roomMembers = mutableStateListOf<RoomMemberUi>()
    private val pendingPreJoinState = mutableStateOf<PendingPreJoin?>(null)
    private val preJoinMicWant = mutableStateOf(false)
    private val preJoinCamWant = mutableStateOf(false)
    private var appliedPreJoinMedia = false
    private var pendingPermAction: (() -> Unit)? = null

    private val fpsState = mutableIntStateOf(0)
    private val kbpsState = mutableIntStateOf(0)
    private val videoWidthState = mutableIntStateOf(1280)
    private val videoHeightState = mutableIntStateOf(720)
    private val videoResState = mutableStateOf("1280x720")
    private val showQrScannerState = mutableStateOf(false)
    private val chatMessages = mutableStateListOf<Pair<String, String>>()

    private val cameraPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (granted) {
            showQrScannerState.value = true
        } else {
            Toast.makeText(this, "Cần cấp quyền Camera để quét mã QR", Toast.LENGTH_LONG).show()
        }
    }

    private val micPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        val act = pendingPermAction
        pendingPermAction = null
        if (granted) {
            act?.invoke()
        } else {
            Toast.makeText(this, "Cần cấp quyền Micro để bật tiếng trong phòng họp", Toast.LENGTH_LONG).show()
        }
    }

    private val camCapturePermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        val act = pendingPermAction
        pendingPermAction = null
        if (granted) {
            act?.invoke()
        } else {
            Toast.makeText(this, "Cần cấp quyền Camera để phát hình trong phòng họp", Toast.LENGTH_LONG).show()
        }
    }

    private val screenShareLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { res ->
        if (res.resultCode == Activity.RESULT_OK && res.data != null) {
            LanternScreenShareService.start(this)
            val dataIntent = res.data!!
            val code = res.resultCode
            mainHandler.postDelayed({
                if (!isStreamingState.value) {
                    LanternScreenShareService.stop(this)
                    return@postDelayed
                }
                val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                val mp = try {
                    mpm.getMediaProjection(code, dataIntent)
                } catch (t: Throwable) {
                    Log.w("LanternScreen", "getMediaProjection error: ${t.message}")
                    null
                }
                val capKbps = if (transportState.value.contains("TURN", ignoreCase = true)) {
                    turnMaxBitrateKbpsState.intValue
                } else {
                    3_000
                }
                if (mp != null && screenCapturer.start(this, mp, capKbps)) {
                    screenShareOnState.value = true
                    LanternNative.sendJson("{\"type\":\"start_share\"}")
                    Toast.makeText(this, "Đang chia sẻ màn hình điện thoại", Toast.LENGTH_SHORT).show()
                } else {
                    LanternScreenShareService.stop(this)
                    Toast.makeText(this, "Không thể khởi động chia sẻ màn hình", Toast.LENGTH_SHORT).show()
                }
            }, 140)
        }
    }

    private val coordUrlState = mutableStateOf(DEFAULT_COORD_URL)
    private val codeInputState = mutableStateOf("")
    private val pinInputState = mutableStateOf("")
    private val activeRoomPinState = mutableStateOf("")
    private val displayNameState = mutableStateOf(android.os.Build.MODEL ?: "Android")
    private val publicStunState = mutableStateOf(true)
    private val presetState = mutableStateOf(QualityPreset.BALANCED)
    private val cfTurnKeyIdState = mutableStateOf("")
    private val cfTurnApiTokenState = mutableStateOf("")
    private val customTurnUrlsState = mutableStateOf("")
    private val customTurnUserState = mutableStateOf("")
    private val customTurnCredState = mutableStateOf("")
    private val turnMaxBitrateKbpsState = mutableIntStateOf(2500)
    private val smartProbeEnabledState = mutableStateOf(false)

    private fun syncTurnConfigToNative() {
        LanternNative.setTurnConfig(
            cfTurnKeyIdState.value.trim(),
            cfTurnApiTokenState.value.trim(),
            customTurnUrlsState.value.trim(),
            customTurnUserState.value.trim(),
            customTurnCredState.value.trim(),
            turnMaxBitrateKbpsState.intValue.coerceIn(500, 15_000),
            smartProbeEnabledState.value,
        )
    }

    private fun loadAndSyncTurnConfig() {
        val prefs = getSharedPreferences("lantern_prefs", Context.MODE_PRIVATE)
        cfTurnKeyIdState.value = prefs.getString("turn_cf_key_id", "") ?: ""
        cfTurnApiTokenState.value = prefs.getString("turn_cf_api_token", "") ?: ""
        customTurnUrlsState.value = prefs.getString("turn_custom_urls", "") ?: ""
        customTurnUserState.value = prefs.getString("turn_custom_user", "") ?: ""
        customTurnCredState.value = prefs.getString("turn_custom_cred", "") ?: ""
        turnMaxBitrateKbpsState.intValue = prefs.getInt("turn_max_bitrate_kbps", 2500).coerceIn(500, 15_000)
        smartProbeEnabledState.value = prefs.getBoolean("turn_smart_probe_enabled", false)
        syncTurnConfigToNative()
    }

    private fun saveAndSyncTurnConfig() {
        getSharedPreferences("lantern_prefs", Context.MODE_PRIVATE).edit()
            .putString("turn_cf_key_id", cfTurnKeyIdState.value.trim())
            .putString("turn_cf_api_token", cfTurnApiTokenState.value.trim())
            .putString("turn_custom_urls", customTurnUrlsState.value.trim())
            .putString("turn_custom_user", customTurnUserState.value.trim())
            .putString("turn_custom_cred", customTurnCredState.value.trim())
            .putInt("turn_max_bitrate_kbps", turnMaxBitrateKbpsState.intValue.coerceIn(500, 15_000))
            .putBoolean("turn_smart_probe_enabled", smartProbeEnabledState.value)
            .apply()
        syncTurnConfigToNative()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        LanternNative.init()
        loadAndSyncTurnConfig()

        audioPlayer = OpusAudioPlayer(2)
        voicePlayer = OpusAudioPlayer(1)
        videoDecoder = HardwareVideoDecoder(
            onStats = { fps, w, h ->
                val kbps = ((bytesCounter.getAndSet(0) * 8L) / 1000L).toInt()
                mainHandler.post {
                    fpsState.intValue = fps
                    kbpsState.intValue = kbps
                    if (w > 0 && h > 0) {
                        videoWidthState.intValue = w
                        videoHeightState.intValue = h
                    }
                    videoResState.value = "${w}x${h}"
                }
            },
            onRequestIdr = {
                LanternNative.sendJson("{\"t\":\"idr\"}")
            },
        )

        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                Surface(
                    modifier = Modifier.fillMaxSize(),
                    color = Color(0xFF0E1117),
                ) {
                    if (isStreamingState.value) {
                        StreamStageScreen()
                    } else if (showQrScannerState.value) {
                        QrScannerScreen(
                            onScanned = { raw ->
                                showQrScannerState.value = false
                                val parsed = parseLanternQr(raw)
                                if (parsed != null) {
                                    joinFromParsed(parsed)
                                } else {
                                    Toast.makeText(this@MainActivity, "Mã QR không phải của Lantern Stream", Toast.LENGTH_LONG).show()
                                }
                            },
                            onClose = { showQrScannerState.value = false },
                        )
                    } else {
                        ConsoleScreen()
                    }
                    pendingPreJoinState.value?.let { pj ->
                        var tmpName by remember(pj) { mutableStateOf(displayNameState.value) }
                        var wantMic by preJoinMicWant
                        var wantCam by preJoinCamWant
                        AlertDialog(
                            onDismissRequest = { pendingPreJoinState.value = null },
                            title = { Text("Chuẩn bị vào Phòng họp") },
                            text = {
                                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                    OutlinedTextField(
                                        value = tmpName,
                                        onValueChange = { tmpName = it.take(32) },
                                        label = { Text("Tên hiển thị") },
                                        singleLine = true,
                                    )
                                    Row(
                                        Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Text("🎤 Bật Micro khi vào phòng")
                                        Switch(checked = wantMic, onCheckedChange = { wantMic = it })
                                    }
                                    Row(
                                        Modifier.fillMaxWidth(),
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Text("📷 Bật Camera khi vào phòng")
                                        Switch(checked = wantCam, onCheckedChange = { wantCam = it })
                                    }
                                }
                            },
                            confirmButton = {
                                Button(onClick = {
                                    val cleanName = tmpName.trim().ifEmpty { android.os.Build.MODEL ?: "Android" }
                                    displayNameState.value = cleanName
                                    pendingPreJoinState.value = null
                                    startCreateRoom(pj.coordUrl, pj.title, pj.mode, pj.pin, cleanName, pj.publicStun, pj.preset)
                                }) { Text("Vào phòng") }
                            },
                            dismissButton = {
                                TextButton(onClick = { pendingPreJoinState.value = null }) { Text("Huỷ") }
                            },
                        )
                    }
                }
            }
        }
    }

    override fun onDestroy() {
        stopLocalMediaTracks()
        LanternNative.disconnect()
        videoDecoder.stop()
        audioPlayer.stop()
        voicePlayer.stop()
        super.onDestroy()
    }

    private fun stopLocalMediaTracks() {
        micCapturer.stop()
        micOnState.value = false
        cameraCapturer.stop()
        camOnState.value = false
        screenCapturer.stop()
        screenShareOnState.value = false
        LanternScreenShareService.stop(this)
    }

    private fun syncRoomMediaState() {
        if (roomCodeState.value == null) return
        val obj = JSONObject()
            .put("type", "media_state")
            .put("mic_on", micOnState.value)
            .put("cam_on", camOnState.value)
            .put("hand_raised", handRaisedState.value)
            .put("noise_filter", true)
        LanternNative.sendJson(obj.toString())
    }

    private fun toggleMic(enable: Boolean) {
        if (!enable) {
            micCapturer.stop()
            micOnState.value = false
            syncRoomMediaState()
            return
        }
        val granted = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        if (!granted) {
            pendingPermAction = { toggleMic(true) }
            micPermLauncher.launch(Manifest.permission.RECORD_AUDIO)
            return
        }
        if (micCapturer.start()) {
            micOnState.value = true
            syncRoomMediaState()
        } else {
            Toast.makeText(this, "Không mở được micro", Toast.LENGTH_SHORT).show()
        }
    }

    private fun toggleCamera(enable: Boolean) {
        if (!enable) {
            cameraCapturer.stop()
            camOnState.value = false
            syncRoomMediaState()
            return
        }
        val granted = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        if (!granted) {
            pendingPermAction = { toggleCamera(true) }
            camCapturePermLauncher.launch(Manifest.permission.CAMERA)
            return
        }
        if (cameraCapturer.start(this, camFrontState.value)) {
            camOnState.value = true
            syncRoomMediaState()
        } else {
            Toast.makeText(this, "Không mở được camera", Toast.LENGTH_SHORT).show()
        }
    }

    private fun switchCamera() {
        if (!camOnState.value) return
        if (cameraCapturer.switchCamera(this)) {
            camFrontState.value = cameraCapturer.isFront()
        }
    }

    private fun toggleScreenShare(enable: Boolean) {
        if (!enable) {
            screenCapturer.stop()
            LanternScreenShareService.stop(this)
            screenShareOnState.value = false
            LanternNative.sendJson("{\"type\":\"stop_share\"}")
            return
        }
        val mpm = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        screenShareLauncher.launch(mpm.createScreenCaptureIntent())
    }

    private fun makeCallback(): LanternCallback = object : LanternCallback {
        override fun onMediaFrame(kind: Int, flags: Int, codec: Int, tsUs: Long, data: ByteArray) {
            bytesCounter.addAndGet(data.size.toLong())
            when (kind) {
                1 -> videoDecoder.pushPacket(codec, flags, tsUs, data)
                2 -> audioPlayer.pushPacket(tsUs, data)
                4 -> voicePlayer.pushPacket(tsUs, data)
                3 -> {
                    if (activePresenterIdState.value.isNullOrEmpty() && !screenShareOnState.value) {
                        if (!remoteCamActiveState.value) {
                            mainHandler.post { remoteCamActiveState.value = true }
                        }
                        // Room camera stream (kind=3) uses H.264 AVC (codecId=0 in HardwareVideoDecoder)
                        videoDecoder.pushPacket(0, flags, tsUs, data)
                    }
                }
            }
        }

        override fun onEventJson(json: String) {
            mainHandler.post { handleNativeEvent(json) }
        }
    }

    private fun handleNativeEvent(raw: String) {
        val v = try {
            JSONObject(raw)
        } catch (_: Throwable) {
            return
        }
        when (v.optString("type")) {
            "wan_connected" -> {
                val rtt = v.optInt("rtt_ms", 0)
                val tr = v.optString("transport", "p2p-udp")
                Log.i("LanternMobile", "wan_connected transport=$tr rtt=${rtt}ms")
                transportState.value = if (tr == "turn-relay") {
                    "TURN Relay (Cloudflare) · ${rtt} ms"
                } else {
                    "P2P UDP trực tiếp · ${rtt} ms"
                }
                viewOnlyState.value = false
                waitingRoomState.value = false
                statusTextState.value = if (tr == "turn-relay") {
                    "Đã kết nối TURN Relay ($rtt ms)"
                } else {
                    "Đã kết nối P2P UDP ($rtt ms)"
                }
            }
            "room_created" -> {
                roomCodeState.value = v.optString("room_code")
            }
            "room_welcome", "room_state", "room_approved" -> {
                if (v.optString("type") == "room_welcome") {
                    val mid = v.optString("member_id")
                    if (mid.isNotEmpty()) myMemberIdState.value = mid
                    val role = v.optString("role")
                    if (role.isNotEmpty()) myRoomRoleState.value = role
                }
                val roomObj = if (v.has("room")) v.getJSONObject("room") else v
                val rCode = roomObj.optString("room_code")
                if (rCode.isNotEmpty()) roomCodeState.value = rCode
                roomTitleState.value = roomObj.optString("title", "Phòng họp")
                val mode = roomObj.optString("room_mode", "meeting")
                roomModeState.value = mode
                val presenterId = roomObj.optString("active_presenter_id").takeIf { it.isNotEmpty() && it != "null" }
                activePresenterIdState.value = presenterId
                activePresenterNameState.value = roomObj.optString("active_presenter_name").takeIf { it.isNotEmpty() && it != "null" }
                val assistId = roomObj.optString("remote_assist_member_id").takeIf { it.isNotEmpty() && it != "null" }
                allowAnyoneShareState.value = roomObj.optBoolean("allow_anyone_share", true)
                roomWaitingEnabledState.value = roomObj.optBoolean("waiting_room", false)
                roomLockedState.value = roomObj.optBoolean("locked", false)
                val membersArr = roomObj.optJSONArray("members")
                if (membersArr != null) {
                    val list = mutableListOf<RoomMemberUi>()
                    var anyRemoteCam = false
                    val myIdNow = myMemberIdState.value
                    for (i in 0 until membersArr.length()) {
                        val m = membersArr.optJSONObject(i) ?: continue
                        val id = m.optString("id").ifEmpty { m.optString("member_id") }
                        if (id.isEmpty()) continue
                        val camOn = m.optBoolean("cam_on", false)
                        if (camOn && id != myIdNow) anyRemoteCam = true
                        list.add(
                            RoomMemberUi(
                                id = id,
                                name = m.optString("name", "Thành viên"),
                                role = m.optString("role", "viewer"),
                                approved = m.optBoolean("approved", true),
                                micOn = m.optBoolean("mic_on", false),
                                camOn = camOn,
                                handRaised = m.optBoolean("hand_raised", false),
                            ),
                        )
                    }
                    roomMembers.clear()
                    roomMembers.addAll(list)
                    if (!anyRemoteCam) {
                        remoteCamActiveState.value = false
                    }
                }
                if (v.optString("type") == "room_welcome") {
                    waitingRoomState.value = !v.optBoolean("approved", true)
                } else if (v.optString("type") == "room_approved") {
                    waitingRoomState.value = false
                }
                val myId = myMemberIdState.value
                if (screenShareOnState.value && presenterId != myId) {
                    screenCapturer.stop()
                    LanternScreenShareService.stop(this)
                    screenShareOnState.value = false
                }
                viewOnlyState.value = !(mode == "remote_control" || (!myId.isNullOrEmpty() && myId == assistId))
                if (!waitingRoomState.value && !appliedPreJoinMedia) {
                    appliedPreJoinMedia = true
                    if (preJoinMicWant.value) toggleMic(true)
                    if (preJoinCamWant.value) toggleCamera(true)
                }
            }
            "director_cmd" -> {
                val act = v.optString("action")
                val by = v.optString("by", "Chủ phòng")
                if (act == "mute_mic") {
                    toggleMic(false)
                    Toast.makeText(this, "$by đã tắt micro của bạn", Toast.LENGTH_SHORT).show()
                } else if (act == "stop_cam") {
                    toggleCamera(false)
                    Toast.makeText(this, "$by đã tắt camera của bạn", Toast.LENGTH_SHORT).show()
                }
            }
            "room_waiting" -> {
                waitingRoomState.value = true
                statusTextState.value = "Đang ở phòng chờ duyệt..."
            }
            "room_media_transport" -> {
                val tr = v.optString("transport")
                val rtt = v.optInt("rtt_ms", 0)
                Log.i("LanternMobile", "room_media_transport transport=$tr rtt=${rtt}ms")
                when (tr) {
                    "p2p-udp" -> {
                        transportState.value = "Phòng họp P2P UDP · ${rtt} ms"
                    }
                    "turn-relay" -> {
                        transportState.value = "Phòng họp TURN Relay · ${rtt} ms"
                    }
                    "turn-connecting" -> {
                        transportState.value = "NAT/4G chặn P2P — đang nối TURN Relay..."
                    }
                    "p2p-connecting" -> {
                        transportState.value = "Đang mở kênh P2P UDP phòng họp..."
                    }
                    else -> {
                        val err = v.optString("error", "P2P thất bại")
                        transportState.value = err
                        Toast.makeText(this, err, Toast.LENGTH_LONG).show()
                    }
                }
            }
            "room_chat" -> {
                val who = v.optString("from_name", "Thành viên")
                val msg = v.optString("text", "")
                if (msg.isNotEmpty()) {
                    chatMessages.add(who to msg)
                }
            }
            "error" -> {
                val err = v.optString("error", "Lỗi kết nối")
                Log.w("LanternMobile", "error: $err")
                statusTextState.value = err
                Toast.makeText(this, err, Toast.LENGTH_LONG).show()
                if (isStreamingState.value) {
                    stopStreamUiOnly()
                }
            }
            "room_error" -> {
                val err = v.optString("error", "Lỗi phòng họp")
                Log.w("LanternMobile", "room_error: $err")
                statusTextState.value = err
                Toast.makeText(this, err, Toast.LENGTH_LONG).show()
                if (isStreamingState.value && roomCodeState.value == null) {
                    stopStreamUiOnly()
                }
            }
            "room_closed" -> {
                val reason = v.optString("reason", "Chủ phòng đã kết thúc phòng họp")
                Log.i("LanternMobile", "room_closed: $reason")
                Toast.makeText(this, reason, Toast.LENGTH_LONG).show()
                statusTextState.value = reason
                stopStreamUiOnly()
            }
            "disconnected" -> {
                Log.i("LanternMobile", "disconnected")
                if (isStreamingState.value) {
                    Toast.makeText(this, "Phiên chia sẻ đã kết thúc", Toast.LENGTH_SHORT).show()
                    statusTextState.value = "Phiên kết nối đã kết thúc"
                    stopStreamUiOnly()
                }
            }
        }
        if (v.optString("t") == "clip") {
            val txt = v.optString("text")
            if (txt.isNotEmpty()) {
                copyText(txt, "Đã nhận Clipboard từ PC")
            }
        }
    }

    private fun joinFromParsed(parsed: ParsedQrJoin) {
        codeInputState.value = parsed.code
        pinInputState.value = parsed.pin
        if (!parsed.coordUrl.isNullOrBlank()) {
            coordUrlState.value = parsed.coordUrl
        }
        startJoin(
            coordUrlState.value,
            parsed.code,
            parsed.pin,
            displayNameState.value,
            publicStunState.value,
            presetState.value,
        )
    }

    private fun startJoin(
        coordUrl: String,
        code: String,
        pin: String,
        displayName: String,
        publicStun: Boolean,
        preset: QualityPreset,
    ) {
        val digits = code.filter { it.isDigit() }
        if (digits.length != 9) {
            statusTextState.value = "Vui lòng nhập đủ 9 chữ số (hoặc dán dòng mời lantern://...)"
            Toast.makeText(this, "Mã kết nối cần đủ 9 chữ số", Toast.LENGTH_SHORT).show()
            return
        }
        chatMessages.clear()
        roomMembers.clear()
        appliedPreJoinMedia = false
        preJoinMicWant.value = false
        preJoinCamWant.value = false
        remoteCamActiveState.value = false
        handRaisedState.value = false
        roomCodeState.value = null
        activeRoomPinState.value = pin.trim()
        transportState.value = "Đang dò STUN & P2P UDP..."
        statusTextState.value = "Đang kết nối tới $digits..."
        videoDecoder.start()
        audioPlayer.start()
        voicePlayer.start()
        audioPlayer.setMuted(audioMutedState.value)
        voicePlayer.setMuted(audioMutedState.value)
        isStreamingState.value = true
        LanternNative.smartJoin(
            coordUrl,
            digits,
            pin,
            displayName,
            publicStun,
            preset.w,
            preset.h,
            preset.fps,
            preset.bitrate,
            makeCallback(),
        )
    }

    private fun startCreateRoom(
        coordUrl: String,
        title: String,
        mode: String,
        pin: String,
        displayName: String,
        publicStun: Boolean,
        preset: QualityPreset,
    ) {
        chatMessages.clear()
        roomMembers.clear()
        appliedPreJoinMedia = false
        preJoinMicWant.value = false
        preJoinCamWant.value = false
        remoteCamActiveState.value = false
        handRaisedState.value = false
        roomCodeState.value = null
        activeRoomPinState.value = pin.trim()
        transportState.value = "Đang tạo phòng họp P2P..."
        videoDecoder.start()
        audioPlayer.start()
        voicePlayer.start()
        audioPlayer.setMuted(audioMutedState.value)
        voicePlayer.setMuted(audioMutedState.value)
        isStreamingState.value = true
        LanternNative.createRoom(
            coordUrl,
            title,
            mode,
            pin,
            displayName,
            publicStun,
            preset.w,
            preset.h,
            preset.fps,
            preset.bitrate,
            makeCallback(),
        )
    }

    private fun stopSession() {
        stopLocalMediaTracks()
        val isOwner = roomCodeState.value != null && myRoomRoleState.value == "owner"
        if (isOwner) {
            LanternNative.sendJson("{\"type\":\"end_room\"}")
            stopStreamUiOnly()
            mainHandler.postDelayed({ LanternNative.disconnect() }, 80)
        } else {
            LanternNative.disconnect()
            stopStreamUiOnly()
        }
    }

    private fun stopStreamUiOnly() {
        stopLocalMediaTracks()
        videoDecoder.stop()
        audioPlayer.stop()
        voicePlayer.stop()
        isStreamingState.value = false
        roomCodeState.value = null
        myRoomRoleState.value = "viewer"
        myMemberIdState.value = null
        activePresenterIdState.value = null
        activePresenterNameState.value = null
        remoteCamActiveState.value = false
        handRaisedState.value = false
        appliedPreJoinMedia = false
        roomMembers.clear()
        waitingRoomState.value = false
        activeRoomPinState.value = ""
        requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    }

    private fun readClipboardText(): String? {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val clip = cm.primaryClip ?: return null
        if (clip.itemCount <= 0) return null
        return clip.getItemAt(0).coerceToText(this)?.toString()?.trim()?.takeIf { it.isNotEmpty() }
    }

    private fun copyText(text: String, toastMsg: String) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("Lantern", text))
        Toast.makeText(this, toastMsg, Toast.LENGTH_SHORT).show()
    }

    @Composable
    private fun ConsoleScreen() {
        var activeTab by remember { mutableStateOf(ConsoleTab.CONNECT) }
        var coordUrl by coordUrlState
        var codeInput by codeInputState
        var pinInput by pinInputState
        var displayName by displayNameState
        var publicStun by publicStunState
        var preset by presetState
        var cfTurnKeyId by cfTurnKeyIdState
        var cfTurnApiToken by cfTurnApiTokenState
        var customTurnUrls by customTurnUrlsState
        var customTurnUser by customTurnUserState
        var customTurnCred by customTurnCredState
        var turnMaxBitrateKbps by turnMaxBitrateKbpsState
        var smartProbeEnabled by smartProbeEnabledState
        var showCustomTurn by remember { mutableStateOf(false) }

        var roomTitle by remember { mutableStateOf("Phòng họp") }
        var roomMode by remember { mutableStateOf("meeting") }
        var roomPin by remember { mutableStateOf("") }

        Scaffold(
            containerColor = Color(0xFF0E1117),
            bottomBar = {
                NavigationBar(containerColor = Color(0xFF161B22)) {
                    NavigationBarItem(
                        selected = activeTab == ConsoleTab.CONNECT,
                        onClick = { activeTab = ConsoleTab.CONNECT },
                        icon = { Text("⚡", fontSize = 18.sp) },
                        label = { Text("Tham gia") },
                    )
                    NavigationBarItem(
                        selected = activeTab == ConsoleTab.ROOM,
                        onClick = { activeTab = ConsoleTab.ROOM },
                        icon = { Text("👥", fontSize = 18.sp) },
                        label = { Text("Tạo phòng") },
                    )
                    NavigationBarItem(
                        selected = activeTab == ConsoleTab.SETTINGS,
                        onClick = { activeTab = ConsoleTab.SETTINGS },
                        icon = { Text("⚙", fontSize = 18.sp) },
                        label = { Text("Cài đặt") },
                    )
                }
            },
        ) { pad ->
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(pad)
                    .padding(16.dp)
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column {
                        Text(
                            "Lantern Stream v${BuildConfig.VERSION_NAME}",
                            fontSize = 22.sp,
                            fontWeight = FontWeight.Bold,
                            color = Color(0xFF58A6FF),
                        )
                        Text("Android Native · P2P UDP Trực tiếp", fontSize = 12.sp, color = Color(0xFF8B949E))
                    }
                    Surface(
                        color = Color(0xFF1F2937),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Text(
                            "0 Media Server",
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                            fontSize = 11.sp,
                            color = Color(0xFF3FB950),
                        )
                    }
                }

                when (activeTab) {
                    ConsoleTab.CONNECT -> {
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                Text("Tham gia Kết nối 1-1 hoặc Phòng họp", fontWeight = FontWeight.SemiBold)
                                Text(
                                    "Tự nhận diện mã 9 số / QR của máy PC (1-1) hoặc Phòng họp nhiều người.",
                                    fontSize = 12.sp,
                                    color = Color(0xFF8B949E),
                                )
                                val digitCount = codeInput.count { it.isDigit() }
                                val hasPartialCode = codeInput.isNotEmpty() && digitCount != 9
                                OutlinedTextField(
                                    value = codeInput,
                                    onValueChange = { raw ->
                                        val parsed = parseLanternQr(raw)
                                        if (parsed != null && parsed.structured) {
                                            Toast.makeText(
                                                this@MainActivity,
                                                "Đã nhận dòng mời — đang kết nối...",
                                                Toast.LENGTH_SHORT,
                                            ).show()
                                            joinFromParsed(parsed)
                                        } else {
                                            codeInput = raw.filter { c -> c.isDigit() || c == ' ' }.take(11)
                                        }
                                    },
                                    label = { Text("Dán dòng mời hoặc Mã 9 chữ số") },
                                    placeholder = { Text("VD: lantern://join?c=... hoặc 515 737 209") },
                                    isError = hasPartialCode,
                                    supportingText = if (hasPartialCode) {
                                        { Text("Cần đủ 9 chữ số ($digitCount/9)") }
                                    } else {
                                        null
                                    },
                                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Text),
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                OutlinedTextField(
                                    value = pinInput,
                                    onValueChange = { pinInput = it.take(16) },
                                    label = { Text("Mã PIN (để trống nếu là Phòng họp mở)") },
                                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                OutlinedTextField(
                                    value = displayName,
                                    onValueChange = { displayName = it.take(32) },
                                    label = { Text("Tên hiển thị") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                Text("Chất lượng nhận:", fontSize = 12.sp, color = Color(0xFF8B949E))
                                Row(
                                    modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                                ) {
                                    listOf(
                                        QualityPreset.MOBILE_4G to "480p · 4G",
                                        QualityPreset.BALANCED to "720p · 60fps",
                                        QualityPreset.HIGH_WIFI to "1080p · 60fps",
                                        QualityPreset.QUAD_HD_2K to "2K · 60fps",
                                    ).forEach { (p, shortLbl) ->
                                        FilterChip(
                                            selected = preset == p,
                                            onClick = { preset = p },
                                            label = { Text(shortLbl, fontSize = 11.sp) },
                                        )
                                    }
                                }
                                Button(
                                    onClick = {
                                        startJoin(coordUrl, codeInput, pinInput, displayName, publicStun, preset)
                                    },
                                    modifier = Modifier.fillMaxWidth().height(48.dp),
                                ) {
                                    Text("Kết nối ngay (P2P UDP)", fontWeight = FontWeight.Bold)
                                }
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    OutlinedButton(
                                        onClick = {
                                            val clip = readClipboardText()
                                            val parsed = clip?.let { parseLanternQr(it) }
                                            if (parsed != null) {
                                                joinFromParsed(parsed)
                                            } else {
                                                Toast.makeText(
                                                    this@MainActivity,
                                                    "Clipboard chưa có dòng mời hoặc mã 9 số",
                                                    Toast.LENGTH_SHORT,
                                                ).show()
                                            }
                                        },
                                        modifier = Modifier.weight(1f).height(46.dp),
                                    ) {
                                        Text("📋 Dán & Vào", fontWeight = FontWeight.SemiBold)
                                    }
                                    OutlinedButton(
                                        onClick = {
                                            val ok = ContextCompat.checkSelfPermission(
                                                this@MainActivity,
                                                Manifest.permission.CAMERA,
                                            ) == PackageManager.PERMISSION_GRANTED
                                            if (ok) {
                                                showQrScannerState.value = true
                                            } else {
                                                cameraPermLauncher.launch(Manifest.permission.CAMERA)
                                            }
                                        },
                                        modifier = Modifier.weight(1f).height(46.dp),
                                    ) {
                                        Text("📷 Quét QR", fontWeight = FontWeight.SemiBold)
                                    }
                                }
                                Text(statusTextState.value, fontSize = 13.sp, color = Color(0xFF8B949E))
                            }
                        }
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                Text("Phân biệt 2 chế độ trên Lantern", fontWeight = FontWeight.SemiBold, fontSize = 14.sp)
                                Text(
                                    "⚡ Kết nối 1-1: Xem hoặc điều khiển riêng 1 máy PC (cần PIN 6 số hoặc quét QR vé mời 1 lần).",
                                    fontSize = 12.sp,
                                    color = Color(0xFF8B949E),
                                )
                                Text(
                                    "👥 Phòng họp: Nhiều người cùng vào — có Mic, Camera, Chat, chia sẻ màn hình; Chủ phòng quản lý quyền.",
                                    fontSize = 12.sp,
                                    color = Color(0xFF8B949E),
                                )
                            }
                        }
                    }
                    ConsoleTab.ROOM -> {
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                Text("Tạo Phòng họp (Nhiều người · Mic · Cam · Chat)", fontWeight = FontWeight.SemiBold)
                                Text(
                                    "Chủ phòng có toàn quyền quản lý quyền chia sẻ màn hình và tắt Mic/Cam thành viên ngay trong phòng.",
                                    fontSize = 12.sp,
                                    color = Color(0xFF8B949E),
                                )
                                OutlinedTextField(
                                    value = roomTitle,
                                    onValueChange = { roomTitle = it.take(60) },
                                    label = { Text("Tên phòng") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                listOf(
                                    Triple(
                                        "meeting",
                                        "👥 Phòng họp",
                                        "Họp nhóm hoặc trình chiếu — Chủ phòng tùy chỉnh quyền chia sẻ màn hình, Mic & Camera.",
                                    ),
                                    Triple(
                                        "remote_control",
                                        "🖱 Phòng hỗ trợ kỹ thuật",
                                        "Phòng họp có thêm quyền điều khiển chuột/phím từ xa khi được cấp phép.",
                                    ),
                                ).forEach { (m, cardTitle, cardDesc) ->
                                    val isSelected = roomMode == m
                                    Surface(
                                        onClick = {
                                            roomMode = m
                                            val isDefaultTitle = roomTitle.isBlank() ||
                                                roomTitle == "Phòng họp" ||
                                                roomTitle == "Phòng họp nhóm" ||
                                                roomTitle == "Phòng hỗ trợ kỹ thuật"
                                            if (isDefaultTitle) {
                                                roomTitle = when (m) {
                                                    "remote_control" -> "Phòng hỗ trợ kỹ thuật"
                                                    else -> "Phòng họp"
                                                }
                                            }
                                        },
                                        shape = RoundedCornerShape(10.dp),
                                        color = if (isSelected) Color(0xFF1F2D3D) else Color(0xFF1C2128),
                                        border = BorderStroke(
                                            width = if (isSelected) 1.5.dp else 1.dp,
                                            color = if (isSelected) Color(0xFF58A6FF) else Color(0xFF30363D),
                                        ),
                                        modifier = Modifier.fillMaxWidth(),
                                    ) {
                                        Column(
                                            modifier = Modifier.padding(12.dp),
                                            verticalArrangement = Arrangement.spacedBy(3.dp),
                                        ) {
                                            Text(
                                                cardTitle,
                                                fontWeight = FontWeight.SemiBold,
                                                fontSize = 14.sp,
                                                color = if (isSelected) Color(0xFF58A6FF) else Color(0xFFE6EDF3),
                                            )
                                            Text(
                                                cardDesc,
                                                fontSize = 12.sp,
                                                color = Color(0xFF8B949E),
                                            )
                                        }
                                    }
                                }
                                OutlinedTextField(
                                    value = roomPin,
                                    onValueChange = { roomPin = it.take(16) },
                                    label = { Text("PIN phòng (tuỳ chọn)") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                Button(
                                    onClick = {
                                        preJoinMicWant.value = false
                                        preJoinCamWant.value = false
                                        pendingPreJoinState.value = PendingPreJoin(
                                            coordUrl = coordUrl,
                                            title = roomTitle,
                                            mode = roomMode,
                                            pin = roomPin,
                                            publicStun = publicStun,
                                            preset = preset,
                                        )
                                    },
                                    modifier = Modifier.fillMaxWidth().height(48.dp),
                                ) {
                                    Text(
                                        when (roomMode) {
                                            "remote_control" -> "🖱 Tạo & Vào Phòng hỗ trợ"
                                            else -> "👥 Tạo & Vào Phòng họp"
                                        },
                                        fontWeight = FontWeight.Bold,
                                    )
                                }
                            }
                        }
                    }
                    ConsoleTab.SETTINGS -> {
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                Text("Cấu hình Chất lượng & Kết nối", fontWeight = FontWeight.SemiBold)
                                OutlinedTextField(
                                    value = coordUrl,
                                    onValueChange = { coordUrl = it },
                                    label = { Text("Coordinator URL") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                Text("Chất lượng luồng video:", fontSize = 13.sp, color = Color(0xFF8B949E))
                                QualityPreset.entries.forEach { p ->
                                    Row(
                                        modifier = Modifier.fillMaxWidth(),
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        RadioButton(selected = preset == p, onClick = { preset = p })
                                        Text(p.label, fontSize = 14.sp)
                                    }
                                }
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Column(Modifier.weight(1f)) {
                                        Text("STUN công cộng (Google/Cloudflare)")
                                        Text("Mặc định BẬT để đục lỗ P2P UDP khác mạng (0 media)", fontSize = 12.sp, color = Color(0xFF8B949E))
                                    }
                                    Switch(checked = publicStun, onCheckedChange = { publicStun = it })
                                }
                            }
                        }
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                Text("🌐 TURN Relay (BYO-TURN & Bóp Bitrate)", fontWeight = FontWeight.SemiBold)
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Column(Modifier.weight(1f)) {
                                        Text("Smart Probe (chuyển TURN khi P2P chậm >60ms)")
                                        Text(
                                            "Mặc định TẮT: chỉ fallback TURN khi NAT/4G chặn hoàn toàn P2P để tránh tốn quota.",
                                            fontSize = 12.sp,
                                            color = Color(0xFF8B949E),
                                        )
                                    }
                                    Switch(
                                        checked = smartProbeEnabled,
                                        onCheckedChange = {
                                            smartProbeEnabled = it
                                            syncTurnConfigToNative()
                                        },
                                    )
                                }
                                Text(
                                    "Giới hạn Bitrate khi qua TURN:",
                                    fontSize = 13.sp,
                                    color = Color(0xFF8B949E),
                                )
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .horizontalScroll(rememberScrollState()),
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    listOf(
                                        1000 to "1 Mbps",
                                        1500 to "1.5 Mbps",
                                        2500 to "2.5 Mbps",
                                        4000 to "4 Mbps",
                                        6000 to "6 Mbps",
                                    ).forEach { (kbps, lbl) ->
                                        FilterChip(
                                            selected = turnMaxBitrateKbps == kbps,
                                            onClick = {
                                                turnMaxBitrateKbps = kbps
                                                syncTurnConfigToNative()
                                            },
                                            label = { Text(lbl, fontSize = 12.sp) },
                                        )
                                    }
                                }
                                OutlinedTextField(
                                    value = cfTurnKeyId,
                                    onValueChange = { cfTurnKeyId = it },
                                    label = { Text("Cloudflare TURN Key ID (BYO · 1000GB/tháng)") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                OutlinedTextField(
                                    value = cfTurnApiToken,
                                    onValueChange = { cfTurnApiToken = it },
                                    label = { Text("Cloudflare API Token (chỉ gọi trực tiếp từ máy)") },
                                    singleLine = true,
                                    visualTransformation = PasswordVisualTransformation(),
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                TextButton(
                                    onClick = { showCustomTurn = !showCustomTurn },
                                    contentPadding = PaddingValues(0.dp),
                                ) {
                                    Text(
                                        if (showCustomTurn) "▼ Ẩn Custom RFC 5766 TURN" else "▶ Custom RFC 5766 TURN (coturn / Metered.ca)",
                                        fontSize = 13.sp,
                                        color = Color(0xFF58A6FF),
                                    )
                                }
                                if (showCustomTurn) {
                                    OutlinedTextField(
                                        value = customTurnUrls,
                                        onValueChange = { customTurnUrls = it },
                                        label = { Text("Custom TURN URLs (turn:host:3478, phân cách dấu phẩy)") },
                                        singleLine = true,
                                        modifier = Modifier.fillMaxWidth(),
                                    )
                                    OutlinedTextField(
                                        value = customTurnUser,
                                        onValueChange = { customTurnUser = it },
                                        label = { Text("Custom TURN Username") },
                                        singleLine = true,
                                        modifier = Modifier.fillMaxWidth(),
                                    )
                                    OutlinedTextField(
                                        value = customTurnCred,
                                        onValueChange = { customTurnCred = it },
                                        label = { Text("Custom TURN Credential") },
                                        singleLine = true,
                                        visualTransformation = PasswordVisualTransformation(),
                                        modifier = Modifier.fillMaxWidth(),
                                    )
                                }
                                Button(
                                    onClick = {
                                        saveAndSyncTurnConfig()
                                        Toast.makeText(this@MainActivity, "Đã lưu cấu hình TURN", Toast.LENGTH_SHORT).show()
                                    },
                                    modifier = Modifier.fillMaxWidth(),
                                ) {
                                    Text("💾 Lưu cấu hình TURN")
                                }
                            }
                        }
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                Text("Thông tin ứng dụng", fontWeight = FontWeight.SemiBold)
                                Text(
                                    "Phiên bản: v${BuildConfig.VERSION_NAME} (build ${BuildConfig.VERSION_CODE})",
                                    fontSize = 14.sp,
                                    color = Color(0xFF58A6FF),
                                )
                                Text(
                                    "Giao thức: Zero-Knowledge X25519 · Mini-ARQ · Auto-ABR · RS FEC",
                                    fontSize = 12.sp,
                                    color = Color(0xFF8B949E),
                                )
                            }
                        }
                    }
                }
            }
        }
    }

    @Composable
    private fun StreamStageScreen() {
        var showHud by remember { mutableStateOf(true) }
        var showKeyboardDialog by remember { mutableStateOf(false) }
        var showChatDialog by remember { mutableStateOf(false) }
        var showParticipantsDialog by remember { mutableStateOf(false) }
        var typedText by remember { mutableStateOf("") }
        var chatDraft by remember { mutableStateOf("") }
        val context = LocalContext.current
        val isCurrentlyLandscape = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE

        BoxWithConstraints(modifier = Modifier.fillMaxSize().background(Color.Black)) {
            val aspect = (videoWidthState.intValue.coerceAtLeast(1).toFloat() / videoHeightState.intValue.coerceAtLeast(1).toFloat()).coerceIn(0.4f, 3.5f)
            val boxAspect = if (maxHeight > 0.dp) maxWidth / maxHeight else 1f
            val videoModifier = if (boxAspect > aspect) {
                Modifier.align(Alignment.Center).fillMaxHeight().aspectRatio(aspect, matchHeightConstraintsFirst = true)
            } else {
                Modifier.align(Alignment.Center).fillMaxWidth().aspectRatio(aspect, matchHeightConstraintsFirst = false)
            }
            AndroidView(
                modifier = videoModifier,
                factory = { ctx ->
                    var downX = 0f
                    var downY = 0f
                    var downMs = 0L
                    var maxPointers = 0
                    var prevTwoY = 0f
                    var sentScroll = false

                    SurfaceView(ctx).apply {
                        holder.addCallback(object : SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: SurfaceHolder) {
                                videoDecoder.attachSurface(holder.surface)
                            }
                            override fun surfaceChanged(holder: SurfaceHolder, f: Int, w: Int, h: Int) {
                                videoDecoder.attachSurface(holder.surface)
                            }
                            override fun surfaceDestroyed(holder: SurfaceHolder) {
                                videoDecoder.attachSurface(null)
                            }
                        })
                        setOnTouchListener { v, ev ->
                            if (viewOnlyState.value) {
                                if (ev.actionMasked == MotionEvent.ACTION_UP) {
                                    showHud = !showHud
                                }
                                return@setOnTouchListener true
                            }
                            val w = v.width.coerceAtLeast(1).toFloat()
                            val h = v.height.coerceAtLeast(1).toFloat()
                            fun normX(px: Float) = ((px / w).coerceIn(0f, 1f) * 65535f).toInt()
                            fun normY(py: Float) = ((py / h).coerceIn(0f, 1f) * 65535f).toInt()

                            when (ev.actionMasked) {
                                MotionEvent.ACTION_DOWN -> {
                                    downX = ev.x
                                    downY = ev.y
                                    downMs = System.currentTimeMillis()
                                    maxPointers = 1
                                    sentScroll = false
                                    LanternNative.sendJson("{\"t\":\"abs\",\"x\":${normX(ev.x)},\"y\":${normY(ev.y)}}")
                                }
                                MotionEvent.ACTION_POINTER_DOWN -> {
                                    maxPointers = maxOf(maxPointers, ev.pointerCount)
                                    if (ev.pointerCount == 2) {
                                        prevTwoY = (ev.getY(0) + ev.getY(1)) / 2f
                                    }
                                }
                                MotionEvent.ACTION_MOVE -> {
                                    maxPointers = maxOf(maxPointers, ev.pointerCount)
                                    if (ev.pointerCount >= 2) {
                                        val midY = (ev.getY(0) + ev.getY(1)) / 2f
                                        val dy = ((midY - prevTwoY) * 2.5f).toInt()
                                        if (abs(dy) >= 6) {
                                            LanternNative.sendJson("{\"t\":\"wheel\",\"dy\":$dy}")
                                            prevTwoY = midY
                                            sentScroll = true
                                        }
                                    } else {
                                        LanternNative.sendJson("{\"t\":\"abs\",\"x\":${normX(ev.x)},\"y\":${normY(ev.y)}}")
                                    }
                                }
                                MotionEvent.ACTION_UP -> {
                                    val dt = System.currentTimeMillis() - downMs
                                    val moved = hypotDist(ev.x - downX, ev.y - downY)
                                    if (maxPointers >= 2 && !sentScroll && dt < 350) {
                                        LanternNative.sendJson("{\"t\":\"btn\",\"b\":3,\"d\":true}")
                                        LanternNative.sendJson("{\"t\":\"btn\",\"b\":3,\"d\":false}")
                                    } else if (moved < 18f) {
                                        val btn = if (dt >= 450L) 3 else 1
                                        LanternNative.sendJson("{\"t\":\"abs\",\"x\":${normX(ev.x)},\"y\":${normY(ev.y)}}")
                                        LanternNative.sendJson("{\"t\":\"btn\",\"b\":$btn,\"d\":true}")
                                        LanternNative.sendJson("{\"t\":\"btn\",\"b\":$btn,\"d\":false}")
                                    }
                                }
                            }
                            true
                        }
                    }
                },
            )

            if (waitingRoomState.value) {
                Box(Modifier.fillMaxSize().background(Color(0xAA000000)), contentAlignment = Alignment.Center) {
                    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                        Column(Modifier.padding(24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                            CircularProgressIndicator()
                            Spacer(Modifier.height(12.dp))
                            Text("Đang ở phòng chờ — đợi chủ phòng duyệt vào", fontWeight = FontWeight.SemiBold)
                            Spacer(Modifier.height(12.dp))
                            OutlinedButton(onClick = { stopSession() }) { Text("Rời phòng") }
                        }
                    }
                }
            } else if (roomCodeState.value != null && activePresenterIdState.value.isNullOrEmpty() && !remoteCamActiveState.value && !screenShareOnState.value) {
                val rc = roomCodeState.value ?: ""
                val isOwner = myRoomRoleState.value == "owner"
                val canShareNow = isOwner || myRoomRoleState.value == "presenter" || allowAnyoneShareState.value
                Box(Modifier.fillMaxSize().background(Color(0xCC0D1117)), contentAlignment = Alignment.Center) {
                    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                        Column(
                            Modifier.padding(22.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Text("Phòng họp đã sẵn sàng", fontWeight = FontWeight.Bold, fontSize = 18.sp)
                            Text("Mã phòng: $rc", color = Color(0xFF58A6FF), fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                            Text(
                                "${roomMembers.size.coerceAtLeast(1)} thành viên · Bật Mic, Camera hoặc Chia sẻ màn hình bên dưới",
                                color = Color(0xFF8B949E),
                                fontSize = 12.sp,
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                Button(
                                    onClick = { toggleMic(!micOnState.value) },
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = if (micOnState.value) Color(0xFF238636) else Color(0xFF30363D),
                                    ),
                                ) { Text(if (micOnState.value) "🎤 Đang bật Mic" else "🎤 Bật Mic") }
                                Button(
                                    onClick = { toggleCamera(!camOnState.value) },
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = if (camOnState.value) Color(0xFF238636) else Color(0xFF30363D),
                                    ),
                                ) { Text(if (camOnState.value) "📷 Đang bật Cam" else "📷 Bật Cam") }
                            }
                            if (canShareNow) {
                                Button(
                                    onClick = { toggleScreenShare(true) },
                                    modifier = Modifier.fillMaxWidth(),
                                ) { Text("🖥 Chia sẻ màn hình điện thoại") }
                            } else {
                                OutlinedButton(
                                    onClick = {
                                        LanternNative.sendJson("{\"type\":\"request_share\"}")
                                        Toast.makeText(context, "Đã gửi yêu cầu xin chia sẻ màn hình", Toast.LENGTH_SHORT).show()
                                    },
                                    modifier = Modifier.fillMaxWidth(),
                                ) { Text("✋ Xin quyền chia sẻ màn hình") }
                            }
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                OutlinedButton(
                                    onClick = {
                                        val link = buildLanternInviteLink(rc, activeRoomPinState.value, coordUrlState.value)
                                        copyText(link, "Đã copy dòng mời — gửi để vào ngay")
                                    },
                                ) { Text("📋 Copy dòng mời") }
                                OutlinedButton(onClick = { copyText(rc, "Đã copy mã phòng") }) { Text("Copy mã") }
                                OutlinedButton(onClick = { stopSession() }) { Text("Rời phòng") }
                            }
                        }
                    }
                }
            }

            if (showHud) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .align(Alignment.TopCenter)
                        .background(Color(0xBB0D1117))
                        .statusBarsPadding()
                        .padding(horizontal = 12.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(
                                "${transportState.value} · ${fpsState.intValue} FPS · ${kbpsState.intValue} kbps · ${videoResState.value}",
                                color = Color(0xFF58A6FF),
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                            )
                            roomCodeState.value?.let { rc ->
                                Text("Phòng: $rc (${roomTitleState.value})", color = Color(0xFF8B949E), fontSize = 11.sp)
                            }
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            TextButton(onClick = { showHud = false }) { Text("Ẩn") }
                            Button(
                                onClick = { stopSession() },
                                colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFDA3633)),
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                            ) {
                                Text(
                                    if (roomCodeState.value != null && myRoomRoleState.value == "owner") "Đóng phòng" else "Ngắt",
                                    fontSize = 12.sp,
                                )
                            }
                        }
                    }

                    Row(
                        modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        AssistChip(
                            onClick = {
                                requestedOrientation = if (isCurrentlyLandscape) {
                                    ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT
                                } else {
                                    ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
                                }
                            },
                            label = { Text(if (isCurrentlyLandscape) "🔄 Dọc" else "🔄 Ngang", fontSize = 11.sp) },
                        )
                        AssistChip(
                            onClick = {
                                if (roomCodeState.value == null || roomModeState.value == "remote_control") {
                                    viewOnlyState.value = !viewOnlyState.value
                                } else {
                                    Toast.makeText(context, "Phòng họp đang khoá chế độ Chỉ xem", Toast.LENGTH_SHORT).show()
                                }
                            },
                            label = { Text(if (viewOnlyState.value) "👁 Chỉ xem" else "🖱 Điều khiển", fontSize = 11.sp) },
                        )
                        AssistChip(
                            onClick = { showKeyboardDialog = true },
                            label = { Text("⌨ Phím", fontSize = 11.sp) },
                        )
                        AssistChip(
                            onClick = {
                                val next = !audioMutedState.value
                                audioMutedState.value = next
                                audioPlayer.setMuted(next)
                                voicePlayer.setMuted(next)
                            },
                            label = { Text(if (audioMutedState.value) "🔇 Loa tắt" else "🔊 Loa", fontSize = 11.sp) },
                        )
                        if (roomCodeState.value != null) {
                            val isOwner = myRoomRoleState.value == "owner"
                            val canShareNow = isOwner || myRoomRoleState.value == "presenter" || allowAnyoneShareState.value
                            AssistChip(
                                onClick = { toggleMic(!micOnState.value) },
                                colors = AssistChipDefaults.assistChipColors(
                                    containerColor = if (micOnState.value) Color(0xFF1F4D2B) else Color.Transparent,
                                ),
                                label = { Text(if (micOnState.value) "🎤 Mic BẬT" else "🎤 Mic", fontSize = 11.sp) },
                            )
                            AssistChip(
                                onClick = { toggleCamera(!camOnState.value) },
                                colors = AssistChipDefaults.assistChipColors(
                                    containerColor = if (camOnState.value) Color(0xFF1F4D2B) else Color.Transparent,
                                ),
                                label = { Text(if (camOnState.value) "📷 Cam BẬT" else "📷 Cam", fontSize = 11.sp) },
                            )
                            if (camOnState.value) {
                                AssistChip(
                                    onClick = { switchCamera() },
                                    label = { Text(if (camFrontState.value) "🔄 Cam sau" else "🔄 Cam trước", fontSize = 11.sp) },
                                )
                            }
                            if (screenShareOnState.value) {
                                AssistChip(
                                    onClick = { toggleScreenShare(false) },
                                    colors = AssistChipDefaults.assistChipColors(containerColor = Color(0xFF7A2828)),
                                    label = { Text("⏹ Dừng chia sẻ", fontSize = 11.sp) },
                                )
                            } else if (canShareNow) {
                                AssistChip(
                                    onClick = { toggleScreenShare(true) },
                                    label = { Text("🖥 Chia sẻ màn", fontSize = 11.sp) },
                                )
                            } else {
                                AssistChip(
                                    onClick = {
                                        LanternNative.sendJson("{\"type\":\"request_share\"}")
                                        Toast.makeText(context, "Đã gửi xin quyền chia sẻ", Toast.LENGTH_SHORT).show()
                                    },
                                    label = { Text("✋ Xin chia sẻ", fontSize = 11.sp) },
                                )
                            }
                            AssistChip(
                                onClick = {
                                    handRaisedState.value = !handRaisedState.value
                                    syncRoomMediaState()
                                },
                                colors = AssistChipDefaults.assistChipColors(
                                    containerColor = if (handRaisedState.value) Color(0xFF5A430D) else Color.Transparent,
                                ),
                                label = { Text(if (handRaisedState.value) "✋ Đang giơ tay" else "✋ Giơ tay", fontSize = 11.sp) },
                            )
                            AssistChip(
                                onClick = { showParticipantsDialog = true },
                                label = { Text("👥 ${roomMembers.size.coerceAtLeast(1)}", fontSize = 11.sp) },
                            )
                            AssistChip(
                                onClick = { showChatDialog = true },
                                label = { Text("💬 Chat (${chatMessages.size})", fontSize = 11.sp) },
                            )
                            AssistChip(
                                onClick = {
                                    val rc = roomCodeState.value ?: ""
                                    val link = buildLanternInviteLink(rc, activeRoomPinState.value, coordUrlState.value)
                                    copyText(link, "Đã copy dòng mời — gửi để vào ngay")
                                },
                                label = { Text("📋 Dòng mời", fontSize = 11.sp) },
                            )
                            AssistChip(
                                onClick = { copyText(roomCodeState.value ?: "", "Đã copy mã phòng") },
                                label = { Text("Copy mã", fontSize = 11.sp) },
                            )
                        } else {
                            AssistChip(
                                onClick = { LanternNative.sendJson("{\"t\":\"idr\"}") },
                                label = { Text("Làm mới hình", fontSize = 11.sp) },
                            )
                        }
                    }
                }
            } else {
                FloatingActionButton(
                    onClick = { showHud = true },
                    modifier = Modifier.align(Alignment.TopEnd).statusBarsPadding().padding(12.dp).size(42.dp),
                    containerColor = Color(0xAA161B22),
                ) {
                    Text("☰", color = Color.White)
                }
            }
        }

        if (showKeyboardDialog) {
            AlertDialog(
                onDismissRequest = { showKeyboardDialog = false },
                title = { Text("Bàn phím gửi sang PC") },
                text = {
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedTextField(
                            value = typedText,
                            onValueChange = { typedText = it },
                            label = { Text("Nhập văn bản (hỗ trợ Tiếng Việt)") },
                            maxLines = 3,
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            listOf("Enter" to 13, "Esc" to 27, "Bksp" to 8, "Tab" to 9).forEach { (lbl, vk) ->
                                OutlinedButton(
                                    onClick = {
                                        LanternNative.sendJson("{\"t\":\"key\",\"vk\":$vk,\"d\":true}")
                                        LanternNative.sendJson("{\"t\":\"key\",\"vk\":$vk,\"d\":false}")
                                    },
                                    contentPadding = PaddingValues(horizontal = 8.dp),
                                ) { Text(lbl, fontSize = 11.sp) }
                            }
                        }
                    }
                },
                confirmButton = {
                    Button(onClick = {
                        if (typedText.isNotEmpty()) {
                            val obj = JSONObject().put("t", "text").put("text", typedText)
                            LanternNative.sendJson(obj.toString())
                            typedText = ""
                        }
                        showKeyboardDialog = false
                    }) { Text("Gửi chữ") }
                },
                dismissButton = {
                    TextButton(onClick = { showKeyboardDialog = false }) { Text("Đóng") }
                },
            )
        }

        if (showChatDialog) {
            AlertDialog(
                onDismissRequest = { showChatDialog = false },
                title = { Text("Chat Phòng họp") },
                text = {
                    Column(Modifier.heightIn(max = 320.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        LazyColumn(Modifier.weight(1f, fill = false)) {
                            items(chatMessages) { (who, msg) ->
                                Text("$who: $msg", fontSize = 13.sp, modifier = Modifier.padding(vertical = 2.dp))
                            }
                        }
                        OutlinedTextField(
                            value = chatDraft,
                            onValueChange = { chatDraft = it.take(500) },
                            label = { Text("Nhập tin nhắn") },
                            singleLine = true,
                        )
                    }
                },
                confirmButton = {
                    Button(onClick = {
                        val clean = chatDraft.trim()
                        if (clean.isNotEmpty()) {
                            val obj = JSONObject().put("type", "room_chat").put("text", clean)
                            LanternNative.sendJson(obj.toString())
                            chatDraft = ""
                        }
                    }) { Text("Gửi") }
                },
                dismissButton = {
                    TextButton(onClick = { showChatDialog = false }) { Text("Đóng") }
                },
            )
        }

        if (showParticipantsDialog) {
            val isOwner = myRoomRoleState.value == "owner"
            AlertDialog(
                onDismissRequest = { showParticipantsDialog = false },
                title = { Text("Thành viên (${roomMembers.size}) & Cài đặt phòng") },
                text = {
                    Column(
                        Modifier.heightIn(max = 380.dp).verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (isOwner) {
                            Row(
                                Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text("Cho phép mọi người chia sẻ màn", fontSize = 13.sp, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = allowAnyoneShareState.value,
                                    onCheckedChange = {
                                        LanternNative.sendJson(
                                            JSONObject().put("type", "update_room").put("allow_anyone_share", it).toString(),
                                        )
                                    },
                                )
                            }
                            Row(
                                Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text("Bật phòng chờ duyệt", fontSize = 13.sp, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = roomWaitingEnabledState.value,
                                    onCheckedChange = {
                                        LanternNative.sendJson(
                                            JSONObject().put("type", "update_room").put("waiting_room", it).toString(),
                                        )
                                    },
                                )
                            }
                            Row(
                                Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text("Khoá phòng (chặn vào mới)", fontSize = 13.sp, modifier = Modifier.weight(1f))
                                Switch(
                                    checked = roomLockedState.value,
                                    onCheckedChange = {
                                        LanternNative.sendJson(
                                            JSONObject().put("type", "update_room").put("locked", it).toString(),
                                        )
                                    },
                                )
                            }
                            HorizontalDivider()
                        }
                        roomMembers.forEach { m ->
                            val badges = buildString {
                                if (m.role == "owner") append("👑 ")
                                if (m.micOn) append("🎤 ")
                                if (m.camOn) append("📷 ")
                                if (m.handRaised) append("✋ ")
                                if (!m.approved) append("⏳ ")
                            }
                            Row(
                                Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text("$badges${m.name}", fontSize = 13.sp, modifier = Modifier.weight(1f))
                                if (isOwner && m.id != myMemberIdState.value) {
                                    Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                                        if (!m.approved) {
                                            TextButton(
                                                onClick = {
                                                    LanternNative.sendJson(
                                                        JSONObject().put("type", "approve_member").put("member_id", m.id).put("approve", true).toString(),
                                                    )
                                                },
                                            ) { Text("Duyệt", fontSize = 11.sp) }
                                        }
                                        if (m.micOn) {
                                            TextButton(
                                                onClick = {
                                                    LanternNative.sendJson(
                                                        JSONObject().put("type", "director_mute_mic").put("member_id", m.id).toString(),
                                                    )
                                                },
                                            ) { Text("Tắt Mic", fontSize = 11.sp) }
                                        }
                                        if (m.camOn) {
                                            TextButton(
                                                onClick = {
                                                    LanternNative.sendJson(
                                                        JSONObject().put("type", "director_stop_cam").put("member_id", m.id).toString(),
                                                    )
                                                },
                                            ) { Text("Tắt Cam", fontSize = 11.sp) }
                                        }
                                        TextButton(
                                            onClick = {
                                                LanternNative.sendJson(
                                                    JSONObject().put("type", "kick_member").put("member_id", m.id).toString(),
                                                )
                                            },
                                        ) { Text("Đuổi", fontSize = 11.sp, color = Color(0xFFF85149)) }
                                    }
                                }
                            }
                        }
                    }
                },
                confirmButton = {
                    TextButton(onClick = { showParticipantsDialog = false }) { Text("Đóng") }
                },
            )
        }
    }

    private fun hypotDist(dx: Float, dy: Float): Float = kotlin.math.sqrt(dx * dx + dy * dy)
}
