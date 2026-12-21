package org.opendisplay.opendisplay_studio

import android.content.Context
import java.io.File
import java.io.FileOutputStream
import java.util.UUID

/**
 * Bounded, durable native change inbox (`OD-146`).
 *
 * Stores ONLY package identifiers, change kind (`updated` / `removed`),
 * monotonic event numbers, and capture versions — never notification text,
 * titles, or screenshots. Stored in its own atomically replaced file separate
 * from Rust's `mirror_state_v1.json` so native Android callbacks never rewrite
 * Rust state.
 */
object MirrorDemandInbox {
    const val FILE_NAME = "mirror_demand_inbox_v1.json"
    const val SCHEMA_VERSION = 1
    const val MAX_ENTRIES = 64

    const val CHANGE_UPDATED = "updated"
    const val CHANGE_REMOVED = "removed"

    data class InboxEntry(
        val packageName: String,
        val changeKind: String,
        val eventNumber: Long,
        val captureVersion: Long,
        val observedAtMs: Long,
    ) {
        fun toMap(): Map<String, Any?> = mapOf(
            "packageName" to packageName,
            "changeKind" to changeKind,
            "eventNumber" to eventNumber,
            "captureVersion" to captureVersion,
            "observedAtMs" to observedAtMs,
        )
    }

    data class InboxSnapshot(
        val schemaVersion: Int,
        val epoch: String,
        val nextEventNumber: Long,
        val rescanRequired: Boolean,
        val rescanEventNumber: Long,
        val entries: Map<String, InboxEntry>,
    ) {
        val isEmpty: Boolean
            get() = !rescanRequired && entries.isEmpty()

        fun toMap(): Map<String, Any?> = mapOf(
            "schemaVersion" to schemaVersion,
            "epoch" to epoch,
            "nextEventNumber" to nextEventNumber,
            "rescanRequired" to rescanRequired,
            "rescanEventNumber" to rescanEventNumber,
            "entries" to entries.values.map { it.toMap() },
        )
    }

    private val lock = Any()

    fun inboxFile(context: Context): File = File(context.filesDir, FILE_NAME)

    fun readSnapshot(context: Context): InboxSnapshot = synchronized(lock) {
        loadOrCreateLocked(inboxFile(context))
    }

    fun readSnapshotFromFile(file: File): InboxSnapshot = synchronized(lock) {
        loadOrCreateLocked(file)
    }

    /**
     * Durably records a package change before any engine or scheduler wakeup.
     * Allocates a monotonic event number and writes atomically (`.tmp` ->
     * `fd.sync()` -> `rename`).
     */
    fun recordPackageChange(
        context: Context,
        packageName: String,
        changeKind: String,
        captureVersion: Long,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot = recordPackageChangeToFile(
        inboxFile(context),
        packageName,
        changeKind,
        captureVersion,
        nowMs,
    )

    fun recordPackageChangeToFile(
        file: File,
        packageName: String,
        changeKind: String,
        captureVersion: Long,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot = synchronized(lock) {
        val cur = loadOrCreateLocked(file)
        if (packageName.isEmpty()) return@synchronized cur
        val eventNo = cur.nextEventNumber.coerceAtLeast(1L)
        val nextNo = eventNo + 1L

        val nextEntries = LinkedHashMap(cur.entries)
        val next = if (!nextEntries.containsKey(packageName) && nextEntries.size >= MAX_ENTRIES) {
            // Bound exceeded -> coalesce into one rescan marker so bounded disk
            // size is guaranteed without silently dropping demand.
            InboxSnapshot(
                schemaVersion = SCHEMA_VERSION,
                epoch = cur.epoch,
                nextEventNumber = nextNo,
                rescanRequired = true,
                rescanEventNumber = eventNo,
                entries = emptyMap(),
            )
        } else {
            nextEntries[packageName] = InboxEntry(
                packageName = packageName,
                changeKind = when (changeKind) {
                    CHANGE_REMOVED -> CHANGE_REMOVED
                    "appeared" -> "appeared"
                    else -> CHANGE_UPDATED
                },
                eventNumber = eventNo,
                captureVersion = captureVersion,
                observedAtMs = nowMs,
            )
            InboxSnapshot(
                schemaVersion = SCHEMA_VERSION,
                epoch = cur.epoch,
                nextEventNumber = nextNo,
                rescanRequired = cur.rescanRequired,
                rescanEventNumber = cur.rescanEventNumber,
                entries = nextEntries,
            )
        }
        writeAtomicLocked(file, next)
        next
    }

    /**
     * Durably records a rescan marker (e.g. listener reconnect, rule enablement,
     * or unavailable wake plan).
     */
    fun recordRescan(
        context: Context,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot = recordRescanToFile(inboxFile(context), nowMs)

    /**
     * Durably records that a CDM-associated BLE tag returned to range (`OD-142`)
     * so Rust's `ImportDemandInbox` clears failure backoff for that target and
     * marks it pending for an immediate catch-up flush.
     */
    fun recordTargetAppeared(
        context: Context,
        macAddress: String,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot = recordTargetAppearedToFile(inboxFile(context), macAddress, nowMs)

    fun recordTargetAppearedToFile(
        file: File,
        macAddress: String,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot {
        val norm = CompanionStandbyPolicy.normalizeMac(macAddress) ?: return readSnapshotFromFile(file)
        return recordPackageChangeToFile(file, "target:$norm", "appeared", 0L, nowMs)
    }

    fun recordRescanToFile(
        file: File,
        nowMs: Long = System.currentTimeMillis(),
    ): InboxSnapshot = synchronized(lock) {
        val cur = loadOrCreateLocked(file)
        val eventNo = cur.nextEventNumber.coerceAtLeast(1L)
        val next = InboxSnapshot(
            schemaVersion = SCHEMA_VERSION,
            epoch = cur.epoch,
            nextEventNumber = eventNo + 1L,
            rescanRequired = true,
            rescanEventNumber = eventNo,
            entries = cur.entries,
        )
        writeAtomicLocked(file, next)
        next
    }

    /**
     * Conditionally acknowledges imported entries ONLY after Rust has committed
     * them to `mirror_state_v1.json`. Compares exact `epoch` and `eventNumber`
     * per package so any arrival during import survives.
     */
    fun acknowledge(
        context: Context,
        epoch: String,
        ackedEntries: Map<String, Long>,
        ackedRescanEventNumber: Long?,
    ): Boolean = acknowledgeInFile(
        inboxFile(context),
        epoch,
        ackedEntries,
        ackedRescanEventNumber,
    )

    fun acknowledgeInFile(
        file: File,
        epoch: String,
        ackedEntries: Map<String, Long>,
        ackedRescanEventNumber: Long?,
    ): Boolean = synchronized(lock) {
        val cur = loadOrCreateLocked(file)
        if (cur.epoch != epoch) return@synchronized false

        val remaining = LinkedHashMap<String, InboxEntry>()
        var changed = false
        for ((pkg, entry) in cur.entries) {
            val ackedNo = ackedEntries[pkg]
            if (ackedNo != null && ackedNo == entry.eventNumber) {
                changed = true
            } else {
                remaining[pkg] = entry
            }
        }
        var nextRescanRequired = cur.rescanRequired
        if (cur.rescanRequired &&
            ackedRescanEventNumber != null &&
            ackedRescanEventNumber == cur.rescanEventNumber
        ) {
            nextRescanRequired = false
            changed = true
        }
        if (!changed) return@synchronized true

        val next = InboxSnapshot(
            schemaVersion = SCHEMA_VERSION,
            epoch = cur.epoch,
            nextEventNumber = cur.nextEventNumber,
            rescanRequired = nextRescanRequired,
            rescanEventNumber = cur.rescanEventNumber,
            entries = remaining,
        )
        writeAtomicLocked(file, next)
        true
    }

    /**
     * Computes the earliest admission delay (`ms` from [nowMs], `0L` = due now,
     * `null` = no dirty package matches any enabled rule) for unimported native
     * demand against Rust's latest committed [MirrorWakePlan].
     */
    fun earliestDirtyDelayMs(
        snapshot: InboxSnapshot,
        plan: MirrorWakePlan,
        nowMs: Long = System.currentTimeMillis(),
    ): Long? {
        if (!plan.hasEnabledRules) return null
        // CDM target-appeared events (`OD-142`) are immediately due for any
        // enabled rule targeting that MAC, even when notifications are disabled.
        if (plan.enabledTargetKeys.isNotEmpty()) {
            val enabledMacs = plan.enabledTargetKeys
                .mapNotNull { CompanionStandbyPolicy.normalizeMac(it) }
                .toSet()
            for ((key, entry) in snapshot.entries) {
                if (entry.changeKind == "appeared" && key.startsWith("target:")) {
                    val mac = CompanionStandbyPolicy.normalizeMac(key.removePrefix("target:"))
                    if (mac != null && enabledMacs.contains(mac)) {
                        return 0L
                    }
                }
            }
        }
        if (!plan.notificationsEnabled) return null
        if (snapshot.rescanRequired) {
            var soonest: Long? = null
            for (eligAt in plan.packageEligibilityAtMs.values) {
                val rem = (eligAt - nowMs).coerceAtLeast(0L)
                if (soonest == null || rem < soonest) soonest = rem
            }
            return soonest
        }
        var soonest: Long? = null
        for (pkg in snapshot.entries.keys) {
            val eligAt = plan.packageEligibilityAtMs[pkg] ?: continue
            val rem = (eligAt - nowMs).coerceAtLeast(0L)
            if (soonest == null || rem < soonest) soonest = rem
        }
        return soonest
    }

    private fun loadOrCreateLocked(file: File): InboxSnapshot {
        if (file.exists()) {
            try {
                val raw = file.readText(Charsets.UTF_8)
                val parsed = parseInboxJson(raw)
                if (parsed != null) {
                    return parsed
                }
            } catch (_: Exception) {
                // Corrupt inbox -> allocate a fresh epoch with rescanRequired so
                // old readers are invalidated and active sources are rescanned.
            }
        }
        val fresh = InboxSnapshot(
            schemaVersion = SCHEMA_VERSION,
            epoch = UUID.randomUUID().toString(),
            nextEventNumber = 2L,
            rescanRequired = file.exists(),
            rescanEventNumber = if (file.exists()) 1L else 0L,
            entries = emptyMap(),
        )
        try {
            writeAtomicLocked(file, fresh)
        } catch (_: Exception) {
        }
        return fresh
    }

    private fun writeAtomicLocked(file: File, snapshot: InboxSnapshot) {
        val parent = file.parentFile
        if (parent != null && !parent.exists()) {
            parent.mkdirs()
        }
        val bytes = serializeInboxJson(snapshot).toByteArray(Charsets.UTF_8)
        val tmp = File(parent ?: File("."), ".${file.name}.tmp.${snapshot.nextEventNumber}")
        try {
            FileOutputStream(tmp).use { out ->
                out.write(bytes)
                out.fd.sync()
            }
            if (!tmp.renameTo(file)) {
                // Fallback on platforms where renameTo does not overwrite atomically.
                file.writeBytes(bytes)
                tmp.delete()
            }
        } catch (err: Exception) {
            tmp.delete()
            throw err
        }
    }

    private fun escapeJson(s: String): String {
        val sb = StringBuilder(s.length + 2)
        sb.append('"')
        for (ch in s) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> if (ch.code < 0x20) {
                    sb.append(String.format("\\u%04x", ch.code))
                } else {
                    sb.append(ch)
                }
            }
        }
        sb.append('"')
        return sb.toString()
    }

    private fun serializeInboxJson(snapshot: InboxSnapshot): String {
        val sb = StringBuilder(256)
        sb.append("{\"schemaVersion\":").append(snapshot.schemaVersion)
        sb.append(",\"epoch\":").append(escapeJson(snapshot.epoch))
        sb.append(",\"nextEventNumber\":").append(snapshot.nextEventNumber)
        sb.append(",\"rescanRequired\":").append(snapshot.rescanRequired)
        sb.append(",\"rescanEventNumber\":").append(snapshot.rescanEventNumber)
        sb.append(",\"entries\":{")
        var first = true
        for ((pkg, entry) in snapshot.entries) {
            if (!first) sb.append(',')
            first = false
            sb.append(escapeJson(pkg)).append(":{")
            sb.append("\"packageName\":").append(escapeJson(entry.packageName))
            sb.append(",\"changeKind\":").append(escapeJson(entry.changeKind))
            sb.append(",\"eventNumber\":").append(entry.eventNumber)
            sb.append(",\"captureVersion\":").append(entry.captureVersion)
            sb.append(",\"observedAtMs\":").append(entry.observedAtMs)
            sb.append('}')
        }
        sb.append("}}")
        return sb.toString()
    }

    private class JsonScanner(private val src: String) {
        private var pos = 0

        fun skipWs() {
            while (pos < src.length && src[pos].isWhitespace()) pos++
        }

        fun peek(): Char? {
            skipWs()
            return if (pos < src.length) src[pos] else null
        }

        fun expect(ch: Char) {
            skipWs()
            if (pos >= src.length || src[pos] != ch) {
                throw IllegalArgumentException("Expected '$ch' at $pos")
            }
            pos++
        }

        fun readValue(): Any? = when (peek()) {
            '{' -> readObject()
            '[' -> readArray()
            '"' -> readString()
            't' -> { expectLiteral("true"); true }
            'f' -> { expectLiteral("false"); false }
            'n' -> { expectLiteral("null"); null }
            else -> readLong()
        }

        fun readObject(): Map<String, Any?> {
            expect('{')
            val map = LinkedHashMap<String, Any?>()
            if (peek() == '}') {
                pos++
                return map
            }
            while (true) {
                val key = readString()
                expect(':')
                map[key] = readValue()
                when (peek()) {
                    ',' -> pos++
                    '}' -> { pos++; return map }
                    else -> throw IllegalArgumentException("Expected ',' or '}' at $pos")
                }
            }
        }

        fun readArray(): List<Any?> {
            expect('[')
            val list = ArrayList<Any?>()
            if (peek() == ']') {
                pos++
                return list
            }
            while (true) {
                list.add(readValue())
                when (peek()) {
                    ',' -> pos++
                    ']' -> { pos++; return list }
                    else -> throw IllegalArgumentException("Expected ',' or ']' at $pos")
                }
            }
        }

        fun readString(): String {
            expect('"')
            val sb = StringBuilder()
            while (pos < src.length) {
                val ch = src[pos++]
                if (ch == '"') return sb.toString()
                if (ch == '\\') {
                    if (pos >= src.length) throw IllegalArgumentException("Unterminated escape")
                    when (val esc = src[pos++]) {
                        '"', '\\', '/' -> sb.append(esc)
                        'b' -> sb.append('\b')
                        'f' -> sb.append('\u000C')
                        'n' -> sb.append('\n')
                        'r' -> sb.append('\r')
                        't' -> sb.append('\t')
                        'u' -> {
                            val hex = src.substring(pos, pos + 4)
                            sb.append(hex.toInt(16).toChar())
                            pos += 4
                        }
                        else -> throw IllegalArgumentException("Bad escape \\$esc")
                    }
                } else {
                    sb.append(ch)
                }
            }
            throw IllegalArgumentException("Unterminated string")
        }

        fun readLong(): Long {
            skipWs()
            val start = pos
            if (pos < src.length && src[pos] == '-') pos++
            while (pos < src.length && src[pos].isDigit()) pos++
            if (pos == start) throw IllegalArgumentException("Expected number at $pos")
            return src.substring(start, pos).toLong()
        }

        private fun expectLiteral(lit: String) {
            skipWs()
            if (!src.startsWith(lit, pos)) {
                throw IllegalArgumentException("Expected $lit at $pos")
            }
            pos += lit.length
        }

        fun ensureEof() {
            skipWs()
            if (pos != src.length) throw IllegalArgumentException("Trailing content at $pos")
        }
    }

    @Suppress("UNCHECKED_CAST")
    private fun parseInboxJson(raw: String): InboxSnapshot? {
        val scanner = JsonScanner(raw)
        val obj = scanner.readObject()
        scanner.ensureEof()
        val schema = (obj["schemaVersion"] as? Long)?.toInt() ?: -1
        val epoch = (obj["epoch"] as? String) ?: ""
        val nextNo = (obj["nextEventNumber"] as? Long) ?: 0L
        if (schema != SCHEMA_VERSION || epoch.isEmpty() || nextNo < 1L) return null
        val rescanReq = (obj["rescanRequired"] as? Boolean) ?: false
        val rescanNo = (obj["rescanEventNumber"] as? Long) ?: 0L
        val entries = LinkedHashMap<String, InboxEntry>()
        val entriesObj = obj["entries"] as? Map<String, Any?>
        if (entriesObj != null) {
            for ((pkg, rawEntry) in entriesObj) {
                val e = rawEntry as? Map<String, Any?> ?: continue
                val ev = (e["eventNumber"] as? Long) ?: 0L
                if (pkg.isNotEmpty() && ev >= 1L) {
                    entries[pkg] = InboxEntry(
                        packageName = pkg,
                        changeKind = (e["changeKind"] as? String) ?: CHANGE_UPDATED,
                        eventNumber = ev,
                        captureVersion = (e["captureVersion"] as? Long) ?: 0L,
                        observedAtMs = (e["observedAtMs"] as? Long) ?: 0L,
                    )
                }
            }
        }
        return InboxSnapshot(
            schemaVersion = SCHEMA_VERSION,
            epoch = epoch,
            nextEventNumber = nextNo,
            rescanRequired = rescanReq,
            rescanEventNumber = rescanNo,
            entries = entries,
        )
    }
}
