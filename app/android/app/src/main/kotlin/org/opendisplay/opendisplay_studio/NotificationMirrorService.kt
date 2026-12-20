package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.app.Person
import android.content.ComponentName
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.drawable.Icon
import android.os.Build
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.view.View
import android.widget.FrameLayout
import android.widget.RemoteViews
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.atomic.AtomicLong
import java.util.zip.CRC32
import kotlin.math.roundToInt

/**
 * Captures posted Android notifications in a bounded in-memory ring buffer.
 *
 * - Metadata emitted over the EventChannel stays small (no large bitmaps in
 *   the event stream, avoiding `TransactionTooLargeException`).
 * - Rich visual assets (`bigContentView` / `contentView` custom RemoteViews
 *   like Dexcom G7's BG history card, `EXTRA_PICTURE`, and large icon) are
 *   cached per notification key and fetched on demand via [getAssets].
 */
class NotificationMirrorService : NotificationListenerService() {
    data class NotificationAssets(
        val remoteViewPng: ByteArray?,
        val picturePng: ByteArray?,
        val largeIconPng: ByteArray?,
    )

    companion object {
        private const val MAX_CAPTURED = 25
        private const val MAX_TITLE_CHARS = 256
        private const val MAX_BODY_CHARS = 1024
        private const val MAX_SUBTEXT_CHARS = 256
        private const val MAX_SENDER_CHARS = 128
        private const val MAX_PICTURE_WIDTH = 800
        private const val MAX_PICTURE_HEIGHT = 600
        private const val MAX_ICON_SIZE = 96
        private const val INITIAL_SETTLE_MS = 2_500L

        @Volatile
        private var connectedAtMs: Long = 0L

        private val lock = Any()
        private val seq = AtomicLong(0L)
        private val captured = ArrayDeque<Map<String, Any?>>()
        private val assetsByKey = ConcurrentHashMap<String, NotificationAssets>()
        private val fingerprintByKey = ConcurrentHashMap<String, String>()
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

        fun getAssets(key: String): Map<String, ByteArray?>? {
            val assets = assetsByKey[key] ?: return null
            return mapOf(
                "remoteViewPng" to assets.remoteViewPng,
                "picturePng" to assets.picturePng,
                "largeIconPng" to assets.largeIconPng,
            )
        }

        fun clearCaptured() {
            val (version, snapshot) = synchronized(lock) {
                captured.clear()
                assetsByKey.clear()
                fingerprintByKey.clear()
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

        private fun replaceAll(items: List<Pair<Map<String, Any?>, NotificationAssets?>>) {
            val (version, snapshot) = synchronized(lock) {
                captured.clear()
                assetsByKey.clear()
                fingerprintByKey.clear()
                for ((meta, assets) in items.take(MAX_CAPTURED)) {
                    captured.addLast(meta)
                    val key = meta["key"] as? String
                    val fp = meta["contentFingerprint"] as? String
                    if (key != null && assets != null) {
                        assetsByKey[key] = assets
                    }
                    if (key != null && fp != null) {
                        fingerprintByKey[key] = fp
                    }
                }
                seq.incrementAndGet() to captured.toList()
            }
            notifyListeners(version, snapshot)
        }

        /**
         * Stores [item] and [assets]. Returns `true` iff this notification's
         * content fingerprint actually changed compared to the previous post
         * for the same key (ignoring `sbn.postTime` keepalive bumps).
         */
        private fun pushIfChanged(item: Map<String, Any?>, assets: NotificationAssets?): Boolean {
            val key = item["key"] as? String
            val fp = item["contentFingerprint"] as? String
            val (changed, version, snapshot) = synchronized(lock) {
                if (key != null && fp != null && fingerprintByKey[key] == fp) {
                    return false
                }
                if (key != null) {
                    captured.removeAll { it["key"] == key }
                    assetsByKey.remove(key)
                    if (fp != null) fingerprintByKey[key] = fp
                }
                captured.addFirst(item)
                if (key != null && assets != null) {
                    assetsByKey[key] = assets
                }
                while (captured.size > MAX_CAPTURED) {
                    val evicted = captured.removeLast()
                    val evictedKey = evicted["key"] as? String
                    if (evictedKey != null) {
                        assetsByKey.remove(evictedKey)
                        fingerprintByKey.remove(evictedKey)
                    }
                }
                Triple(true, seq.incrementAndGet(), captured.toList())
            }
            if (changed) {
                notifyListeners(version, snapshot)
            }
            return changed
        }

        private fun removeByKey(key: String?) {
            if (key == null) return
            val (version, snapshot) = synchronized(lock) {
                val removedMeta = captured.removeAll { it["key"] == key }
                val removedAssets = assetsByKey.remove(key) != null
                fingerprintByKey.remove(key)
                if (!removedMeta && !removedAssets) return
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
        connectedAtMs = System.currentTimeMillis()
        try {
            val active = activeNotifications ?: return
            val encoded = active
                .mapNotNull { sbn ->
                    encodeNotification(sbn)?.also { (meta, assets) ->
                        recordDebugCapture("connected", true, sbn, meta, assets)
                    }
                }
                .sortedByDescending { (it.first["postTimeMs"] as? Long) ?: 0L }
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
        val encoded = encodeNotification(sbn)
        if (encoded == null) {
            // Finding #3: if an existing key is replaced by a secret, group-summary,
            // or ineligible alert, remove the stale prior alert immediately.
            removeByKey(sbn.key)
            return
        }
        val changed = pushIfChanged(encoded.first, encoded.second)
        recordDebugCapture("posted", changed, sbn, encoded.first, encoded.second)
        if (!changed) {
            // Identical notification content (e.g. keepalive postTime bump):
            // do not wake Flutter or JobScheduler.
            return
        }
        val hasVisual = (encoded.first["hasRemoteView"] == true) ||
            (encoded.first["hasPicture"] == true)
        val isKeepalive = sbn.isOngoing && !hasVisual
        if (!isKeepalive && !MainActivity.isInForeground) {
            val now = System.currentTimeMillis()
            val settleRem = (connectedAtMs + INITIAL_SETTLE_MS - now).coerceAtLeast(0L)
            val delayMs = MirrorJobScheduler.nextNotificationDelayMs(
                applicationContext,
                sbn.packageName,
            )
            if (delayMs != null) {
                val effectiveDelay = maxOf(delayMs, settleRem)
                if (effectiveDelay == 0L) {
                    MirrorJobScheduler.scheduleImmediate(applicationContext)
                } else {
                    // Coalesce during initial settle window or minimum-refresh cooldown.
                    MirrorJobScheduler.scheduleDelayed(applicationContext, effectiveDelay)
                }
            }
        }
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        removeByKey(sbn?.key)
    }

    private fun encodeNotification(sbn: StatusBarNotification): Pair<Map<String, Any?>, NotificationAssets?>? {
        if (sbn.packageName == applicationContext.packageName) {
            return null
        }
        val notification = sbn.notification ?: return null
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

        // Finding #1: extract a genuine structured sender from MessagingStyle
        // Person metadata rather than assuming EXTRA_TITLE is a safe identity.
        val sender = extractStructuredSender(notification)

        val remoteViewPng = extractRemoteViewPng(notification)
        val picturePng = extractPicturePng(notification)
        val largeIconPng = extractLargeIconPng(notification)

        if (title.isEmpty() && body.isEmpty() && remoteViewPng == null && picturePng == null) {
            return null
        }

        val appLabel = try {
            val appInfo = packageManager.getApplicationInfo(sbn.packageName, 0)
            packageManager.getApplicationLabel(appInfo).toString()
        } catch (_: Exception) {
            sbn.packageName
        }

        val assets = if (remoteViewPng != null || picturePng != null || largeIconPng != null) {
            NotificationAssets(
                remoteViewPng = remoteViewPng,
                picturePng = picturePng,
                largeIconPng = largeIconPng,
            )
        } else {
            null
        }

        val fingerprint = computeContentFingerprint(
            title = title,
            body = body,
            subText = subText,
            remoteViewPng = remoteViewPng,
            picturePng = picturePng,
        )

        val meta = mapOf(
            "key" to sbn.key,
            "notificationId" to sbn.id,
            "channelId" to (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) notification.channelId else null),
            "packageName" to sbn.packageName,
            "appLabel" to appLabel,
            "sender" to sender,
            "title" to title,
            "text" to body,
            "subText" to subText,
            "postTimeMs" to sbn.postTime,
            "category" to notification.category,
            "isOngoing" to sbn.isOngoing,
            "hasPicture" to (picturePng != null),
            "hasRemoteView" to (remoteViewPng != null),
            "hasLargeIcon" to (largeIconPng != null),
            "contentFingerprint" to fingerprint,
        )
        return meta to assets
    }

    private fun computeContentFingerprint(
        title: String,
        body: String,
        subText: String,
        remoteViewPng: ByteArray?,
        picturePng: ByteArray?,
    ): String {
        val crc = CRC32()
        fun feed(s: String) {
            val b = s.toByteArray(Charsets.UTF_8)
            crc.update(b, 0, b.size)
            crc.update(0)
        }
        feed(title)
        feed(body)
        feed(subText)
        if (remoteViewPng != null) {
            crc.update(remoteViewPng, 0, remoteViewPng.size)
        }
        if (picturePng != null) {
            crc.update(picturePng, 0, picturePng.size)
        }
        return "${remoteViewPng?.size ?: 0}:${picturePng?.size ?: 0}:${crc.value.toString(16)}"
    }

    /**
     * In debug builds, appends full notification metadata and deduplicated PNG
     * blobs to `filesDir/od_notif_capture/` so traces can be pulled into
     * Parquet for offline reconstruction and UX analysis.
     */
    private fun recordDebugCapture(
        eventType: String,
        changed: Boolean,
        sbn: StatusBarNotification,
        meta: Map<String, Any?>,
        assets: NotificationAssets?,
    ) {
        if ((applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) == 0) return
        try {
            val root = File(applicationContext.filesDir, "od_notif_capture")
            val blobsDir = File(root, "blobs").apply { mkdirs() }

            fun writeBlob(bytes: ByteArray?): String? {
                if (bytes == null || bytes.isEmpty()) return null
                val crc = CRC32().apply { update(bytes) }.value.toString(16).padStart(8, '0')
                val name = "${bytes.size}_$crc.png"
                val file = File(blobsDir, name)
                if (!file.exists()) {
                    file.writeBytes(bytes)
                }
                return name
            }

            val obj = JSONObject().apply {
                put("capturedAtMs", System.currentTimeMillis())
                put("eventType", eventType)
                put("changed", changed)
                put("key", meta["key"])
                put("notificationId", meta["notificationId"])
                put("channelId", meta["channelId"])
                put("packageName", meta["packageName"])
                put("appLabel", meta["appLabel"])
                put("sender", meta["sender"])
                put("title", meta["title"])
                put("text", meta["text"])
                put("subText", meta["subText"])
                put("postTimeMs", meta["postTimeMs"])
                put("whenMs", sbn.notification?.`when` ?: 0L)
                put("category", meta["category"])
                put("flags", sbn.notification?.flags ?: 0)
                put("visibility", sbn.notification?.visibility ?: 0)
                put("isOngoing", meta["isOngoing"])
                put("hasPicture", meta["hasPicture"])
                put("hasRemoteView", meta["hasRemoteView"])
                put("hasLargeIcon", meta["hasLargeIcon"])
                put("contentFingerprint", meta["contentFingerprint"])
                put("remoteViewFile", writeBlob(assets?.remoteViewPng))
                put("pictureFile", writeBlob(assets?.picturePng))
                put("largeIconFile", writeBlob(assets?.largeIconPng))
            }
            val eventsFile = File(root, "events.jsonl")
            if (eventsFile.exists() && eventsFile.length() > 16L * 1024L * 1024L) {
                eventsFile.delete()
            }
            eventsFile.appendText(obj.toString() + "\n")
        } catch (_: Exception) {
            // Never disrupt live notification capture.
        }
    }

    private fun extractStructuredSender(notification: Notification): String? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.P) return null
        val extras = notification.extras ?: return null
        val person = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_MESSAGING_PERSON, Person::class.java)
        } else {
            @Suppress("DEPRECATION")
            extras.getParcelable(Notification.EXTRA_MESSAGING_PERSON)
        }
        val personName = person?.name?.toString()?.trim()?.take(MAX_SENDER_CHARS)
        if (!personName.isNullOrEmpty()) return personName
        return null
    }

    private fun extractPicturePng(notification: Notification): ByteArray? {
        val extras = notification.extras ?: return null
        val bitmap: Bitmap? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_PICTURE, Bitmap::class.java)
        } else {
            @Suppress("DEPRECATION")
            extras.getParcelable(Notification.EXTRA_PICTURE)
        }
        if (bitmap != null) {
            return encodeScaledPng(bitmap, MAX_PICTURE_WIDTH, MAX_PICTURE_HEIGHT)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val icon = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                extras.getParcelable(Notification.EXTRA_PICTURE_ICON, Icon::class.java)
            } else {
                @Suppress("DEPRECATION")
                extras.getParcelable(Notification.EXTRA_PICTURE_ICON)
            }
            if (icon != null) {
                return encodeIconPng(icon, MAX_PICTURE_WIDTH, MAX_PICTURE_HEIGHT)
            }
        }
        return null
    }

    private fun extractLargeIconPng(notification: Notification): ByteArray? {
        val icon = notification.getLargeIcon()
        if (icon != null) {
            return encodeIconPng(icon, MAX_ICON_SIZE, MAX_ICON_SIZE)
        }
        val extras = notification.extras ?: return null
        @Suppress("DEPRECATION")
        val legacy = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_LARGE_ICON, Bitmap::class.java)
        } else {
            extras.getParcelable(Notification.EXTRA_LARGE_ICON)
        }
        return legacy?.let { encodeScaledPng(it, MAX_ICON_SIZE, MAX_ICON_SIZE) }
    }

    /**
     * Renders custom notification `RemoteViews` (`bigContentView` preferred,
     * falling back to `contentView`) such as Dexcom G7's blood glucose readout,
     * warning icon, and trend graph into a crisp, e-paper-ready PNG.
     *
     * - Forces light mode (`UI_MODE_NIGHT_NO`) so dark-mode notifications do
     *   not draw invisible white text onto our white e-paper background.
     * - Cleans near-white low-saturation background shading (e.g., Dexcom's
     *   gray in-range band) to pure white and darkens neutral text/lines while
     *   preserving chromatic warning icons (red/amber/green).
     */
    @Suppress("DEPRECATION")
    private fun extractRemoteViewPng(notification: Notification): ByteArray? {
        val rv: RemoteViews = notification.bigContentView ?: notification.contentView ?: return null
        return try {
            val lightConfig = Configuration(applicationContext.resources.configuration).apply {
                uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
                    Configuration.UI_MODE_NIGHT_NO
            }
            val lightContext = applicationContext.createConfigurationContext(lightConfig)
            val parent = FrameLayout(lightContext)
            val view = rv.apply(lightContext, parent)
            val widthPx = MAX_PICTURE_WIDTH
            val widthSpec = View.MeasureSpec.makeMeasureSpec(widthPx, View.MeasureSpec.EXACTLY)
            val heightSpec = View.MeasureSpec.makeMeasureSpec(MAX_PICTURE_HEIGHT, View.MeasureSpec.AT_MOST)
            view.measure(widthSpec, heightSpec)
            val measuredW = view.measuredWidth.coerceIn(1, MAX_PICTURE_WIDTH)
            val measuredH = view.measuredHeight.coerceIn(1, MAX_PICTURE_HEIGHT)
            view.layout(0, 0, measuredW, measuredH)

            val bitmap = Bitmap.createBitmap(measuredW, measuredH, Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.drawColor(Color.WHITE)
                view.draw(canvas)
                normalizeForEpaper(bitmap)
                val out = ByteArrayOutputStream()
                if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
            } finally {
                bitmap.recycle()
            }
        } catch (_: Exception) {
            null
        }
    }

    /**
     * Optimizes a rendered notification bitmap for e-paper:
     * - Snaps low-saturation light-gray background bands (luma >= 210, e.g.
     *   Dexcom's in-range shading) cleanly to pure white so auto-contrast and
     *   dithering do not flood them with noise.
     * - Deepens neutral mid/dark text and chart strokes (luma < 165) toward
     *   black so readings stay crisp even with auto-contrast disabled.
     * - Leaves chromatic pixels (e.g., red warning icons) intact.
     */
    private fun normalizeForEpaper(bitmap: Bitmap) {
        val w = bitmap.width
        val h = bitmap.height
        val total = w * h
        if (total <= 0) return
        val pixels = IntArray(total)
        bitmap.getPixels(pixels, 0, w, 0, 0, w, h)
        for (i in 0 until total) {
            val c = pixels[i]
            val r = (c ushr 16) and 0xFF
            val g = (c ushr 8) and 0xFF
            val b = c and 0xFF
            val maxC = maxOf(r, g, b)
            val minC = minOf(r, g, b)
            val chroma = maxC - minC
            // Keep vivid warning/status colors untouched.
            if (chroma >= 32) continue
            val luma = (r * 77 + g * 150 + b * 29) ushr 8
            pixels[i] = when {
                luma >= 210 -> Color.WHITE
                luma < 120 -> {
                    val d = (luma * 0.45f).roundToInt().coerceIn(0, 255)
                    Color.rgb(d, d, d)
                }
                luma < 175 -> {
                    // Gently darken anti-aliased light text/axes so they stay legible.
                    val d = ((luma - 120) * 1.4f + 54f).roundToInt().coerceIn(0, 255)
                    Color.rgb(d, d, d)
                }
                else -> c
            }
        }
        bitmap.setPixels(pixels, 0, w, 0, 0, w, h)
    }

    private fun encodeIconPng(icon: Icon, maxW: Int, maxH: Int): ByteArray? {
        return try {
            val drawable = icon.loadDrawable(applicationContext) ?: return null
            val intrinsicW = if (drawable.intrinsicWidth > 0) drawable.intrinsicWidth else maxW.coerceAtMost(96)
            val intrinsicH = if (drawable.intrinsicHeight > 0) drawable.intrinsicHeight else maxH.coerceAtMost(96)
            val scale = minOf(1f, maxW.toFloat() / intrinsicW, maxH.toFloat() / intrinsicH)
            val w = (intrinsicW * scale).roundToInt().coerceIn(1, maxW)
            val h = (intrinsicH * scale).roundToInt().coerceIn(1, maxH)
            val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.drawColor(Color.WHITE)
                drawable.setBounds(0, 0, w, h)
                drawable.draw(canvas)
                val out = ByteArrayOutputStream()
                if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
            } finally {
                bitmap.recycle()
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun encodeScaledPng(src: Bitmap, maxW: Int, maxH: Int): ByteArray? {
        if (src.width <= 0 || src.height <= 0) return null
        val scale = minOf(1f, maxW.toFloat() / src.width, maxH.toFloat() / src.height)
        val w = (src.width * scale).roundToInt().coerceIn(1, maxW)
        val h = (src.height * scale).roundToInt().coerceIn(1, maxH)
        val bitmap = if (w == src.width && h == src.height) {
            src
        } else {
            Bitmap.createScaledBitmap(src, w, h, true)
        }
        return try {
            val out = ByteArrayOutputStream()
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
        } finally {
            if (bitmap !== src) {
                bitmap.recycle()
            }
        }
    }
}
