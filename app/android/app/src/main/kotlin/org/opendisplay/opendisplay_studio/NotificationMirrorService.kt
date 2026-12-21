package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.app.Person
import android.content.ComponentName
import android.content.Context
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.drawable.Icon
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.view.View
import android.widget.FrameLayout
import android.widget.RemoteViews
import java.io.ByteArrayOutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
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

    internal sealed class RecaptureLookupResult {
        data class Recovered(
            val meta: Map<String, Any?>,
            val assets: NotificationAssets?,
        ) : RecaptureLookupResult()
        object StillMissing : RecaptureLookupResult()
        object Removed : RecaptureLookupResult()
        object Unavailable : RecaptureLookupResult()
    }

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
        internal const val MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS = 3
        internal const val MIN_RECAPTURE_INTERVAL_MS = 4_000L

        internal data class RecaptureState(
            val captureVersion: Long,
            val attempts: Int,
            val lastAttemptMs: Long,
        )

        @Volatile
        private var connectedAtMs: Long = 0L

        @Volatile
        private var snapshotReady: Boolean = false

        @Volatile
        private var activeInstance: NotificationMirrorService? = null

        private val lock = Any()
        private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
        private val inboxExecutor = Executors.newSingleThreadExecutor()
        private val seq = AtomicLong(0L)
        private val captured = ArrayDeque<Map<String, Any?>>()
        private val assetsByKey = ConcurrentHashMap<String, NotificationAssets>()
        private val fingerprintByKey = ConcurrentHashMap<String, String>()
        private val recaptureStateByKey = ConcurrentHashMap<String, RecaptureState>()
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

        fun isSnapshotReady(): Boolean = snapshotReady

        fun getCaptured(): List<Map<String, Any?>> {
            activeInstance?.recaptureMissingRemoteViewsFromActive()
            return synchronized(lock) {
                captured.toList()
            }
        }

        /**
         * Returns the live captured notification list when the listener is
         * connected and has completed initial enumeration, or `null` when
         * unavailable (`M5`), so dispatchers never mistake a disconnected
         * listener for a confirmed empty notification tray.
         */
        fun getCapturedOrNull(): List<Map<String, Any?>>? {
            if (!snapshotReady) return null
            activeInstance?.recaptureMissingRemoteViewsFromActive()
            return synchronized(lock) {
                if (!snapshotReady) null else captured.toList()
            }
        }

        internal fun setSnapshotReadyForTests(ready: Boolean) {
            snapshotReady = ready
        }

        private val ENUM_RETRY_BACKOFF_MS = longArrayOf(500L, 1_000L, 2_000L, 4_000L)

        internal fun enumerationBackoffMs(attempt: Int): Long? =
            ENUM_RETRY_BACKOFF_MS.getOrNull(attempt)

        internal fun retryEnumerationUntilReadyForTests(
            readActive: () -> List<Map<String, Any?>>?,
            maxAttempts: Int = ENUM_RETRY_BACKOFF_MS.size + 1,
        ): Pair<Boolean, Int> {
            var attempts = 0
            while (attempts < maxAttempts) {
                attempts += 1
                val active = readActive()
                if (active != null) {
                    replaceAll(active.map { it to null })
                    snapshotReady = true
                    return true to attempts
                }
                snapshotReady = false
                clearCaptured()
                if (enumerationBackoffMs(attempts - 1) == null) {
                    break
                }
            }
            return false to attempts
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
                recaptureStateByKey.clear()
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

        private fun replaceAll(
            items: List<Pair<Map<String, Any?>, NotificationAssets?>>,
            nowMs: Long = System.currentTimeMillis(),
        ) {
            val (version, snapshot) = synchronized(lock) {
                captured.clear()
                assetsByKey.clear()
                fingerprintByKey.clear()
                recaptureStateByKey.clear()
                val nextVer = seq.incrementAndGet()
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
                    if (key != null && meta["expectsRemoteView"] == true && meta["hasRemoteView"] != true) {
                        recaptureStateByKey[key] = RecaptureState(
                            captureVersion = nextVer,
                            attempts = 0,
                            lastAttemptMs = nowMs,
                        )
                    }
                }
                nextVer to captured.toList()
            }
            notifyListeners(version, snapshot)
        }

        /**
         * Stores [item] and [assets]. Returns `true` iff this notification's
         * content fingerprint actually changed compared to the previous post
         * for the same key (ignoring `sbn.postTime` keepalive bumps).
         */
        private fun pushIfChanged(
            item: Map<String, Any?>,
            assets: NotificationAssets?,
            nowMs: Long = System.currentTimeMillis(),
        ): Boolean {
            val key = item["key"] as? String
            val fp = item["contentFingerprint"] as? String
            val (changed, version, snapshot) = synchronized(lock) {
                if (key != null && fp != null && fingerprintByKey[key] == fp) {
                    return false
                }
                if (key != null) {
                    captured.removeAll { it["key"] == key }
                    assetsByKey.remove(key)
                    recaptureStateByKey.remove(key)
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
                        recaptureStateByKey.remove(evictedKey)
                    }
                }
                val nextVer = seq.incrementAndGet()
                if (key != null && item["expectsRemoteView"] == true && item["hasRemoteView"] != true) {
                    recaptureStateByKey[key] = RecaptureState(
                        captureVersion = nextVer,
                        attempts = 0,
                        lastAttemptMs = nowMs,
                    )
                }
                Triple(true, nextVer, captured.toList())
            }
            if (changed) {
                notifyListeners(version, snapshot)
            }
            return changed
        }

        private fun removeByKey(key: String?): Boolean {
            if (key == null) return false
            val (version, snapshot) = synchronized(lock) {
                val removedMeta = captured.removeAll { it["key"] == key }
                val removedAssets = assetsByKey.remove(key) != null
                fingerprintByKey.remove(key)
                recaptureStateByKey.remove(key)
                if (!removedMeta && !removedAssets) return false
                seq.incrementAndGet() to captured.toList()
            }
            notifyListeners(version, snapshot)
            return true
        }

        /**
         * Bounded, version- and time-gated recapture helper (`M3c`):
         *
         * - Ordinary back-to-back `getCaptured()` reads (e.g. multiple targets
         *   in one dispatch or UI reads) within [MIN_RECAPTURE_INTERVAL_MS]
         *   do not consume recapture budget.
         * - Distinguishes active-list removal ([RecaptureLookupResult.Removed],
         *   evicting the stale entry) from transient failure / permission loss
         *   ([RecaptureLookupResult.StillMissing] / [RecaptureLookupResult.Unavailable],
         *   advancing attempts to [MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS] so
         *   retries converge to `remoteViewRecaptureExhausted = true`).
         */
        internal fun recaptureMissingRemoteViews(
            nowMs: Long = System.currentTimeMillis(),
            recapture: (String) -> RecaptureLookupResult,
        ): Boolean {
            val eligible = synchronized(lock) {
                captured.mapNotNull { item ->
                    val key = item["key"] as? String ?: return@mapNotNull null
                    if (item["expectsRemoteView"] != true || item["hasRemoteView"] == true) {
                        return@mapNotNull null
                    }
                    val state = recaptureStateByKey[key] ?: RecaptureState(
                        captureVersion = seq.get(),
                        attempts = 0,
                        lastAttemptMs = 0L,
                    )
                    if (state.attempts >= MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS) {
                        return@mapNotNull null
                    }
                    if (nowMs - state.lastAttemptMs < MIN_RECAPTURE_INTERVAL_MS) {
                        return@mapNotNull null
                    }
                    key to state.captureVersion
                }
            }
            if (eligible.isEmpty()) return false
            var anyUpdated = false
            for ((key, expectedVersion) in eligible) {
                val outcome = recapture(key)
                val (updated, version, snapshot) = synchronized(lock) {
                    val idx = captured.indexOfFirst { it["key"] == key }
                    val curState = recaptureStateByKey[key]
                    if (idx < 0 || (curState != null && curState.captureVersion != expectedVersion)) {
                        Triple(false, 0L, emptyList<Map<String, Any?>>())
                    } else {
                        when (outcome) {
                            is RecaptureLookupResult.Recovered -> {
                                captured.removeAt(idx)
                                captured.add(idx, outcome.meta)
                                if (outcome.assets != null) {
                                    assetsByKey[key] = outcome.assets
                                }
                                val fp = outcome.meta["contentFingerprint"] as? String
                                if (fp != null) {
                                    fingerprintByKey[key] = fp
                                }
                                recaptureStateByKey.remove(key)
                                Triple(true, seq.incrementAndGet(), captured.toList())
                            }
                            RecaptureLookupResult.Removed -> {
                                captured.removeAt(idx)
                                assetsByKey.remove(key)
                                fingerprintByKey.remove(key)
                                recaptureStateByKey.remove(key)
                                Triple(true, seq.incrementAndGet(), captured.toList())
                            }
                            RecaptureLookupResult.StillMissing,
                            RecaptureLookupResult.Unavailable -> {
                                val prev = curState ?: RecaptureState(expectedVersion, 0, 0L)
                                val nextAttempts = prev.attempts + 1
                                recaptureStateByKey[key] = prev.copy(
                                    attempts = nextAttempts,
                                    lastAttemptMs = nowMs,
                                )
                                val existing = captured.removeAt(idx).toMutableMap()
                                existing["remoteViewRecaptureAttempts"] = nextAttempts
                                existing["remoteViewRecaptureExhausted"] =
                                    nextAttempts >= MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS
                                captured.add(idx, existing)
                                Triple(true, seq.incrementAndGet(), captured.toList())
                            }
                        }
                    }
                }
                if (updated) {
                    anyUpdated = true
                    notifyListeners(version, snapshot)
                }
            }
            return anyUpdated
        }

        /**
         * Pure, JVM-testable admission path for [onNotificationPosted] (`M1` + `M3`).
         */
        internal fun ingestPosted(
            meta: Map<String, Any?>,
            assets: NotificationAssets?,
            nowMs: Long = System.currentTimeMillis(),
            recordDemand: (packageName: String, captureVersion: Long) -> Unit,
        ): Boolean {
            val pkg = meta["packageName"] as? String ?: return false
            val changed = pushIfChanged(meta, assets, nowMs = nowMs)
            if (!changed) {
                return false
            }
            val captureVer = seq.get()
            recordDemand(pkg, captureVer)
            return true
        }

        private fun notifyListeners(version: Long, snapshot: List<Map<String, Any?>>) {
            for (listener in listeners) {
                listener(version, snapshot)
            }
        }
    }

    private val enumRetryHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private var enumRetryAttempt = 0
    private val enumRetryRunnable = Runnable {
        if (activeInstance !== this || snapshotReady) return@Runnable
        if (tryEnumerateActiveNotifications()) {
            val appCtx = applicationContext
            inboxExecutor.execute {
                MirrorDemandInbox.recordRescan(appCtx)
                MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
            }
        } else {
            scheduleEnumerationRetry()
        }
    }

    private fun tryEnumerateActiveNotifications(): Boolean {
        return try {
            val active = activeNotifications ?: run {
                snapshotReady = false
                clearCaptured()
                return false
            }
            val encoded = active
                .mapNotNull { sbn -> encodeNotification(sbn) }
                .sortedByDescending { (it.first["postTimeMs"] as? Long) ?: 0L }
                .take(MAX_CAPTURED)
            replaceAll(encoded)
            snapshotReady = true
            enumRetryAttempt = 0
            true
        } catch (_: SecurityException) {
            // Permission revoked concurrently.
            snapshotReady = false
            clearCaptured()
            false
        }
    }

    private fun scheduleEnumerationRetry() {
        val backoffMs = enumerationBackoffMs(enumRetryAttempt) ?: return
        enumRetryAttempt += 1
        enumRetryHandler.removeCallbacks(enumRetryRunnable)
        enumRetryHandler.postDelayed(enumRetryRunnable, backoffMs)
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        activeInstance = this
        connectedAtMs = System.currentTimeMillis()
        enumRetryAttempt = 0
        enumRetryHandler.removeCallbacks(enumRetryRunnable)
        if (!tryEnumerateActiveNotifications()) {
            scheduleEnumerationRetry()
        }
        val appCtx = applicationContext
        inboxExecutor.execute {
            MirrorDemandInbox.recordRescan(appCtx)
            MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
        }
    }

    override fun onListenerDisconnected() {
        enumRetryHandler.removeCallbacks(enumRetryRunnable)
        enumRetryAttempt = 0
        snapshotReady = false
        if (activeInstance === this) {
            activeInstance = null
        }
        // Treat listener disconnect as unavailable, never as confirmed removal.
        clearCaptured()
        super.onListenerDisconnected()
    }

    override fun onDestroy() {
        enumRetryHandler.removeCallbacks(enumRetryRunnable)
        enumRetryAttempt = 0
        snapshotReady = false
        if (activeInstance === this) {
            activeInstance = null
        }
        super.onDestroy()
    }

    private fun recaptureMissingRemoteViewsFromActive() {
        // Lazily obtain and index activeNotifications only when at least one
        // missing key is actually eligible for recapture (`M3c` perf + `M5`).
        var loaded = false
        var activeByKey: Map<String, StatusBarNotification>? = null
        recaptureMissingRemoteViews { key ->
            if (!loaded) {
                loaded = true
                activeByKey = try {
                    activeNotifications?.associateBy { it.key }
                } catch (_: SecurityException) {
                    null
                }
            }
            val map = activeByKey
                ?: return@recaptureMissingRemoteViews RecaptureLookupResult.Unavailable
            val sbn = map[key]
                ?: return@recaptureMissingRemoteViews RecaptureLookupResult.Removed
            val encoded = encodeNotification(sbn)
            if (encoded != null && encoded.first["hasRemoteView"] == true) {
                RecaptureLookupResult.Recovered(encoded.first, encoded.second)
            } else {
                RecaptureLookupResult.StillMissing
            }
        }
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val pkg = sbn.packageName ?: return
        val encoded = encodeNotification(sbn)
        if (encoded == null) {
            // Finding #3: if an existing key is replaced by a secret, group-summary,
            // or ineligible alert, remove the stale prior alert immediately and
            // record a durable removal change.
            if (removeByKey(sbn.key)) {
                val ver = seq.get()
                val appCtx = applicationContext
                inboxExecutor.execute {
                    MirrorDemandInbox.recordPackageChange(
                        appCtx,
                        pkg,
                        MirrorDemandInbox.CHANGE_REMOVED,
                        ver,
                    )
                    if (!MainActivity.isInForeground) {
                        MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
                    }
                }
            }
            return
        }
        val (meta, assets) = encoded
        val appCtx = applicationContext
        ingestPosted(meta, assets) { postedPkg, captureVer ->
            // Persist durable native demand off the main thread BEFORE choosing or
            // waking an engine — even while MainActivity is visible so hiding/killing
            // before debounce cannot lose the latest update (`OD-146`).
            inboxExecutor.execute {
                MirrorDemandInbox.recordPackageChange(
                    appCtx,
                    postedPkg,
                    MirrorDemandInbox.CHANGE_UPDATED,
                    captureVer,
                )
                if (!MainActivity.isInForeground) {
                    val now = System.currentTimeMillis()
                    val settleRem = (connectedAtMs + INITIAL_SETTLE_MS - now).coerceAtLeast(0L)
                    val delayMs = MirrorJobScheduler.nextNotificationDelayMs(
                        appCtx,
                        postedPkg,
                        watchRegionChanged = true,
                    )
                    if (delayMs != null) {
                        val effectiveDelay = maxOf(delayMs, settleRem)
                        if (effectiveDelay == 0L) {
                            MirrorBackgroundService.triggerImmediate(appCtx)
                        } else {
                            MirrorBackgroundService.triggerDelayed(appCtx, effectiveDelay)
                        }
                    }
                }
            }
        }
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val pkg = sbn.packageName ?: return
        if (removeByKey(sbn.key)) {
            val captureVer = seq.get()
            val appCtx = applicationContext
            inboxExecutor.execute {
                MirrorDemandInbox.recordPackageChange(
                    appCtx,
                    pkg,
                    MirrorDemandInbox.CHANGE_REMOVED,
                    captureVer,
                )
                if (!MainActivity.isInForeground) {
                    MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
                }
            }
        }
    }

    private fun encodeNotification(
        sbn: StatusBarNotification,
    ): Pair<Map<String, Any?>, NotificationAssets?>? {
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

        @Suppress("DEPRECATION")
        val expectsRemoteView =
            notification.bigContentView != null || notification.contentView != null
        val remoteViewPng = extractRemoteViewPngOnMain(notification)
        val picturePng = extractPicturePng(notification)
        val largeIconPng = extractLargeIconPng(notification)

        if (title.isEmpty() && body.isEmpty() && remoteViewPng == null && picturePng == null && !expectsRemoteView) {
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
            sender = sender,
            title = title,
            body = body,
            subText = subText,
            remoteViewPng = remoteViewPng,
            picturePng = picturePng,
            largeIconPng = largeIconPng,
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
            "expectsRemoteView" to expectsRemoteView,
            "hasLargeIcon" to (largeIconPng != null),
            "contentFingerprint" to fingerprint,
            "remoteViewRecaptureAttempts" to 0,
            "remoteViewRecaptureExhausted" to false,
        )
        return meta to assets
    }

    internal fun computeContentFingerprint(
        sender: String?,
        title: String,
        body: String,
        subText: String,
        remoteViewPng: ByteArray?,
        picturePng: ByteArray?,
        largeIconPng: ByteArray?,
    ): String {
        val crc = CRC32()
        fun feed(s: String) {
            val b = s.toByteArray(Charsets.UTF_8)
            crc.update(b, 0, b.size)
            crc.update(0)
        }
        feed(sender.orEmpty())
        feed(title)
        feed(body)
        feed(subText)
        if (remoteViewPng != null) {
            crc.update(remoteViewPng, 0, remoteViewPng.size)
        }
        if (picturePng != null) {
            crc.update(picturePng, 0, picturePng.size)
        }
        if (largeIconPng != null) {
            crc.update(largeIconPng, 0, largeIconPng.size)
        }
        return "${remoteViewPng?.size ?: 0}:${picturePng?.size ?: 0}:${largeIconPng?.size ?: 0}:${crc.value.toString(16)}"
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

    private fun extractRemoteViewPngOnMain(notification: Notification): ByteArray? {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return extractRemoteViewPng(notification)
        }
        val result = AtomicReference<ByteArray?>(null)
        val latch = CountDownLatch(1)
        mainHandler.post {
            try {
                result.set(extractRemoteViewPng(notification))
            } finally {
                latch.countDown()
            }
        }
        latch.await(1_200L, TimeUnit.MILLISECONDS)
        return result.get()
    }

    /**
     * Renders custom notification `RemoteViews` (`bigContentView` preferred,
     * falling back to `contentView`) such as Dexcom G7's blood glucose readout,
     * warning icon, and trend graph into a crisp, e-paper-ready PNG.
     *
     * Always runs on the Android main `Looper` so view inflation does not fail
     * on binder threads during `onListenerConnected()`.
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
