package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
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
import java.util.concurrent.Executors

/**
 * Short-lived foreground service that hosts a headless [FlutterEngine] running
 * `backgroundMirrorEntrypoint()` so due notification, widget, and layout rules
 * invoke `libod_bridge.so` (BLE + LAN) even when the UI is closed and the
 * screen is off.
 *
 * Lifecycle:
 * - Acquires a bounded [PowerManager.WakeLock] (max 90 seconds).
 * - Exposes `device_store`, `notification_mirror`, and `widget_mirror` channels
 *   plus a `bg_mirror` completion channel (`finishRun`).
 * - Destroys the headless engine, releases the wake lock, and stops itself as
 *   soon as Dart reports completion or the safety timeout fires.
 */
class MirrorBackgroundService : Service() {
    companion object {
        const val ACTION_RUN_PERIODIC = "org.opendisplay.studio.ACTION_BG_MIRROR_PERIODIC"
        const val ACTION_RUN_IMMEDIATE = "org.opendisplay.studio.ACTION_BG_MIRROR_IMMEDIATE"
        private const val CHANNEL_ID = "od_bg_mirror"
        private const val NOTIFICATION_ID = 0x4F4410
        private const val BG_CHANNEL = "org.opendisplay.studio/bg_mirror"
        private const val DEVICE_STORE_CHANNEL = "org.opendisplay.studio/device_store"
        private const val NOTIFICATION_MIRROR_CHANNEL = "org.opendisplay.studio/notification_mirror"
        private const val WIDGET_MIRROR_CHANNEL = "org.opendisplay.studio/widget_mirror"
        private const val DEVICE_STORE_KEY = "state_json"
        private const val SAFETY_TIMEOUT_MS = 85_000L
        private const val WAKELOCK_TIMEOUT_MS = 95_000L

        @Volatile
        var isRunning: Boolean = false
            private set
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var flutterEngine: FlutterEngine? = null
    private var widgetMirrorHost: AppWidgetMirrorHost? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null
    private var finished = false

    private val timeoutRunnable = Runnable {
        MirrorJobScheduler.recordStatus(
            applicationContext,
            "timeout",
            "Headless mirror run timed out after ${SAFETY_TIMEOUT_MS / 1000}s",
        )
        shutdownAndStop()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForegroundCompat()
        if (MainActivity.isInForeground) {
            // Avoid spawning a second FlutterEngine that would overwrite
            // od-bridge's process-global command/progress sinks while the UI is active.
            MirrorJobScheduler.recordStatus(
                applicationContext,
                "deferred",
                "Skipped headless run while app is in foreground",
            )
            shutdownAndStop()
            return START_NOT_STICKY
        }
        if (isRunning) {
            return START_NOT_STICKY
        }
        isRunning = true
        finished = false
        acquireWakeLock()
        MirrorJobScheduler.recordStatus(
            applicationContext,
            "running",
            if (intent?.action == ACTION_RUN_IMMEDIATE) "Running notification trigger" else "Running scheduled mirror",
        )
        mainHandler.postDelayed(timeoutRunnable, SAFETY_TIMEOUT_MS)

        try {
            launchHeadlessEngine()
        } catch (err: Exception) {
            MirrorJobScheduler.recordStatus(
                applicationContext,
                "error",
                err.message ?: "Failed to start headless Flutter engine",
            )
            shutdownAndStop()
        }
        return START_NOT_STICKY
    }

    private fun startForegroundCompat() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && nm != null) {
            val existing = nm.getNotificationChannel(CHANNEL_ID)
            if (existing == null) {
                val channel = NotificationChannel(
                    CHANNEL_ID,
                    "Background Mirror Updates",
                    NotificationManager.IMPORTANCE_LOW,
                ).apply {
                    description = "Quiet indicator while pushing auto-mirror updates to e-paper tags."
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
        val notification = builder
            .setContentTitle("OpenDisplay Studio")
            .setContentText("Syncing auto-mirror rules to e-paper tags…")
            .setSmallIcon(R.drawable.ic_quick_send)
            .setOngoing(true)
            .build()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            try {
                startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE or
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
                )
            } catch (_: Exception) {
                startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
                )
            }
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun launchHeadlessEngine() {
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
                    MirrorJobScheduler.recordStatus(applicationContext, status, summary)
                    result.success(true)
                    mainHandler.post { shutdownAndStop() }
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
                                    if (!finished) result.success(png)
                                }
                            } catch (err: Exception) {
                                mainHandler.post {
                                    if (!finished) result.error("snapshot_failed", err.message, null)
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

    private fun shutdownAndStop() {
        if (finished) return
        finished = true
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
        isRunning = false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } else {
            @Suppress("DEPRECATION")
            stopForeground(true)
        }
        stopSelf()
    }

    override fun onDestroy() {
        shutdownAndStop()
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
