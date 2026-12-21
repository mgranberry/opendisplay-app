package org.opendisplay.opendisplay_studio

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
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
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors

/**
 * Persistent `connectedDevice` foreground service (when auto-mirror rules are
 * enabled) that hosts a short-lived headless [FlutterEngine] on demand to run
 * `backgroundMirrorEntrypoint()` via `libod_bridge.so` (BLE + LAN).
 *
 * Resource & Android 15/16 lifecycle design:
 * - Uses ONLY `FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE` in persistent standby
 *   mode (when `BLUETOOTH_CONNECT` is granted) so Android 15+'s 6-hour
 *   `dataSync` FGS cap does not apply.
 * - While idle between updates, holds NO [PowerManager.WakeLock], NO
 *   [android.net.wifi.WifiManager.MulticastLock], and NO [FlutterEngine],
 *   keeping idle RAM and battery impact minimal.
 * - Spawns the headless [FlutterEngine] + bounded 95 s wake lock only during
 *   active mirror runs, then destroys the engine and returns to quiet standby
 *   (or stops itself if all mirror rules are disabled).
 */
class MirrorBackgroundService : Service() {
    companion object {
        const val ACTION_ENSURE_PERSISTENT = "org.opendisplay.studio.ACTION_BG_MIRROR_PERSISTENT"
        const val ACTION_RUN_PERIODIC = "org.opendisplay.studio.ACTION_BG_MIRROR_PERIODIC"
        const val ACTION_RUN_IMMEDIATE = "org.opendisplay.studio.ACTION_BG_MIRROR_IMMEDIATE"
        const val ACTION_RUN_DELAYED = "org.opendisplay.studio.ACTION_BG_MIRROR_DELAYED"
        const val EXTRA_DELAY_MS = "delay_ms"

        private const val CHANNEL_ID = "od_bg_mirror"
        private const val NOTIFICATION_ID = 0x4F4410
        private const val BG_CHANNEL = "org.opendisplay.studio/bg_mirror"
        private const val DEVICE_STORE_CHANNEL = "org.opendisplay.studio/device_store"
        private const val NOTIFICATION_MIRROR_CHANNEL = "org.opendisplay.studio/notification_mirror"
        private const val WIDGET_MIRROR_CHANNEL = "org.opendisplay.studio/widget_mirror"
        private const val DEVICE_STORE_KEY = "state_json"
        private const val SAFETY_TIMEOUT_MS = 85_000L
        private const val WAKELOCK_TIMEOUT_MS = 95_000L
        private const val IMMEDIATE_TRIGGER_DEBOUNCE_MS = 1_500L

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        var isPersistentAlive: Boolean = false
            private set

        private fun hasBluetoothConnectPermission(context: Context): Boolean {
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                context.checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) ==
                    PackageManager.PERMISSION_GRANTED
            } else {
                true
            }
        }

        private fun startServiceCompat(context: Context, intent: Intent): Boolean {
            return try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    context.startForegroundService(intent)
                } else {
                    context.startService(intent)
                }
                true
            } catch (_: Exception) {
                false
            }
        }

        /**
         * Ensures the persistent standby foreground service is running iff at
         * least one auto-mirror rule is enabled (and Bluetooth connect
         * permission is granted for `connectedDevice` FGS).
         */
        fun syncPersistent(context: Context): Boolean {
            val appCtx = context.applicationContext
            if (!MirrorJobScheduler.hasEnabledRules(appCtx) ||
                !hasBluetoothConnectPermission(appCtx)
            ) {
                if (isPersistentAlive) {
                    try {
                        appCtx.stopService(Intent(appCtx, MirrorBackgroundService::class.java))
                    } catch (_: Exception) {
                    }
                }
                return false
            }
            if (isPersistentAlive) return true
            val intent = Intent(appCtx, MirrorBackgroundService::class.java).apply {
                action = ACTION_ENSURE_PERSISTENT
            }
            return startServiceCompat(appCtx, intent)
        }

        /**
         * Triggers an immediate mirror run directly in [MirrorBackgroundService],
         * bypassing `JobScheduler` batching. Falls back to [MirrorJobScheduler]
         * if Android denies background FGS start.
         */
        fun triggerImmediate(context: Context): Boolean {
            val appCtx = context.applicationContext
            val intent = Intent(appCtx, MirrorBackgroundService::class.java).apply {
                action = ACTION_RUN_IMMEDIATE
            }
            if (startServiceCompat(appCtx, intent)) {
                return true
            }
            return MirrorJobScheduler.scheduleImmediate(appCtx)
        }

        /**
         * Schedules a coalesced delayed mirror run in [MirrorBackgroundService]
         * and backs it with [MirrorJobScheduler.scheduleDelayed] in case Deep
         * Doze or process reclamation delays the in-process timer.
         */
        fun triggerDelayed(context: Context, delayMs: Long): Boolean {
            val appCtx = context.applicationContext
            val clampedDelay = delayMs.coerceAtLeast(IMMEDIATE_TRIGGER_DEBOUNCE_MS)
            val scheduledJob = MirrorJobScheduler.scheduleDelayed(appCtx, clampedDelay)
            if (!isPersistentAlive && !hasBluetoothConnectPermission(appCtx)) {
                return scheduledJob
            }
            val intent = Intent(appCtx, MirrorBackgroundService::class.java).apply {
                action = ACTION_RUN_DELAYED
                putExtra(EXTRA_DELAY_MS, clampedDelay)
            }
            return startServiceCompat(appCtx, intent) || scheduledJob
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var flutterEngine: FlutterEngine? = null
    private var widgetMirrorHost: AppWidgetMirrorHost? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null
    private var runActive = false
    private var runGeneration: Long = 0L
    private var pendingRerun = false
    private var persistentMode = false
    private var scheduledDelayedAtMs = 0L
    private var lastIdleStatusText = "Auto-mirror active · Watching for updates"

    private val delayedRunRunnable = Runnable {
        scheduledDelayedAtMs = 0L
        beginRunIfAllowed(ACTION_RUN_IMMEDIATE)
    }

    private val timeoutRunnable = Runnable {
        val gen = runGeneration
        val msg = "Headless mirror run timed out after ${SAFETY_TIMEOUT_MS / 1000}s"
        MirrorJobScheduler.recordStatus(applicationContext, "timeout", msg)
        finishActiveRun(gen, "timeout", msg)
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val rulesEnabled = MirrorJobScheduler.hasEnabledRules(applicationContext)
        val canPersist = rulesEnabled && hasBluetoothConnectPermission(applicationContext)
        persistentMode = canPersist

        val action = intent?.action ?: ACTION_ENSURE_PERSISTENT
        val initialText = if (runActive) {
            "Syncing auto-mirror rules to e-paper tags…"
        } else {
            lastIdleStatusText
        }
        if (!startForegroundCompat(initialText, useConnectedDeviceOnly = canPersist)) {
            if (rulesEnabled && action != ACTION_ENSURE_PERSISTENT) {
                // Retain the trigger when OS FGS promotion fails after start acceptance.
                MirrorJobScheduler.scheduleDelayed(applicationContext, 15_000L)
            }
            stopServiceCompletely()
            return START_NOT_STICKY
        }
        isPersistentAlive = persistentMode

        if (!rulesEnabled) {
            stopServiceCompletely()
            return START_NOT_STICKY
        }

        if (!persistentMode && action == ACTION_ENSURE_PERSISTENT) {
            // Never leave an idle dataSync fallback service running.
            stopServiceCompletely()
            return START_NOT_STICKY
        }

        when (action) {
            ACTION_ENSURE_PERSISTENT -> {
                // Stay quietly in standby until a notification or periodic job fires.
            }
            ACTION_RUN_DELAYED -> {
                val delayMs = intent?.getLongExtra(EXTRA_DELAY_MS, IMMEDIATE_TRIGGER_DEBOUNCE_MS)
                    ?.coerceAtLeast(IMMEDIATE_TRIGGER_DEBOUNCE_MS)
                    ?: IMMEDIATE_TRIGGER_DEBOUNCE_MS
                scheduleInServiceDelay(delayMs)
            }
            ACTION_RUN_IMMEDIATE, ACTION_RUN_PERIODIC -> {
                beginRunIfAllowed(action)
            }
        }

        return if (persistentMode) START_STICKY else START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        MirrorJobScheduler.recordStatus(
            applicationContext,
            "timeout",
            "Foreground service reached OS time limit",
        )
        stopServiceCompletely()
    }

    private fun scheduleInServiceDelay(delayMs: Long) {
        val now = System.currentTimeMillis()
        val desiredAt = now + delayMs
        if (scheduledDelayedAtMs > now && scheduledDelayedAtMs <= desiredAt) {
            return
        }
        mainHandler.removeCallbacks(delayedRunRunnable)
        scheduledDelayedAtMs = desiredAt
        mainHandler.postDelayed(delayedRunRunnable, delayMs)
    }

    private fun beginRunIfAllowed(action: String) {
        if (!MirrorJobScheduler.hasEnabledRules(applicationContext)) {
            stopServiceCompletely()
            return
        }
        if (MainActivity.isInForeground) {
            // Foreground UI's MirrorDispatcher already handles updates while open.
            MirrorJobScheduler.recordStatus(
                applicationContext,
                "deferred",
                "Skipped headless run while app is in foreground",
            )
            if (!persistentMode) {
                stopServiceCompletely()
            }
            return
        }
        if (runActive) {
            pendingRerun = true
            return
        }

        mainHandler.removeCallbacks(delayedRunRunnable)
        scheduledDelayedAtMs = 0L
        MirrorJobScheduler.cancelImmediate(applicationContext)
        runActive = true
        val myGen = ++runGeneration
        isRunning = true
        pendingRerun = false

        updateNotification("Syncing auto-mirror rules to e-paper tags…")
        acquireWakeLock()
        MirrorJobScheduler.recordStatus(
            applicationContext,
            "running",
            if (action == ACTION_RUN_IMMEDIATE) "Running notification trigger" else "Running scheduled mirror",
        )
        mainHandler.postDelayed(timeoutRunnable, SAFETY_TIMEOUT_MS)

        try {
            launchHeadlessEngine(myGen)
        } catch (err: Exception) {
            val msg = err.message ?: "Failed to start headless Flutter engine"
            MirrorJobScheduler.recordStatus(applicationContext, "error", msg)
            finishActiveRun(myGen, "error", msg)
        }
    }

    private fun buildNotification(text: String): Notification {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            val existing = nm.getNotificationChannel(CHANNEL_ID)
            if (existing == null) {
                val channel = NotificationChannel(
                    CHANNEL_ID,
                    "Background Mirror Updates",
                    NotificationManager.IMPORTANCE_LOW,
                ).apply {
                    description = "Quiet indicator while auto-mirror is active for e-paper tags."
                    setShowBadge(false)
                }
                nm.createNotificationChannel(channel)
            }
        }
        val launchIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pendingFlags = PendingIntent.FLAG_UPDATE_CURRENT or
            (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) PendingIntent.FLAG_IMMUTABLE else 0)
        val contentIntent = PendingIntent.getActivity(this, 0x4F4411, launchIntent, pendingFlags)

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
            .setContentIntent(contentIntent)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
    }

    private fun updateNotification(text: String) {
        try {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            nm.notify(NOTIFICATION_ID, buildNotification(text))
        } catch (_: Exception) {
        }
    }

    private fun startForegroundCompat(text: String, useConnectedDeviceOnly: Boolean): Boolean {
        val notification = buildNotification(text)
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                if (useConnectedDeviceOnly) {
                    try {
                        startForeground(
                            NOTIFICATION_ID,
                            notification,
                            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
                        )
                        return true
                    } catch (_: Exception) {
                        // Fall back to short-lived dataSync if connectedDevice is rejected.
                        persistentMode = false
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
            persistentMode = false
            false
        }
    }

    private fun launchHeadlessEngine(myGen: Long) {
        val loader = FlutterInjector.instance().flutterLoader()
        if (!loader.initialized()) {
            loader.startInitialization(applicationContext)
        }
        loader.ensureInitializationComplete(applicationContext, null)

        val host = AppWidgetMirrorHost(applicationContext).also {
            it.startListening()
            widgetMirrorHost = it
        }

        val engine = FlutterEngine(applicationContext)
        flutterEngine = engine
        val messenger = engine.dartExecutor.binaryMessenger

        MethodChannel(messenger, BG_CHANNEL).setMethodCallHandler { call, result ->
            when (call.method) {
                "finishRun" -> {
                    val status = call.argument<String>("status") ?: "ok"
                    val summary = call.argument<String>("summary") ?: ""
                    val nextDelayMs = (call.argument<Number>("nextDelayMs"))?.toLong()
                    MirrorJobScheduler.recordStatus(applicationContext, status, summary)
                    result.success(true)
                    mainHandler.post { finishActiveRun(myGen, status, summary, nextDelayMs) }
                }
                else -> result.notImplemented()
            }
        }

        MethodChannel(messenger, DEVICE_STORE_CHANNEL).setMethodCallHandler { call, result ->
            val prefs = getSharedPreferences(MirrorJobScheduler.PREFS_NAME, MODE_PRIVATE)
            when (call.method) {
                "load" -> result.success(prefs.getString(DEVICE_STORE_KEY, null))
                "save" -> {
                    prefs.edit().putString(DEVICE_STORE_KEY, call.argument<String>("json")).apply()
                    result.success(true)
                }
                "loadMirrorRules" -> result.success(prefs.getString(MirrorJobScheduler.KEY_MIRROR_RULES, null))
                "saveMirrorRules" -> {
                    prefs.edit().putString(MirrorJobScheduler.KEY_MIRROR_RULES, call.argument<String>("json")).apply()
                    result.success(true)
                }
                "mutateMirrorRule" -> {
                    @Suppress("UNCHECKED_CAST")
                    val args = (call.arguments as? Map<String, Any?>) ?: emptyMap()
                    result.success(
                        MirrorJobScheduler.applyRuleMutation(applicationContext, args),
                    )
                }
                "loadMirrorPolicy" -> result.success(
                    prefs.getString(MirrorJobScheduler.KEY_MIRROR_POLICY, null),
                )
                "saveMirrorPolicy" -> {
                    prefs.edit().putString(MirrorJobScheduler.KEY_MIRROR_POLICY, call.argument<String>("json")).apply()
                    result.success(true)
                }
                "loadWidgetLayouts" -> result.success(prefs.getString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, null))
                "saveWidgetLayouts" -> {
                    prefs.edit().putString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, call.argument<String>("json")).apply()
                    result.success(true)
                }
                "acquireMulticastLock" -> result.success(acquireMulticastLock())
                "releaseMulticastLock" -> {
                    releaseMulticastLock()
                    result.success(true)
                }
                "getBackgroundMirrorStatus" -> result.success(MirrorJobScheduler.getStatus(applicationContext))
                else -> result.notImplemented()
            }
        }

        MethodChannel(messenger, NOTIFICATION_MIRROR_CHANNEL).setMethodCallHandler { call, result ->
            when (call.method) {
                "isAccessEnabled" -> result.success(NotificationMirrorService.isAccessEnabled(this))
                "getCapturedNotifications" -> result.success(NotificationMirrorService.getCaptured())
                "getNotificationAssets" -> {
                    val key = call.argument<String>("key")
                        ?: return@setMethodCallHandler result.error("bad_args", "Missing key", null)
                    result.success(NotificationMirrorService.getAssets(key))
                }
                else -> result.notImplemented()
            }
        }

        MethodChannel(messenger, WIDGET_MIRROR_CHANNEL).setMethodCallHandler { call: MethodCall, result ->
            when (call.method) {
                "getBoundWidgets" -> result.success(host.getBoundWidgets())
                "captureWidgetSnapshot" -> {
                    val appWidgetId = call.argument<Int>("appWidgetId")
                        ?: return@setMethodCallHandler result.error("bad_args", "Missing appWidgetId", null)
                    val width = call.argument<Int>("width")
                        ?: return@setMethodCallHandler result.error("bad_args", "Missing width", null)
                    val height = call.argument<Int>("height")
                        ?: return@setMethodCallHandler result.error("bad_args", "Missing height", null)
                    val scaleFactor = (call.argument<Double>("scaleFactor") ?: 1.0).toFloat()
                    val targetDensity = (call.argument<Double>("targetDensity") ?: 0.0).toFloat()
                    mainHandler.post {
                        val bitmap = try {
                            host.renderSnapshotBitmap(
                                appWidgetId,
                                width,
                                height,
                                scaleFactor = scaleFactor,
                                targetDensityOverride = targetDensity,
                            )
                        } catch (err: Exception) {
                            result.error("snapshot_failed", err.message, null)
                            return@post
                        }
                        ioExecutor.execute {
                            try {
                                val png = host.encodeAndRecyclePng(bitmap)
                                mainHandler.post {
                                    if (runActive && runGeneration == myGen) result.success(png)
                                }
                            } catch (err: Exception) {
                                mainHandler.post {
                                    if (runActive && runGeneration == myGen) {
                                        result.error("snapshot_failed", err.message, null)
                                    }
                                }
                            }
                        }
                    }
                }
                else -> result.notImplemented()
            }
        }

        val entrypoint = DartExecutor.DartEntrypoint(
            loader.findAppBundlePath(),
            "package:opendisplay_studio/main.dart",
            "backgroundMirrorEntrypoint",
        )
        engine.dartExecutor.executeDartEntrypoint(entrypoint)
    }

    private fun acquireWakeLock() {
        try {
            val pm = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
            val lock = wakeLock ?: pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                "opendisplay:bg_mirror",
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
    }

    private fun acquireMulticastLock(): Boolean {
        return try {
            val wm = applicationContext.getSystemService(WIFI_SERVICE) as? android.net.wifi.WifiManager
                ?: return false
            val lock = multicastLock ?: wm.createMulticastLock("od_bg_mdns").also {
                it.setReferenceCounted(false)
                multicastLock = it
            }
            if (!lock.isHeld) lock.acquire()
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun releaseMulticastLock() {
        try {
            multicastLock?.let { if (it.isHeld) it.release() }
        } catch (_: Exception) {
        }
    }

    private fun teardownActiveEngine() {
        mainHandler.removeCallbacks(timeoutRunnable)
        try {
            widgetMirrorHost?.stopListening()
        } catch (_: Exception) {
        }
        widgetMirrorHost = null
        try {
            flutterEngine?.destroy()
        } catch (_: Exception) {
        }
        flutterEngine = null
        releaseMulticastLock()
        releaseWakeLock()
        runActive = false
        isRunning = false
    }

    private fun finishActiveRun(
        expectedGen: Long,
        status: String,
        summary: String,
        nextDelayMs: Long? = null,
    ) {
        if (!runActive || runGeneration != expectedGen) return
        val shouldRerun = pendingRerun
        pendingRerun = false
        teardownActiveEngine()

        val timeStr = SimpleDateFormat("HH:mm", Locale.getDefault()).format(Date())
        lastIdleStatusText = if (status == "ok" && summary.isNotBlank()) {
            "Auto-mirror active · $summary ($timeStr)"
        } else {
            "Auto-mirror active · Watching for updates ($timeStr)"
        }

        val nativeDelay = MirrorJobScheduler.computeEarliestDeadlineMs(applicationContext)
        val durableNextDelay = when {
            nextDelayMs != null && nextDelayMs > 0L && nativeDelay != null && nativeDelay > 0L ->
                minOf(nextDelayMs, nativeDelay)
            nextDelayMs != null && nextDelayMs > 0L -> nextDelayMs
            nativeDelay != null && nativeDelay > 0L -> nativeDelay
            else -> null
        }
        if (shouldRerun && !MainActivity.isInForeground) {
            MirrorJobScheduler.scheduleDelayed(applicationContext, IMMEDIATE_TRIGGER_DEBOUNCE_MS)
        } else if (durableNextDelay != null) {
            MirrorJobScheduler.scheduleDelayed(applicationContext, durableNextDelay)
        }

        if (!persistentMode || !MirrorJobScheduler.hasEnabledRules(applicationContext)) {
            stopServiceCompletely()
            return
        }

        updateNotification(lastIdleStatusText)
        if (shouldRerun && !MainActivity.isInForeground) {
            scheduleInServiceDelay(IMMEDIATE_TRIGGER_DEBOUNCE_MS)
        } else if (durableNextDelay != null) {
            scheduleInServiceDelay(durableNextDelay)
        }
    }

    private fun stopServiceCompletely() {
        mainHandler.removeCallbacks(delayedRunRunnable)
        scheduledDelayedAtMs = 0L
        pendingRerun = false
        teardownActiveEngine()
        isPersistentAlive = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } else {
            @Suppress("DEPRECATION")
            stopForeground(true)
        }
        stopSelf()
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(delayedRunRunnable)
        teardownActiveEngine()
        isPersistentAlive = false
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
