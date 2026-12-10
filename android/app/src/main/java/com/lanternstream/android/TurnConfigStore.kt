package com.lanternstream.android

import android.content.Context

internal data class TurnConfigData(
    val enabled: Boolean,
    val endpoint: String,
    val username: String,
    val secret: String,
    val maxBitrateKbps: Int,
    val smartProbeEnabled: Boolean,
)

internal object TurnConfigStore {
    private const val PREFS_NAME = "lantern_prefs"

    fun syncToNative(cfg: TurnConfigData): Boolean = LanternNative.setTurnConfig(
        cfg.enabled,
        cfg.endpoint.trim(),
        cfg.username.trim(),
        cfg.secret.trim(),
        cfg.maxBitrateKbps.coerceIn(500, 15_000),
        cfg.smartProbeEnabled,
    )

    fun loadAndSync(context: Context): TurnConfigData {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val endpoint = prefs.getString("turn_endpoint", "")
            ?.takeIf { it.isNotBlank() }
            ?: (prefs.getString("turn_custom_urls", "") ?: "")
        val username = prefs.getString("turn_username", "")
            ?.takeIf { it.isNotBlank() }
            ?: (prefs.getString("turn_custom_user", "") ?: "")
        val secret = prefs.getString("turn_secret", "")
            ?.takeIf { it.isNotBlank() }
            ?: (prefs.getString("turn_custom_cred", "") ?: "")
        val maxBitrate = prefs.getInt("turn_max_bitrate_kbps", 2500).coerceIn(500, 15_000)
        val smartProbe = prefs.getBoolean("turn_smart_probe_enabled", false)
        val hasSavedTurn = endpoint.isNotBlank()
        val enabled = prefs.getBoolean("turn_enabled", hasSavedTurn)
        var cfg = TurnConfigData(
            enabled = enabled,
            endpoint = endpoint,
            username = username,
            secret = secret,
            maxBitrateKbps = maxBitrate,
            smartProbeEnabled = smartProbe,
        )
        if (!syncToNative(cfg)) {
            cfg = cfg.copy(enabled = false)
            syncToNative(cfg)
        }
        return cfg
    }

    fun saveAndSync(context: Context, cfg: TurnConfigData): Boolean {
        if (!syncToNative(cfg)) return false
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
            .putBoolean("turn_enabled", cfg.enabled)
            .putString("turn_endpoint", cfg.endpoint.trim())
            .putString("turn_username", cfg.username.trim())
            .putString("turn_secret", cfg.secret.trim())
            .putInt("turn_max_bitrate_kbps", cfg.maxBitrateKbps.coerceIn(500, 15_000))
            .putBoolean("turn_smart_probe_enabled", cfg.smartProbeEnabled)
            .apply()
        return true
    }
}
