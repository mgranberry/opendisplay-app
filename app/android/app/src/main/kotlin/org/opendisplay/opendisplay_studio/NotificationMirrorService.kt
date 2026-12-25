package org.opendisplay.opendisplay_studio

import android.content.ComponentName
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import java.util.concurrent.Executors

/**
 * Android [NotificationListenerService] owning listener callbacks, connection
 * lifetime, and initial enumeration retries (`OD-161`).
 *
 * Delegates:
 * - Capture encoding & fingerprinting to [NotificationCaptureEncoder]
 * - Main-thread RemoteViews & bitmap rendering to [NotificationVisualRenderer]
 * - Snapshot readiness, deduplication, removal & recapture budgets to [NotificationCaptureInbox]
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
        private const val INITIAL_SETTLE_MS = 2_500L
        internal const val MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS = 3
        internal const val MIN_RECAPTURE_INTERVAL_MS = 4_000L

        @Volatile
        private var connectedAtMs: Long = 0L

        @Volatile
        private var activeInstance: NotificationMirrorService? = null

        @Volatile
        private var activeListenerToken: Any? = null

        internal fun onListenerTokenConnected(token: Any) {
            activeListenerToken = token
        }

        internal fun onListenerTokenDisconnected(token: Any) {
            if (activeListenerToken === token) {
                activeListenerToken = null
                // Treat listener disconnect as unavailable, never as confirmed removal.
                inbox.markUnavailableAndClear()
            }
        }

        internal fun onListenerTokenDestroyed(token: Any) {
            if (activeListenerToken === token) {
                activeListenerToken = null
                inbox.markUnavailable()
            }
        }

        private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
        private val inboxExecutor = Executors.newSingleThreadExecutor()
        internal val inbox = NotificationCaptureInbox()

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

        fun isSnapshotReady(): Boolean = inbox.isSnapshotReady()

        fun getCaptured(): List<Map<String, Any?>> {
            activeInstance?.recaptureMissingRemoteViewsFromActive()
            return inbox.getCaptured()
        }

        /**
         * Returns the live captured notification list when the listener is
         * connected and has completed initial enumeration, or `null` when
         * unavailable (`M5`), so dispatchers never mistake a disconnected
         * listener for a confirmed empty notification tray.
         */
        fun getCapturedOrNull(): List<Map<String, Any?>>? {
            if (!inbox.isSnapshotReady()) return null
            activeInstance?.recaptureMissingRemoteViewsFromActive()
            return inbox.getCapturedOrNull()
        }

        internal fun setSnapshotReadyForTests(ready: Boolean) {
            inbox.setSnapshotReadyForTests(ready)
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
                    inbox.replaceAll(active.map { CapturedNotification(it, null) })
                    return true to attempts
                }
                inbox.markUnavailableAndClear()
                if (enumerationBackoffMs(attempts - 1) == null) {
                    break
                }
            }
            return false to attempts
        }

        fun getAssets(key: String): Map<String, ByteArray?>? = inbox.getAssets(key)

        fun clearCaptured() {
            inbox.clearCaptured()
        }

        fun addListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
            inbox.addListener(listener)
        }

        fun removeListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
            inbox.removeListener(listener)
        }

        internal fun recaptureMissingRemoteViews(
            nowMs: Long = System.currentTimeMillis(),
            recapture: (String) -> RecaptureLookupResult,
        ): Boolean = inbox.recaptureMissingRemoteViews(nowMs = nowMs, recapture = recapture)

        internal fun ingestPosted(
            meta: Map<String, Any?>,
            assets: NotificationAssets?,
            nowMs: Long = System.currentTimeMillis(),
            recordDemand: (packageName: String, captureVersion: Long) -> Unit,
        ): Boolean = inbox.ingestPosted(
            item = CapturedNotification(meta, assets),
            nowMs = nowMs,
            recordDemand = recordDemand,
        )
    }

    private val visualRenderer by lazy {
        NotificationVisualRenderer(applicationContext, mainHandler)
    }

    private var enumRetryAttempt = 0
    private val enumRetryRunnable = Runnable {
        if (activeInstance !== this || inbox.isSnapshotReady()) return@Runnable
        if (tryEnumerateActiveNotifications()) {
            notifyEnumerationReady()
        } else {
            scheduleEnumerationRetry()
        }
    }

    private fun notifyEnumerationReady() {
        val appCtx = applicationContext
        inboxExecutor.execute {
            MirrorDemandInbox.recordRescan(appCtx)
            if (MainActivity.isInForeground) {
                ForegroundWorkBridge.notifyWorkAvailable()
            }
            MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
        }
    }

    private fun tryEnumerateActiveNotifications(): Boolean {
        return try {
            val active = activeNotifications ?: run {
                inbox.markUnavailableAndClear()
                return false
            }
            val encoded = active
                .mapNotNull { sbn ->
                    NotificationCaptureEncoder.encodeNotification(
                        applicationContext,
                        sbn,
                        visualRenderer,
                    )
                }
                .sortedByDescending { (it.meta["postTimeMs"] as? Long) ?: 0L }
                .take(NotificationCaptureInbox.DEFAULT_MAX_CAPTURED)
            inbox.replaceAll(encoded)
            enumRetryAttempt = 0
            true
        } catch (_: SecurityException) {
            // Permission revoked concurrently.
            inbox.markUnavailableAndClear()
            false
        }
    }

    private fun scheduleEnumerationRetry() {
        val backoffMs = enumerationBackoffMs(enumRetryAttempt) ?: return
        enumRetryAttempt += 1
        mainHandler.removeCallbacks(enumRetryRunnable)
        mainHandler.postDelayed(enumRetryRunnable, backoffMs)
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        activeInstance = this
        onListenerTokenConnected(this)
        connectedAtMs = System.currentTimeMillis()
        enumRetryAttempt = 0
        mainHandler.removeCallbacks(enumRetryRunnable)
        if (tryEnumerateActiveNotifications()) {
            notifyEnumerationReady()
        } else {
            scheduleEnumerationRetry()
        }
    }

    override fun onListenerDisconnected() {
        mainHandler.removeCallbacks(enumRetryRunnable)
        enumRetryAttempt = 0
        if (activeInstance === this) {
            activeInstance = null
        }
        onListenerTokenDisconnected(this)
        super.onListenerDisconnected()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(enumRetryRunnable)
        enumRetryAttempt = 0
        if (activeInstance === this) {
            activeInstance = null
        }
        onListenerTokenDestroyed(this)
        super.onDestroy()
    }

    private fun recaptureMissingRemoteViewsFromActive() {
        // Lazily obtain and index activeNotifications only when at least one
        // missing key is actually eligible for recapture (`M3c` perf + `M5`).
        var loaded = false
        var activeByKey: Map<String, StatusBarNotification>? = null
        inbox.recaptureMissingRemoteViews { key ->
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
            val encoded = NotificationCaptureEncoder.encodeNotification(
                applicationContext,
                sbn,
                visualRenderer,
            )
            if (encoded != null && encoded.meta["hasRemoteView"] == true) {
                RecaptureLookupResult.Recovered(encoded.meta, encoded.assets)
            } else {
                RecaptureLookupResult.StillMissing
            }
        }
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        if (sbn == null) return
        val pkg = sbn.packageName ?: return
        val encoded = NotificationCaptureEncoder.encodeNotification(
            applicationContext,
            sbn,
            visualRenderer,
        )
        if (encoded == null) {
            // Finding #3: if an existing key is replaced by a secret, group-summary,
            // or ineligible alert, remove the stale prior alert immediately and
            // record a durable removal change.
            val removedVer = inbox.removeByKeyWithVersion(sbn.key)
            if (removedVer != null) {
                val appCtx = applicationContext
                inboxExecutor.execute {
                    MirrorDemandInbox.recordPackageChange(
                        appCtx,
                        pkg,
                        MirrorDemandInbox.CHANGE_REMOVED,
                        removedVer,
                    )
                    if (!MainActivity.isInForeground) {
                        MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
                    }
                }
            }
            return
        }
        val appCtx = applicationContext
        inbox.ingestPosted(encoded) { postedPkg, captureVer ->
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
        val captureVer = inbox.removeByKeyWithVersion(sbn.key)
        if (captureVer != null) {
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
}
