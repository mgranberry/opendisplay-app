package org.opendisplay.opendisplay_studio

import android.content.Context
import java.io.BufferedReader
import java.io.File
import java.io.FileInputStream
import java.io.InputStreamReader
import java.io.Reader
import java.io.StringReader

/**
 * Pure-Kotlin streaming reader for the `wakePlan` header of Rust's single
 * versioned commit document (`mirror_state_v1.json`, `OD-145`).
 *
 * Reads ONLY `schemaVersion`, `stateGeneration`, and `wakePlan` and stops
 * reading before the opaque `state` payload. Never duplicates rule JSON
 * parsing, backoff, or heartbeat math in Kotlin.
 */
data class WatchRegionRect(
    val left: Double,
    val top: Double,
    val right: Double,
    val bottom: Double,
) {
    fun toFloatArray(): FloatArray {
        val l = left.toFloat().coerceIn(0f, 0.95f)
        val t = top.toFloat().coerceIn(0f, 0.95f)
        val r = right.toFloat().coerceIn(l + 0.05f, 1f)
        val b = bottom.toFloat().coerceIn(t + 0.05f, 1f)
        return floatArrayOf(l, t, r, b)
    }
}

/**
 * Pure, zero-allocation 64-bit MurmurHash3 word mixer over exact ARGB crop
 * pixels and crop bounds (`OD-146` / `OD-131` native watch-region pre-filter).
 */
object WatchRegionHasher {
    fun hashArgbRegion(x0: Int, y0: Int, rw: Int, rh: Int, pixels: IntArray): Long {
        val c1 = -0x783c846eeebdac2bL // 0x87c37b91114253d5
        val c2 = 0x4cf5ad432745937fL
        var h1 = (x0.toLong() shl 48) xor (y0.toLong() shl 32) xor (rw.toLong() shl 16) xor rh.toLong()
        var i = 0
        val n = pixels.size
        while (i + 1 < n) {
            var k1 = (pixels[i].toLong() and 0xFFFFFFFFL) or (pixels[i + 1].toLong() shl 32)
            k1 *= c1
            k1 = java.lang.Long.rotateLeft(k1, 31)
            k1 *= c2
            h1 = h1 xor k1
            h1 = java.lang.Long.rotateLeft(h1, 27) * 5L + 0x52dce729L
            i += 2
        }
        if (i < n) {
            var k1 = pixels[i].toLong() and 0xFFFFFFFFL
            k1 *= c1
            k1 = java.lang.Long.rotateLeft(k1, 31)
            k1 *= c2
            h1 = h1 xor k1
        }
        h1 = h1 xor (n.toLong() * 4L)
        h1 = (h1 xor (h1 ushr 33)) * -0xae502812aa7333L // 0xff51afd7ed558ccd
        h1 = (h1 xor (h1 ushr 33)) * -0x3b314601e57a13adL // 0xc4ceb9fe1a85ec53
        return h1 xor (h1 ushr 33)
    }
}

data class MirrorWakePlan(
    val schemaVersion: Int,
    val stateGeneration: Long,
    val hasEnabledRules: Boolean,
    val notificationsEnabled: Boolean,
    val widgetsEnabled: Boolean,
    val nextGlobalWakeAtMs: Long?,
    val packageEligibilityAtMs: Map<String, Long>,
    val enabledTargetKeys: List<String> = emptyList(),
    val packageWatchRegions: Map<String, WatchRegionRect> = emptyMap(),
)

sealed class WakePlanReadResult {
    data object Missing : WakePlanReadResult()
    data class Valid(val plan: MirrorWakePlan) : WakePlanReadResult()
    data class FailedClosed(val reason: String) : WakePlanReadResult()
}

object MirrorWakePlanReader {
    const val SUPPORTED_SCHEMA_VERSION = 1
    const val STATE_FILE_NAME = "mirror_state_v1.json"

    private val cacheLock = Any()
    private var cachedPath: String? = null
    private var cachedLastModified: Long = -1L
    private var cachedLength: Long = -1L
    private var cachedResult: WakePlanReadResult? = null

    fun stateFile(context: Context): File =
        File(context.applicationContext.filesDir, STATE_FILE_NAME)

    fun invalidateCache() = synchronized(cacheLock) {
        cachedPath = null
        cachedLastModified = -1L
        cachedLength = -1L
        cachedResult = null
    }

    /**
     * Reads the committed wake projection from [file], caching by
     * `(path, lastModified, length)` so repeated notification bursts avoid
     * re-parsing unchanged commits.
     */
    fun readFile(file: File): WakePlanReadResult {
        if (!file.exists()) {
            return WakePlanReadResult.Missing
        }
        val path = file.absolutePath
        val mod = file.lastModified()
        val len = file.length()
        synchronized(cacheLock) {
            if (cachedPath == path && cachedLastModified == mod && cachedLength == len) {
                cachedResult?.let { return it }
            }
        }
        val parsed = try {
            BufferedReader(InputStreamReader(FileInputStream(file), Charsets.UTF_8)).use { reader ->
                parseHeader(reader)
            }
        } catch (err: Exception) {
            WakePlanReadResult.FailedClosed("read_failed: ${err.message}")
        }
        synchronized(cacheLock) {
            cachedPath = path
            cachedLastModified = mod
            cachedLength = len
            cachedResult = parsed
        }
        return parsed
    }

    fun read(context: Context): WakePlanReadResult = readFile(stateFile(context))

    fun parseHeaderFromString(json: String): WakePlanReadResult =
        parseHeader(StringReader(json))

    /**
     * Streaming top-level JSON scanner that extracts `schemaVersion`,
     * `stateGeneration`, and `wakePlan`, stopping immediately once `wakePlan`
     * has been parsed without scanning the trailing `state` object.
     */
    fun parseHeader(reader: Reader): WakePlanReadResult {
        return try {
            val scanner = JsonHeaderScanner(reader)
            scanner.expectChar('{')
            var schemaVersion: Int? = null
            var stateGeneration: Long? = null
            var wakePlan: MirrorWakePlan? = null

            if (!scanner.peekIs('}')) {
                while (true) {
                    val key = scanner.readString()
                    scanner.expectChar(':')
                    when (key) {
                        "schemaVersion" -> {
                            schemaVersion = scanner.readLong().toInt()
                            if (schemaVersion != SUPPORTED_SCHEMA_VERSION) {
                                return WakePlanReadResult.FailedClosed(
                                    "unsupported_schema_$schemaVersion",
                                )
                            }
                        }
                        "stateGeneration" -> {
                            stateGeneration = scanner.readLong()
                        }
                        "wakePlan" -> {
                            wakePlan = readWakePlanObject(scanner)
                            // Stop streaming immediately once schema + plan are read!
                            val sv = schemaVersion ?: wakePlan.schemaVersion
                            if (sv != SUPPORTED_SCHEMA_VERSION) {
                                return WakePlanReadResult.FailedClosed("unsupported_schema_$sv")
                            }
                            return WakePlanReadResult.Valid(
                                wakePlan.copy(
                                    schemaVersion = sv,
                                    stateGeneration = stateGeneration ?: wakePlan.stateGeneration,
                                ),
                            )
                        }
                        else -> scanner.skipValue()
                    }
                    if (scanner.tryConsume(',')) continue
                    break
                }
            }
            val plan = wakePlan
                ?: return WakePlanReadResult.FailedClosed("missing_wake_plan")
            val sv = schemaVersion ?: plan.schemaVersion
            if (sv != SUPPORTED_SCHEMA_VERSION) {
                return WakePlanReadResult.FailedClosed("unsupported_schema_$sv")
            }
            WakePlanReadResult.Valid(plan)
        } catch (err: Exception) {
            WakePlanReadResult.FailedClosed("malformed_header: ${err.message}")
        }
    }

    private fun readWakePlanObject(scanner: JsonHeaderScanner): MirrorWakePlan {
        scanner.expectChar('{')
        var schemaVersion = 0
        var stateGeneration = 0L
        var hasEnabledRules = false
        var notificationsEnabled = false
        var widgetsEnabled = false
        var nextGlobalWakeAtMs: Long? = null
        val pkgElig = LinkedHashMap<String, Long>()
        val enabledTargets = ArrayList<String>()
        val pkgWatchRegions = LinkedHashMap<String, WatchRegionRect>()

        if (!scanner.peekIs('}')) {
            while (true) {
                val key = scanner.readString()
                scanner.expectChar(':')
                when (key) {
                    "schemaVersion" -> schemaVersion = scanner.readLong().toInt()
                    "stateGeneration" -> stateGeneration = scanner.readLong()
                    "hasEnabledRules" -> hasEnabledRules = scanner.readBoolean()
                    "notificationsEnabled" -> notificationsEnabled = scanner.readBoolean()
                    "widgetsEnabled" -> widgetsEnabled = scanner.readBoolean()
                    "nextGlobalWakeAtMs" -> nextGlobalWakeAtMs = scanner.readNullableLong()
                    "packageEligibilityAtMs" -> {
                        scanner.expectChar('{')
                        if (!scanner.peekIs('}')) {
                            while (true) {
                                val pkg = scanner.readString()
                                scanner.expectChar(':')
                                pkgElig[pkg] = scanner.readLong()
                                if (scanner.tryConsume(',')) continue
                                break
                            }
                        }
                        scanner.expectChar('}')
                    }
                    "enabledTargetKeys" -> {
                        scanner.expectChar('[')
                        if (!scanner.peekIs(']')) {
                            while (true) {
                                enabledTargets.add(scanner.readString())
                                if (scanner.tryConsume(',')) continue
                                break
                            }
                        }
                        scanner.expectChar(']')
                    }
                    "packageWatchRegions" -> {
                        scanner.expectChar('{')
                        if (!scanner.peekIs('}')) {
                            while (true) {
                                val pkg = scanner.readString()
                                scanner.expectChar(':')
                                pkgWatchRegions[pkg] = readWatchRegionObject(scanner)
                                if (scanner.tryConsume(',')) continue
                                break
                            }
                        }
                        scanner.expectChar('}')
                    }
                    else -> scanner.skipValue()
                }
                if (scanner.tryConsume(',')) continue
                break
            }
        }
        scanner.expectChar('}')
        return MirrorWakePlan(
            schemaVersion = schemaVersion,
            stateGeneration = stateGeneration,
            hasEnabledRules = hasEnabledRules,
            notificationsEnabled = notificationsEnabled,
            widgetsEnabled = widgetsEnabled,
            nextGlobalWakeAtMs = nextGlobalWakeAtMs,
            packageEligibilityAtMs = pkgElig,
            enabledTargetKeys = enabledTargets,
            packageWatchRegions = pkgWatchRegions,
        )
    }

    private fun readWatchRegionObject(scanner: JsonHeaderScanner): WatchRegionRect {
        scanner.expectChar('{')
        var left = 0.0
        var top = 0.0
        var right = 1.0
        var bottom = 1.0
        if (!scanner.peekIs('}')) {
            while (true) {
                val key = scanner.readString()
                scanner.expectChar(':')
                when (key) {
                    "left" -> left = scanner.readDouble()
                    "top" -> top = scanner.readDouble()
                    "right" -> right = scanner.readDouble()
                    "bottom" -> bottom = scanner.readDouble()
                    else -> scanner.skipValue()
                }
                if (scanner.tryConsume(',')) continue
                break
            }
        }
        scanner.expectChar('}')
        return WatchRegionRect(left = left, top = top, right = right, bottom = bottom)
    }

    /** Minimal strict streaming JSON scanner with 1-char lookahead. */
    private class JsonHeaderScanner(private val reader: Reader) {
        private var lookahead: Int = -2 // -2 = empty, -1 = EOF

        private fun peekRaw(): Int {
            if (lookahead == -2) {
                lookahead = reader.read()
            }
            return lookahead
        }

        private fun nextRaw(): Int {
            val c = peekRaw()
            lookahead = -2
            return c
        }

        private fun skipWs() {
            while (true) {
                val c = peekRaw()
                if (c == ' '.code || c == '\n'.code || c == '\r'.code || c == '\t'.code) {
                    nextRaw()
                } else {
                    break
                }
            }
        }

        fun peekIs(expected: Char): Boolean {
            skipWs()
            return peekRaw() == expected.code
        }

        fun tryConsume(expected: Char): Boolean {
            skipWs()
            if (peekRaw() == expected.code) {
                nextRaw()
                return true
            }
            return false
        }

        fun expectChar(expected: Char) {
            skipWs()
            val c = nextRaw()
            if (c != expected.code) {
                throw IllegalArgumentException("Expected '$expected' but got ${if (c < 0) "EOF" else c.toChar()}")
            }
        }

        fun readString(): String {
            expectChar('"')
            val sb = StringBuilder()
            while (true) {
                val c = nextRaw()
                if (c < 0) throw IllegalArgumentException("Unterminated string")
                if (c == '"'.code) break
                if (c == '\\'.code) {
                    val esc = nextRaw()
                    when (esc) {
                        '"'.code -> sb.append('"')
                        '\\'.code -> sb.append('\\')
                        '/'.code -> sb.append('/')
                        'b'.code -> sb.append('\b')
                        'f'.code -> sb.append('\u000C')
                        'n'.code -> sb.append('\n')
                        'r'.code -> sb.append('\r')
                        't'.code -> sb.append('\t')
                        'u'.code -> {
                            val hex = CharArray(4)
                            for (i in 0 until 4) {
                                val h = nextRaw()
                                if (h < 0) throw IllegalArgumentException("Bad unicode escape")
                                hex[i] = h.toChar()
                            }
                            sb.append(String(hex).toInt(16).toChar())
                        }
                        else -> throw IllegalArgumentException("Bad escape")
                    }
                } else {
                    sb.append(c.toChar())
                }
            }
            return sb.toString()
        }

        fun readLong(): Long {
            skipWs()
            val sb = StringBuilder()
            if (peekRaw() == '-'.code) {
                sb.append(nextRaw().toChar())
            }
            while (true) {
                val c = peekRaw()
                if (c in '0'.code..'9'.code) {
                    sb.append(nextRaw().toChar())
                } else {
                    break
                }
            }
            if (sb.isEmpty()) throw IllegalArgumentException("Expected integer")
            return sb.toString().toLong()
        }

        fun readDouble(): Double {
            skipWs()
            val sb = StringBuilder()
            while (true) {
                val c = peekRaw()
                if (c in '0'.code..'9'.code ||
                    c == '-'.code ||
                    c == '+'.code ||
                    c == '.'.code ||
                    c == 'e'.code ||
                    c == 'E'.code
                ) {
                    sb.append(nextRaw().toChar())
                } else {
                    break
                }
            }
            if (sb.isEmpty()) throw IllegalArgumentException("Expected number")
            return sb.toString().toDouble()
        }

        fun readNullableLong(): Long? {
            skipWs()
            if (peekRaw() == 'n'.code) {
                expectLiteral("null")
                return null
            }
            return readLong()
        }

        fun readBoolean(): Boolean {
            skipWs()
            return when (peekRaw()) {
                't'.code -> {
                    expectLiteral("true")
                    true
                }
                'f'.code -> {
                    expectLiteral("false")
                    false
                }
                else -> throw IllegalArgumentException("Expected boolean")
            }
        }

        private fun expectLiteral(lit: String) {
            for (ch in lit) {
                if (nextRaw() != ch.code) {
                    throw IllegalArgumentException("Expected literal $lit")
                }
            }
        }

        fun skipValue() {
            skipWs()
            when (peekRaw()) {
                '"'.code -> readString()
                '{'.code -> {
                    nextRaw()
                    if (!peekIs('}')) {
                        while (true) {
                            readString()
                            expectChar(':')
                            skipValue()
                            if (tryConsume(',')) continue
                            break
                        }
                    }
                    expectChar('}')
                }
                '['.code -> {
                    nextRaw()
                    if (!peekIs(']')) {
                        while (true) {
                            skipValue()
                            if (tryConsume(',')) continue
                            break
                        }
                    }
                    expectChar(']')
                }
                't'.code -> expectLiteral("true")
                'f'.code -> expectLiteral("false")
                'n'.code -> expectLiteral("null")
                else -> {
                    var consumed = false
                    while (true) {
                        val c = peekRaw()
                        if (c < 0 || c == ','.code || c == '}'.code || c == ']'.code ||
                            c == ' '.code || c == '\n'.code || c == '\r'.code || c == '\t'.code
                        ) {
                            break
                        }
                        nextRaw()
                        consumed = true
                    }
                    if (!consumed) throw IllegalArgumentException("Unexpected token")
                }
            }
        }
    }
}
