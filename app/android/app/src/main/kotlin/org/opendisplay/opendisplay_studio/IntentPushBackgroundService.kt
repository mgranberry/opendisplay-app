package org.opendisplay.opendisplay_studio

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import io.flutter.FlutterInjector
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.embedding.engine.dart.DartExecutor
import io.flutter.plugin.common.MethodChannel
import java.util.concurrent.Executors

/**
 * Short-lived headless foreground service that executes queued Android Intent /
 * Tasker push requests without opening [MainActivity] or violating Android
 * 10–15 Background Activity Launch (BAL) restrictions (`OD-59`).
 *
 * Lifecycle:
 * 1. Started by [IntentPushReceiver] only when no foreground Flutter engine is
 *    attached.
 * 2. Promotes to foreground (`connectedDevice` when `BLUETOOTH_CONNECT` is
 *    granted, else `dataSync`) with a bounded wake lock and 90 s safety timeout.
 * 3. Spawns a headless [FlutterEngine] bound with
 *    [StudioChannelCapabilities.HEADLESS] and runs
 *    `runHeadlessAndroidIntentPush` to drain [IntentPushQueue].
 * 4. Tears down channel -> [StudioChannelRegistration] -> [FlutterEngine] ->
 *    wake lock -> `stopForeground` + `stopSelf` as soon as the queue drains.
 */
class IntentPushBackgroundService : Service() {
    companion object {
        private const val CHANNEL_ID = "od_intent_push"
        private const val NOTIFICATION_ID = 0x4F4459
        private const val SAFETY_TIMEOUT_MS = 90_000L
        private const val SHUTDOWN_DRAIN_GRACE_MS = 10_000L
        private const val WAKELOCK_TIMEOUT_MS = 105_000L

        /**
         * Attempts to start this service for headless push execution.
         * Returns `null` on success, or an error message when OS background
         * restrictions (e.g. Android 12–15 FGS start limits) reject the start.
         */
        fun startForQueuedWork(context: Context): String? {
            val appCtx = context.applicationContext
            val intent = Intent(appCtx, IntentPushBackgroundService::class.java)
            return try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    appCtx.startForegroundService(intent)
                } else {
                    appCtx.startService(intent)
                }
                null
            } catch (err: Exception) {
                err.message ?: "Background foreground-service start was rejected by Android"
            }
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "od-intent-push-bg").apply { isDaemon = true }
    }

    private var flutterEngine: FlutterEngine? = null
    private var intentPushChannel: MethodChannel? = null
    private var channelRegistration: StudioChannelRegistration? = null
    private var widgetMirrorHost: AppWidgetMirrorHost? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var running = false
    private var destroyed = false
    private var ownsHeadlessQueue = false
    private var teardownCompleted = false
    private var shutdownInProgress = false
    private var pendingFailStatus: String? = null
    private var pendingFailError: String? = null

    private val forceTeardownRunnable = Runnable {
        if (!destroyed && !teardownCompleted) {
            teardownAndStop(
                failStatus = pendingFailStatus ?: "timeout",
                failError = pendingFailError
                    ?: "Headless intent push did not acknowledge cancellation within ${SHUTDOWN_DRAIN_GRACE_MS / 1000}s",
                cancellationAcknowledged = false,
            )
        }
    }

    private val timeoutRunnable = Runnable {
        if (!destroyed && running) {
            requestCancelAndShutdown(
                failStatus = "timeout",
                failError = "Headless intent push timed out after ${SAFETY_TIMEOUT_MS / 1000}s",
            )
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!startForegroundCompat("Pushing content to e-paper display…")) {
            IntentPushQueue.failAllPendingIfNoForegroundEngine(
                status = "background_restricted",
                error = "Unable to enter foreground service state for background push",
            )
            stopSelf(startId)
            return START_NOT_STICKY
        }

        if (IntentPushQueue.hasLiveForegroundEngine() || !IntentPushQueue.hasPendingWork()) {
            teardownAndStop(
                failStatus = null,
                failError = null,
                cancellationAcknowledged = true,
            )
            return START_NOT_STICKY
        }

        if (!running) {
            launchHeadlessEngine()
        }
        return START_NOT_STICKY
    }

    private fun launchHeadlessEngine() {
        running = true
        acquireWakeLock()
        mainHandler.removeCallbacks(timeoutRunnable)
        mainHandler.postDelayed(timeoutRunnable, SAFETY_TIMEOUT_MS)

        try {
            val loader = FlutterInjector.instance().flutterLoader()
            if (!loader.initialized()) {
                loader.startInitialization(applicationContext)
            }
            loader.ensureInitializationComplete(applicationContext, null)

            val host = AppWidgetMirrorHost(applicationContext).also {
                widgetMirrorHost = it
            }

            val engine = FlutterEngine(applicationContext)
            flutterEngine = engine
            val messenger = engine.dartExecutor.binaryMessenger

            channelRegistration = StudioPlatformChannels.attach(
                context = applicationContext,
                messenger = messenger,
                capabilities = StudioChannelCapabilities.HEADLESS,
                widgetMirrorHost = host,
                mainHandler = mainHandler,
                ioExecutor = ioExecutor,
                multicastTag = "od_intent_push_mdns",
                ownWidgetHostLifecycle = true,
                isOwnerAlive = { !destroyed && running },
            )

            intentPushChannel = MethodChannel(
                messenger,
                IntentPushContract.CHANNEL_NAME,
            ).also { ch ->
                ownsHeadlessQueue = true
                IntentPushQueue.attachChannel(
                    channel = ch,
                    isHeadless = true,
                    onHeadlessIdle = { requestDartShutdown(ch) },
                )
                ch.setMethodCallHandler { call, result ->
                    when (call.method) {
                        "ready" -> {
                            IntentPushQueue.markDartReady(ch)
                            result.success(true)
                        }
                        "finishHeadlessRun" -> {
                            result.success(true)
                            mainHandler.post {
                                teardownAndStop(
                                    failStatus = pendingFailStatus,
                                    failError = pendingFailError,
                                    cancellationAcknowledged = true,
                                )
                            }
                        }
                        else -> result.notImplemented()
                    }
                }
            }

            val entrypoint = DartExecutor.DartEntrypoint(
                loader.findAppBundlePath(),
                "package:opendisplay_studio/src/android/android_intent_push_bridge.dart",
                "runHeadlessAndroidIntentPush",
            )
            engine.dartExecutor.executeDartEntrypoint(entrypoint)
        } catch (err: Throwable) {
            teardownAndStop(
                failStatus = "headless_launch_failed",
                failError = err.message ?: "Failed to start headless Flutter engine",
                cancellationAcknowledged = false,
            )
        }
    }

    private fun requestDartShutdown(channel: MethodChannel) {
        if (destroyed || !running || shutdownInProgress || intentPushChannel !== channel) return
        try {
            channel.invokeMethod("shutdown", null)
        } catch (_: Exception) {
            teardownAndStop(
                failStatus = null,
                failError = null,
                cancellationAcknowledged = false,
            )
        }
    }

    /**
     * Two-phase timeout shutdown (`P1-3` / R3 `P1-2`): notifies Dart to cancel
     * any active physical BLE transfer and await `ble.close()` BEFORE tearing
     * down the engine or detaching from [IntentPushQueue]. If Dart fails to
     * acknowledge cancellation or the grace window expires before
     * `finishHeadlessRun`, [teardownAndStop] detaches with
     * `cancellationAcknowledged = false` so [IntentPushQueue] latches
     * `transferFenceBroken` and NEVER promotes a waiting foreground engine onto
     * the same physical BLE radio.
     */
    private fun requestCancelAndShutdown(failStatus: String, failError: String) {
        if (destroyed || teardownCompleted || shutdownInProgress) return
        shutdownInProgress = true
        pendingFailStatus = failStatus
        pendingFailError = failError
        mainHandler.removeCallbacks(timeoutRunnable)

        val ch = intentPushChannel
        if (ch == null) {
            teardownAndStop(
                failStatus = failStatus,
                failError = failError,
                cancellationAcknowledged = false,
            )
            return
        }

        mainHandler.removeCallbacks(forceTeardownRunnable)
        mainHandler.postDelayed(forceTeardownRunnable, SHUTDOWN_DRAIN_GRACE_MS)
        try {
            ch.invokeMethod(
                "cancelAndShutdown",
                mapOf("reason" to failStatus),
                object : MethodChannel.Result {
                    override fun success(result: Any?) {
                        // Dart acknowledged cancellation and will invoke
                        // `finishHeadlessRun` once `ble.close()` completes.
                    }

                    override fun error(
                        errorCode: String,
                        errorMessage: String?,
                        errorDetails: Any?,
                    ) {
                        teardownAndStop(
                            failStatus = failStatus,
                            failError = failError,
                            cancellationAcknowledged = false,
                        )
                    }

                    override fun notImplemented() {
                        teardownAndStop(
                            failStatus = failStatus,
                            failError = failError,
                            cancellationAcknowledged = false,
                        )
                    }
                },
            )
        } catch (_: Throwable) {
            teardownAndStop(
                failStatus = failStatus,
                failError = failError,
                cancellationAcknowledged = false,
            )
        }
    }

    private fun teardownAndStop(
        failStatus: String?,
        failError: String?,
        cancellationAcknowledged: Boolean,
    ) {
        mainHandler.removeCallbacks(timeoutRunnable)
        mainHandler.removeCallbacks(forceTeardownRunnable)
        val wasOwned = ownsHeadlessQueue
        ownsHeadlessQueue = false
        running = false
        shutdownInProgress = false

        val ch = intentPushChannel
        intentPushChannel = null
        try {
            ch?.setMethodCallHandler(null)
        } catch (_: Throwable) {
        }

        if (!teardownCompleted) {
            teardownCompleted = true

            // Destroy FlutterEngine and platform channels BEFORE detaching from
            // IntentPushQueue so even on a wedged-isolate force-teardown, no
            // waiting foreground engine can be promoted while the headless
            // isolate is still alive.
            val reg = channelRegistration
            channelRegistration = null
            try {
                reg?.close()
            } catch (_: Throwable) {
            }
            widgetMirrorHost = null

            val engine = flutterEngine
            flutterEngine = null
            try {
                engine?.destroy()
            } catch (_: Throwable) {
            }

            if (ch != null) {
                IntentPushQueue.detachChannel(
                    channel = ch,
                    strandedStatus = failStatus ?: "engine_detached",
                    strandedError = failError ?: "Flutter engine detached while push was in flight",
                    cancellationAcknowledged = cancellationAcknowledged,
                )
            }

            // Only fail pending items if this headless session actually owned
            // the queue AND no live foreground engine is currently attached.
            if (wasOwned && failStatus != null && failError != null) {
                IntentPushQueue.failAllPendingIfNoForegroundEngine(failStatus, failError)
            }

            releaseWakeLock()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                stopForeground(STOP_FOREGROUND_REMOVE)
            } else {
                @Suppress("DEPRECATION")
                stopForeground(true)
            }
            stopSelf()
            return
        }

        if (ch != null) {
            IntentPushQueue.detachChannel(
                channel = ch,
                strandedStatus = failStatus ?: "engine_detached",
                strandedError = failError ?: "Flutter engine detached while push was in flight",
                cancellationAcknowledged = cancellationAcknowledged,
            )
        }
        if (wasOwned && failStatus != null && failError != null) {
            IntentPushQueue.failAllPendingIfNoForegroundEngine(failStatus, failError)
        }
    }

    private fun acquireWakeLock() {
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
            val lock = wakeLock ?: pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                "OpenDisplayStudio:IntentPush",
            ).also {
                it.setReferenceCounted(false)
                wakeLock = it
            }
            if (!lock.isHeld) {
                lock.acquire(WAKELOCK_TIMEOUT_MS)
            }
        } catch (_: Exception) {
        }
    }

    private fun releaseWakeLock() {
        try {
            wakeLock?.let { if (it.isHeld) it.release() }
        } catch (_: Exception) {
        }
        wakeLock = null
    }

    private fun hasBluetoothConnectPermission(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        return checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
            PackageManager.PERMISSION_GRANTED
    }

    private fun buildNotification(text: String): Notification {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            if (nm.getNotificationChannel(CHANNEL_ID) == null) {
                val channel = NotificationChannel(
                    CHANNEL_ID,
                    "External Push & Tasker",
                    NotificationManager.IMPORTANCE_LOW,
                ).apply {
                    description = "Transient status while pushing an external intent or Tasker payload."
                    setShowBadge(false)
                }
                nm.createNotificationChannel(channel)
            }
        }
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
        }
        return builder
            .setContentTitle("OpenDisplay Studio")
            .setContentText(text)
            .setSmallIcon(R.drawable.ic_quick_send)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
    }

    private fun startForegroundCompat(text: String): Boolean {
        val notification = buildNotification(text)
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                if (hasBluetoothConnectPermission()) {
                    try {
                        startForeground(
                            NOTIFICATION_ID,
                            notification,
                            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
                        )
                        return true
                    } catch (_: Exception) {
                        // Fall back to short-lived dataSync if connectedDevice is rejected.
                    }
                }
                startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
                )
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    override fun onDestroy() {
        destroyed = true
        teardownAndStop(
            failStatus = "service_destroyed",
            failError = "Headless intent push service was destroyed before completion",
            cancellationAcknowledged = false,
        )
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
