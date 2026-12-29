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
        private const val DEVICE_STORE_PREFS = "opendisplay_studio_devices"
        private const val QUICK_SEND_METHOD_CHANNEL = "org.opendisplay.studio/quick_send"
        private const val QUICK_SEND_EVENT_CHANNEL = "org.opendisplay.studio/quick_send_events"
        private const val NOTIFICATION_MIRROR_EVENT_CHANNEL =
            "org.opendisplay.studio/notification_mirror_events"
        private const val MIRROR_WORK_EVENT_CHANNEL =
            "org.opendisplay.studio/mirror_work_events"
        private const val STATE_PENDING_WIDGET_ID = "od_pending_widget_id"
        private const val STATE_PENDING_WIDGET_STEP = "od_pending_widget_step"
        private const val REQ_PICK_SINGLE = 4101
        private const val REQ_PICK_MULTIPLE = 4102
        private const val REQ_PICK_WIDGET = 4201
        private const val REQ_BIND_WIDGET = 4202
        private const val REQ_CONFIGURE_WIDGET = 4203
        private const val MAX_IMAGE_BYTES = 32L * 1024L * 1024L
    }

    private val ioExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    private var channelRegistration: StudioChannelRegistration? = null
    private var intakeMethodChannel: MethodChannel? = null
    private var intakeEventChannel: EventChannel? = null
    private var quickSendMethodChannel: MethodChannel? = null
    private var quickSendEventChannel: EventChannel? = null
    private var intentPushMethodChannel: MethodChannel? = null
    private var companionMethodChannel: MethodChannel? = null
    private var previewSurfaceManager: PreviewSurfaceManager? = null
    private var notificationEventChannel: EventChannel? = null
    private var mirrorWorkEventChannel: EventChannel? = null
    private var mirrorWorkSink: EventChannel.EventSink? = null
    private val mirrorWorkListener: () -> Unit = {
        if (!isDestroyed && !isFinishing) {
            mirrorWorkSink?.success(true)
        }
    }
    private var widgetListening = false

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
    private val widgetMirrorHost: AppWidgetMirrorHost by lazy(LazyThreadSafetyMode.NONE) {
        AppWidgetMirrorHost(applicationContext)
    }
    private val widgetBindState = WidgetBindState(AppWidgetManager.INVALID_APPWIDGET_ID)

    override fun onCreate(savedInstanceState: Bundle?) {
        if (savedInstanceState != null) {
            val restoredId = savedInstanceState.getInt(
                STATE_PENDING_WIDGET_ID,
                AppWidgetManager.INVALID_APPWIDGET_ID,
            )
            val restoredStepName = savedInstanceState.getString(STATE_PENDING_WIDGET_STEP)
            val restoredStep = WidgetBindStep.entries.firstOrNull { it.name == restoredStepName }
                ?: WidgetBindStep.PICK
            widgetBindState.restorePending(restoredId, restoredStep)
        }
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) {
            if (intent?.action == QuickSendTileService.ACTION_QUICK_SEND) {
                pendingQuickSend = true
                intent?.action = Intent.ACTION_MAIN
            }
            if (isDirectIntentPushAction(intent?.action)) {
                val pushIntent = Intent(intent)
                intent?.action = Intent.ACTION_MAIN
                ioExecutor.execute {
                    IntentPushReceiver.handleIncomingIntent(applicationContext, pushIntent)
                }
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
        if (isDirectIntentPushAction(intent.action)) {
            val pushIntent = Intent(intent)
            intent.action = Intent.ACTION_MAIN
            ioExecutor.execute {
                IntentPushReceiver.handleIncomingIntent(applicationContext, pushIntent)
            }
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

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        val pendingId = widgetBindState.pendingWidgetId
        if (pendingId != AppWidgetManager.INVALID_APPWIDGET_ID) {
            outState.putInt(STATE_PENDING_WIDGET_ID, pendingId)
            outState.putString(STATE_PENDING_WIDGET_STEP, widgetBindState.pendingStep.name)
        }
    }

    override fun onStart() {
        super.onStart()
        isInForeground = true
        if (!widgetListening) {
            widgetListening = true
            widgetMirrorHost.startListening()
        }
    }

    override fun onStop() {
        isInForeground = false
        if (widgetListening) {
            widgetListening = false
            widgetMirrorHost.stopListening()
        }
        val nextDelay = MirrorJobScheduler.computeEarliestDeadlineMs(applicationContext)
        if (nextDelay != null) {
            MirrorBackgroundService.triggerDelayed(applicationContext, nextDelay)
        }
        super.onStop()
    }

    private fun detachChannels() {
        channelRegistration?.close()
        channelRegistration = null
        intakeMethodChannel?.setMethodCallHandler(null)
        intakeMethodChannel = null
        intakeEventChannel?.setStreamHandler(null)
        intakeEventChannel = null
        quickSendMethodChannel?.setMethodCallHandler(null)
        quickSendMethodChannel = null
        intentPushMethodChannel?.setMethodCallHandler(null)
        intentPushMethodChannel?.let { IntentPushQueue.detachChannel(it) }
        intentPushMethodChannel = null
        companionMethodChannel?.setMethodCallHandler(null)
        companionMethodChannel = null
        previewSurfaceManager?.disposeAll()
        previewSurfaceManager = null
        quickSendEventChannel?.setStreamHandler(null)
        quickSendEventChannel = null
        notificationEventChannel?.setStreamHandler(null)
        notificationEventChannel = null
        mirrorWorkEventChannel?.setStreamHandler(null)
        mirrorWorkEventChannel = null
        ForegroundWorkBridge.detach(mirrorWorkListener)
        mirrorWorkSink = null
        NotificationMirrorService.removeListener(notificationListener)
        notificationEventSink = null
        eventSink = null
        quickSendEventSink = null
        widgetBindState.onEngineDetached()
        pendingPickerResult = null
    }

    override fun cleanUpFlutterEngine(flutterEngine: FlutterEngine) {
        detachChannels()
        super.cleanUpFlutterEngine(flutterEngine)
    }

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        detachChannels()

        val messenger = flutterEngine.dartExecutor.binaryMessenger
        previewSurfaceManager = PreviewSurfaceManager(flutterEngine.renderer, messenger)

        intakeEventChannel = EventChannel(messenger, INTAKE_EVENT_CHANNEL).also { ch ->
            ch.setStreamHandler(object : EventChannel.StreamHandler {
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
        }

        intakeMethodChannel = MethodChannel(messenger, INTAKE_METHOD_CHANNEL).also { ch ->
            ch.setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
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
        }

        channelRegistration = StudioPlatformChannels.attach(
            context = applicationContext,
            messenger = messenger,
            capabilities = StudioChannelCapabilities.ACTIVITY,
            widgetMirrorHost = widgetMirrorHost,
            mainHandler = mainHandler,
            ioExecutor = ioExecutor,
            multicastTag = "od_mdns_discovery",
            ownWidgetHostLifecycle = false,
            isOwnerAlive = { !isDestroyed && !isFinishing },
            openAccessSettings = {
                startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
            },
            launchPickAndBindWidget = { providerStr, result ->
                launchWidgetPickOrBind(providerStr, result)
            },
        )

        companionMethodChannel = MethodChannel(
            messenger,
            "org.opendisplay.studio/companion_device",
        ).also { ch ->
            ch.setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "isSupported" -> result.success(CompanionDeviceBridge.isSupported(applicationContext))
                    "getAssociations" -> result.success(
                        CompanionDeviceBridge.getAssociatedAddresses(applicationContext).sorted(),
                    )
                    "getPresentDevices" -> result.success(CompanionPresenceTracker.presentAddresses())
                    "associate" -> {
                        val address = call.argument<String>("address")
                        CompanionDeviceBridge.associate(this, address) { payload ->
                            mainHandler.post {
                                if (!isDestroyed && !isFinishing) {
                                    result.success(payload)
                                }
                            }
                        }
                    }
                    "disassociate" -> {
                        val address = call.argument<String>("address")
                        if (address.isNullOrBlank()) {
                            result.success(false)
                        } else {
                            result.success(CompanionDeviceBridge.disassociate(applicationContext, address))
                        }
                    }
                    else -> result.notImplemented()
                }
            }
        }
        CompanionDeviceBridge.startObservingAllAssociated(applicationContext)

        quickSendEventChannel = EventChannel(messenger, QUICK_SEND_EVENT_CHANNEL).also { ch ->
            ch.setStreamHandler(object : EventChannel.StreamHandler {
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
        }

        quickSendMethodChannel = MethodChannel(messenger, QUICK_SEND_METHOD_CHANNEL).also { ch ->
            ch.setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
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
        }

        intentPushMethodChannel = MethodChannel(
            messenger,
            IntentPushContract.CHANNEL_NAME,
        ).also { ch ->
            IntentPushQueue.attachChannel(ch)
            ch.setMethodCallHandler { call: MethodCall, result: MethodChannel.Result ->
                when (call.method) {
                    "ready" -> {
                        IntentPushQueue.markDartReady(ch)
                        result.success(true)
                    }
                    "getExternalPushAuthConfig" -> {
                        val enabled = IntentPushAuthStore.isEnabled(applicationContext)
                        val token = IntentPushAuthStore.getToken(applicationContext)
                        result.success(
                            mapOf(
                                "enabled" to enabled,
                                "hasToken" to (token != null),
                                "token" to token,
                            ),
                        )
                    }
                    "setExternalPushAuthEnabled" -> {
                        val enabled = call.argument<Boolean>("enabled") ?: false
                        val token = IntentPushAuthStore.setEnabled(applicationContext, enabled)
                        result.success(
                            mapOf(
                                "enabled" to enabled,
                                "hasToken" to (token != null),
                                "token" to token,
                            ),
                        )
                    }
                    "regenerateExternalPushToken" -> {
                        val token = IntentPushAuthStore.regenerateToken(applicationContext)
                        result.success(
                            mapOf(
                                "enabled" to IntentPushAuthStore.isEnabled(applicationContext),
                                "hasToken" to true,
                                "token" to token,
                            ),
                        )
                    }
                    else -> result.notImplemented()
                }
            }
        }

        notificationEventChannel = EventChannel(messenger, NOTIFICATION_MIRROR_EVENT_CHANNEL).also { ch ->
            ch.setStreamHandler(object : EventChannel.StreamHandler {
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
        }

        mirrorWorkEventChannel = EventChannel(messenger, MIRROR_WORK_EVENT_CHANNEL).also { ch ->
            ch.setStreamHandler(object : EventChannel.StreamHandler {
                override fun onListen(arguments: Any?, events: EventChannel.EventSink?) {
                    mirrorWorkSink = events
                    if (events != null) {
                        ForegroundWorkBridge.attach(mirrorWorkListener)
                    } else {
                        ForegroundWorkBridge.detach(mirrorWorkListener)
                    }
                }

                override fun onCancel(arguments: Any?) {
                    ForegroundWorkBridge.detach(mirrorWorkListener)
                    mirrorWorkSink = null
                }
            })
        }
    }

    private fun launchWidgetPickOrBind(providerStr: String?, result: StudioChannelResult) {
        val appWidgetId = widgetBindState.beginRequest(
            allocateId = { widgetMirrorHost.allocateWidgetId() },
            result = result,
        ) ?: return

        if (!providerStr.isNullOrBlank()) {
            val cn = ComponentName.unflattenFromString(providerStr)
            if (cn == null) {
                widgetBindState.failPending(
                    "bad_provider",
                    "Invalid widget provider: $providerStr",
                    onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
                )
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
                    widgetBindState.expectStep(WidgetBindStep.BIND)
                    startActivityForResult(bindIntent, REQ_BIND_WIDGET)
                } catch (err: Exception) {
                    widgetBindState.failPending(
                        "bind_failed",
                        err.message ?: "Failed to bind widget",
                        onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
                    )
                }
            }
            return
        }

        val pickIntent = Intent(AppWidgetManager.ACTION_APPWIDGET_PICK).apply {
            putExtra(AppWidgetManager.EXTRA_APPWIDGET_ID, appWidgetId)
        }
        try {
            widgetBindState.expectStep(WidgetBindStep.PICK)
            startActivityForResult(pickIntent, REQ_PICK_WIDGET)
        } catch (err: Exception) {
            widgetBindState.failPending(
                "pick_failed",
                err.message ?: "Failed to open widget picker",
                onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
            )
        }
    }

    private fun maybeConfigureWidget(appWidgetId: Int) {
        val info = widgetMirrorHost.getProviderInfo(appWidgetId)
        if (info?.configure != null) {
            try {
                widgetBindState.expectStep(WidgetBindStep.CONFIGURE)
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
                widgetBindState.failPending(
                    "configure_failed",
                    err.message ?: "Failed to launch widget configuration",
                    onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
                )
                return
            }
        }
        completeBoundWidget(appWidgetId)
    }

    private fun recordBoundWidgetPayload(appWidgetId: Int): Map<String, Any?>? {
        widgetMirrorHost.recordBoundWidget(appWidgetId)
        val info = widgetMirrorHost.getProviderInfo(appWidgetId) ?: return null
        return mapOf(
            "appWidgetId" to appWidgetId,
            "label" to info.loadLabel(packageManager),
            "provider" to info.provider.flattenToString(),
            "packageName" to info.provider.packageName,
        )
    }

    private fun completeBoundWidget(appWidgetId: Int) {
        widgetBindState.completeSuccess(
            appWidgetId = appWidgetId,
            onRecordSuccess = { recordBoundWidgetPayload(it) },
            onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
        )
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
        if (CompanionDeviceBridge.handleActivityResult(this, requestCode, resultCode, data)) {
            return
        }
        if (requestCode == REQ_PICK_WIDGET ||
            requestCode == REQ_BIND_WIDGET ||
            requestCode == REQ_CONFIGURE_WIDGET
        ) {
            val step = when (requestCode) {
                REQ_PICK_WIDGET -> WidgetBindStep.PICK
                REQ_BIND_WIDGET -> WidgetBindStep.BIND
                else -> WidgetBindStep.CONFIGURE
            }
            val returnedId = if (data != null && data.hasExtra(AppWidgetManager.EXTRA_APPWIDGET_ID)) {
                data.getIntExtra(
                    AppWidgetManager.EXTRA_APPWIDGET_ID,
                    AppWidgetManager.INVALID_APPWIDGET_ID,
                )
            } else {
                null
            }
            widgetBindState.onActivityResult(
                step = step,
                isOk = resultCode == Activity.RESULT_OK,
                returnedId = returnedId,
                onNeedsConfigure = { maybeConfigureWidget(it) },
                onRecordSuccess = { recordBoundWidgetPayload(it) },
                onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
            )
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

    private fun isDirectIntentPushAction(action: String?): Boolean {
        return action == IntentPushContract.ACTION_PUSH_IMAGE ||
            action == IntentPushContract.ACTION_PUSH_ODL ||
            action == IntentPushContract.ACTION_LOCALE_FIRE_SETTING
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

    override fun onDestroy() {
        detachChannels()
        if (widgetListening) {
            widgetListening = false
            widgetMirrorHost.stopListening()
        }
        widgetBindState.onDestroy(
            isChangingConfigurations = isChangingConfigurations,
            onDeleteId = { widgetMirrorHost.deleteWidgetId(it) },
        )
        ioExecutor.shutdownNow()
        super.onDestroy()
    }
}
