package com.lanternstream.android

import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.delay
import org.json.JSONObject
import kotlin.math.abs

@Composable
internal fun MainActivity.StreamStageScreen() {
    var showHud by remember { mutableStateOf(true) }
    var showKeyboardDialog by remember { mutableStateOf(false) }
    var showChatDialog by remember { mutableStateOf(false) }
    var showParticipantsDialog by remember { mutableStateOf(false) }
    var typedText by remember { mutableStateOf("") }
    var chatDraft by remember { mutableStateOf("") }
    val context = LocalContext.current
    val isCurrentlyLandscape = LocalConfiguration.current.orientation == Configuration.ORIENTATION_LANDSCAPE

    val presenter = activePresenterIdState.value
    val watchingVideo = roomCodeState.value == null ||
        (presenter != null && presenter != myMemberIdState.value) || remoteCamActiveState.value
    val videoFresh = remember(presenter, watchingVideo) { mutableStateOf(false) }
    LaunchedEffect(presenter, watchingVideo) {
        while (watchingVideo) {
            val recent = videoDecoder.hasRecentFrame()
            if (videoFresh.value && !recent) {
                Log.i("LanternScreen", "No decoded frames for 5 seconds; hiding last frame")
            }
            videoFresh.value = recent
            delay(250)
        }
    }

    BoxWithConstraints(modifier = Modifier.fillMaxSize().background(Color.Black)) {
        val aspect = videoWidthState.intValue.coerceAtLeast(1).toFloat() /
            videoHeightState.intValue.coerceAtLeast(1).toFloat()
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
                var lastMoveMs = 0L
                var lastMoveNx = -1
                var lastMoveNy = -1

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
                                val nx = normX(ev.x)
                                val ny = normY(ev.y)
                                lastMoveMs = SystemClock.elapsedRealtime()
                                lastMoveNx = nx
                                lastMoveNy = ny
                                LanternNative.sendJson("{\"t\":\"abs\",\"x\":$nx,\"y\":$ny}")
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
                                    val nx = normX(ev.x)
                                    val ny = normY(ev.y)
                                    val nowMs = SystemClock.elapsedRealtime()
                                    if (nowMs - lastMoveMs >= 16L || abs(nx - lastMoveNx) >= 400 || abs(ny - lastMoveNy) >= 400) {
                                        lastMoveMs = nowMs
                                        lastMoveNx = nx
                                        lastMoveNy = ny
                                        LanternNative.sendJson("{\"t\":\"abs\",\"x\":$nx,\"y\":$ny}")
                                    }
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

        if (watchingVideo && !videoFresh.value && !waitingRoomState.value) {
            Box(Modifier.fillMaxSize().background(Color.Black), contentAlignment = Alignment.Center) {
                Text("Đang chờ hình. Luồng chia sẻ có thể đã bị gián đoạn.")
            }
        }
        if (waitingRoomState.value) {
            Box(Modifier.fillMaxSize().background(Color(0xAA000000)), contentAlignment = Alignment.Center) {
                Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
                    Column(Modifier.padding(24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                        CircularProgressIndicator()
                        Spacer(Modifier.height(12.dp))
                        Text("Đang ở phòng chờ — đợi chủ phòng duyệt vào", fontWeight = FontWeight.SemiBold)
                        Spacer(Modifier.height(12.dp))
                        OutlinedButton(onClick = { stopSession() }) { Text("Rời phòng") }
                    }
                }
            }
        } else if (roomCodeState.value != null && screenShareOnState.value) {
            val rc = roomCodeState.value ?: ""
            Box(Modifier.fillMaxSize().background(Color(0xFF0D1117)), contentAlignment = Alignment.Center) {
                Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
                    Column(
                        Modifier.padding(22.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Text("🖥 Bạn đang chia sẻ màn hình điện thoại", fontWeight = FontWeight.Bold, fontSize = 17.sp)
                        Text("Mã phòng: $rc · ${roomMembers.size.coerceAtLeast(1)} thành viên", color = Color(0xFF8B949E), fontSize = 13.sp)
                        Button(
                            onClick = { toggleScreenShare(false) },
                            colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFDA3633), contentColor = Color.White),
                            modifier = Modifier.fillMaxWidth(),
                        ) { Text("⏹ Dừng chia sẻ màn hình") }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Button(
                                onClick = { toggleMic(!micOnState.value) },
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (micOnState.value) Color(0xFF238636) else Color(0xFF30363D),
                                    contentColor = Color.White,
                                ),
                            ) { Text(if (micOnState.value) "🎤 Đang bật Mic" else "🎤 Bật Mic") }
                            Button(
                                onClick = { toggleCamera(!camOnState.value) },
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (camOnState.value) Color(0xFF238636) else Color(0xFF30363D),
                                    contentColor = Color.White,
                                ),
                            ) { Text(if (camOnState.value) "📷 Đang bật Cam" else "📷 Bật Cam") }
                        }
                    }
                }
            }
        } else if (roomCodeState.value != null && activePresenterIdState.value.isNullOrEmpty() && !remoteCamActiveState.value && !screenShareOnState.value) {
            val rc = roomCodeState.value ?: ""
            val isOwner = myRoomRoleState.value == "owner"
            val canShareNow = isOwner || myRoomRoleState.value == "presenter" || allowAnyoneShareState.value
            Box(Modifier.fillMaxSize().background(Color(0xFF0D1117)), contentAlignment = Alignment.Center) {
                Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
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
                                    contentColor = Color.White,
                                ),
                            ) { Text(if (micOnState.value) "🎤 Đang bật Mic" else "🎤 Bật Mic") }
                            Button(
                                onClick = { toggleCamera(!camOnState.value) },
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (camOnState.value) Color(0xFF238636) else Color(0xFF30363D),
                                    contentColor = Color.White,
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
                        Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(
                                onClick = {
                                    val link = buildLanternInviteLink(rc, activeRoomPinState.value, coordUrlState.value)
                                    copyText(link, "Đã copy dòng mời — gửi để vào ngay")
                                },
                                modifier = Modifier.weight(1.4f),
                                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 8.dp),
                            ) { Text("📋 Copy dòng mời", maxLines = 1, fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { copyText(rc, "Đã copy mã phòng") },
                                modifier = Modifier.weight(1f),
                                contentPadding = PaddingValues(horizontal = 8.dp, vertical = 8.dp),
                            ) { Text("Copy mã", maxLines = 1, fontSize = 12.sp) }
                        }
                        OutlinedButton(
                            onClick = { stopSession() },
                            modifier = Modifier.fillMaxWidth(),
                        ) { Text("Rời phòng", color = Color(0xFFF85149)) }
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
                        HudTelemetryText()
                        roomCodeState.value?.let { rc ->
                            Text("Phòng: $rc (${roomTitleState.value})", color = Color(0xFF8B949E), fontSize = 11.sp)
                        }
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        TextButton(onClick = { showHud = false }) { Text("Ẩn") }
                        Button(
                            onClick = { stopSession() },
                            colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFDA3633), contentColor = Color.White),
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
                            voiceMixer.setMuted(next)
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

@Composable
private fun MainActivity.HudTelemetryText() {
    Text(
        "${transportState.value} · ${fpsState.intValue} FPS · ${kbpsState.intValue} kbps · ${videoResState.value}",
        color = Color(0xFF58A6FF),
        fontSize = 12.sp,
        fontWeight = FontWeight.SemiBold,
    )
}

private fun hypotDist(dx: Float, dy: Float): Float = kotlin.math.sqrt(dx * dx + dy * dy)
