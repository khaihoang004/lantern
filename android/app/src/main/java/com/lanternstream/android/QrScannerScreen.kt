package com.lanternstream.android

import android.net.Uri
import android.util.Log
import android.view.ViewGroup
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

const val DEFAULT_COORD_URL = "https://lantern-coord-edge.khaihoang004.workers.dev"

data class ParsedQrJoin(
    val code: String,
    val pin: String,
    val coordUrl: String?,
    val structured: Boolean = true,
)

fun buildLanternInviteLink(
    code: String,
    pin: String,
    coordUrl: String,
    defaultCoordUrl: String = DEFAULT_COORD_URL,
): String {
    val digits = code.filter { it.isDigit() }
    val cleanPin = pin.trim()
    val sb = StringBuilder("lantern://join?c=").append(digits)
    if (cleanPin.isNotEmpty()) {
        sb.append("&p=").append(Uri.encode(cleanPin))
    }
    val cu = coordUrl.trim().trimEnd('/')
    val def = defaultCoordUrl.trim().trimEnd('/')
    if (cu.isNotEmpty() && cu != def) {
        sb.append("&u=").append(Uri.encode(cu))
    }
    return sb.toString()
}

fun parseLanternQr(raw: String): ParsedQrJoin? {
    val trimmed = raw.trim()
    if (trimmed.isEmpty()) return null

    // 1. lantern:// URI (including embedded inside surrounding text)
    val uriStart = trimmed.indexOf("lantern://", ignoreCase = true)
    if (uriStart >= 0) {
        val sub = trimmed.substring(uriStart)
        val endIdx = sub.indexOfFirst { it.isWhitespace() || it in charArrayOf('"', '\'', '>', ')', ',') }
        val token = (if (endIdx >= 0) sub.substring(0, endIdx) else sub).trimEnd('!', '.', ';')
        try {
            val uri = Uri.parse(token)
            val code = (uri.getQueryParameter("c") ?: "").filter { it.isDigit() }
            if (code.length == 9) {
                val ticket = (uri.getQueryParameter("t") ?: "").trim()
                val pin = if (ticket.isNotEmpty()) {
                    "ot:$ticket"
                } else {
                    (uri.getQueryParameter("p") ?: "").trim()
                }
                val coord = uri.getQueryParameter("u")?.trim()?.takeIf {
                    it.startsWith("http://") || it.startsWith("https://")
                }
                return ParsedQrJoin(code = code, pin = pin, coordUrl = coord, structured = true)
            }
        } catch (_: Throwable) {
        }
    }

    // 2. Human-readable "Mã: 515 737 209 | PIN: 4633"
    val lower = trimmed.lowercase()
    var searchFrom = 0
    while (true) {
        val idx = lower.indexOf("pin", startIndex = searchFrom)
        if (idx < 0) break
        val beforeOk = idx == 0 || trimmed[idx - 1].let { it.isWhitespace() || it in charArrayOf('|', '/', ',', ';', ':', '(') }
        val afterIdx = idx + 3
        val afterOk = afterIdx < trimmed.length && trimmed[afterIdx].let { it.isWhitespace() || it in charArrayOf(':', '=', '-') }
        if (beforeOk && afterOk) {
            val left = trimmed.substring(0, idx)
            if (!left.contains('.')) {
                val code = left.filter { it.isDigit() }
                if (code.length == 9) {
                    val right = trimmed.substring(afterIdx).trimStart { it.isWhitespace() || it in charArrayOf(':', '=', '-') }
                    val pinEnd = right.indexOfFirst { it.isWhitespace() || it in charArrayOf('|', ',', ';', ')') }
                    val pin = (if (pinEnd >= 0) right.substring(0, pinEnd) else right).trim()
                    return ParsedQrJoin(code = code, pin = pin, coordUrl = null, structured = true)
                }
            }
        }
        searchFrom = afterIdx
    }

    // 3. Compact "515737209:4633" or "515 737 209/4633"
    if (!trimmed.contains("://")) {
        val sepIdx = trimmed.indexOf(':').takeIf { it >= 0 } ?: trimmed.indexOf('/')
        if (sepIdx > 0) {
            val left = trimmed.substring(0, sepIdx)
            val right = trimmed.substring(sepIdx + 1).trim()
            if (!left.contains('.') && left.all { it.isDigit() || it == ' ' || it == '-' }) {
                val code = left.filter { it.isDigit() }
                if (code.length == 9 && right.isNotEmpty() && right.length <= 32 && right.none { it.isWhitespace() }) {
                    return ParsedQrJoin(code = code, pin = right, coordUrl = null, structured = true)
                }
            }
        }
    }

    // 4. Bare 9 digits
    if (trimmed.all { it.isDigit() || it == ' ' || it == '-' }) {
        val digits = trimmed.filter { it.isDigit() }
        if (digits.length == 9) {
            return ParsedQrJoin(code = digits, pin = "", coordUrl = null, structured = false)
        }
    }
    return null
}

@Composable
fun QrScannerScreen(
    onScanned: (String) -> Unit,
    onClose: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val triggered = remember { AtomicBoolean(false) }
    val analyzerExec = remember { Executors.newSingleThreadExecutor() }

    DisposableEffect(Unit) {
        onDispose {
            analyzerExec.shutdownNow()
        }
    }

    Box(modifier = Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { ctx ->
                val previewView = PreviewView(ctx).apply {
                    layoutParams = ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    )
                    scaleType = PreviewView.ScaleType.FILL_CENTER
                }
                val providerFuture = ProcessCameraProvider.getInstance(ctx)
                providerFuture.addListener({
                    try {
                        val provider = providerFuture.get()
                        val preview = Preview.Builder().build().also {
                            it.surfaceProvider = previewView.surfaceProvider
                        }
                        val reader = MultiFormatReader().apply {
                            setHints(
                                mapOf(
                                    DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE),
                                    DecodeHintType.TRY_HARDER to true,
                                ),
                            )
                        }
                        val analysis = ImageAnalysis.Builder()
                            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                            .build()
                        analysis.setAnalyzer(analyzerExec) { img ->
                            try {
                                if (triggered.get()) return@setAnalyzer
                                val plane = img.planes.firstOrNull() ?: return@setAnalyzer
                                val buf = plane.buffer
                                val bytes = ByteArray(buf.remaining())
                                buf.get(bytes)
                                val src = PlanarYUVLuminanceSource(
                                    bytes,
                                    plane.rowStride,
                                    img.height,
                                    0,
                                    0,
                                    img.width.coerceAtMost(plane.rowStride),
                                    img.height,
                                    false,
                                )
                                val bitmap = BinaryBitmap(HybridBinarizer(src))
                                val res = try {
                                    reader.decodeWithState(bitmap)
                                } catch (_: Throwable) {
                                    null
                                } finally {
                                    reader.reset()
                                }
                                val txt = res?.text
                                if (!txt.isNullOrBlank() && triggered.compareAndSet(false, true)) {
                                    Log.i("LanternQR", "Scanned QR payload")
                                    previewView.post { onScanned(txt) }
                                }
                            } catch (t: Throwable) {
                                Log.w("LanternQR", "Analyzer frame err: ${t.message}")
                            } finally {
                                img.close()
                            }
                        }
                        provider.unbindAll()
                        provider.bindToLifecycle(
                            lifecycleOwner,
                            CameraSelector.DEFAULT_BACK_CAMERA,
                            preview,
                            analysis,
                        )
                    } catch (t: Throwable) {
                        Log.e("LanternQR", "CameraX bind error: ${t.message}")
                    }
                }, ContextCompat.getMainExecutor(ctx))
                previewView
            },
        )

        Canvas(modifier = Modifier.fillMaxSize()) {
            val boxSize = size.minDimension * 0.66f
            val left = (size.width - boxSize) / 2f
            val top = (size.height - boxSize) / 2f
            val right = left + boxSize
            val bottom = top + boxSize
            val corner = 36f
            val stroke = 8f
            val accent = Color(0xFF58A6FF)

            // Corner framing brackets
            drawLine(accent, Offset(left, top), Offset(left + corner, top), stroke)
            drawLine(accent, Offset(left, top), Offset(left, top + corner), stroke)
            drawLine(accent, Offset(right - corner, top), Offset(right, top), stroke)
            drawLine(accent, Offset(right, top), Offset(right, top + corner), stroke)
            drawLine(accent, Offset(left, bottom), Offset(left + corner, bottom), stroke)
            drawLine(accent, Offset(left, bottom - corner), Offset(left, bottom), stroke)
            drawLine(accent, Offset(right - corner, bottom), Offset(right, bottom), stroke)
            drawLine(accent, Offset(right, bottom - corner), Offset(right, bottom), stroke)
        }

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .align(Alignment.TopCenter)
                .statusBarsPadding()
                .background(Color(0xAA0D1117))
                .padding(horizontal = 16.dp, vertical = 12.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text("Quét mã QR Lantern Stream", color = Color.White, fontWeight = FontWeight.Bold, fontSize = 16.sp)
            Text(
                "Hướng camera vào mã QR trên PC để tự điền Mã & PIN",
                color = Color(0xFF8B949E),
                fontSize = 12.sp,
            )
        }

        Button(
            onClick = onClose,
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .navigationBarsPadding()
                .padding(bottom = 28.dp),
            colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFDA3633), contentColor = Color.White),
        ) {
            Text("Đóng camera")
        }
    }
}
