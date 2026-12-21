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
import io.flutter.plugin.common.MethodChannel
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors

/**
 * Process-local coalescing bridge (`M4`) delivering work-available hints from
 * background Android services ([OpenDisplayCompanionService] and
 * [MirrorBackgroundService]) directly to the attached foreground Studio engine.
 *
 * The durable [MirrorDemandInbox] remains authoritative; this bridge only
 * nudges the foreground scheduler to import and evaluate pending work promptly.
 */
internal object ForegroundWorkBridge {
    private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
    private val lock = Any()
    private var listener: (() -> Unit)? = null
    private var pendingSignal = false
    private var deliveryScheduled = false
    private var poster: (Runnable) -> Unit = { mainHandler.post(it) }

    fun attach(onWorkAvailable: () -> Unit) {
        val schedule = synchronized(lock) {
            listener = onWorkAvailable
            if (pendingSignal && !deliveryScheduled) {
                deliveryScheduled = true
                true
            } else {
                false
            }
        }
        if (schedule) {
            postDelivery()
        }
    }

    fun detach(onWorkAvailable: () -> Unit) {
        synchronized(lock) {
            if (listener === onWorkAvailable) {
                listener = null
            }
        }
    }

    fun notifyWorkAvailable() {
        val schedule = synchronized(lock) {
            pendingSignal = true
            if (listener != null && !deliveryScheduled) {
                deliveryScheduled = true
                true
            } else {
                false
            }
        }
        if (schedule) {
            postDelivery()
        }
    }

    private fun postDelivery() {
        val dispatch = synchronized(lock) { poster }
        dispatch(
            Runnable {
                val target = synchronized(lock) {
                    deliveryScheduled = false
                    val l = listener
                    if (l == null || !pendingSignal) {
                        // Keep pendingSignal intact until a live listener actually receives it (`M4`).
                        null
                    } else {
                        pendingSignal = false
                        l
                    }
                }
                target?.invoke()
            },
        )
    }

    internal fun setPosterForTests(testPoster: (Runnable) -> Unit) {
        synchronized(lock) {
            poster = testPoster
        }
    }

    internal fun resetForTests() {
        synchronized(lock) {
            listener = null
            pendingSignal = false
            deliveryScheduled = false
            poster = { mainHandler.post(it) }
        }
    }
}

/**
 * Pure, JVM-testable lifecycle transition policy for [MirrorBackgroundService]
 * (`M4` / `OD-146` / `OD-142`): ensures an active headless send is never
 * destroyed mid-transfer when Studio opens in foreground and another trigger
 * arrives, while preserving rule revocation and clean handoff on completion.
 */
internal enum class HeadlessTriggerDecision {
    STOP_REVOKED,
    COALESCE_ACTIVE_RUN,
    DEFER_TO_FOREGROUND_AND_STOP,
    DEFER_TO_FOREGROUND_KEEP_PERSISTENT,
    START_RUN,
}

internal enum class HeadlessCompletionDecision {
    HANDOFF_TO_FOREGROUND_AND_STOP,
    HANDOFF_TO_FOREGROUND_KEEP_PERSISTENT,
    SCHEDULE_RERUN_AND_KEEP_PERSISTENT,
    SCHEDULE_RERUN_AND_STOP,
    IDLE_KEEP_PERSISTENT,
    IDLE_STOP,
}

internal object HeadlessRunLifecyclePolicy {
    fun onTrigger(
        hasEnabledRules: Boolean,
        runActive: Boolean,
        isInForeground: Boolean,
        persistentMode: Boolean,
    ): HeadlessTriggerDecision {
        if (!hasEnabledRules) return HeadlessTriggerDecision.STOP_REVOKED
        if (runActive) return HeadlessTriggerDecision.COALESCE_ACTIVE_RUN
        if (isInForeground) {
            return if (persistentMode) {
                HeadlessTriggerDecision.DEFER_TO_FOREGROUND_KEEP_PERSISTENT
            } else {
                HeadlessTriggerDecision.DEFER_TO_FOREGROUND_AND_STOP
            }
        }
        return HeadlessTriggerDecision.START_RUN
    }

    fun onRunCompleted(
        pendingRerun: Boolean,
        isInForeground: Boolean,
        keepPersistent: Boolean,
    ): HeadlessCompletionDecision {
        if (pendingRerun && isInForeground) {
            return if (keepPersistent) {
                HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_KEEP_PERSISTENT
            } else {
                HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_AND_STOP
            }
        }
        if (pendingRerun) {
            return if (keepPersistent) {
                HeadlessCompletionDecision.SCHEDULE_RERUN_AND_KEEP_PERSISTENT
            } else {
                HeadlessCompletionDecision.SCHEDULE_RERUN_AND_STOP
            }
        }
        return if (keepPersistent) {
            HeadlessCompletionDecision.IDLE_KEEP_PERSISTENT
        } else {
            HeadlessCompletionDecision.IDLE_STOP
        }
    }
}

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
         * Returns `true` when persistent `connectedDevice` FGS standby is
         * required: at least one rule is enabled, `BLUETOOTH_CONNECT` is
         * granted, and at least one enabled target does NOT have confirmed
         * `CompanionDeviceManager` presence observation (`OD-142` / `M2` —
         * e.g. LAN tags, unassociated BLE tags, or associated BLE tags whose
         * presence observer registration failed).
         */
        internal fun needsPersistentStandby(context: Context): Boolean {
            val appCtx = context.applicationContext
            val wake = MirrorWakePlanReader.read(appCtx)
            val enabledTargetKeys = if (wake is WakePlanReadResult.Valid) {
                wake.plan.enabledTargetKeys
            } else {
                null
            }
            return CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = MirrorJobScheduler.hasEnabledRules(appCtx),
                hasBluetoothConnectPermission = hasBluetoothConnectPermission(appCtx),
                enabledTargetKeys = enabledTargetKeys,
                associatedMacs = CompanionDeviceBridge.getAssociatedAddresses(appCtx),
                registerObserver = { mac -> CompanionDeviceBridge.startObservingPresence(appCtx, mac) },
            )
        }

        /**
         * Ensures the persistent standby foreground service is running iff
         * [needsPersistentStandby] is `true`, while ensuring CDM presence
         * observation stays active for all associated BLE tags (`OD-142`).
         */
        fun syncPersistent(context: Context): Boolean {
            val appCtx = context.applicationContext
            if (!needsPersistentStandby(appCtx)) {
                // Never kill an actively running short-lived headless transfer (`OD-142`):
                // `finishActiveRun` will stop the service cleanly once the run completes.
                if (isPersistentAlive && !isRunning) {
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
    private var bgChannel: MethodChannel? = null
    private var channelRegistration: StudioChannelRegistration? = null
    private var widgetMirrorHost: AppWidgetMirrorHost? = null
    private var wakeLock: PowerManager.WakeLock? = null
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
        val canUseConnectedDevice = rulesEnabled && hasBluetoothConnectPermission(applicationContext)
        val shouldPersist = needsPersistentStandby(applicationContext)
        persistentMode = shouldPersist

        val action = intent?.action ?: ACTION_ENSURE_PERSISTENT
        val initialText = if (runActive) {
            "Syncing auto-mirror rules to e-paper tags…"
        } else {
            lastIdleStatusText
        }
        if (!startForegroundCompat(initialText, useConnectedDeviceOnly = canUseConnectedDevice)) {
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

        if (!persistentMode && action == ACTION_ENSURE_PERSISTENT && !runActive) {
            // Never leave an idle dataSync fallback service running, while
            // protecting an already-active headless transfer (`M4`).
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
        when (
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = MirrorJobScheduler.hasEnabledRules(applicationContext),
                runActive = runActive,
                isInForeground = MainActivity.isInForeground,
                persistentMode = persistentMode,
            )
        ) {
            HeadlessTriggerDecision.STOP_REVOKED -> {
                stopServiceCompletely()
                return
            }
            HeadlessTriggerDecision.COALESCE_ACTIVE_RUN -> {
                pendingRerun = true
                return
            }
            HeadlessTriggerDecision.DEFER_TO_FOREGROUND_AND_STOP -> {
                MirrorJobScheduler.recordStatus(
                    applicationContext,
                    "deferred",
                    "Skipped headless run while app is in foreground",
                )
                stopServiceCompletely()
                return
            }
            HeadlessTriggerDecision.DEFER_TO_FOREGROUND_KEEP_PERSISTENT -> {
                MirrorJobScheduler.recordStatus(
                    applicationContext,
                    "deferred",
                    "Skipped headless run while app is in foreground",
                )
                return
            }
            HeadlessTriggerDecision.START_RUN -> Unit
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

        bgChannel = MethodChannel(messenger, BG_CHANNEL).also { ch ->
            ch.setMethodCallHandler { call, result ->
                when (call.method) {
                    "finishRun" -> {
                        if (!runActive || runGeneration != myGen) {
                            result.success(false)
                            return@setMethodCallHandler
                        }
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
        }

        channelRegistration = StudioPlatformChannels.attach(
            context = applicationContext,
            messenger = messenger,
            capabilities = StudioChannelCapabilities.HEADLESS,
            widgetMirrorHost = host,
            mainHandler = mainHandler,
            ioExecutor = ioExecutor,
            multicastTag = "od_bg_mdns",
            ownWidgetHostLifecycle = true,
            isOwnerAlive = { runActive && runGeneration == myGen },
        )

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

    private fun teardownActiveEngine() {
        mainHandler.removeCallbacks(timeoutRunnable)
        runActive = false
        isRunning = false
        try {
            bgChannel?.setMethodCallHandler(null)
        } catch (_: Exception) {
        }
        bgChannel = null
        // Invalidate and close channel registration BEFORE destroying the engine
        // so late async replies are fenced and multicast + widget listening are
        // released exactly once.
        val reg = channelRegistration
        channelRegistration = null
        if (reg != null) {
            reg.close()
        } else {
            try {
                widgetMirrorHost?.stopListening()
            } catch (_: Exception) {
            }
        }
        widgetMirrorHost = null
        try {
            flutterEngine?.destroy()
        } catch (_: Exception) {
        }
        flutterEngine = null
        releaseWakeLock()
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

        // Single projection authority (`OD-146`): reconcile strictly from Rust's
        // committed WakeupPlan + unimported MirrorDemandInbox (no competing
        // Dart-vs-native delay merge).
        MirrorWakePlanReader.invalidateCache()
        val durableNextDelay = MirrorJobScheduler.computeEarliestDeadlineMs(applicationContext)
        val keepPersistent = persistentMode && needsPersistentStandby(applicationContext)
        val completion = HeadlessRunLifecyclePolicy.onRunCompleted(
            pendingRerun = shouldRerun,
            isInForeground = MainActivity.isInForeground,
            keepPersistent = keepPersistent,
        )
        when (completion) {
            HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_AND_STOP -> {
                if (durableNextDelay != null) {
                    MirrorJobScheduler.scheduleDelayed(applicationContext, durableNextDelay)
                }
                ForegroundWorkBridge.notifyWorkAvailable()
                stopServiceCompletely()
                return
            }
            HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_KEEP_PERSISTENT -> {
                if (durableNextDelay != null) {
                    MirrorJobScheduler.scheduleDelayed(applicationContext, durableNextDelay)
                }
                ForegroundWorkBridge.notifyWorkAvailable()
                updateNotification(lastIdleStatusText)
                if (durableNextDelay != null) {
                    scheduleInServiceDelay(durableNextDelay)
                }
            }
            HeadlessCompletionDecision.SCHEDULE_RERUN_AND_STOP -> {
                MirrorJobScheduler.scheduleDelayed(applicationContext, IMMEDIATE_TRIGGER_DEBOUNCE_MS)
                stopServiceCompletely()
                return
            }
            HeadlessCompletionDecision.SCHEDULE_RERUN_AND_KEEP_PERSISTENT -> {
                MirrorJobScheduler.scheduleDelayed(applicationContext, IMMEDIATE_TRIGGER_DEBOUNCE_MS)
                updateNotification(lastIdleStatusText)
                scheduleInServiceDelay(IMMEDIATE_TRIGGER_DEBOUNCE_MS)
            }
            HeadlessCompletionDecision.IDLE_STOP -> {
                if (durableNextDelay != null) {
                    MirrorJobScheduler.scheduleDelayed(applicationContext, durableNextDelay)
                }
                stopServiceCompletely()
                return
            }
            HeadlessCompletionDecision.IDLE_KEEP_PERSISTENT -> {
                if (durableNextDelay != null) {
                    MirrorJobScheduler.scheduleDelayed(applicationContext, durableNextDelay)
                }
                updateNotification(lastIdleStatusText)
                if (durableNextDelay != null) {
                    scheduleInServiceDelay(durableNextDelay)
                }
            }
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
