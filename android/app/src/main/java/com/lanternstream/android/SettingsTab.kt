package com.lanternstream.android

import android.widget.Toast
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

@Composable
internal fun SettingsTabContent(
    coordUrl: String,
    onCoordUrlChange: (String) -> Unit,
    preset: QualityPreset,
    onPresetChange: (QualityPreset) -> Unit,
    publicStun: Boolean,
    onPublicStunChange: (Boolean) -> Unit,
    turnEnabled: Boolean,
    onTurnEnabledChange: (Boolean) -> Unit,
    turnEndpoint: String,
    onTurnEndpointChange: (String) -> Unit,
    turnUsername: String,
    onTurnUsernameChange: (String) -> Unit,
    turnSecret: String,
    onTurnSecretChange: (String) -> Unit,
    smartProbeEnabled: Boolean,
    onSmartProbeEnabledChange: (Boolean) -> Unit,
    turnMaxBitrateKbps: Int,
    onTurnMaxBitrateKbpsChange: (Int) -> Unit,
    onSaveTurnConfig: () -> Boolean,
) {
    val context = LocalContext.current
    var showTurnSecret by remember { mutableStateOf(false) }
    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text("Cấu hình Chất lượng & Kết nối", fontWeight = FontWeight.SemiBold)
            OutlinedTextField(
                value = coordUrl,
                onValueChange = onCoordUrlChange,
                label = { Text("Coordinator URL") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            VideoQualitySelector(preset, onPresetChange)
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("STUN công cộng (Google/Cloudflare)")
                    Text("Mặc định BẬT để đục lỗ P2P UDP khác mạng (0 media)", fontSize = 12.sp, color = Color(0xFF8B949E))
                }
                Switch(checked = publicStun, onCheckedChange = onPublicStunChange)
            }
        }
    }
    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text("Nhập cấu hình TURN", fontWeight = FontWeight.SemiBold)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                FilterChip(
                    selected = !turnEnabled,
                    onClick = { onTurnEnabledChange(false) },
                    label = { Text("Kết nối trực tiếp") },
                )
                FilterChip(
                    selected = turnEnabled,
                    onClick = { onTurnEnabledChange(true) },
                    label = { Text("Dùng TURN riêng") },
                )
            }
            if (turnEnabled) {
                Text(
                    "Hỗ trợ: turn:host:3478, turn:user:pass@host:3478, turn-secret:SECRET@host:3478, URL API https://... hoặc dán JSON iceServers.",
                    fontSize = 12.sp,
                    color = Color(0xFF8B949E),
                )
                OutlinedTextField(
                    value = turnEndpoint,
                    onValueChange = onTurnEndpointChange,
                    label = { Text("Địa chỉ TURN / API URL / JSON") },
                    maxLines = 3,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = turnUsername,
                    onValueChange = onTurnUsernameChange,
                    label = { Text("Username (tùy chọn)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = turnSecret,
                    onValueChange = onTurnSecretChange,
                    label = { Text("Password / API Token (tùy chọn)") },
                    singleLine = true,
                    visualTransformation = if (showTurnSecret) VisualTransformation.None else PasswordVisualTransformation(),
                    trailingIcon = {
                        TextButton(onClick = { showTurnSecret = !showTurnSecret }) {
                            Text(if (showTurnSecret) "Ẩn" else "Hiện", fontSize = 12.sp)
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("Smart Probe (chuyển TURN khi P2P chậm >60ms)")
                        Text(
                            "Mặc định TẮT: chỉ fallback TURN khi Symmetric NAT / tường lửa chặn P2P hoàn toàn.",
                            fontSize = 12.sp,
                            color = Color(0xFF8B949E),
                        )
                    }
                    Switch(
                        checked = smartProbeEnabled,
                        onCheckedChange = onSmartProbeEnabledChange,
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
                            onClick = { onTurnMaxBitrateKbpsChange(kbps) },
                            label = { Text(lbl, fontSize = 12.sp) },
                        )
                    }
                }
            }
            Button(
                onClick = {
                    val status = if (onSaveTurnConfig()) {
                        "Đã lưu cấu hình TURN."
                    } else {
                        "Nhập địa chỉ TURN/API hợp lệ (kèm Username/Password hoặc Secret nếu cần)."
                    }
                    Toast.makeText(context, status, Toast.LENGTH_LONG).show()
                },
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text("Lưu cấu hình TURN")
            }
        }
    }
    Card(colors = CardDefaults.cardColors(containerColor = Color(0xFF161B22), contentColor = Color(0xFFF0F6FC))) {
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

@Composable
internal fun VideoQualitySelector(quality: QualityPreset, onChange: (QualityPreset) -> Unit) {
    Column {
        Text("Độ phân giải video", fontSize = 13.sp)
        Row(
            modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            VideoResolution.entries.forEach { resolution ->
                FilterChip(
                    selected = quality.resolution == resolution,
                    onClick = { onChange(quality.copy(resolution = resolution)) },
                    label = { Text("${resolution.h}p") },
                )
            }
        }
        Row(
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text("FPS", fontSize = 13.sp)
            for (fps in listOf(30, 60)) {
                FilterChip(
                    selected = quality.fps == fps,
                    onClick = { onChange(quality.copy(fps = fps)) },
                    label = { Text(fps.toString()) },
                )
            }
            Text("Video mục tiêu ${quality.bitrate / 1000.0} Mbps", fontSize = 12.sp)
        }
    }
}
