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
 *   explicitly opts in via Studio or [TaskerPluginEditActivity].
 * - The shared push token is generated with [SecureRandom] (256 bits) and
 *   stored in app-private `SharedPreferences` (`MODE_PRIVATE`).
 * - Token verification uses constant-time [MessageDigest.isEqual].
 */
object IntentPushAuthStore {
    const val PREFS_NAME = "od_intent_push_auth"
    const val KEY_ENABLED = "external_push_enabled"
    const val KEY_TOKEN = "external_push_token"
    const val MIN_TOKEN_LENGTH = 16

    private val secureRandom = SecureRandom()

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
     * first time with no stored token, generates a fresh 256-bit token.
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

    fun regenerateToken(context: Context): String {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val token = generateToken()
        prefs.edit()
            .putString(KEY_TOKEN, token)
            .apply()
        return token
    }

    /**
     * Pure constant-time token verification suitable for both runtime and
     * deterministic JVM unit tests.
     */
    fun verifyTokenRaw(
        enabled: Boolean,
        expectedToken: String?,
        suppliedToken: String?,
    ): AuthOutcome {
        if (!enabled) {
            return AuthOutcome.Rejected(
                "External intent push is disabled; enable it and configure a push_token in OpenDisplay Studio",
            )
        }
        val expected = expectedToken?.trim()
        if (expected.isNullOrEmpty() || expected.length < MIN_TOKEN_LENGTH) {
            return AuthOutcome.Rejected(
                "External push token is not configured in OpenDisplay Studio",
            )
        }
        val supplied = suppliedToken?.trim()
        if (supplied.isNullOrEmpty()) {
            return AuthOutcome.Rejected("Missing required push_token")
        }
        val expectedBytes = expected.toByteArray(StandardCharsets.UTF_8)
        val suppliedBytes = supplied.toByteArray(StandardCharsets.UTF_8)
        if (!MessageDigest.isEqual(expectedBytes, suppliedBytes)) {
            return AuthOutcome.Rejected("Invalid push_token")
        }
        return AuthOutcome.Authorized
    }

    fun verifyToken(context: Context, suppliedToken: String?): AuthOutcome {
        val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val enabled = prefs.getBoolean(KEY_ENABLED, false)
        val expected = prefs.getString(KEY_TOKEN, null)
        return verifyTokenRaw(
            enabled = enabled,
            expectedToken = expected,
            suppliedToken = suppliedToken,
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
