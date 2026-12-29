package org.opendisplay.opendisplay_studio

import android.app.Activity
import android.os.Bundle
import android.os.ResultReceiver
import java.nio.charset.StandardCharsets

/**
 * Shared contract, constants, and pit-of-success validators for Android Intent
 * and Tasker/Locale plugin frame/ODL submission (`OD-59`).
 */
object IntentPushContract {
    const val CHANNEL_NAME = "org.opendisplay.studio/intent_push"

    const val ACTION_PUSH_IMAGE = "org.opendisplay.studio.ACTION_PUSH_IMAGE"
    const val ACTION_PUSH_ODL = "org.opendisplay.studio.ACTION_PUSH_ODL"
    const val ACTION_LOCALE_FIRE_SETTING = "com.twofortyfouram.locale.intent.action.FIRE_SETTING"
    const val ACTION_LOCALE_EDIT_SETTING = "com.twofortyfouram.locale.intent.action.EDIT_SETTING"

    const val EXTRA_LOCALE_BUNDLE = "com.twofortyfouram.locale.intent.extra.BUNDLE"
    const val EXTRA_LOCALE_BLURB = "com.twofortyfouram.locale.intent.extra.STRING_BLURB"

    const val EXTRA_DEVICE_ID = "device_id"
    const val EXTRA_PUSH_TOKEN = "push_token"
    const val EXTRA_DITHER_PRESET = "dither_preset"
    const val EXTRA_DITHER_MODE = "dither_mode"
    const val EXTRA_REFRESH_MODE = "refresh_mode"
    const val EXTRA_ODL_JSON = "odl_json"
    const val EXTRA_RESULT_RECEIVER = "result_receiver"

    // Tasker/Locale bundle keys
    const val KEY_ACTION_TYPE = "action_type"
    const val KEY_IMAGE_URI = "image_uri"
    const val ACTION_TYPE_IMAGE = "image"
    const val ACTION_TYPE_ODL = "odl"

    // Internal marker when IntentPushReceiver wakes MainActivity on cold start.
    const val EXTRA_WAKE_FOR_QUEUED_PUSH = "od_intent_push_wake"

    // Hard payload & memory caps enforced before waking Flutter or touching device I/O.
    const val MAX_IMAGE_BYTES = 16 * 1024 * 1024 // 16 MiB
    const val MAX_ODL_JSON_BYTES = 256 * 1024 // 256 KiB
    const val MAX_DEVICE_ID_LENGTH = 128
    const val MAX_QUEUED_REQUESTS = 4
    const val MAX_TOTAL_BUFFERED_BYTES = 24 * 1024 * 1024 // 24 MiB aggregate across queued + in-flight + reserved
    const val CONTENT_READ_TIMEOUT_MS = 5_000L // Strictly below Android's 10 s broadcast ANR window
    const val MAX_CONCURRENT_INTAKE_READS = 4

    // ResultReceiver result codes & bundle keys.
    const val RESULT_OK = Activity.RESULT_OK
    const val RESULT_ERROR = Activity.RESULT_CANCELED
    const val RESULT_KEY_OK = "ok"
    const val RESULT_KEY_STATUS = "status"
    const val RESULT_KEY_ERROR = "error"

    val SUPPORTED_DITHER_PRESETS: List<String> = listOf(
        "burkes",
        "atkinson",
        "floyd_steinberg",
        "stucki",
        "ordered",
    )

    val SUPPORTED_REFRESH_MODES: List<String> = listOf(
        "full",
        "partial",
        "fast",
    )

    fun isAllowedContentUriScheme(scheme: String?): Boolean {
        return scheme != null && scheme.equals("content", ignoreCase = true)
    }

    /**
     * Rejects empty authorities and Studio's own package/FileProvider
     * authorities so an external caller cannot abuse Studio as a confused
     * deputy to read app-internal files.
     */
    fun isForbiddenUriAuthority(authority: String?, ownPackageName: String): Boolean {
        val auth = authority?.trim()?.lowercase() ?: return true
        if (auth.isEmpty()) return true
        val own = ownPackageName.trim().lowercase()
        if (own.isEmpty()) return false
        return auth == own || auth.startsWith("$own.")
    }

    /**
     * Pure check for whether an incoming intent carries an explicit per-intent
     * read grant (`FLAG_GRANT_READ_URI_PERMISSION`) bound to a grant-bearing
     * URI slot (`intent.data` or `ClipData`) matching [targetUriString].
     */
    fun hasExplicitGrantForUri(
        intentFlags: Int,
        flagGrantReadUriPermission: Int,
        targetUriString: String,
        intentDataUriString: String?,
        clipDataUriStrings: List<String>,
    ): Boolean {
        if ((intentFlags and flagGrantReadUriPermission) == 0) return false
        if (intentDataUriString == targetUriString) return true
        return targetUriString in clipDataUriStrings
    }

    fun normalizeDeviceId(raw: String?, required: Boolean = true): Pair<String?, String?> {
        if (raw == null) {
            return if (required) {
                null to "device_id is required for external pushes"
            } else {
                null to null
            }
        }
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) {
            return if (required) {
                null to "device_id is required for external pushes"
            } else {
                null to null
            }
        }
        if (trimmed.length > MAX_DEVICE_ID_LENGTH) {
            return null to "device_id exceeds $MAX_DEVICE_ID_LENGTH characters"
        }
        return trimmed to null
    }

    fun normalizeDitherPreset(raw: String?): Pair<String?, String?> {
        if (raw == null) return null to null
        val normalized = raw.trim().lowercase().replace('-', '_').replace(' ', '_')
        if (normalized.isEmpty()) return null to null
        if (normalized in SUPPORTED_DITHER_PRESETS) {
            return normalized to null
        }
        return null to "Unsupported dither preset: $raw"
    }

    fun normalizeRefreshMode(raw: String?): Pair<String, String?> {
        if (raw == null || raw.trim().isEmpty()) return "full" to null
        val normalized = raw.trim().lowercase()
        if (normalized in SUPPORTED_REFRESH_MODES) {
            return normalized to null
        }
        return "full" to "Unsupported refresh mode: $raw"
    }

    fun validateOdlJsonBytes(raw: String?): Pair<String?, Pair<String, String>?> {
        if (raw == null) {
            return null to ("empty_odl" to "Missing odl_json payload")
        }
        val trimmed = raw.trim()
        if (trimmed.isEmpty()) {
            return null to ("empty_odl" to "odl_json payload is empty")
        }
        val utf8Bytes = trimmed.toByteArray(StandardCharsets.UTF_8)
        if (utf8Bytes.size > MAX_ODL_JSON_BYTES) {
            return null to (
                "payload_too_large" to
                    "ODL JSON exceeds 256 KiB limit (${utf8Bytes.size} bytes)"
                )
        }
        if (!trimmed.startsWith("{") || !trimmed.endsWith("}")) {
            return null to ("invalid_odl_json" to "ODL JSON must be a JSON object")
        }
        return trimmed to null
    }

    /**
     * Checks PNG, JPEG, GIF, WebP, or BMP magic bytes so non-image streams are
     * rejected before waking Flutter or touching device I/O.
     */
    fun hasSupportedImageMagic(bytes: ByteArray): Boolean {
        if (bytes.size < 4) return false
        // PNG: 89 50 4E 47 0D 0A 1A 0A
        if (bytes.size >= 8 &&
            bytes[0] == 0x89.toByte() &&
            bytes[1] == 0x50.toByte() &&
            bytes[2] == 0x4E.toByte() &&
            bytes[3] == 0x47.toByte() &&
            bytes[4] == 0x0D.toByte() &&
            bytes[5] == 0x0A.toByte() &&
            bytes[6] == 0x1A.toByte() &&
            bytes[7] == 0x0A.toByte()
        ) {
            return true
        }
        // JPEG: FF D8 FF
        if (bytes[0] == 0xFF.toByte() &&
            bytes[1] == 0xD8.toByte() &&
            bytes[2] == 0xFF.toByte()
        ) {
            return true
        }
        // GIF87a / GIF89a
        if (bytes.size >= 6 &&
            bytes[0] == 0x47.toByte() &&
            bytes[1] == 0x49.toByte() &&
            bytes[2] == 0x46.toByte() &&
            bytes[3] == 0x38.toByte() &&
            (bytes[4] == 0x37.toByte() || bytes[4] == 0x39.toByte()) &&
            bytes[5] == 0x61.toByte()
        ) {
            return true
        }
        // WebP: RIFF....WEBP
        if (bytes.size >= 12 &&
            bytes[0] == 0x52.toByte() &&
            bytes[1] == 0x49.toByte() &&
            bytes[2] == 0x46.toByte() &&
            bytes[3] == 0x46.toByte() &&
            bytes[8] == 0x57.toByte() &&
            bytes[9] == 0x45.toByte() &&
            bytes[10] == 0x42.toByte() &&
            bytes[11] == 0x50.toByte()
        ) {
            return true
        }
        // BMP: 42 4D
        if (bytes[0] == 0x42.toByte() && bytes[1] == 0x4D.toByte()) {
            return true
        }
        return false
    }

    fun buildTaskerBlurb(
        actionType: String,
        deviceId: String?,
        ditherPreset: String?,
        refreshMode: String,
    ): String {
        val target = if (deviceId.isNullOrBlank()) "active display" else deviceId.trim()
        return if (actionType == ACTION_TYPE_ODL) {
            "Push ODL ($refreshMode) -> $target"
        } else {
            val dither = ditherPreset?.takeIf { it.isNotBlank() } ?: "default"
            "Push image ($dither, $refreshMode) -> $target"
        }
    }

    fun sendResult(
        receiver: ResultReceiver?,
        ok: Boolean,
        status: String,
        error: String? = null,
    ) {
        if (receiver == null) return
        val bundle = Bundle().apply {
            putBoolean(RESULT_KEY_OK, ok)
            putString(RESULT_KEY_STATUS, status)
            if (error != null) {
                putString(RESULT_KEY_ERROR, error)
            }
        }
        receiver.send(if (ok) RESULT_OK else RESULT_ERROR, bundle)
    }
}
