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
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicLong

class MainActivity : ComponentActivity() {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val bytesCounter = AtomicLong(0)

    internal lateinit var videoDecoder: HardwareVideoDecoder
    internal lateinit var audioPlayer: OpusAudioPlayer
    internal lateinit var voiceMixer: VoiceMixerPlayer
    private val micCapturer = AndroidMicCapturer()
    private val cameraCapturer = AndroidCameraCapturer()
    private val screenCapturer = AndroidScreenCapturer()

    internal val isStreamingState = mutableStateOf(false)
    private val statusTextState = mutableStateOf("Sẵn sàng kết nối P2P UDP (0 media qua Coordinator)")
    internal val transportState = mutableStateOf("Chưa kết nối")
    internal val roomCodeState = mutableStateOf<String?>(null)
    internal val roomTitleState = mutableStateOf("")
    internal val roomModeState = mutableStateOf("meeting")
    internal val myRoomRoleState = mutableStateOf("viewer")
    internal val waitingRoomState = mutableStateOf(false)
    internal val viewOnlyState = mutableStateOf(true)
    internal val myMemberIdState = mutableStateOf<String?>(null)
    internal val activePresenterIdState = mutableStateOf<String?>(null)
    private val activePresenterNameState = mutableStateOf<String?>(null)
    internal val allowAnyoneShareState = mutableStateOf(true)
    internal val roomWaitingEnabledState = mutableStateOf(false)
    internal val roomLockedState = mutableStateOf(false)
    internal val audioMutedState = mutableStateOf(false)
    internal val micOnState = mutableStateOf(false)
    internal val camOnState = mutableStateOf(false)
    internal val camFrontState = mutableStateOf(true)
    internal val screenShareOnState = mutableStateOf(false)
    internal val handRaisedState = mutableStateOf(false)
    internal val remoteCamActiveState = mutableStateOf(false)
    internal val roomMembers = mutableStateListOf<RoomMemberUi>()
    private val pendingPreJoinState = mutableStateOf<PendingPreJoin?>(null)
    private val preJoinMicWant = mutableStateOf(false)
    private val preJoinCamWant = mutableStateOf(false)
    private var appliedPreJoinMedia = false
    private var pendingPermAction: (() -> Unit)? = null

    internal val fpsState = mutableIntStateOf(0)
    internal val kbpsState = mutableIntStateOf(0)
    internal val videoWidthState = mutableIntStateOf(1280)
    internal val videoHeightState = mutableIntStateOf(720)
    internal val videoResState = mutableStateOf("1280x720")
    private val showQrScannerState = mutableStateOf(false)
    internal val chatMessages = mutableStateListOf<Pair<String, String>>()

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
                val quality = presetState.value
                val capKbps = if (transportState.value.contains("TURN", ignoreCase = true)) {
                    minOf(quality.bitrate, turnMaxBitrateKbpsState.intValue)
                } else {
                    quality.bitrate
                }
                if (mp != null && screenCapturer.start(this, mp, quality, capKbps) {
                    Log.i("LanternScreen", "Android stopped projection; sending stop_share")
                    if (screenShareOnState.value) toggleScreenShare(false)
                }) {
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

    internal val coordUrlState = mutableStateOf(DEFAULT_COORD_URL)
    private val codeInputState = mutableStateOf("")
    private val pinInputState = mutableStateOf("")
    internal val activeRoomPinState = mutableStateOf("")
    private val displayNameState = mutableStateOf(android.os.Build.MODEL ?: "Android")
    private val publicStunState = mutableStateOf(true)
    private val presetState = mutableStateOf(QualityPreset())
    private val turnEnabledState = mutableStateOf(false)
    private val turnEndpointState = mutableStateOf("")
    private val turnUsernameState = mutableStateOf("")
    private val turnSecretState = mutableStateOf("")
    private val turnMaxBitrateKbpsState = mutableIntStateOf(2500)
    private val smartProbeEnabledState = mutableStateOf(false)

    private fun currentTurnConfig(): TurnConfigData = TurnConfigData(
        enabled = turnEnabledState.value,
        endpoint = turnEndpointState.value,
        username = turnUsernameState.value,
        secret = turnSecretState.value,
        maxBitrateKbps = turnMaxBitrateKbpsState.intValue,
        smartProbeEnabled = smartProbeEnabledState.value,
    )

    private fun loadAndSyncTurnConfig() {
        val cfg = TurnConfigStore.loadAndSync(this)
        turnEnabledState.value = cfg.enabled
        turnEndpointState.value = cfg.endpoint
        turnUsernameState.value = cfg.username
        turnSecretState.value = cfg.secret
        turnMaxBitrateKbpsState.intValue = cfg.maxBitrateKbps
        smartProbeEnabledState.value = cfg.smartProbeEnabled
    }

    private fun saveAndSyncTurnConfig(): Boolean =
        TurnConfigStore.saveAndSync(this, currentTurnConfig())

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        LanternNative.init()
        loadAndSyncTurnConfig()

        audioPlayer = OpusAudioPlayer(2)
        voiceMixer = VoiceMixerPlayer()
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
            MaterialTheme(
                colorScheme = darkColorScheme(
                    background = Color(0xFF0E1117),
                    surface = Color(0xFF161B22),
                    surfaceVariant = Color(0xFF21262D),
                    onBackground = Color(0xFFF0F6FC),
                    onSurface = Color(0xFFF0F6FC),
                    onSurfaceVariant = Color(0xFF8B949E),
                ),
            ) {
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
        voiceMixer.stop()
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

    internal fun syncRoomMediaState() {
        if (roomCodeState.value == null) return
        val obj = JSONObject()
            .put("type", "media_state")
            .put("mic_on", micOnState.value)
            .put("cam_on", camOnState.value)
            .put("hand_raised", handRaisedState.value)
            .put("noise_filter", true)
        LanternNative.sendJson(obj.toString())
    }

    internal fun toggleMic(enable: Boolean) {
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

    internal fun toggleCamera(enable: Boolean) {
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

    internal fun switchCamera() {
        if (!camOnState.value) return
        if (cameraCapturer.switchCamera(this)) {
            camFrontState.value = cameraCapturer.isFront()
        }
    }

    internal fun toggleScreenShare(enable: Boolean) {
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
        override fun onMediaFrame(peerTag: Int, kind: Int, flags: Int, codec: Int, tsUs: Long, data: ByteArray) {
            bytesCounter.addAndGet(data.size.toLong())
            when (kind) {
                1 -> {
                    val presenter = activePresenterIdState.value
                    if (roomCodeState.value == null || (presenter != null && presenter != myMemberIdState.value)) {
                        videoDecoder.pushPacket(codec, flags, tsUs, data)
                    }
                }
                2 -> audioPlayer.pushPacket(tsUs, data)
                4 -> voiceMixer.pushPacket(peerTag, tsUs, data)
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
                    "TURN riêng · ${rtt} ms"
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
                if (activePresenterIdState.value != presenterId) {
                    videoDecoder.resetVideoSource()
                    remoteCamActiveState.value = false
                    Log.i("LanternScreen", if (presenterId == null) "Remote presenter stopped" else "Remote presenter changed")
                }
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
                        transportState.value = "NAT/tường lửa chặn P2P — đang nối TURN Relay..."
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
        when (v.optString("t")) {
            "clip" -> {
                val txt = v.optString("text")
                if (txt.isNotEmpty()) {
                    copyText(txt, "Đã nhận Clipboard từ PC")
                }
            }
            "abr" -> {
                val kbps = v.optInt("kbps", 0)
                if (kbps > 0) {
                    if (screenCapturer.isRunning()) {
                        screenCapturer.setBitrate(kbps)
                    } else if (cameraCapturer.isRunning()) {
                        cameraCapturer.setBitrate(kbps)
                    }
                }
            }
            "idr" -> {
                if (screenCapturer.isRunning()) screenCapturer.requestIdr()
                if (cameraCapturer.isRunning()) cameraCapturer.requestIdr()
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
        voiceMixer.start()
        audioPlayer.setMuted(audioMutedState.value)
        voiceMixer.setMuted(audioMutedState.value)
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
        voiceMixer.start()
        audioPlayer.setMuted(audioMutedState.value)
        voiceMixer.setMuted(audioMutedState.value)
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

    internal fun stopSession() {
        stopLocalMediaTracks()
        val isRoom = roomCodeState.value != null
        val isOwner = isRoom && myRoomRoleState.value == "owner"
        statusTextState.value = when {
            isOwner -> "Đã kết thúc phòng họp"
            isRoom -> "Đã rời phòng họp"
            else -> "Đã ngắt kết nối"
        }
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
        voiceMixer.stop()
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

    internal fun copyText(text: String, toastMsg: String) {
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
        var turnEnabled by turnEnabledState
        var turnEndpoint by turnEndpointState
        var turnUsername by turnUsernameState
        var turnSecret by turnSecretState
        var turnMaxBitrateKbps by turnMaxBitrateKbpsState
        var smartProbeEnabled by smartProbeEnabledState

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
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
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
                                VideoQualitySelector(preset) { preset = it }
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
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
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
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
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
                        SettingsTabContent(
                            coordUrl = coordUrl,
                            onCoordUrlChange = { coordUrl = it },
                            preset = preset,
                            onPresetChange = { preset = it },
                            publicStun = publicStun,
                            onPublicStunChange = { publicStun = it },
                            turnEnabled = turnEnabled,
                            onTurnEnabledChange = { turnEnabled = it },
                            turnEndpoint = turnEndpoint,
                            onTurnEndpointChange = { turnEndpoint = it },
                            turnUsername = turnUsername,
                            onTurnUsernameChange = { turnUsername = it },
                            turnSecret = turnSecret,
                            onTurnSecretChange = { turnSecret = it },
                            smartProbeEnabled = smartProbeEnabled,
                            onSmartProbeEnabledChange = { smartProbeEnabled = it },
                            turnMaxBitrateKbps = turnMaxBitrateKbps,
                            onTurnMaxBitrateKbpsChange = { turnMaxBitrateKbps = it },
                            onSaveTurnConfig = ::saveAndSyncTurnConfig,
                        )
                    }
                }
            }
        }
    }
}
