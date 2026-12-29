package org.opendisplay.opendisplay_studio

import android.content.Context
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.security.SecureRandom

/**
 * Single authoritative owner for opt-in external Intent / Tasker push
 * authentication (`OD-59`).
 *
 * Security invariants:
 * - External automation pushes are **disabled by default** until the user
 *   explicitly opts in via Studio settings.
 * - Studio's reusable global token ([KEY_TOKEN]) is generated with
 *   [SecureRandom] (256 bits), stored in app-private `SharedPreferences`
 *   (`MODE_PRIVATE`), and NEVER returned by exported [TaskerPluginEditActivity].
 * - [TaskerPluginEditActivity] mints dedicated per-rule [ScopedPushToken]s
 *   bound to `(actionType, deviceId)` so a recipient automation app cannot
 *   authorize arbitrary uploads to other targets or action types.
 * - Token verification uses constant-time [MessageDigest.isEqual].
 */
object IntentPushAuthStore {
    const val PREFS_NAME = "od_intent_push_auth"
    const val KEY_ENABLED = "external_push_enabled"
    const val KEY_TOKEN = "external_push_token"
    const val KEY_SCOPED_TOKENS = "external_push_scoped_tokens_v1"
    const val MIN_TOKEN_LENGTH = 16
    const val MAX_SCOPED_TOKENS = 32

    private val secureRandom = SecureRandom()

    data class ScopedPushToken(
        val token: String,
        val actionType: String,
        val deviceId: String,
        val callerPackage: String? = null,
    )

    sealed class AuthOutcome {
        data object Authorized : AuthOutcome()
        data class Rejected(val error: String) : AuthOutcome()
    }

    fun isEnabled(context: Context): Boolean {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return prefs.getBoolean(KEY_ENABLED, false)
    }

    fun getToken(context: Context): String? {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        return prefs.getString(KEY_TOKEN, null)?.trim()?.takeIf { it.length >= MIN_TOKEN_LENGTH }
    }

    /**
     * Enables or disables external push authentication. When enabling for the
     * first time with no stored token, generates a fresh 256-bit global token.
     */
    fun setEnabled(context: Context, enabled: Boolean): String? {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        var token = prefs.getString(KEY_TOKEN, null)?.trim()?.takeIf { it.length >= MIN_TOKEN_LENGTH }
        if (enabled && token == null) {
            token = generateToken()
        }
        prefs.edit()
            .putBoolean(KEY_ENABLED, enabled)
            .apply {
                if (token != null) {
                    putString(KEY_TOKEN, token)
                }
            }
            .apply()
        return token
    }

    /**
     * Rotates Studio's global push token AND revokes all previously minted
     * per-rule scoped tokens.
     */
    fun regenerateToken(context: Context): String {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val token = generateToken()
        prefs.edit()
            .putString(KEY_TOKEN, token)
            .remove(KEY_SCOPED_TOKENS)
            .apply()
        return token
    }

    /**
     * Mints a dedicated per-rule 256-bit token bound to [actionType] and
     * [deviceId] (and optionally recording [callerPackage] for audit), without
     * ever reading or exposing Studio's reusable global token ([KEY_TOKEN]).
     *
     * If [replaceToken] matches a previously minted rule token, that old rule
     * token is replaced so editing an existing Tasker rule does not leak stale
     * credentials.
     */
    fun mintScopedToken(
        context: Context,
        actionType: String,
        deviceId: String,
        callerPackage: String? = null,
        replaceToken: String? = null,
    ): String {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val existing = decodeScopedTokens(prefs.getString(KEY_SCOPED_TOKENS, null))
            .filterNot { entry ->
                replaceToken != null && constantTimeEquals(entry.token, replaceToken.trim())
            }
            .toMutableList()
        val minted = generateToken()
        existing.add(
            ScopedPushToken(
                token = minted,
                actionType = actionType.trim().lowercase(),
                deviceId = deviceId.trim(),
                callerPackage = callerPackage?.trim()?.takeIf { it.isNotEmpty() },
            ),
        )
        while (existing.size > MAX_SCOPED_TOKENS) {
            existing.removeAt(0)
        }
        prefs.edit()
            .putString(KEY_SCOPED_TOKENS, encodeScopedTokens(existing))
            .apply()
        return minted
    }

    private fun escapeField(value: String): String {
        val sb = StringBuilder(value.length)
        for (ch in value) {
            when (ch) {
                '\\' -> sb.append("\\\\")
                '\t' -> sb.append("\\t")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                else -> sb.append(ch)
            }
        }
        return sb.toString()
    }

    private fun unescapeField(value: String): String {
        val sb = StringBuilder(value.length)
        var i = 0
        while (i < value.length) {
            val ch = value[i]
            if (ch == '\\' && i + 1 < value.length) {
                when (value[i + 1]) {
                    '\\' -> sb.append('\\')
                    't' -> sb.append('\t')
                    'n' -> sb.append('\n')
                    'r' -> sb.append('\r')
                    else -> sb.append(value[i + 1])
                }
                i += 2
            } else {
                sb.append(ch)
                i += 1
            }
        }
        return sb.toString()
    }

    internal fun encodeScopedTokens(tokens: List<ScopedPushToken>): String {
        val sb = StringBuilder()
        for ((idx, entry) in tokens.withIndex()) {
            if (idx > 0) sb.append('\n')
            sb.append(escapeField(entry.token))
            sb.append('\t')
            sb.append(escapeField(entry.actionType))
            sb.append('\t')
            sb.append(escapeField(entry.deviceId))
            sb.append('\t')
            sb.append(escapeField(entry.callerPackage.orEmpty()))
        }
        return sb.toString()
    }

    internal fun decodeScopedTokens(raw: String?): List<ScopedPushToken> {
        if (raw.isNullOrBlank()) return emptyList()
        val out = ArrayList<ScopedPushToken>()
        for (line in raw.split('\n')) {
            if (line.isEmpty()) continue
            val parts = line.split('\t')
            if (parts.size < 3) continue
            val token = unescapeField(parts[0]).trim()
            val actionType = unescapeField(parts[1]).trim().lowercase()
            val deviceId = unescapeField(parts[2]).trim()
            val caller = if (parts.size >= 4) {
                unescapeField(parts[3]).trim().takeIf { it.isNotEmpty() }
            } else {
                null
            }
            if (token.length >= MIN_TOKEN_LENGTH &&
                actionType.isNotEmpty() &&
                deviceId.isNotEmpty()
            ) {
                out.add(ScopedPushToken(token, actionType, deviceId, caller))
            }
        }
        return out
    }

    private fun constantTimeEquals(a: String, b: String): Boolean {
        val aBytes = a.toByteArray(StandardCharsets.UTF_8)
        val bBytes = b.toByteArray(StandardCharsets.UTF_8)
        return MessageDigest.isEqual(aBytes, bBytes)
    }

    /**
     * Pure constant-time token verification suitable for both runtime and
     * deterministic JVM unit tests.
     *
     * Authorizes if:
     * 1. External push is enabled AND [suppliedToken] matches Studio's global
     *    [expectedToken], OR
     * 2. External push is enabled AND [suppliedToken] matches a [ScopedPushToken]
     *    whose `actionType` and `deviceId` match the incoming request's
     *    [requestActionType] and [requestDeviceId].
     */
    fun verifyTokenRaw(
        enabled: Boolean,
        expectedToken: String?,
        suppliedToken: String?,
        scopedTokens: List<ScopedPushToken> = emptyList(),
        requestActionType: String? = null,
        requestDeviceId: String? = null,
    ): AuthOutcome {
        if (!enabled) {
            return AuthOutcome.Rejected(
                "External intent push is disabled; enable it and configure a push_token in OpenDisplay Studio",
            )
        }
        val expected = expectedToken?.trim()?.takeIf { it.length >= MIN_TOKEN_LENGTH }
        if (expected == null && scopedTokens.isEmpty()) {
            return AuthOutcome.Rejected(
                "External push token is not configured in OpenDisplay Studio",
            )
        }
        val supplied = suppliedToken?.trim()
        if (supplied.isNullOrEmpty()) {
            return AuthOutcome.Rejected("Missing required push_token")
        }
        if (expected != null && constantTimeEquals(expected, supplied)) {
            return AuthOutcome.Authorized
        }
        val normAction = requestActionType?.trim()?.lowercase()
        val normDevice = requestDeviceId?.trim()
        var matchedScopedTokenButWrongScope = false
        for (entry in scopedTokens) {
            if (constantTimeEquals(entry.token, supplied)) {
                if (normAction != null &&
                    normDevice != null &&
                    entry.actionType == normAction &&
                    entry.deviceId == normDevice
                ) {
                    return AuthOutcome.Authorized
                }
                matchedScopedTokenButWrongScope = true
            }
        }
        if (matchedScopedTokenButWrongScope) {
            return AuthOutcome.Rejected(
                "Scoped push_token is not authorized for this action or target display",
            )
        }
        return AuthOutcome.Rejected("Invalid push_token")
    }

    fun verifyToken(
        context: Context,
        suppliedToken: String?,
        requestActionType: String? = null,
        requestDeviceId: String? = null,
    ): AuthOutcome {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val enabled = prefs.getBoolean(KEY_ENABLED, false)
        val expected = prefs.getString(KEY_TOKEN, null)
        val scoped = decodeScopedTokens(prefs.getString(KEY_SCOPED_TOKENS, null))
        return verifyTokenRaw(
            enabled = enabled,
            expectedToken = expected,
            suppliedToken = suppliedToken,
            scopedTokens = scoped,
            requestActionType = requestActionType,
            requestDeviceId = requestDeviceId,
        )
    }

    fun generateToken(): String {
        val bytes = ByteArray(32)
        secureRandom.nextBytes(bytes)
        val sb = StringBuilder(64)
        for (b in bytes) {
            val v = b.toInt() and 0xFF
            sb.append("0123456789abcdef"[v ushr 4])
            sb.append("0123456789abcdef"[v and 0x0F])
        }
        return sb.toString()
    }
}
