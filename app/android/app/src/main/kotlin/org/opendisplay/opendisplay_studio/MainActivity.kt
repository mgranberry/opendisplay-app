package org.opendisplay.opendisplay_studio

import android.app.Activity
import android.appwidget.AppWidgetManager
import android.content.ComponentName
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.provider.Settings
import android.service.quicksettings.TileService
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.EventChannel
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.io.IOException
import java.util.UUID
import java.util.concurrent.Executors

class MainActivity : FlutterActivity() {
    companion object {
        @Volatile
        var isInForeground: Boolean = false
            private set

        private const val INTAKE_METHOD_CHANNEL = "org.opendisplay.studio/image_intake"
        private const val INTAKE_EVENT_CHANNEL = "org.opendisplay.studio/image_intake_events"
        private const val DEVICE_STORE_CHANNEL = "org.opendisplay.studio/device_store"
        private const val DEVICE_STORE_PREFS = "opendisplay_studio_devices"
        private const val DEVICE_STORE_KEY = "state_json"
        private const val MIRROR_RULES_KEY = "mirror_rules_json"
        private const val QUICK_SEND_METHOD_CHANNEL = "org.opendisplay.studio/quick_send"
        private const val QUICK_SEND_EVENT_CHANNEL = "org.opendisplay.studio/quick_send_events"
        private const val NOTIFICATION_MIRROR_METHOD_CHANNEL =
            "org.opendisplay.studio/notification_mirror"
        private const val NOTIFICATION_MIRROR_EVENT_CHANNEL =
            "org.opendisplay.studio/notification_mirror_events"
        private const val WIDGET_MIRROR_METHOD_CHANNEL =
            "org.opendisplay.studio/widget_mirror"
        private const val REQ_PICK_SINGLE = 4101
        private const val REQ_PICK_MULTIPLE = 4102
        private const val REQ_PICK_WIDGET = 4201
        private const val REQ_BIND_WIDGET = 4202
        private const val REQ_CONFIGURE_WIDGET = 4203
        private const val MAX_IMAGE_BYTES = 32L * 1024L * 1024L
    }

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    private var eventSink: EventChannel.EventSink? = null
    private var pendingPickerResult: MethodChannel.Result? = null
    private var pendingPickerSource: String = "localPicker"
    private var pendingPickerRetention: String = "transient"
    private var pendingInitialBatch: Map<String, Any?>? = null
    private var pendingEventBatch: Map<String, Any?>? = null
    private var quickSendEventSink: EventChannel.EventSink? = null
    private var pendingQuickSend: Boolean = false
    private var notificationEventSink: EventChannel.EventSink? = null
    private var lastNotificationSeq: Long = -1L
    private val notificationListener: (Long, List<Map<String, Any?>>) -> Unit = { version, snapshot ->
        mainHandler.post {
            if (version >= lastNotificationSeq) {
                lastNotificationSeq = version
                notificationEventSink?.success(snapshot)
            }
        }
    }
    private lateinit var widgetMirrorHost: AppWidgetMirrorHost
    private var pendingWidgetResult: MethodChannel.Result? = null
    private var pendingWidgetId: Int = AppWidgetManager.INVALID_APPWIDGET_ID

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        widgetMirrorHost = AppWidgetMirrorHost(this)
        if (savedInstanceState == null) {
            if (intent?.action == QuickSendTileService.ACTION_QUICK_SEND) {
                pendingQuickSend = true
                intent?.action = Intent.ACTION_MAIN
            }
            extractSharedUris(intent)?.let { (source, uris) ->
                pendingInitialBatch = mapOf(
                    "source" to source,
                    "retention" to "transient",
                    "uris" to uris,
                )
                intent?.action = Intent.ACTION_MAIN
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        if (intent.action == QuickSendTileService.ACTION_QUICK_SEND) {
            val sink = quickSendEventSink
            if (sink != null) {
                sink.success(true)
            } else {
                pendingQuickSend = true
            }
            intent.action = Intent.ACTION_MAIN
        }
        extractSharedUris(intent)?.let { (source, uris) ->
            intent.action = Intent.ACTION_MAIN
            materializeBatchAsync(source, "transient", uris) { batch ->
                val sink = eventSink
                if (sink != null) {
                    sink.success(batch)
                } else {
                    pendingEventBatch = batch
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        isInForeground = true
        if (::widgetMirrorHost.isInitialized) {
            widgetMirrorHost.startListening()
        }
    }

    override fun onStop() {
        isInForeground = false
        if (::widgetMirrorHost.isInitialized) {
            widgetMirrorHost.stopListening()
        }
        val nextDelay = MirrorJobScheduler.computeEarliestDeadlineMs(applicationContext)
        if (nextDelay != null) {
            MirrorBackgroundService.triggerDelayed(applicationContext, nextDelay)
        }
        super.onStop()
    }

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)

        EventChannel(flutterEngine.dartExecutor.binaryMessenger, INTAKE_EVENT_CHANNEL)
            .setStreamHandler(object : EventChannel.StreamHandler {
                override fun onListen(arguments: Any?, events: EventChannel.EventSink?) {
                    eventSink = events
                    val buffered = pendingEventBatch
                    if (events != null && buffered != null) {
                        pendingEventBatch = null
                        events.success(buffered)
                    }
                }

                override fun onCancel(arguments: Any?) {
                    eventSink = null
                }
            })

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, INTAKE_METHOD_CHANNEL)
            .setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "pickVisualMedia" -> {
                        val allowMultiple = call.argument<Boolean>("allowMultiple") ?: false
                        val maxItems = call.argument<Int>("maxItems") ?: 10
                        val retention = call.argument<String>("retention") ?: "transient"
                        launchPhotoPicker(allowMultiple, maxItems, retention, result)
                    }

                    "getInitialSharedBatch" -> {
                        val initial = pendingInitialBatch
                        pendingInitialBatch = null
                        if (initial == null) {
                            result.success(null)
                        } else {
                            @Suppress("UNCHECKED_CAST")
                            val uris = initial["uris"] as? List<Uri> ?: emptyList()
                            val source = initial["source"] as? String ?: "singleShare"
                            val retention = initial["retention"] as? String ?: "transient"
                            materializeBatchAsync(source, retention, uris) { batch ->
                                result.success(batch)
                            }
                        }
                    }

                    "clearTransientIntakeCache" -> {
                        ioExecutor.execute {
                            File(cacheDir, "od_intake").deleteRecursively()
                            mainHandler.post { result.success(null) }
                        }
                    }

                    else -> result.notImplemented()
                }
            }

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, DEVICE_STORE_CHANNEL)
            .setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                val prefs = getSharedPreferences(DEVICE_STORE_PREFS, MODE_PRIVATE)
                when (call.method) {
                    "load" -> result.success(prefs.getString(DEVICE_STORE_KEY, null))
                    "save" -> {
                        val json = call.argument<String>("json")
                        prefs.edit().putString(DEVICE_STORE_KEY, json).apply()
                        result.success(true)
                    }
                    "loadMirrorRules" -> result.success(prefs.getString(MIRROR_RULES_KEY, null))
                    "saveMirrorRules" -> {
                        val json = call.argument<String>("json")
                        prefs.edit().putString(MIRROR_RULES_KEY, json).apply()
                        MirrorJobScheduler.syncPeriodic(applicationContext)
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
                        val json = call.argument<String>("json")
                        prefs.edit()
                            .putString(MirrorJobScheduler.KEY_MIRROR_POLICY, json)
                            .apply()
                        result.success(true)
                    }
                    "loadWidgetLayouts" -> result.success(
                        prefs.getString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, null),
                    )
                    "saveWidgetLayouts" -> {
                        val json = call.argument<String>("json")
                        prefs.edit()
                            .putString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, json)
                            .apply()
                        result.success(true)
                    }
                    "syncBackgroundMirror" -> {
                        val intervalSeconds = call.argument<Int>("intervalSeconds") ?: 900
                        result.success(
                            MirrorJobScheduler.syncPeriodic(applicationContext, intervalSeconds),
                        )
                    }
                    "triggerBackgroundMirrorNow" -> {
                        result.success(
                            MirrorJobScheduler.scheduleImmediate(applicationContext, force = true),
                        )
                    }
                    "getBackgroundMirrorStatus" -> {
                        result.success(MirrorJobScheduler.getStatus(applicationContext))
                    }
                    "acquireMulticastLock" -> {
                        result.success(acquireMulticastLock())
                    }
                    "releaseMulticastLock" -> {
                        releaseMulticastLock()
                        result.success(true)
                    }
                    else -> result.notImplemented()
                }
            }

        EventChannel(flutterEngine.dartExecutor.binaryMessenger, QUICK_SEND_EVENT_CHANNEL)
            .setStreamHandler(object : EventChannel.StreamHandler {
                override fun onListen(arguments: Any?, events: EventChannel.EventSink?) {
                    quickSendEventSink = events
                    if (pendingQuickSend && events != null) {
                        pendingQuickSend = false
                        events.success(true)
                    }
                }

                override fun onCancel(arguments: Any?) {
                    quickSendEventSink = null
                }
            })

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, QUICK_SEND_METHOD_CHANNEL)
            .setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "consumePendingQuickSend" -> {
                        val pending = pendingQuickSend
                        pendingQuickSend = false
                        result.success(pending)
                    }
                    "updateTileState" -> {
                        val targetName = call.argument<String>("targetName")
                        val state = call.argument<String>("state") ?: "idle"
                        getSharedPreferences(DEVICE_STORE_PREFS, MODE_PRIVATE)
                            .edit()
                            .putString(QuickSendTileService.KEY_TARGET_NAME, targetName)
                            .putString(QuickSendTileService.KEY_STATE, state)
                            .apply()
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
                            TileService.requestListeningState(
                                this,
                                ComponentName(this, QuickSendTileService::class.java),
                            )
                        }
                        OpenDisplayWidgetProvider.updateAll(this)
                        result.success(true)
                    }
                    else -> result.notImplemented()
                }
            }

        EventChannel(flutterEngine.dartExecutor.binaryMessenger, NOTIFICATION_MIRROR_EVENT_CHANNEL)
            .setStreamHandler(object : EventChannel.StreamHandler {
                override fun onListen(arguments: Any?, events: EventChannel.EventSink?) {
                    NotificationMirrorService.removeListener(notificationListener)
                    notificationEventSink = events
                    NotificationMirrorService.addListener(notificationListener)
                    events?.success(NotificationMirrorService.getCaptured())
                }

                override fun onCancel(arguments: Any?) {
                    NotificationMirrorService.removeListener(notificationListener)
                    notificationEventSink = null
                }
            })

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, NOTIFICATION_MIRROR_METHOD_CHANNEL)
            .setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "isAccessEnabled" -> {
                        result.success(NotificationMirrorService.isAccessEnabled(this))
                    }
                    "openAccessSettings" -> {
                        try {
                            startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
                            result.success(true)
                        } catch (err: Exception) {
                            result.error("settings_failed", err.message, null)
                        }
                    }
                    "getCapturedNotifications" -> {
                        result.success(NotificationMirrorService.getCaptured())
                    }
                    "getNotificationAssets" -> {
                        val key = call.argument<String>("key")
                            ?: return@setMethodCallHandler result.error("bad_args", "Missing notification key", null)
                        result.success(NotificationMirrorService.getAssets(key))
                    }
                    "clearNotifications" -> {
                        NotificationMirrorService.clearCaptured()
                        result.success(true)
                    }
                    else -> result.notImplemented()
                }
            }

        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, WIDGET_MIRROR_METHOD_CHANNEL)
            .setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "listInstalledWidgets" -> {
                        ioExecutor.execute {
                            try {
                                val list = widgetMirrorHost.listInstalledWidgets()
                                mainHandler.post {
                                    if (!isDestroyed && !isFinishing) {
                                        result.success(list)
                                    }
                                }
                            } catch (err: Exception) {
                                mainHandler.post {
                                    if (!isDestroyed && !isFinishing) {
                                        result.error("list_failed", err.message ?: "Unable to list widgets", null)
                                    }
                                }
                            }
                        }
                    }
                    "getBoundWidgets" -> {
                        result.success(widgetMirrorHost.getBoundWidgets())
                    }
                    "pickAndBindWidget" -> {
                        val providerStr = call.argument<String>("provider")
                        launchWidgetPickOrBind(providerStr, result)
                    }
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
                                widgetMirrorHost.renderSnapshotBitmap(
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
                                    val png = widgetMirrorHost.encodeAndRecyclePng(bitmap)
                                    mainHandler.post {
                                        if (!isDestroyed && !isFinishing) {
                                            result.success(png)
                                        }
                                    }
                                } catch (err: Exception) {
                                    mainHandler.post {
                                        if (!isDestroyed && !isFinishing) {
                                            result.error("snapshot_failed", err.message, null)
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "removeWidget" -> {
                        val appWidgetId = call.argument<Int>("appWidgetId")
                            ?: return@setMethodCallHandler result.error("bad_args", "Missing appWidgetId", null)
                        widgetMirrorHost.deleteWidgetId(appWidgetId)
                        result.success(true)
                    }
                    else -> result.notImplemented()
                }
            }
    }

    private fun launchWidgetPickOrBind(providerStr: String?, result: MethodChannel.Result) {
        if (pendingWidgetResult != null) {
            result.error("widget_picker_busy", "Another widget picker request is active", null)
            return
        }
        val appWidgetId = widgetMirrorHost.allocateWidgetId()
        pendingWidgetId = appWidgetId
        pendingWidgetResult = result

        if (!providerStr.isNullOrBlank()) {
            val cn = ComponentName.unflattenFromString(providerStr)
            if (cn == null) {
                finishPendingWidgetError(appWidgetId, "bad_provider", "Invalid widget provider: $providerStr")
                return
            }
            if (widgetMirrorHost.bindProviderIfAllowed(appWidgetId, cn)) {
                maybeConfigureWidget(appWidgetId)
            } else {
                val bindIntent = Intent(AppWidgetManager.ACTION_APPWIDGET_BIND).apply {
                    putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, appWidgetId)
                    putExtra(AppWidgetManager.EXTRA_APPWIDGET_PROVIDER, cn)
                }
                try {
                    startActivityForResult(bindIntent, REQ_BIND_WIDGET)
                } catch (err: Exception) {
                    finishPendingWidgetError(appWidgetId, "bind_failed", err.message ?: "Failed to bind widget")
                }
            }
            return
        }

        val pickIntent = Intent(AppWidgetManager.ACTION_APPWIDGET_PICK).apply {
            putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, appWidgetId)
        }
        try {
            startActivityForResult(pickIntent, REQ_PICK_WIDGET)
        } catch (err: Exception) {
            finishPendingWidgetError(appWidgetId, "pick_failed", err.message ?: "Failed to open widget picker")
        }
    }

    private fun maybeConfigureWidget(appWidgetId: Int) {
        val info = widgetMirrorHost.getProviderInfo(appWidgetId)
        if (info?.configure != null) {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    widgetMirrorHost.widgetHost.startAppWidgetConfigureActivityForResult(
                        this,
                        appWidgetId,
                        0,
                        REQ_CONFIGURE_WIDGET,
                        null,
                    )
                } else {
                    val cfgIntent = Intent(AppWidgetManager.ACTION_APPWIDGET_CONFIGURE).apply {
                        component = info.configure
                        putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, appWidgetId)
                    }
                    startActivityForResult(cfgIntent, REQ_CONFIGURE_WIDGET)
                }
                return
            } catch (err: Exception) {
                // Finding #4: mandatory configuration launch failure must NOT
                // silently save an unconfigured/unusable widget binding.
                finishPendingWidgetError(
                    appWidgetId,
                    "configure_failed",
                    err.message ?: "Failed to launch widget configuration",
                )
                return
            }
        }
        finishPendingWidgetSuccess(appWidgetId)
    }

    private fun finishPendingWidgetSuccess(appWidgetId: Int) {
        widgetMirrorHost.recordBoundWidget(appWidgetId)
        val info = widgetMirrorHost.getProviderInfo(appWidgetId)
        val callback = pendingWidgetResult
        pendingWidgetResult = null
        pendingWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID
        if (info == null) {
            widgetMirrorHost.deleteWidgetId(appWidgetId)
            callback?.success(null)
            return
        }
        callback?.success(
            mapOf(
                "appWidgetId" to appWidgetId,
                "label" to info.loadLabel(packageManager),
                "provider" to info.provider.flattenToString(),
                "packageName" to info.provider.packageName,
            ),
        )
    }

    private fun finishPendingWidgetError(appWidgetId: Int, code: String, message: String) {
        if (pendingWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID) {
            widgetMirrorHost.deleteWidgetId(pendingWidgetId)
        }
        if (appWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID && appWidgetId != pendingWidgetId) {
            widgetMirrorHost.deleteWidgetId(appWidgetId)
        }
        val callback = pendingWidgetResult
        pendingWidgetResult = null
        pendingWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID
        callback?.error(code, message, null)
    }

    private fun cancelPendingWidget(appWidgetId: Int) {
        if (pendingWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID) {
            widgetMirrorHost.deleteWidgetId(pendingWidgetId)
        }
        if (appWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID && appWidgetId != pendingWidgetId) {
            widgetMirrorHost.deleteWidgetId(appWidgetId)
        }
        val callback = pendingWidgetResult
        pendingWidgetResult = null
        pendingWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID
        callback?.success(null)
    }

    private fun launchPhotoPicker(
        allowMultiple: Boolean,
        maxItems: Int,
        retention: String,
        result: MethodChannel.Result,
    ) {
        if (pendingPickerResult != null) {
            result.error("picker_busy", "Another photo picker request is active", null)
            return
        }
        pendingPickerResult = result
        pendingPickerSource = "cloudPicker"
        pendingPickerRetention = retention

        val intent = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            Intent(MediaStore.ACTION_PICK_IMAGES).apply {
                type = "image/*"
                if (allowMultiple) {
                    putExtra(
                        MediaStore.EXTRA_PICK_IMAGES_MAX,
                        maxItems.coerceIn(2, MediaStore.getPickImagesMaxLimit()),
                    )
                }
            }
        } else {
            Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "image/*"
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, allowMultiple)
            }
        }

        val reqCode = if (allowMultiple) REQ_PICK_MULTIPLE else REQ_PICK_SINGLE
        try {
            startActivityForResult(intent, reqCode)
        } catch (err: Exception) {
            pendingPickerResult = null
            result.error("picker_launch_failed", err.message, null)
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQ_PICK_WIDGET || requestCode == REQ_BIND_WIDGET) {
            val activeId = pendingWidgetId
            if (pendingWidgetResult == null || activeId == AppWidgetManager.INVALID_APPWIDGET_ID) {
                return
            }
            val returnedId = data?.getIntExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, activeId) ?: activeId
            if (resultCode == Activity.RESULT_OK && returnedId == activeId) {
                maybeConfigureWidget(activeId)
            } else {
                cancelPendingWidget(activeId)
            }
            return
        }
        if (requestCode == REQ_CONFIGURE_WIDGET) {
            val activeId = pendingWidgetId
            if (pendingWidgetResult == null || activeId == AppWidgetManager.INVALID_APPWIDGET_ID) {
                return
            }
            val returnedId = data?.getIntExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, activeId) ?: activeId
            if (resultCode == Activity.RESULT_OK && returnedId == activeId) {
                finishPendingWidgetSuccess(activeId)
            } else {
                cancelPendingWidget(activeId)
            }
            return
        }
        if (requestCode == REQ_PICK_SINGLE || requestCode == REQ_PICK_MULTIPLE) {
            val callback = pendingPickerResult
            pendingPickerResult = null
            if (callback == null) return

            if (resultCode != Activity.RESULT_OK || data == null) {
                callback.success(null)
                return
            }

            val uris = collectUrisFromIntent(data)
            val retention = pendingPickerRetention
            val source = pendingPickerSource
            if (retention == "playlist") {
                val flags = data.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION
                if ((data.flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION) != 0 && flags != 0) {
                    for (uri in uris) {
                        try {
                            contentResolver.takePersistableUriPermission(uri, flags)
                        } catch (_: SecurityException) {
                            // Local cached copy in filesDir/od_playlists still succeeds.
                        }
                    }
                }
            }

            materializeBatchAsync(source, retention, uris) { batch ->
                callback.success(batch)
            }
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    private fun extractSharedUris(intent: Intent?): Pair<String, List<Uri>>? {
        if (intent == null) return null
        return when (intent.action) {
            Intent.ACTION_SEND -> {
                val uri = getParcelableExtraCompat(intent, Intent.EXTRA_STREAM) ?: return null
                "singleShare" to listOf(uri)
            }

            Intent.ACTION_SEND_MULTIPLE -> {
                val uris = getParcelableArrayListCompat(intent, Intent.EXTRA_STREAM) ?: return null
                if (uris.isEmpty()) null else "multipleShare" to uris
            }

            else -> null
        }
    }

    private fun collectUrisFromIntent(data: Intent): List<Uri> {
        val out = ArrayList<Uri>()
        val clip = data.clipData
        if (clip != null) {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i).uri?.let { out.add(it) }
            }
        }
        if (out.isEmpty()) {
            data.data?.let { out.add(it) }
        }
        return out
    }

    private fun materializeBatchAsync(
        source: String,
        retention: String,
        uris: List<Uri>,
        onDone: (Map<String, Any?>) -> Unit,
    ) {
        ioExecutor.execute {
            val baseDir = if (retention == "playlist") {
                File(filesDir, "od_playlists").apply { mkdirs() }
            } else {
                val root = File(cacheDir, "od_intake").apply { mkdirs() }
                val cutoff = System.currentTimeMillis() - 60_000L
                root.listFiles()?.forEach { child ->
                    if (child.lastModified() < cutoff) {
                        child.deleteRecursively()
                    }
                }
                File(root, UUID.randomUUID().toString()).apply { mkdirs() }
            }

            val items = ArrayList<Map<String, Any?>>(uris.size)
            for ((index, uri) in uris.withIndex()) {
                items.add(materializeOne(uri, index, source, retention, baseDir))
            }
            val payload = mapOf(
                "source" to source,
                "retention" to retention,
                "items" to items,
            )
            mainHandler.post {
                if (!isDestroyed && !isFinishing) {
                    onDone(payload)
                }
            }
        }
    }

    private fun materializeOne(
        uri: Uri,
        orderIndex: Int,
        source: String,
        retention: String,
        baseDir: File,
    ): Map<String, Any?> {
        val id = UUID.randomUUID().toString()
        val mime = try {
            contentResolver.getType(uri)
        } catch (_: SecurityException) {
            null
        }
        if (mime != null && !mime.startsWith("image/")) {
            return errorItem(id, orderIndex, source, retention, mime, "unsupported_mime", "Unsupported MIME type: $mime")
        }

        val outFile = File(baseDir, "$id.img")
        return try {
            val stream = contentResolver.openInputStream(uri)
                ?: return errorItem(id, orderIndex, source, retention, mime, "materialization_failed", "Content stream unavailable")

            var totalBytes = 0L
            stream.use { input ->
                outFile.outputStream().use { output ->
                    val buf = ByteArray(16 * 1024)
                    while (true) {
                        val read = input.read(buf)
                        if (read < 0) break
                        totalBytes += read
                        if (totalBytes > MAX_IMAGE_BYTES) {
                            output.close()
                            outFile.delete()
                            return errorItem(
                                id,
                                orderIndex,
                                source,
                                retention,
                                mime,
                                "too_large",
                                "Image exceeds 32 MiB limit",
                            )
                        }
                        output.write(buf, 0, read)
                    }
                }
            }
            if (totalBytes == 0L) {
                outFile.delete()
                return errorItem(id, orderIndex, source, retention, mime, "empty_image", "Image file is empty")
            }

            mapOf(
                "id" to id,
                "orderIndex" to orderIndex,
                "source" to source,
                "retention" to retention,
                "mimeType" to (mime ?: "image/*"),
                "cachedPath" to outFile.absolutePath,
                "byteLength" to totalBytes,
                "errorCode" to null,
                "errorMessage" to null,
            )
        } catch (sec: SecurityException) {
            outFile.delete()
            errorItem(
                id,
                orderIndex,
                source,
                retention,
                mime,
                "permission_expired",
                sec.message ?: "Content URI permission expired",
            )
        } catch (io: IOException) {
            outFile.delete()
            errorItem(
                id,
                orderIndex,
                source,
                retention,
                mime,
                "materialization_failed",
                io.message ?: "Failed to read shared content",
            )
        }
    }

    private fun errorItem(
        id: String,
        orderIndex: Int,
        source: String,
        retention: String,
        mime: String?,
        code: String,
        message: String,
    ): Map<String, Any?> = mapOf(
        "id" to id,
        "orderIndex" to orderIndex,
        "source" to source,
        "retention" to retention,
        "mimeType" to mime,
        "cachedPath" to null,
        "byteLength" to 0L,
        "errorCode" to code,
        "errorMessage" to message,
    )

    @Suppress("DEPRECATION")
    private fun getParcelableExtraCompat(intent: Intent, key: String): Uri? {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(key, Uri::class.java)
        } else {
            intent.getParcelableExtra(key)
        }
    }

    @Suppress("DEPRECATION")
    private fun getParcelableArrayListCompat(intent: Intent, key: String): ArrayList<Uri>? {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableArrayListExtra(key, Uri::class.java)
        } else {
            intent.getParcelableArrayListExtra(key)
        }
    }

    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null

    private fun acquireMulticastLock(): Boolean {
        return try {
            val wm = applicationContext.getSystemService(WIFI_SERVICE) as? android.net.wifi.WifiManager
                ?: return false
            val lock = multicastLock ?: wm.createMulticastLock("od_mdns_discovery").also {
                it.setReferenceCounted(false)
                multicastLock = it
            }
            if (!lock.isHeld) {
                lock.acquire()
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun releaseMulticastLock() {
        try {
            multicastLock?.let { lock ->
                if (lock.isHeld) {
                    lock.release()
                }
            }
        } catch (_: Exception) {
        }
    }

    override fun onDestroy() {
        NotificationMirrorService.removeListener(notificationListener)
        notificationEventSink = null
        if (pendingWidgetId != AppWidgetManager.INVALID_APPWIDGET_ID) {
            widgetMirrorHost.deleteWidgetId(pendingWidgetId)
            pendingWidgetId = AppWidgetManager.INVALID_APPWIDGET_ID
        }
        pendingWidgetResult?.success(null)
        pendingWidgetResult = null
        releaseMulticastLock()
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
