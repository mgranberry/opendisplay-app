package org.opendisplay.opendisplay_studio

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.widget.RemoteViews

/**
 * Warm-paper Material You home-screen widget displaying active tag status and
 * dispatching a one-tap Quick-Send intent into [MainActivity].
 */
class OpenDisplayWidgetProvider : AppWidgetProvider() {
    companion object {
        const val ACTION_REFRESH = "org.opendisplay.opendisplay_studio.ACTION_WIDGET_REFRESH"
        private const val PREFS_NAME = "opendisplay_studio_devices"

        fun updateAll(context: Context) {
            val manager = AppWidgetManager.getInstance(context)
            val ids = manager.getAppWidgetIds(
                ComponentName(context, OpenDisplayWidgetProvider::class.java),
            )
            if (ids.isEmpty()) return
            for (id in ids) {
                manager.updateAppWidget(id, buildViews(context))
            }
        }

        private fun buildViews(context: Context): RemoteViews {
            val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            val targetName = prefs.getString(QuickSendTileService.KEY_TARGET_NAME, null)
            val state = prefs.getString(QuickSendTileService.KEY_STATE, "idle") ?: "idle"

            val views = RemoteViews(context.packageName, R.layout.od_studio_widget)
            val hasTarget = !targetName.isNullOrBlank()
            views.setTextViewText(
                R.id.od_widget_tag,
                if (hasTarget) targetName else "No active tag selected",
            )
            views.setTextViewText(
                R.id.od_widget_status,
                when {
                    !hasTarget || state == "no_device" -> "Open app to select a display"
                    state == "uploading" -> "Uploading frame…"
                    state == "permission_denied" -> "Bluetooth permission required"
                    else -> "Ready · Tap to pick & send"
                },
            )

            val sendIntent = Intent(context, MainActivity::class.java).apply {
                action = QuickSendTileService.ACTION_QUICK_SEND
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
            }
            val sendPending = PendingIntent.getActivity(
                context,
                1001,
                sendIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            views.setOnClickPendingIntent(R.id.od_widget_send, sendPending)

            val openIntent = Intent(context, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
            }
            val openPending = PendingIntent.getActivity(
                context,
                1002,
                openIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            views.setOnClickPendingIntent(R.id.od_widget_root, openPending)

            val refreshIntent = Intent(context, OpenDisplayWidgetProvider::class.java).apply {
                action = ACTION_REFRESH
            }
            val refreshPending = PendingIntent.getBroadcast(
                context,
                1003,
                refreshIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            views.setOnClickPendingIntent(R.id.od_widget_refresh, refreshPending)
            return views
        }
    }

    override fun onUpdate(
        context: Context,
        appWidgetManager: AppWidgetManager,
        appWidgetIds: IntArray,
    ) {
        for (id in appWidgetIds) {
            appWidgetManager.updateAppWidget(id, buildViews(context))
        }
    }

    override fun onReceive(context: Context, intent: Intent) {
        super.onReceive(context, intent)
        if (intent.action == ACTION_REFRESH) {
            updateAll(context)
        }
    }
}
