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
    const val KEY_WIDGET_LAYOUTS = "widget_layouts_json"
    const val KEY_LAST_BG_RUN_MS = "last_bg_run_ms"
    const val KEY_LAST_BG_STATUS = "last_bg_status"
    const val KEY_LAST_BG_SUMMARY = "last_bg_summary"

    // Android enforces a 15-minute minimum for periodic JobScheduler jobs.
    private const val MIN_PERIODIC_MS = 15L * 60L * 1000L
    private const val IMMEDIATE_COOLDOWN_MS = 15_000L

    @Volatile
    private var lastImmediateScheduleMs: Long = 0L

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

    fun hasEnabledNotificationRuleFor(context: Context, packageName: String): Boolean {
        if (packageName.isEmpty()) return false
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_MIRROR_RULES, null) ?: return false
        return try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                if (!obj.optBoolean("enabled", true)) continue
                if (obj.optString("kind") != "notification") continue
                if (obj.optString("sourceId") == packageName) {
                    val targets = obj.optJSONArray("targetDeviceKeys")
                    if (targets != null && targets.length() > 0) return true
                    if (obj.optString("targetDeviceKey", "").isNotEmpty()) return true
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
            return false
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
        val builder = JobInfo.Builder(JOB_IMMEDIATE_ID, component)
            .setOverrideDeadline(if (force) 1_000L else 5_000L)
            .setMinimumLatency(if (force) 0L else 1_500L)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_NONE)
        return scheduler.schedule(builder.build()) == JobScheduler.RESULT_SUCCESS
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
