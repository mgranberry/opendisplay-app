package org.opendisplay.opendisplay_studio

import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.os.Build
import org.json.JSONArray

/**
 * Schedules headless background mirror runs via Android's [JobScheduler]
 * (zero external Gradle dependencies) so enabled notification, widget, and
 * layout rules continue to execute when the app is closed and the screen is off.
 */
object MirrorJobScheduler {
    const val JOB_PERIODIC_ID = 0x4F4401
    const val JOB_IMMEDIATE_ID = 0x4F4402
    const val PREFS_NAME = "opendisplay_studio_devices"
    const val KEY_MIRROR_RULES = "mirror_rules_json"
    const val KEY_MIRROR_POLICY = "mirror_policy_json"
    const val KEY_WIDGET_LAYOUTS = "widget_layouts_json"
    const val KEY_LAST_BG_RUN_MS = "last_bg_run_ms"
    const val KEY_LAST_BG_STATUS = "last_bg_status"
    const val KEY_LAST_BG_SUMMARY = "last_bg_summary"

    // Android enforces a 15-minute minimum for periodic JobScheduler jobs.
    private const val MIN_PERIODIC_MS = 15L * 60L * 1000L
    private const val IMMEDIATE_COOLDOWN_MS = 15_000L

    @Volatile
    private var lastImmediateScheduleMs: Long = 0L

    @Volatile
    private var scheduledOneShotAtMs: Long = 0L

    fun hasEnabledRules(context: Context): Boolean {
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return false
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (obj.optBoolean("enabled", true)) {
                    val targets = obj.optJSONArray("targetDeviceKeys")
                    if (targets != null && targets.length() > 0) return true
                    val legacy = obj.optString("targetDeviceKey", "")
                    if (legacy.isNotEmpty()) return true
                }
            }
            false
        } catch (_: Exception) {
            false
        }
    }

    fun hasEnabledNotificationRuleFor(context: Context, packageName: String): Boolean =
        hasDueNotificationRuleFor(context, packageName, checkDebounce = false)

    /**
     * Returns the normalized `[left, top, right, bottom]` watch region for an
     * enabled notification rule matching [packageName], or `null` if none.
     */
    fun watchRegionForPackage(context: Context, packageName: String): FloatArray? {
        if (packageName.isEmpty()) return null
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return null
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (!obj.optBoolean("enabled", true)) continue
                if (obj.optString("kind") != "notification") continue
                if (obj.optString("sourceId") != packageName) continue
                val wr = obj.optJSONObject("watchRegion") ?: continue
                val left = wr.optDouble("left", 0.0).toFloat().coerceIn(0f, 0.95f)
                val top = wr.optDouble("top", 0.0).toFloat().coerceIn(0f, 0.95f)
                val right = wr.optDouble("right", 1.0).toFloat().coerceIn(left + 0.05f, 1f)
                val bottom = wr.optDouble("bottom", 1.0).toFloat().coerceIn(top + 0.05f, 1f)
                return floatArrayOf(left, top, right, bottom)
            }
            null
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Returns the soonest delay in milliseconds before an enabled notification
     * rule matching [packageName] is allowed to fire (`0L` = due now,
     * `> 0L` = queued until cooldown/heartbeat ends, `null` = no wake needed).
     *
     * When [watchRegionChanged] is false and the rule has a `watchRegion`,
     * skips waking for non-watch-region noise (e.g., Dexcom's 30 s 1-px graph
     * scroll) unless a target has never been sent or its `maxIntervalSeconds`
     * heartbeat is due/scheduled.
     */
    fun nextNotificationDelayMs(
        context: Context,
        packageName: String,
        watchRegionChanged: Boolean = true,
    ): Long? {
        if (packageName.isEmpty()) return null
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return null
        val nowMs = System.currentTimeMillis()
        var soonest: Long? = null
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (!obj.optBoolean("enabled", true)) continue
                if (obj.optString("kind") != "notification") continue
                if (obj.optString("sourceId") != packageName) continue
                val hasWatchRegion = obj.optJSONObject("watchRegion") != null
                val minMs = obj.optInt("minIntervalSeconds", 300).coerceIn(10, 86400) * 1000L
                val maxSec = obj.optInt("maxIntervalSeconds", 0)
                val maxMs = if (maxSec >= 30) maxSec.coerceIn(30, 86400) * 1000L else 0L
                val sentMap = obj.optJSONObject("lastSentByTargetMs")
                val failedMap = obj.optJSONObject("lastFailedByTargetMs")
                val failCountMap = obj.optJSONObject("failureCountByTarget")

                fun backoffRemMs(key: String): Long {
                    val count = failCountMap?.optInt(key, 0) ?: 0
                    val lastFail = failedMap?.optLong(key, 0L) ?: 0L
                    if (count <= 0 || lastFail <= 0L) return 0L
                    val backoffMs = when {
                        count == 1 -> 120_000L
                        count == 2 -> 300_000L
                        else -> 900_000L
                    }
                    return (backoffMs - (nowMs - lastFail)).coerceAtLeast(0L)
                }

                fun evalTarget(key: String, lastMs: Long) {
                    val baseRem: Long? = when {
                        lastMs == 0L -> 0L
                        !hasWatchRegion || watchRegionChanged ->
                            (minMs - (nowMs - lastMs)).coerceAtLeast(0L)
                        maxMs > 0L ->
                            (maxMs - (nowMs - lastMs)).coerceAtLeast(0L)
                        else -> null
                    }
                    val rem = baseRem?.let { maxOf(it, backoffRemMs(key)) }
                    if (rem != null && (soonest == null || rem < soonest!!)) {
                        soonest = rem
                    }
                }

                val targets = obj.optJSONArray("targetDeviceKeys")
                if (targets != null && targets.length() > 0) {
                    for (t in 0 until targets.length()) {
                        val key = targets.optString(t, "")
                        if (key.isEmpty()) continue
                        val lastMs = if (sentMap != null && sentMap.has(key)) {
                            sentMap.optLong(key, 0L)
                        } else {
                            0L
                        }
                        evalTarget(key, lastMs)
                    }
                } else {
                    val legacy = obj.optString("targetDeviceKey", "")
                    if (legacy.isNotEmpty()) {
                        evalTarget(legacy, obj.optLong("lastSentAtMs", 0L))
                    }
                }
            }
            soonest
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Schedules a coalesced one-shot background mirror run delayed by
     * [delayMs] so updates arriving during cooldown are queued and flushed
     * with the latest data right after the minimum refresh window expires.
     *
     * Never replaces an already-pending sooner wakeup with a later one.
     */
    fun scheduleDelayed(context: Context, delayMs: Long): Boolean {
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return false
        val now = System.currentTimeMillis()
        val latency = delayMs.coerceAtLeast(1_500L)
        val desiredAt = now + latency
        val hasPending = scheduler.allPendingJobs.any { it.id == JOB_IMMEDIATE_ID }
        if (hasPending && scheduledOneShotAtMs > now && scheduledOneShotAtMs <= desiredAt) {
            return true
        }
        scheduledOneShotAtMs = desiredAt
        val component = ComponentName(context, MirrorJobService::class.java)
        val builder = JobInfo.Builder(JOB_IMMEDIATE_ID, component)
            .setMinimumLatency(latency)
            .setOverrideDeadline(latency + 5_000L)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        return scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
    }

    fun hasDueNotificationRuleFor(
        context: Context,
        packageName: String,
        checkDebounce: Boolean = true,
    ): Boolean {
        if (packageName.isEmpty()) return false
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return false
        val nowMs = System.currentTimeMillis()
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (!obj.optBoolean("enabled", true)) continue
                if (obj.optString("kind") != "notification") continue
                if (obj.optString("sourceId") != packageName) continue
                val targets = obj.optJSONArray("targetDeviceKeys")
                val minMs = obj.optInt("minIntervalSeconds", 300).coerceIn(10, 86400) * 1000L
                val sentMap = obj.optJSONObject("lastSentByTargetMs")
                if (targets != null && targets.length() > 0) {
                    if (!checkDebounce) return true
                    for (t in 0 until targets.length()) {
                        val key = targets.optString(t, "")
                        if (key.isEmpty()) continue
                        val lastMs = if (sentMap != null && sentMap.has(key)) {
                            sentMap.optLong(key, 0L)
                        } else {
                            0L
                        }
                        if (lastMs == 0L || nowMs - lastMs >= minMs) {
                            return true
                        }
                    }
                } else {
                    val legacy = obj.optString("targetDeviceKey", "")
                    if (legacy.isNotEmpty()) {
                        if (!checkDebounce) return true
                        val lastMs = obj.optLong("lastSentAtMs", 0L)
                        if (lastMs == 0L || nowMs - lastMs >= minMs) {
                            return true
                        }
                    }
                }
            }
            false
        } catch (_: Exception) {
            false
        }
    }

    /**
     * Syncs the periodic background job with whether any enabled mirror rule
     * exists in SharedPreferences. Safe to call after every rule save.
     */
    fun syncPeriodic(context: Context, intervalSeconds: Int = 900): Boolean {
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return false
        if (!hasEnabledRules(context)) {
            scheduler.cancel(JOB_PERIODIC_ID)
            MirrorBackgroundService.syncPersistent(context)
            return false
        }
        MirrorBackgroundService.syncPersistent(context)
        val periodMs = (intervalSeconds.toLong() * 1000L).coerceAtLeast(MIN_PERIODIC_MS)
        val component = ComponentName(context, MirrorJobService::class.java)
        val builder = JobInfo.Builder(JOB_PERIODIC_ID, component)
            .setPeriodic(periodMs)
            .setPersisted(true)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            builder.setRequiresBatteryNotLow(false)
        }
        return scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
    }

    /**
     * Schedules a near-immediate one-shot background mirror run (debounced to
     * avoid waking the headless Flutter engine on rapid notification bursts).
     */
    fun scheduleImmediate(context: Context, force: Boolean = false): Boolean {
        val now = System.currentTimeMillis()
        if (!force && now - lastImmediateScheduleMs < IMMEDIATE_COOLDOWN_MS) {
            return false
        }
        lastImmediateScheduleMs = now

        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return false
        val component = ComponentName(context, MirrorJobService::class.java)
        val latency = if (force) 0L else 1_500L
        val builder = JobInfo.Builder(JOB_IMMEDIATE_ID, component)
            .setMinimumLatency(latency)
            .setOverrideDeadline(latency + 3_000L)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        return scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
    }

    /**
     * Computes the earliest upcoming deadline (ms from now) across all enabled
     * rules for pending cooldowns, failure backoffs, and heartbeats, so
     * background scheduling stays durable across skips and foreground handoff.
     */
    fun computeEarliestDeadlineMs(context: Context): Long? {
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return null
        val nowMs = System.currentTimeMillis()
        var soonest: Long? = null
        fun consider(ms: Long) {
            if (ms <= 0L) return
            if (soonest == null || ms < soonest!!) soonest = ms
        }
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (!obj.optBoolean("enabled", true)) continue
                val minMs = obj.optInt("minIntervalSeconds", 300).coerceIn(10, 86400) * 1000L
                val maxSec = obj.optInt("maxIntervalSeconds", 0)
                val maxMs = if (maxSec >= 30) maxSec.coerceIn(30, 86400) * 1000L else 0L
                val sentMap = obj.optJSONObject("lastSentByTargetMs")
                val failedMap = obj.optJSONObject("lastFailedByTargetMs")
                val failCountMap = obj.optJSONObject("failureCountByTarget")
                val pendingArr = obj.optJSONArray("pendingTargets")
                val pendingSet = HashSet<String>()
                if (pendingArr != null) {
                    for (p in 0 until pendingArr.length()) {
                        val k = pendingArr.optString(p, "")
                        if (k.isNotEmpty()) pendingSet.add(k)
                    }
                }
                val targets = obj.optJSONArray("targetDeviceKeys") ?: continue
                for (t in 0 until targets.length()) {
                    val key = targets.optString(t, "")
                    if (key.isEmpty()) continue
                    val count = failCountMap?.optInt(key, 0) ?: 0
                    val lastFail = failedMap?.optLong(key, 0L) ?: 0L
                    val backoffRem = if (count > 0 && lastFail > 0L) {
                        val b = when (count) {
                            1 -> 120_000L
                            2 -> 300_000L
                            else -> 900_000L
                        }
                        (b - (nowMs - lastFail)).coerceAtLeast(0L)
                    } else {
                        0L
                    }
                    val lastSent = if (sentMap != null && sentMap.has(key)) {
                        sentMap.optLong(key, 0L)
                    } else {
                        0L
                    }
                    if (pendingSet.contains(key)) {
                        val coolRem = if (lastSent > 0L) (minMs - (nowMs - lastSent)).coerceAtLeast(0L) else 0L
                        consider(maxOf(coolRem, backoffRem).coerceAtLeast(1_500L))
                    } else if (backoffRem > 0L) {
                        consider(backoffRem)
                    }
                    if (maxMs > 0L && lastSent > 0L) {
                        val hbRem = (maxMs - (nowMs - lastSent)).coerceAtLeast(0L)
                        consider(maxOf(hbRem, backoffRem).coerceAtLeast(1_500L))
                    }
                }
            }
            soonest
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Cancels any pending one-shot `JOB_IMMEDIATE_ID` job once
     * [MirrorBackgroundService] has already started executing the run.
     */
    fun cancelImmediate(context: Context) {
        scheduledOneShotAtMs = 0L
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return
        scheduler.cancel(JOB_IMMEDIATE_ID)
    }

    fun recordStatus(context: Context, status: String, summary: String) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putLong(KEY_LAST_BG_RUN_MS, System.currentTimeMillis())
            .putString(KEY_LAST_BG_STATUS, status)
            .putString(KEY_LAST_BG_SUMMARY, summary)
            .apply()
    }

    fun getStatus(context: Context): Map<String, Any?> {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
        val periodicScheduled = scheduler?.allPendingJobs?.any { it.id == JOB_PERIODIC_ID } == true
        return mapOf(
            "periodicScheduled" to periodicScheduled,
            "hasEnabledRules" to hasEnabledRules(context),
            "lastRunMs" to prefs.getLong(KEY_LAST_BG_RUN_MS, 0L),
            "lastStatus" to (prefs.getString(KEY_LAST_BG_STATUS, "idle") ?: "idle"),
            "lastSummary" to (prefs.getString(KEY_LAST_BG_SUMMARY, "") ?: ""),
        )
    }
}
