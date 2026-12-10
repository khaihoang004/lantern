package com.lanternstream.android

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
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
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs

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
    private val audioMutedState = mutableStateOf(false)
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

    private val coordUrlState = mutableStateOf(DEFAULT_COORD_URL)
    private val codeInputState = mutableStateOf("")
    private val pinInputState = mutableStateOf("")
    private val activeRoomPinState = mutableStateOf("")
    private val displayNameState = mutableStateOf(android.os.Build.MODEL ?: "Android")
    private val publicStunState = mutableStateOf(true)
    private val presetState = mutableStateOf(QualityPreset.BALANCED)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        LanternNative.init()

        audioPlayer = OpusAudioPlayer()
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
                }
            }
        }
    }

    override fun onDestroy() {
        LanternNative.disconnect()
        videoDecoder.stop()
        audioPlayer.stop()
        super.onDestroy()
    }

    private fun makeCallback(): LanternCallback = object : LanternCallback {
        override fun onMediaFrame(kind: Int, flags: Int, codec: Int, tsUs: Long, data: ByteArray) {
            bytesCounter.addAndGet(data.size.toLong())
            if (kind == 1) {
                videoDecoder.pushPacket(codec, flags, tsUs, data)
            } else if (kind == 2) {
                audioPlayer.pushPacket(tsUs, data)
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
                Log.i("LanternMobile", "wan_connected rtt=${rtt}ms")
                transportState.value = "P2P UDP trực tiếp · ${rtt} ms"
                viewOnlyState.value = false
                waitingRoomState.value = false
                statusTextState.value = "Đã kết nối P2P UDP ($rtt ms)"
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
                if (v.optString("type") == "room_welcome") {
                    waitingRoomState.value = !v.optBoolean("approved", true)
                } else if (v.optString("type") == "room_approved") {
                    waitingRoomState.value = false
                }
                val myId = myMemberIdState.value
                viewOnlyState.value = !(mode == "remote_control" || (!myId.isNullOrEmpty() && myId == assistId))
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
        roomCodeState.value = null
        activeRoomPinState.value = pin.trim()
        transportState.value = "Đang dò STUN & P2P UDP..."
        statusTextState.value = "Đang kết nối tới $digits..."
        videoDecoder.start()
        audioPlayer.start()
        audioPlayer.setMuted(audioMutedState.value)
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
        roomCodeState.value = null
        activeRoomPinState.value = pin.trim()
        transportState.value = "Đang tạo phòng họp P2P..."
        videoDecoder.start()
        audioPlayer.start()
        audioPlayer.setMuted(audioMutedState.value)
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
        videoDecoder.stop()
        audioPlayer.stop()
        isStreamingState.value = false
        roomCodeState.value = null
        myRoomRoleState.value = "viewer"
        myMemberIdState.value = null
        activePresenterIdState.value = null
        activePresenterNameState.value = null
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

        var roomTitle by remember { mutableStateOf("Phòng họp nhóm") }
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
                        label = { Text("Kết nối") },
                    )
                    NavigationBarItem(
                        selected = activeTab == ConsoleTab.ROOM,
                        onClick = { activeTab = ConsoleTab.ROOM },
                        icon = { Text("👥", fontSize = 18.sp) },
                        label = { Text("Phòng họp") },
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
                                Text("Vào máy PC hoặc Phòng họp (Không cần đăng nhập)", fontWeight = FontWeight.SemiBold)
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
                    }
                    ConsoleTab.ROOM -> {
                        Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                                Text("Tạo Phòng họp mới từ Android", fontWeight = FontWeight.SemiBold)
                                OutlinedTextField(
                                    value = roomTitle,
                                    onValueChange = { roomTitle = it.take(60) },
                                    label = { Text("Tên phòng") },
                                    singleLine = true,
                                    modifier = Modifier.fillMaxWidth(),
                                )
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    listOf(
                                        "meeting" to "Họp (Chỉ xem)",
                                        "present" to "Trình chiếu",
                                        "remote_control" to "Điều khiển",
                                    ).forEach { (m, label) ->
                                        FilterChip(
                                            selected = roomMode == m,
                                            onClick = { roomMode = m },
                                            label = { Text(label, fontSize = 12.sp) },
                                        )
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
                                        startCreateRoom(coordUrl, roomTitle, roomMode, roomPin, displayName, publicStun, preset)
                                    },
                                    modifier = Modifier.fillMaxWidth().height(48.dp),
                                ) {
                                    Text("Tạo & Vào Phòng ngay", fontWeight = FontWeight.Bold)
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
            } else if (roomCodeState.value != null && activePresenterIdState.value.isNullOrEmpty()) {
                val rc = roomCodeState.value ?: ""
                Box(Modifier.fillMaxSize().background(Color(0xCC0D1117)), contentAlignment = Alignment.Center) {
                    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22))) {
                        Column(
                            Modifier.padding(24.dp),
                            horizontalAlignment = Alignment.CenterHorizontally,
                            verticalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            Text("Phòng họp đã sẵn sàng", fontWeight = FontWeight.Bold, fontSize = 18.sp)
                            Text("Mã phòng: $rc", color = Color(0xFF58A6FF), fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                            Text(
                                "Đang chờ người trình bày chia sẻ màn hình...",
                                color = Color(0xFF8B949E),
                                fontSize = 13.sp,
                            )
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
                            },
                            label = { Text(if (audioMutedState.value) "🔇 Tắt tiếng" else "🔊 Tiếng", fontSize = 11.sp) },
                        )
                        if (roomCodeState.value != null) {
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
    }

    private fun hypotDist(dx: Float, dy: Float): Float = kotlin.math.sqrt(dx * dx + dy * dy)
}
