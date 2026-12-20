package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.content.ComponentName
import android.content.Context
import android.os.Build
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.atomic.AtomicLong

/**
 * Captures posted Android notifications in a bounded in-memory ring buffer
 * and notifies listeners (e.g. `MainActivity`'s EventChannel) with
 * monotonically sequenced snapshots so out-of-order binder threads cannot
 * overwrite newer state.
 */
class NotificationMirrorService : NotificationListenerService() {
    companion object {
        private const val MAX_CAPTURED = 25
        private const val MAX_TITLE_CHARS = 256
        private const val MAX_BODY_CHARS = 1024
        private const val MAX_SUBTEXT_CHARS = 256

        private val lock = Any()
        private val seq = AtomicLong(0L)
        private val captured = ArrayDeque<Map<String, Any?>>()
        private val listeners = CopyOnWriteArraySet<(Long, List<Map<String, Any?>>) -> Unit>()

        fun isAccessEnabled(context: Context): Boolean {
            val flat = Settings.Secure.getString(
                context.contentResolver,
                "enabled_notification_listeners",
            ) ?: return false
            val target = ComponentName(context, NotificationMirrorService::class.java)
            return flat.split(':').any { entry ->
                val cn = ComponentName.unflattenFromString(entry)
                cn != null && cn.packageName == target.packageName && cn.className == target.className
            }
        }

        fun getCaptured(): List<Map<String, Any?>> = synchronized(lock) {
            captured.toList()
        }

        fun clearCaptured() {
            val (version, snapshot) = synchronized(lock) {
                captured.clear()
                seq.incrementAndGet() to emptyList<Map<String, Any?>>()
            }
            notifyListeners(version, snapshot)
        }

        fun addListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
            listeners.add(listener)
        }

        fun removeListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
            listeners.remove(listener)
        }

        private fun replaceAll(items: List<Map<String, Any?>>) {
            val (version, snapshot) = synchronized(lock) {
                captured.clear()
                for (item in items.take(MAX_CAPTURED)) {
                    captured.addLast(item)
                }
                seq.incrementAndGet() to captured.toList()
            }
            notifyListeners(version, snapshot)
        }

        private fun push(item: Map<String, Any?>) {
            val key = item["key"] as? String
            val (version, snapshot) = synchronized(lock) {
                if (key != null) {
                    captured.removeAll { it["key"] == key }
                }
                captured.addFirst(item)
                while (captured.size > MAX_CAPTURED) {
                    captured.removeLast()
                }
                seq.incrementAndGet() to captured.toList()
            }
            notifyListeners(version, snapshot)
        }

        private fun removeByKey(key: String?) {
            if (key == null) return
            val (version, snapshot) = synchronized(lock) {
                val removed = captured.removeAll { it["key"] == key }
                if (!removed) return
                seq.incrementAndGet() to captured.toList()
            }
            notifyListeners(version, snapshot)
        }

        private fun notifyListeners(version: Long, snapshot: List<Map<String, Any?>>) {
            for (listener in listeners) {
                listener(version, snapshot)
            }
        }
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        try {
            val active = activeNotifications ?: return
            val encoded = active
                .mapNotNull { encodeNotification(it) }
                .sortedByDescending { (it["postTimeMs"] as? Long) ?: 0L }
                .take(MAX_CAPTURED)
            replaceAll(encoded)
        } catch (_: SecurityException) {
            // Permission revoked concurrently.
        }
    }

    override fun onListenerDisconnected() {
        clearCaptured()
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        encodeNotification(sbn)?.let { push(it) }
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        removeByKey(sbn?.key)
    }

    private fun encodeNotification(sbn: StatusBarNotification): Map<String, Any?>? {
        if (sbn.packageName == applicationContext.packageName) {
            return null
        }
        val notification = sbn.notification ?: return null
        // Skip duplicate group summaries and lock-screen-secret alerts.
        if ((notification.flags and Notification.FLAG_GROUP_SUMMARY) != 0) {
            return null
        }
        if (notification.visibility == Notification.VISIBILITY_SECRET) {
            return null
        }
        val extras = notification.extras ?: return null
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)
            ?.toString()?.trim()?.take(MAX_TITLE_CHARS).orEmpty()
        val text = extras.getCharSequence(Notification.EXTRA_TEXT)
            ?.toString()?.trim()?.take(MAX_BODY_CHARS).orEmpty()
        val bigText = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)
            ?.toString()?.trim()?.take(MAX_BODY_CHARS).orEmpty()
        val subText = extras.getCharSequence(Notification.EXTRA_SUB_TEXT)
            ?.toString()?.trim()?.take(MAX_SUBTEXT_CHARS).orEmpty()
        val body = if (bigText.isNotEmpty()) bigText else text
        if (title.isEmpty() && body.isEmpty()) {
            return null
        }
        val appLabel = try {
            val appInfo = packageManager.getApplicationInfo(sbn.packageName, 0)
            packageManager.getApplicationLabel(appInfo).toString()
        } catch (_: Exception) {
            sbn.packageName
        }
        val hasPicture = extras.containsKey(Notification.EXTRA_PICTURE) ||
            (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                extras.containsKey(Notification.EXTRA_PICTURE_ICON))
        return mapOf(
            "key" to sbn.key,
            "packageName" to sbn.packageName,
            "appLabel" to appLabel,
            "title" to title,
            "text" to body,
            "subText" to subText,
            "postTimeMs" to sbn.postTime,
            "category" to notification.category,
            "isOngoing" to sbn.isOngoing,
            "hasPicture" to hasPicture,
        )
    }
}
