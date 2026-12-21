package org.opendisplay.opendisplay_studio

import android.app.job.JobParameters
import android.app.job.JobService
import android.content.Intent
import android.os.Build

/**
 * Lightweight [JobService] invoked by Android [JobScheduler] (periodic or
 * notification-triggered). Starts [MirrorBackgroundService] to execute due
 * rules inside a headless Flutter engine backed by `libod_bridge.so`.
 */
class MirrorJobService : JobService() {
    override fun onStartJob(params: JobParameters?): Boolean {
        if (!MirrorJobScheduler.hasEnabledRules(applicationContext)) {
            return false
        }
        val started = startMirrorService(params?.jobId == MirrorJobScheduler.JOB_IMMEDIATE_ID)
        if (!started) {
            MirrorJobScheduler.recordStatus(
                applicationContext,
                "blocked",
                "OS blocked background foreground service start; rescheduling",
            )
            // Retain pending work by asking JobScheduler to reschedule with backoff.
            if (params != null) {
                jobFinished(params, true)
                return true
            }
        }
        return false
    }

    override fun onStopJob(params: JobParameters?): Boolean = false

    private fun startMirrorService(immediate: Boolean): Boolean {
        val intent = Intent(applicationContext, MirrorBackgroundService::class.java).apply {
            action = if (immediate) {
                MirrorBackgroundService.ACTION_RUN_IMMEDIATE
            } else {
                MirrorBackgroundService.ACTION_RUN_PERIODIC
            }
        }
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                applicationContext.startForegroundService(intent)
            } else {
                applicationContext.startService(intent)
            }
            true
        } catch (_: Exception) {
            false
        }
    }
}
