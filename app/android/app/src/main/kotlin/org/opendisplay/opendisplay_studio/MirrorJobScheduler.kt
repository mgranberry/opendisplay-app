package org.opendisplay.opendisplay_studio

import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject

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
    const val KEY_SCHEDULED_ONE_SHOT_AT_MS = "scheduled_one_shot_at_ms"

    // Android enforces a 15-minute minimum for periodic JobScheduler jobs.
    private const val MIN_PERIODIC_MS = 15L * 60L * 1000L
    private const val IMMEDIATE_COOLDOWN_MS = 15_000L

    private val rulesLock = Any()
    private val scheduleLock = Any()

    /**
     * Atomically mutates the persisted mirror rules JSON inside a single
     * process-wide lock backed by synchronous `SharedPreferences.commit()`,
     * preventing cross-engine (UI + headless) lost updates and revision races.
     */
    @Suppress("UNCHECKED_CAST")
    fun applyRuleMutation(context: Context, args: Map<String, Any?>): String = synchronized(rulesLock) {
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val raw = prefs.getString(KEY_MIRROR_RULES, null)
        val arr = try {
            if (!raw.isNullOrEmpty()) JSONArray(raw) else JSONArray()
        } catch (_: Exception) {
            JSONArray()
        }
        val op = args["op"] as? String ?: return@synchronized arr.toString()
        val id = args["id"] as? String ?: return@synchronized arr.toString()

        var idx = -1
        for (i in 0 until arr.length()) {
            val obj = arr.optJSONObject(i) ?: continue
            if (obj.optString("id") == id) {
                idx = i
                break
            }
        }

        fun filterObjByTargets(src: JSONObject?, valid: Set<String>): JSONObject {
            val out = JSONObject()
            if (src == null) return out
            val keys = src.keys()
            while (keys.hasNext()) {
                val k = keys.next()
                if (valid.contains(k)) out.put(k, src.get(k))
            }
            return out
        }

        when (op) {
            "remove" -> {
                if (idx >= 0) arr.remove(idx)
            }
            "setEnabled" -> {
                if (idx >= 0) {
                    val obj = arr.getJSONObject(idx)
                    obj.put("enabled", args["enabled"] as? Boolean ?: true)
                    obj.put("revision", obj.optInt("revision", 0) + 1)
                }
            }
            "upsert" -> {
                val ruleJson = args["ruleJson"] as? String
                if (!ruleJson.isNullOrEmpty()) {
                    val incoming = JSONObject(ruleJson)
                    val minSec = incoming.optInt("minIntervalSeconds", 300).coerceIn(10, 86400)
                    if (incoming.has("maxIntervalSeconds") && !incoming.isNull("maxIntervalSeconds")) {
                        val maxSec = incoming.optInt("maxIntervalSeconds", minSec)
                        incoming.put("maxIntervalSeconds", maxOf(maxSec, minSec))
                    }
                    if (idx < 0) {
                        incoming.put("revision", incoming.optInt("revision", 0) + 1)
                        arr.put(incoming)
                    } else {
                        val prev = arr.getJSONObject(idx)
                        val prevRev = prev.optInt("revision", 0)
                        val inRev = incoming.optInt("revision", 0)
                        val validTargets = HashSet<String>()
                        val tArr = incoming.optJSONArray("targetDeviceKeys")
                        if (tArr != null) {
                            for (t in 0 until tArr.length()) {
                                val k = tArr.optString(t, "")
                                if (k.isNotEmpty()) validTargets.add(k)
                            }
                        }
                        if (inRev < prevRev) {
                            incoming.put("enabled", prev.optBoolean("enabled", true))
                        }
                        incoming.put("lastSentByTargetMs", filterObjByTargets(prev.optJSONObject("lastSentByTargetMs"), validTargets))
                        incoming.put("lastContentKeyByTarget", filterObjByTargets(prev.optJSONObject("lastContentKeyByTarget"), validTargets))
                        incoming.put("partialCountByTarget", filterObjByTargets(prev.optJSONObject("partialCountByTarget"), validTargets))
                        incoming.put("lastFailedByTargetMs", filterObjByTargets(prev.optJSONObject("lastFailedByTargetMs"), validTargets))
                        incoming.put("failureCountByTarget", filterObjByTargets(prev.optJSONObject("failureCountByTarget"), validTargets))
                        val prevPending = prev.optJSONArray("pendingTargets")
                        val nextPending = JSONArray()
                        if (prevPending != null) {
                            for (p in 0 until prevPending.length()) {
                                val k = prevPending.optString(p, "")
                                if (validTargets.contains(k)) nextPending.put(k)
                            }
                        }
                        incoming.put("pendingTargets", nextPending)
                        incoming.put("revision", prevRev + 1)
                        arr.put(idx, incoming)
                    }
                }
            }
            "recordSent" -> {
                if (idx >= 0) {
                    val obj = arr.getJSONObject(idx)
                    val targetKey = args["targetKey"] as? String ?: ""
                    val nowMs = (args["nowMs"] as? Number)?.toLong() ?: 0L
                    val expectedRev = (args["expectedRevision"] as? Number)?.toInt()
                    val curRev = obj.optInt("revision", 0)
                    if (targetKey.isNotEmpty() && (expectedRev == null || expectedRev == curRev)) {
                        val sentMap = obj.optJSONObject("lastSentByTargetMs") ?: JSONObject()
                        val prevTs = if (sentMap.has(targetKey)) sentMap.optLong(targetKey, 0L) else -1L
                        if (prevTs < nowMs) {
                            sentMap.put(targetKey, nowMs)
                            obj.put("lastSentByTargetMs", sentMap)
                            val contentKey = args["contentKey"] as? String
                            if (!contentKey.isNullOrEmpty()) {
                                val contentMap = obj.optJSONObject("lastContentKeyByTarget") ?: JSONObject()
                                contentMap.put(targetKey, contentKey)
                                obj.put("lastContentKeyByTarget", contentMap)
                            }
                            val partialMap = obj.optJSONObject("partialCountByTarget") ?: JSONObject()
                            val usedFull = args["usedFullRefresh"] as? Boolean ?: true
                            partialMap.put(targetKey, if (usedFull) 0 else partialMap.optInt(targetKey, 0) + 1)
                            obj.put("partialCountByTarget", partialMap)
                            obj.optJSONObject("lastFailedByTargetMs")?.remove(targetKey)
                            obj.optJSONObject("failureCountByTarget")?.remove(targetKey)
                            val pend = obj.optJSONArray("pendingTargets")
                            if (pend != null) {
                                val kept = JSONArray()
                                for (p in 0 until pend.length()) {
                                    val k = pend.optString(p, "")
                                    if (k.isNotEmpty() && k != targetKey) kept.put(k)
                                }
                                obj.put("pendingTargets", kept)
                            }
                        }
                    }
                }
            }
            "recordFailed" -> {
                if (idx >= 0) {
                    val obj = arr.getJSONObject(idx)
                    val targetKey = args["targetKey"] as? String ?: ""
                    val nowMs = (args["nowMs"] as? Number)?.toLong() ?: 0L
                    val expectedRev = (args["expectedRevision"] as? Number)?.toInt()
                    val curRev = obj.optInt("revision", 0)
                    if (targetKey.isNotEmpty() && (expectedRev == null || expectedRev == curRev)) {
                        val failedMap = obj.optJSONObject("lastFailedByTargetMs") ?: JSONObject()
                        failedMap.put(targetKey, nowMs)
                        obj.put("lastFailedByTargetMs", failedMap)
                        val countMap = obj.optJSONObject("failureCountByTarget") ?: JSONObject()
                        countMap.put(targetKey, (countMap.optInt(targetKey, 0) + 1).coerceIn(1, 10))
                        obj.put("failureCountByTarget", countMap)
                    }
                }
            }
            "markPending" -> {
                if (idx >= 0) {
                    val obj = arr.getJSONObject(idx)
                    if (obj.optBoolean("enabled", true)) {
                        val keysToAdd = args["targetKeys"] as? List<*> ?: emptyList<Any>()
                        val existing = HashSet<String>()
                        val pend = obj.optJSONArray("pendingTargets") ?: JSONArray()
                        for (p in 0 until pend.length()) {
                            val k = pend.optString(p, "")
                            if (k.isNotEmpty()) existing.add(k)
                        }
                        for (k in keysToAdd) {
                            if (k is String && k.isNotEmpty() && existing.add(k)) {
                                pend.put(k)
                            }
                        }
                        obj.put("pendingTargets", pend)
                    }
                }
            }
            "clearPending" -> {
                if (idx >= 0) {
                    val obj = arr.getJSONObject(idx)
                    val targetKey = args["targetKey"] as? String ?: ""
                    val expectedRev = (args["expectedRevision"] as? Number)?.toInt()
                    val curRev = obj.optInt("revision", 0)
                    if (targetKey.isNotEmpty() && (expectedRev == null || expectedRev == curRev)) {
                        val pend = obj.optJSONArray("pendingTargets")
                        if (pend != null) {
                            val kept = JSONArray()
                            for (p in 0 until pend.length()) {
                                val k = pend.optString(p, "")
                                if (k.isNotEmpty() && k != targetKey) kept.put(k)
                            }
                            obj.put("pendingTargets", kept)
                        }
                    }
                }
            }
        }

        val outJson = arr.toString()
        prefs.edit().putString(KEY_MIRROR_RULES, outJson).commit()
        syncPeriodic(context)
        outJson
    }

    @Volatile
    private var lastImmediateScheduleMs: Long = 0L

    @Volatile
    private var scheduledOneShotAtMs: Long = 0L

    fun hasEnabledRules(context: Context): Boolean {
        when (val read = MirrorWakePlanReader.read(context)) {
            is WakePlanReadResult.Valid -> return read.plan.hasEnabledRules
            is WakePlanReadResult.FailedClosed -> return false
            is WakePlanReadResult.Missing -> Unit
        }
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
        when (val read = MirrorWakePlanReader.read(context)) {
            is WakePlanReadResult.Valid -> {
                return read.plan.packageWatchRegions[packageName]?.toFloatArray()
            }
            is WakePlanReadResult.FailedClosed -> return null
            is WakePlanReadResult.Missing -> {}
        }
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
        when (val read = MirrorWakePlanReader.read(context)) {
            is WakePlanReadResult.Valid -> {
                val plan = read.plan
                if (!plan.notificationsEnabled || !plan.hasEnabledRules) return null
                val eligAt = plan.packageEligibilityAtMs[packageName] ?: return null
                val nowMs = System.currentTimeMillis()
                return (eligAt - nowMs).coerceAtLeast(0L)
            }
            is WakePlanReadResult.FailedClosed -> return null
            is WakePlanReadResult.Missing -> Unit
        }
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
     * Persists [KEY_SCHEDULED_ONE_SHOT_AT_MS] so an earlier pending OS job is
     * preserved even across process restarts (`OD-146`).
     */
    fun scheduleDelayed(context: Context, delayMs: Long): Boolean = synchronized(scheduleLock) {
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return@synchronized false
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val now = System.currentTimeMillis()
        val latency = delayMs.coerceAtLeast(1_500L)
        val desiredAt = now + latency
        val hasPending = scheduler.allPendingJobs.any { it.id == JOB_IMMEDIATE_ID }
        val persistedAt = maxOf(
            scheduledOneShotAtMs,
            prefs.getLong(KEY_SCHEDULED_ONE_SHOT_AT_MS, 0L),
        )
        if (hasPending && persistedAt > now && persistedAt <= desiredAt) {
            scheduledOneShotAtMs = persistedAt
            return@synchronized true
        }
        scheduledOneShotAtMs = desiredAt
        prefs.edit().putLong(KEY_SCHEDULED_ONE_SHOT_AT_MS, desiredAt).commit()
        val component = ComponentName(context, MirrorJobService::class.java)
        val builder = JobInfo.Builder(JOB_IMMEDIATE_ID, component)
            .setMinimumLatency(latency)
            .setOverrideDeadline(latency + 5_000L)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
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
     * Syncs the periodic recovery job with Rust's committed wake plan without
     * replacing an already-scheduled periodic job on every mutation (`OD-146`).
     */
    fun syncPeriodic(context: Context, intervalSeconds: Int = 900): Boolean = synchronized(scheduleLock) {
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return@synchronized false
        if (!hasEnabledRules(context)) {
            scheduler.cancel(JOB_PERIODIC_ID)
            MirrorBackgroundService.syncPersistent(context)
            return@synchronized false
        }
        MirrorBackgroundService.syncPersistent(context)
        if (scheduler.allPendingJobs.any { it.id == JOB_PERIODIC_ID }) {
            return@synchronized true
        }
        val periodMs = (intervalSeconds.toLong() * 1000L).coerceAtLeast(MIN_PERIODIC_MS)
        val component = ComponentName(context, MirrorJobService::class.java)
        val builder = JobInfo.Builder(JOB_PERIODIC_ID, component)
            .setPeriodic(periodMs)
            .setPersisted(true)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            builder.setRequiresBatteryNotLow(false)
        }
        scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
    }

    /**
     * Schedules a near-immediate one-shot background mirror run (debounced to
     * avoid waking the headless Flutter engine on rapid notification bursts).
     */
    fun scheduleImmediate(context: Context, force: Boolean = false): Boolean = synchronized(scheduleLock) {
        val now = System.currentTimeMillis()
        if (!force && now - lastImmediateScheduleMs < IMMEDIATE_COOLDOWN_MS) {
            return@synchronized false
        }
        lastImmediateScheduleMs = now

        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return@synchronized false
        val component = ComponentName(context, MirrorJobService::class.java)
        val latency = if (force) 0L else 1_500L
        val desiredAt = now + latency
        scheduledOneShotAtMs = desiredAt
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putLong(KEY_SCHEDULED_ONE_SHOT_AT_MS, desiredAt)
            .commit()
        val builder = JobInfo.Builder(JOB_IMMEDIATE_ID, component)
            .setMinimumLatency(latency)
            .setOverrideDeadline(latency + 3_000L)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
    }

    /**
     * Computes the earliest upcoming deadline (ms from now) from Rust's latest
     * committed `WakeupPlan` combined with any unimported native demand in
     * [MirrorDemandInbox] (`OD-146`).
     */
    fun computeEarliestDeadlineMs(context: Context): Long? {
        when (val read = MirrorWakePlanReader.read(context)) {
            is WakePlanReadResult.Valid -> {
                val plan = read.plan
                if (!plan.hasEnabledRules) return null
                val nowMs = System.currentTimeMillis()
                val planDelay = plan.nextGlobalWakeAtMs?.let {
                    (it - nowMs).coerceAtLeast(1_500L)
                }
                val inbox = MirrorDemandInbox.readSnapshot(context)
                val dirtyDelay = MirrorDemandInbox.earliestDirtyDelayMs(inbox, plan, nowMs)
                    ?.coerceAtLeast(1_500L)
                return when {
                    planDelay != null && dirtyDelay != null -> minOf(planDelay, dirtyDelay)
                    planDelay != null -> planDelay
                    else -> dirtyDelay
                }
            }
            is WakePlanReadResult.FailedClosed -> return null
            is WakePlanReadResult.Missing -> Unit
        }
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
                        val effMaxMs = maxOf(maxMs, minMs)
                        val hbRem = effMaxMs - (nowMs - lastSent)
                        if (hbRem > 0L) {
                            consider(maxOf(hbRem, backoffRem))
                        }
                    }
                }
            }
            soonest
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Reconciles Android periodic/one-shot jobs and persistent FGS standby
     * directly from Rust's latest committed `mirror_state_v1.json` wake plan.
     */
    fun reconcileFromCommittedPlan(context: Context) {
        MirrorWakePlanReader.invalidateCache()
        syncPeriodic(context)
        val nextDelay = computeEarliestDeadlineMs(context)
        if (nextDelay != null && !MainActivity.isInForeground) {
            MirrorBackgroundService.triggerDelayed(context, nextDelay)
        }
    }

    /**
     * Cancels any pending one-shot `JOB_IMMEDIATE_ID` job once
     * [MirrorBackgroundService] has already started executing the run.
     */
    fun cancelImmediate(context: Context) = synchronized(scheduleLock) {
        scheduledOneShotAtMs = 0L
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .remove(KEY_SCHEDULED_ONE_SHOT_AT_MS)
            .commit()
        val scheduler = context.getSystemService(Context.JOB_SCHEDULER_SERVICE) as? JobScheduler
            ?: return@synchronized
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
