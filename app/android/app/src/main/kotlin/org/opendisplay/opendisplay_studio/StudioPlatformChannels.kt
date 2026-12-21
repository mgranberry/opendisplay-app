package org.opendisplay.opendisplay_studio

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.Looper
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Shared channel names used by both Activity and headless Flutter messengers
 * (`OD-144`). Private channels (`bg_mirror`, `image_intake`, `quick_send`, and
 * `notification_mirror_events`) remain with their respective owners.
 */
object StudioChannelNames {
    const val DEVICE_STORE = "org.opendisplay.studio/device_store"
    const val NOTIFICATION_MIRROR = "org.opendisplay.studio/notification_mirror"
    const val WIDGET_MIRROR = "org.opendisplay.studio/widget_mirror"
    const val DEVICE_STORE_KEY = "state_json"
}

/**
 * Explicit capability boundary for a per-messenger channel registration.
 * Headless engines MUST NOT launch UI pickers, open system settings, clear
 * notifications, remove widgets, or invoke explicit scheduling controls.
 */
data class StudioChannelCapabilities(
    val syncPeriodicOnRuleSave: Boolean,
    val allowSchedulingControls: Boolean,
    val allowOpenAccessSettings: Boolean,
    val allowClearNotifications: Boolean,
    val allowListInstalledWidgets: Boolean,
    val allowWidgetBindingUi: Boolean,
    val allowRemoveWidget: Boolean,
) {
    companion object {
        val ACTIVITY = StudioChannelCapabilities(
            syncPeriodicOnRuleSave = true,
            allowSchedulingControls = true,
            allowOpenAccessSettings = true,
            allowClearNotifications = true,
            allowListInstalledWidgets = true,
            allowWidgetBindingUi = true,
            allowRemoveWidget = true,
        )

        val HEADLESS = StudioChannelCapabilities(
            syncPeriodicOnRuleSave = false,
            allowSchedulingControls = false,
            allowOpenAccessSettings = false,
            allowClearNotifications = false,
            allowListInstalledWidgets = false,
            allowWidgetBindingUi = false,
            allowRemoveWidget = false,
        )
    }
}

/** Pure abstraction over a Flutter [MethodCall] for JVM testability. */
data class StudioChannelCall(
    val method: String,
    val arguments: Any?,
) {
    @Suppress("UNCHECKED_CAST")
    fun <T> argument(key: String): T? = (arguments as? Map<String, Any?>)?.get(key) as? T
}

/** Pure abstraction over [MethodChannel.Result] for JVM testability. */
interface StudioChannelResult {
    fun success(result: Any?)
    fun error(errorCode: String, errorMessage: String?, errorDetails: Any?)
    fun notImplemented()
}

/** Registers or clears a method call handler on a single messenger. */
fun interface StudioChannelRegistrar {
    fun setHandler(channelName: String, handler: ((StudioChannelCall, StudioChannelResult) -> Unit)?)
}

/** Main-thread and background IO execution abstraction. */
interface StudioChannelExecutor {
    fun postMain(runnable: Runnable)
    fun postIo(runnable: Runnable)
}

interface StudioDeviceStoreBackend {
    fun loadDevices(): String?
    fun saveDevices(json: String?)
    fun commitDevices(expectedRevision: Long, nextRevision: Long, json: String): Map<String, Any?> {
        return DeviceStoreRevisionCommitter.commit(
            expectedRevision = expectedRevision,
            nextRevision = nextRevision,
            candidateJson = json,
            readCurrent = { loadDevices() },
            writeNew = { next ->
                saveDevices(next)
                true
            },
        )
    }
    fun loadMirrorRules(): String?
    fun saveMirrorRules(json: String?, syncPeriodic: Boolean)
    fun mutateMirrorRule(args: Map<String, Any?>): String
    fun loadMirrorPolicy(): String?
    fun saveMirrorPolicy(json: String?)
    fun loadWidgetLayouts(): String?
    fun saveWidgetLayouts(json: String?)
    fun syncBackgroundMirror(intervalSeconds: Int): Boolean
    fun triggerBackgroundMirrorNow(): Boolean
    fun getBackgroundMirrorStatus(): Map<String, Any?>
    fun getMirrorStatePath(): String? = null
    fun loadMirrorBootstrap(): Map<String, Any?>? = getMirrorStatePath()?.let { path ->
        mapOf(
            "storePath" to path,
            "legacyRulesJson" to loadMirrorRules(),
            "legacyPolicyJson" to loadMirrorPolicy(),
            "legacyLayoutsJson" to loadWidgetLayouts(),
        )
    }
    fun reconcileMirrorSchedule(stateGeneration: Long?): Boolean = false
    fun readMirrorDemandInbox(): Map<String, Any?>? = null
    fun ackMirrorDemandInbox(
        epoch: String,
        ackedEntries: Map<String, Long>,
        ackedRescanEventNumber: Long?,
    ): Boolean = false
}

interface StudioNotificationBackend {
    fun isAccessEnabled(): Boolean
    fun openAccessSettings()
    fun getCapturedNotifications(): List<Map<String, Any?>>?
    fun getNotificationAssets(key: String): Map<String, ByteArray?>?
    fun clearNotifications()
}

interface StudioWidgetBackend {
    fun listInstalledWidgets(): List<Map<String, Any?>>
    fun getBoundWidgets(): List<Map<String, Any?>>
    fun launchPickAndBind(provider: String?, result: StudioChannelResult)
    fun renderSnapshotOnMain(
        appWidgetId: Int,
        width: Int,
        height: Int,
        scaleFactor: Float,
        targetDensity: Float,
    ): Any
    fun encodeSnapshotOffMain(rendered: Any): ByteArray
    fun deleteWidgetId(appWidgetId: Int)
    fun stopListening()
}

interface StudioMulticastLockBackend {
    fun acquire(): Boolean
    fun release()
}

/**
 * Per-messenger channel registration that owns its handlers, multicast lock
 * release, optional widget-host listening teardown, and async reply fencing.
 *
 * Calling [close] invalidates the registration immediately so no in-flight
 * async reply can touch a destroyed or replacement messenger, unregisters all
 * channel handlers, and releases owned resources at most once.
 */
class StudioChannelRegistration(
    val capabilities: StudioChannelCapabilities,
    private val registrar: StudioChannelRegistrar,
    private val executor: StudioChannelExecutor,
    private val deviceStore: StudioDeviceStoreBackend,
    private val notifications: StudioNotificationBackend,
    private val widgets: StudioWidgetBackend,
    private val multicastLock: StudioMulticastLockBackend,
    private val ownWidgetHostLifecycle: Boolean,
    private val isOwnerAlive: () -> Boolean = { true },
    private val onClosed: (() -> Unit)? = null,
    private val transportOwnerFencing: TransportOwnerFencingRegistry = ProcessTransportOwnerFencing.registry,
) {
    companion object {
        private val nextId = AtomicLong(1L)
    }

    val registrationId: Long = nextId.getAndIncrement()

    private val active = AtomicBoolean(true)
    private val multicastAcquired = AtomicBoolean(false)
    private val multicastReleased = AtomicBoolean(false)
    private val widgetHostStopped = AtomicBoolean(false)

    val isActive: Boolean
        get() = active.get()

    fun isFencedAlive(): Boolean = active.get() && isOwnerAlive()

    /** Wraps [delegate] so replies are dropped after close/invalidation and sent at most once. */
    fun fenceResult(delegate: StudioChannelResult): StudioChannelResult =
        FencedResult(delegate)

    private inner class FencedResult(
        private val delegate: StudioChannelResult,
    ) : StudioChannelResult {
        private val replied = AtomicBoolean(false)

        override fun success(result: Any?) {
            if (!isFencedAlive()) return
            if (replied.compareAndSet(false, true)) {
                delegate.success(result)
            }
        }

        override fun error(errorCode: String, errorMessage: String?, errorDetails: Any?) {
            if (!isFencedAlive()) return
            if (replied.compareAndSet(false, true)) {
                delegate.error(errorCode, errorMessage, errorDetails)
            }
        }

        override fun notImplemented() {
            if (!isFencedAlive()) return
            if (replied.compareAndSet(false, true)) {
                delegate.notImplemented()
            }
        }
    }

    init {
        registrar.setHandler(StudioChannelNames.DEVICE_STORE) { call, rawResult ->
            handleDeviceStore(call, fenceResult(rawResult))
        }
        registrar.setHandler(StudioChannelNames.NOTIFICATION_MIRROR) { call, rawResult ->
            handleNotificationMirror(call, fenceResult(rawResult))
        }
        registrar.setHandler(StudioChannelNames.WIDGET_MIRROR) { call, rawResult ->
            handleWidgetMirror(call, fenceResult(rawResult))
        }
    }

    private fun handleDeviceStore(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "load" -> result.success(deviceStore.loadDevices())
            "save" -> {
                val payload = call.argument<String>("json")
                val existing = deviceStore.loadDevices()
                if (DeviceStoreRevisionCommitter.isLegacySaveBlocked(existing, payload)) {
                    result.error(
                        "stale_schema",
                        "Legacy whole-list save rejected after v2 registry cutover",
                        null,
                    )
                    return
                }
                deviceStore.saveDevices(payload)
                result.success(true)
            }
            "commitDevices" -> {
                val expectedRev = (call.argument<Number>("expectedRevision"))?.toLong()
                val nextRev = (call.argument<Number>("nextRevision"))?.toLong()
                val payload = call.argument<String>("json")
                if (expectedRev == null || nextRev == null || payload.isNullOrEmpty()) {
                    result.error("invalid_args", "commitDevices requires expectedRevision, nextRevision, and json", null)
                    return
                }
                executor.postIo {
                    val reply = try {
                        deviceStore.commitDevices(expectedRev, nextRev, payload)
                    } catch (err: Exception) {
                        executor.postMain {
                            result.error("io_error", err.message ?: "commitDevices failed", null)
                        }
                        return@postIo
                    }
                    executor.postMain {
                        if (reply["ioError"] == true) {
                            result.error(
                                "io_error",
                                reply["error"] as? String ?: "Device store commit failed",
                                null,
                            )
                        } else {
                            result.success(reply)
                        }
                    }
                }
            }
            "loadMirrorRules" -> result.success(deviceStore.loadMirrorRules())
            "saveMirrorRules" -> {
                deviceStore.saveMirrorRules(
                    call.argument<String>("json"),
                    syncPeriodic = capabilities.syncPeriodicOnRuleSave,
                )
                result.success(true)
            }
            "mutateMirrorRule" -> {
                @Suppress("UNCHECKED_CAST")
                val args = (call.arguments as? Map<String, Any?>) ?: emptyMap()
                result.success(deviceStore.mutateMirrorRule(args))
            }
            "loadMirrorPolicy" -> result.success(deviceStore.loadMirrorPolicy())
            "saveMirrorPolicy" -> {
                deviceStore.saveMirrorPolicy(call.argument<String>("json"))
                result.success(true)
            }
            "loadWidgetLayouts" -> result.success(deviceStore.loadWidgetLayouts())
            "saveWidgetLayouts" -> {
                deviceStore.saveWidgetLayouts(call.argument<String>("json"))
                result.success(true)
            }
            "syncBackgroundMirror" -> {
                if (!capabilities.allowSchedulingControls) {
                    result.notImplemented()
                    return
                }
                val intervalSeconds = call.argument<Int>("intervalSeconds") ?: 900
                result.success(deviceStore.syncBackgroundMirror(intervalSeconds))
            }
            "triggerBackgroundMirrorNow" -> {
                if (!capabilities.allowSchedulingControls) {
                    result.notImplemented()
                    return
                }
                result.success(deviceStore.triggerBackgroundMirrorNow())
            }
            "getBackgroundMirrorStatus" -> result.success(deviceStore.getBackgroundMirrorStatus())
            "getMirrorStatePath" -> result.success(deviceStore.getMirrorStatePath())
            "loadMirrorBootstrap" -> {
                try {
                    result.success(deviceStore.loadMirrorBootstrap())
                } catch (err: Exception) {
                    result.error("bootstrap_failed", err.message, null)
                }
            }
            "reconcileMirrorSchedule" -> {
                val gen = (call.argument<Number>("stateGeneration"))?.toLong()
                result.success(deviceStore.reconcileMirrorSchedule(gen))
            }
            "readMirrorDemandInbox" -> {
                executor.postIo {
                    try {
                        val snap = deviceStore.readMirrorDemandInbox()
                        executor.postMain {
                            if (isFencedAlive()) result.success(snap)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) result.error("inbox_read_failed", err.message, null)
                        }
                    }
                }
            }
            "ackMirrorDemandInbox" -> {
                val epoch = call.argument<String>("epoch") ?: ""
                @Suppress("UNCHECKED_CAST")
                val rawEntries = call.argument<Map<String, Any?>>("ackedEntries") ?: emptyMap()
                val acked = HashMap<String, Long>()
                for ((k, v) in rawEntries) {
                    val n = (v as? Number)?.toLong()
                    if (k.isNotEmpty() && n != null) acked[k] = n
                }
                val rescanNo = (call.argument<Number>("ackedRescanEventNumber"))?.toLong()
                executor.postIo {
                    try {
                        val ok = deviceStore.ackMirrorDemandInbox(epoch, acked, rescanNo)
                        executor.postMain {
                            if (isFencedAlive()) result.success(ok)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) result.error("inbox_ack_failed", err.message, null)
                        }
                    }
                }
            }
            "acquireMulticastLock" -> {
                val acquired = multicastLock.acquire()
                if (acquired) {
                    multicastAcquired.set(true)
                    multicastReleased.set(false)
                }
                result.success(acquired)
            }
            "releaseMulticastLock" -> {
                releaseMulticastOnce()
                result.success(true)
            }
            "registerTransportOwner" -> {
                val ownerId = (call.argument<Number>("ownerId"))?.toLong()
                if (ownerId == null || ownerId <= 0L) {
                    result.error("invalid_args", "registerTransportOwner requires positive ownerId", null)
                    return
                }
                result.success(transportOwnerFencing.registerOwner(registrationId, ownerId))
            }
            "unregisterTransportOwner" -> {
                val ownerId = (call.argument<Number>("ownerId"))?.toLong()
                if (ownerId == null || ownerId <= 0L) {
                    result.error("invalid_args", "unregisterTransportOwner requires positive ownerId", null)
                    return
                }
                result.success(transportOwnerFencing.unregisterOwner(registrationId, ownerId))
            }
            else -> result.notImplemented()
        }
    }

    private fun handleNotificationMirror(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "isAccessEnabled" -> result.success(notifications.isAccessEnabled())
            "openAccessSettings" -> {
                if (!capabilities.allowOpenAccessSettings) {
                    result.notImplemented()
                    return
                }
                try {
                    notifications.openAccessSettings()
                    result.success(true)
                } catch (err: Exception) {
                    result.error("settings_failed", err.message, null)
                }
            }
            "getCapturedNotifications" -> result.success(notifications.getCapturedNotifications())
            "getNotificationAssets" -> {
                val key = call.argument<String>("key")
                if (key == null) {
                    result.error("bad_args", "Missing notification key", null)
                    return
                }
                result.success(notifications.getNotificationAssets(key))
            }
            "clearNotifications" -> {
                if (!capabilities.allowClearNotifications) {
                    result.notImplemented()
                    return
                }
                notifications.clearNotifications()
                result.success(true)
            }
            else -> result.notImplemented()
        }
    }

    private fun handleWidgetMirror(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "listInstalledWidgets" -> {
                if (!capabilities.allowListInstalledWidgets) {
                    result.notImplemented()
                    return
                }
                executor.postIo {
                    if (!isFencedAlive()) return@postIo
                    try {
                        val list = widgets.listInstalledWidgets()
                        executor.postMain {
                            if (isFencedAlive()) result.success(list)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) {
                                result.error("list_failed", err.message ?: "Unable to list widgets", null)
                            }
                        }
                    }
                }
            }
            "getBoundWidgets" -> result.success(widgets.getBoundWidgets())
            "pickAndBindWidget" -> {
                if (!capabilities.allowWidgetBindingUi) {
                    result.notImplemented()
                    return
                }
                val providerStr = call.argument<String>("provider")
                widgets.launchPickAndBind(providerStr, result)
            }
            "captureWidgetSnapshot" -> {
                val appWidgetId = call.argument<Int>("appWidgetId")
                if (appWidgetId == null) {
                    result.error("bad_args", "Missing appWidgetId", null)
                    return
                }
                val width = call.argument<Int>("width")
                if (width == null) {
                    result.error("bad_args", "Missing width", null)
                    return
                }
                val height = call.argument<Int>("height")
                if (height == null) {
                    result.error("bad_args", "Missing height", null)
                    return
                }
                val scaleFactor = (call.argument<Number>("scaleFactor")?.toDouble() ?: 1.0).toFloat()
                val targetDensity = (call.argument<Number>("targetDensity")?.toDouble() ?: 0.0).toFloat()

                executor.postMain {
                    if (!isFencedAlive()) return@postMain
                    val rendered = try {
                        widgets.renderSnapshotOnMain(
                            appWidgetId,
                            width,
                            height,
                            scaleFactor,
                            targetDensity,
                        )
                    } catch (err: Exception) {
                        result.error("snapshot_failed", err.message, null)
                        return@postMain
                    }
                    executor.postIo {
                        try {
                            val png = widgets.encodeSnapshotOffMain(rendered)
                            executor.postMain {
                                if (isFencedAlive()) result.success(png)
                            }
                        } catch (err: Exception) {
                            executor.postMain {
                                if (isFencedAlive()) result.error("snapshot_failed", err.message, null)
                            }
                        }
                    }
                }
            }
            "removeWidget" -> {
                if (!capabilities.allowRemoveWidget) {
                    result.notImplemented()
                    return
                }
                val appWidgetId = call.argument<Int>("appWidgetId")
                if (appWidgetId == null) {
                    result.error("bad_args", "Missing appWidgetId", null)
                    return
                }
                widgets.deleteWidgetId(appWidgetId)
                result.success(true)
            }
            else -> result.notImplemented()
        }
    }

    private fun releaseMulticastOnce() {
        if (multicastAcquired.get() && multicastReleased.compareAndSet(false, true)) {
            try {
                multicastLock.release()
            } catch (_: Exception) {
            }
        }
    }

    /**
     * Invalidates this registration immediately, unregisters all handlers, and
     * releases owned multicast and widget-host resources at most once.
     */
    fun close() {
        if (active.compareAndSet(true, false)) {
            try {
                registrar.setHandler(StudioChannelNames.DEVICE_STORE, null)
            } catch (_: Exception) {
            }
            try {
                registrar.setHandler(StudioChannelNames.NOTIFICATION_MIRROR, null)
            } catch (_: Exception) {
            }
            try {
                registrar.setHandler(StudioChannelNames.WIDGET_MIRROR, null)
            } catch (_: Exception) {
            }
            releaseMulticastOnce()
            if (ownWidgetHostLifecycle && widgetHostStopped.compareAndSet(false, true)) {
                try {
                    widgets.stopListening()
                } catch (_: Exception) {
                }
            }
            try {
                transportOwnerFencing.retireRegistration(registrationId)
            } catch (_: Exception) {
            }
            try {
                onClosed?.invoke()
            } catch (_: Exception) {
            }
        }
    }
}

/**
 * Android + Flutter [BinaryMessenger] factory binding [StudioChannelRegistration]
 * to either [MainActivity] or [MirrorBackgroundService].
 */
object StudioPlatformChannels {
    fun attach(
        context: Context,
        messenger: BinaryMessenger,
        capabilities: StudioChannelCapabilities,
        widgetMirrorHost: AppWidgetMirrorHost,
        mainHandler: Handler = Handler(Looper.getMainLooper()),
        ioExecutor: Executor,
        multicastTag: String,
        ownWidgetHostLifecycle: Boolean,
        isOwnerAlive: () -> Boolean = { true },
        openAccessSettings: (() -> Unit)? = null,
        launchPickAndBindWidget: ((provider: String?, result: StudioChannelResult) -> Unit)? = null,
        onClosed: (() -> Unit)? = null,
    ): StudioChannelRegistration {
        val appCtx = context.applicationContext
        val registrar = StudioChannelRegistrar { channelName, handler ->
            val channel = MethodChannel(messenger, channelName)
            if (handler == null) {
                channel.setMethodCallHandler(null)
            } else {
                channel.setMethodCallHandler { call: MethodCall, resultCallback: MethodChannel.Result ->
                    handler(
                        StudioChannelCall(call.method, call.arguments),
                        object : StudioChannelResult {
                            override fun success(result: Any?) = resultCallback.success(result)
                            override fun error(
                                errorCode: String,
                                errorMessage: String?,
                                errorDetails: Any?,
                            ) = resultCallback.error(errorCode, errorMessage, errorDetails)
                            override fun notImplemented() = resultCallback.notImplemented()
                        },
                    )
                }
            }
        }

        val executor = object : StudioChannelExecutor {
            override fun postMain(runnable: Runnable) {
                mainHandler.post(runnable)
            }

            override fun postIo(runnable: Runnable) {
                ioExecutor.execute(runnable)
            }
        }

        val deviceStore = object : StudioDeviceStoreBackend {
            private fun prefs() =
                appCtx.getSharedPreferences(MirrorJobScheduler.PREFS_NAME, Context.MODE_PRIVATE)

            override fun loadDevices(): String? = synchronized(DeviceStoreRevisionCommitter.PROCESS_LOCK) {
                prefs().getString(StudioChannelNames.DEVICE_STORE_KEY, null)
            }

            override fun saveDevices(json: String?) {
                synchronized(DeviceStoreRevisionCommitter.PROCESS_LOCK) {
                    prefs().edit().putString(StudioChannelNames.DEVICE_STORE_KEY, json).commit()
                }
            }

            override fun commitDevices(
                expectedRevision: Long,
                nextRevision: Long,
                json: String,
            ): Map<String, Any?> = DeviceStoreRevisionCommitter.commit(
                expectedRevision = expectedRevision,
                nextRevision = nextRevision,
                candidateJson = json,
                readCurrent = { prefs().getString(StudioChannelNames.DEVICE_STORE_KEY, null) },
                writeNew = { next ->
                    prefs().edit().putString(StudioChannelNames.DEVICE_STORE_KEY, next).commit()
                },
            )

            override fun loadMirrorRules(): String? =
                prefs().getString(MirrorJobScheduler.KEY_MIRROR_RULES, null)

            override fun saveMirrorRules(json: String?, syncPeriodic: Boolean) {
                prefs().edit().putString(MirrorJobScheduler.KEY_MIRROR_RULES, json).apply()
                if (syncPeriodic) {
                    MirrorJobScheduler.syncPeriodic(appCtx)
                }
            }

            override fun mutateMirrorRule(args: Map<String, Any?>): String =
                MirrorJobScheduler.applyRuleMutation(appCtx, args)

            override fun loadMirrorPolicy(): String? =
                prefs().getString(MirrorJobScheduler.KEY_MIRROR_POLICY, null)

            override fun saveMirrorPolicy(json: String?) {
                prefs().edit().putString(MirrorJobScheduler.KEY_MIRROR_POLICY, json).apply()
            }

            override fun loadWidgetLayouts(): String? =
                prefs().getString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, null)

            override fun saveWidgetLayouts(json: String?) {
                prefs().edit().putString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, json).apply()
            }

            override fun syncBackgroundMirror(intervalSeconds: Int): Boolean =
                MirrorJobScheduler.syncPeriodic(appCtx, intervalSeconds)

            override fun triggerBackgroundMirrorNow(): Boolean =
                MirrorJobScheduler.scheduleImmediate(appCtx, force = true)

            override fun getBackgroundMirrorStatus(): Map<String, Any?> =
                MirrorJobScheduler.getStatus(appCtx)

            override fun getMirrorStatePath(): String =
                MirrorWakePlanReader.stateFile(appCtx).absolutePath

            override fun reconcileMirrorSchedule(stateGeneration: Long?): Boolean {
                MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
                return true
            }

            override fun readMirrorDemandInbox(): Map<String, Any?> =
                MirrorDemandInbox.readSnapshot(appCtx).toMap()

            override fun ackMirrorDemandInbox(
                epoch: String,
                ackedEntries: Map<String, Long>,
                ackedRescanEventNumber: Long?,
            ): Boolean = MirrorDemandInbox.acknowledge(
                appCtx,
                epoch,
                ackedEntries,
                ackedRescanEventNumber,
            )
        }

        val notifications = object : StudioNotificationBackend {
            override fun isAccessEnabled(): Boolean =
                NotificationMirrorService.isAccessEnabled(appCtx)

            override fun openAccessSettings() {
                val launcher = openAccessSettings
                    ?: throw IllegalStateException("openAccessSettings unavailable")
                launcher()
            }

            override fun getCapturedNotifications(): List<Map<String, Any?>>? =
                NotificationMirrorService.getCapturedOrNull()

            override fun getNotificationAssets(key: String): Map<String, ByteArray?>? =
                NotificationMirrorService.getAssets(key)

            override fun clearNotifications() {
                NotificationMirrorService.clearCaptured()
            }
        }

        val widgets = object : StudioWidgetBackend {
            override fun listInstalledWidgets(): List<Map<String, Any?>> =
                widgetMirrorHost.listInstalledWidgets()

            override fun getBoundWidgets(): List<Map<String, Any?>> =
                widgetMirrorHost.getBoundWidgets()

            override fun launchPickAndBind(provider: String?, result: StudioChannelResult) {
                val launcher = launchPickAndBindWidget
                if (launcher == null) {
                    result.notImplemented()
                    return
                }
                launcher(provider, result)
            }

            override fun renderSnapshotOnMain(
                appWidgetId: Int,
                width: Int,
                height: Int,
                scaleFactor: Float,
                targetDensity: Float,
            ): Any = widgetMirrorHost.renderSnapshotBitmap(
                appWidgetId,
                width,
                height,
                scaleFactor = scaleFactor,
                targetDensityOverride = targetDensity,
            )

            override fun encodeSnapshotOffMain(rendered: Any): ByteArray =
                widgetMirrorHost.encodeAndRecyclePng(rendered as android.graphics.Bitmap)

            override fun deleteWidgetId(appWidgetId: Int) {
                widgetMirrorHost.deleteWidgetId(appWidgetId)
            }

            override fun stopListening() {
                widgetMirrorHost.stopListening()
            }
        }

        val multicastLock = object : StudioMulticastLockBackend {
            private var lock: WifiManager.MulticastLock? = null

            override fun acquire(): Boolean {
                return try {
                    val wm = appCtx.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                        ?: return false
                    val existing = lock ?: wm.createMulticastLock(multicastTag).also {
                        it.setReferenceCounted(false)
                        lock = it
                    }
                    if (!existing.isHeld) {
                        existing.acquire()
                    }
                    true
                } catch (_: Exception) {
                    false
                }
            }

            override fun release() {
                try {
                    lock?.let { l ->
                        if (l.isHeld) {
                            l.release()
                        }
                    }
                } catch (_: Exception) {
                }
            }
        }

        return StudioChannelRegistration(
            capabilities = capabilities,
            registrar = registrar,
            executor = executor,
            deviceStore = deviceStore,
            notifications = notifications,
            widgets = widgets,
            multicastLock = multicastLock,
            ownWidgetHostLifecycle = ownWidgetHostLifecycle,
            isOwnerAlive = isOwnerAlive,
            onClosed = onClosed,
        )
    }
}

/**
 * Pure state machine managing a single Activity's in-flight `AppWidget`
 * pick/bind/configure request (`OD-144`).
 *
 * Guarantees:
 * - A restored outstanding [pendingWidgetId] (after Activity recreation without
 *   a live [StudioChannelResult]) remains busy so an overlapping bind B cannot
 *   overwrite it or be deleted by A's result.
 * - Results carrying a different explicit widget ID are ignored rather than
 *   cancelling the active request.
 * - Each allocated widget ID is deleted at most once on cancellation, error, or
 *   final Activity destruction.
 */
enum class WidgetBindStep {
    NONE,
    PICK,
    BIND,
    CONFIGURE,
}

class WidgetBindState(
    private val invalidId: Int = 0,
) {
    var pendingWidgetId: Int = invalidId
        private set

    var pendingStep: WidgetBindStep = WidgetBindStep.NONE
        private set

    private var pendingResult: StudioChannelResult? = null

    val isBusy: Boolean
        get() = pendingWidgetId != invalidId || pendingResult != null

    fun restorePending(restoredId: Int, restoredStep: WidgetBindStep) {
        if (restoredId != invalidId) {
            pendingWidgetId = restoredId
            pendingStep = if (restoredStep != WidgetBindStep.NONE) restoredStep else WidgetBindStep.PICK
        } else {
            pendingWidgetId = invalidId
            pendingStep = WidgetBindStep.NONE
        }
        pendingResult = null
    }

    fun beginRequest(allocateId: () -> Int, result: StudioChannelResult): Int? {
        if (isBusy) {
            result.error("widget_picker_busy", "Another widget picker request is active", null)
            return null
        }
        val allocated = allocateId()
        pendingWidgetId = allocated
        pendingStep = WidgetBindStep.NONE
        pendingResult = result
        return allocated
    }

    fun expectStep(step: WidgetBindStep) {
        if (pendingWidgetId != invalidId) {
            pendingStep = step
        }
    }

    fun onEngineDetached() {
        pendingResult = null
    }

    fun completeSuccess(
        appWidgetId: Int,
        onRecordSuccess: (Int) -> Map<String, Any?>?,
        onDeleteId: (Int) -> Unit,
    ) {
        val activeId = pendingWidgetId
        if (activeId == invalidId || activeId != appWidgetId) return
        pendingWidgetId = invalidId
        pendingStep = WidgetBindStep.NONE
        val callback = pendingResult
        pendingResult = null
        val payload = onRecordSuccess(activeId)
        if (payload == null) {
            onDeleteId(activeId)
            callback?.success(null)
        } else {
            callback?.success(payload)
        }
    }

    fun failPending(code: String, message: String, onDeleteId: (Int) -> Unit) {
        val activeId = pendingWidgetId
        pendingWidgetId = invalidId
        pendingStep = WidgetBindStep.NONE
        val callback = pendingResult
        pendingResult = null
        if (activeId != invalidId) {
            onDeleteId(activeId)
        }
        callback?.error(code, message, null)
    }

    fun cancelPending(onDeleteId: (Int) -> Unit) {
        val activeId = pendingWidgetId
        pendingWidgetId = invalidId
        pendingStep = WidgetBindStep.NONE
        val callback = pendingResult
        pendingResult = null
        if (activeId != invalidId) {
            onDeleteId(activeId)
        }
        callback?.success(null)
    }

    fun onActivityResult(
        step: WidgetBindStep,
        isOk: Boolean,
        returnedId: Int?,
        onNeedsConfigure: (Int) -> Unit,
        onRecordSuccess: (Int) -> Map<String, Any?>?,
        onDeleteId: (Int) -> Unit,
    ) {
        val activeId = pendingWidgetId
        if (activeId == invalidId) return
        if (pendingStep == WidgetBindStep.NONE || step != pendingStep) {
            // Wrong-step stray callback (e.g., late CONFIGURE result while in PICK/BIND): ignore.
            return
        }
        if (returnedId != null && returnedId != invalidId && returnedId != activeId) {
            // Stale result belonging to a different widget allocation: ignore.
            return
        }
        if (isOk && (returnedId == null || returnedId == activeId)) {
            if (step == WidgetBindStep.CONFIGURE) {
                completeSuccess(activeId, onRecordSuccess, onDeleteId)
            } else {
                pendingStep = WidgetBindStep.NONE
                onNeedsConfigure(activeId)
            }
        } else {
            cancelPending(onDeleteId)
        }
    }

    fun onDestroy(isChangingConfigurations: Boolean, onDeleteId: (Int) -> Unit) {
        pendingResult = null
        if (!isChangingConfigurations && pendingWidgetId != invalidId) {
            val activeId = pendingWidgetId
            pendingWidgetId = invalidId
            pendingStep = WidgetBindStep.NONE
            onDeleteId(activeId)
        }
    }
}

/**
 * Process-wide serialized Compare-And-Swap committer for the OD-148 device
 * registry store shared between Activity and headless Flutter engines.
 *
 * Uses pure Kotlin top-level field extraction so it runs identically on Android
 * and in plain JVM unit tests without `org.json` stubs.
 */
object DeviceStoreRevisionCommitter {
    const val CURRENT_SCHEMA_VERSION = 2

    /** Process-wide serialization lock shared across all Flutter engines. */
    val PROCESS_LOCK: Any = Any()

    internal fun extractTopLevelIntField(json: String?, fieldName: String): Long? {
        if (json.isNullOrBlank()) return null
        val s = json.trim()
        if (!s.startsWith("{") || !s.endsWith("}")) return null
        var i = 0
        val n = s.length
        var braceDepth = 0
        var bracketDepth = 0
        var expectingTopKey = false
        var inString = false
        var escape = false
        while (i < n) {
            val ch = s[i]
            if (inString) {
                if (escape) {
                    escape = false
                } else if (ch == '\\') {
                    escape = true
                } else if (ch == '"') {
                    inString = false
                }
                i++
                continue
            }
            when (ch) {
                '{' -> {
                    braceDepth++
                    if (braceDepth == 1 && bracketDepth == 0) {
                        expectingTopKey = true
                    }
                    i++
                }
                '}' -> {
                    if (braceDepth == 1 && bracketDepth == 0) {
                        expectingTopKey = false
                    }
                    braceDepth--
                    i++
                }
                '[' -> {
                    bracketDepth++
                    i++
                }
                ']' -> {
                    bracketDepth--
                    i++
                }
                ',' -> {
                    if (braceDepth == 1 && bracketDepth == 0) {
                        expectingTopKey = true
                    }
                    i++
                }
                '"' -> {
                    if (braceDepth == 1 && bracketDepth == 0 && expectingTopKey) {
                        expectingTopKey = false
                        val keyStart = i + 1
                        var j = keyStart
                        var esc = false
                        while (j < n) {
                            val c = s[j]
                            if (esc) {
                                esc = false
                            } else if (c == '\\') {
                                esc = true
                            } else if (c == '"') {
                                break
                            }
                            j++
                        }
                        if (j >= n) return null
                        val key = s.substring(keyStart, j)
                        var k = j + 1
                        while (k < n && s[k].isWhitespace()) k++
                        if (k < n && s[k] == ':') {
                            k++
                            while (k < n && s[k].isWhitespace()) k++
                            if (key == fieldName) {
                                val numStart = k
                                if (k < n && s[k] == '-') k++
                                while (k < n && s[k].isDigit()) k++
                                if (k > numStart) {
                                    return s.substring(numStart, k).toLongOrNull()
                                }
                                return null
                            }
                            i = k
                            continue
                        }
                        i = j + 1
                        continue
                    } else {
                        inString = true
                        i++
                    }
                }
                else -> i++
            }
        }
        return null
    }

    fun isLegacySaveBlocked(existingJson: String?, candidateJson: String?): Boolean {
        val existingSchema = extractTopLevelIntField(existingJson, "schemaVersion") ?: 1L
        if (existingSchema < CURRENT_SCHEMA_VERSION) return false
        val candidateSchema = extractTopLevelIntField(candidateJson, "schemaVersion") ?: 1L
        return candidateSchema < CURRENT_SCHEMA_VERSION
    }

    fun commit(
        expectedRevision: Long,
        nextRevision: Long,
        candidateJson: String,
        readCurrent: () -> String?,
        writeNew: (String) -> Boolean,
    ): Map<String, Any?> = synchronized(PROCESS_LOCK) {
        val trimmedCandidate = candidateJson.trim()
        if (!trimmedCandidate.startsWith("{") || !trimmedCandidate.endsWith("}")) {
            return mapOf(
                "committed" to false,
                "conflict" to false,
                "error" to "Candidate device registry payload is not a JSON object",
            )
        }

        val currentJson = readCurrent()
        val currentSchema = if (currentJson.isNullOrBlank()) {
            0L
        } else {
            extractTopLevelIntField(currentJson, "schemaVersion") ?: 1L
        }
        val candidateSchema = extractTopLevelIntField(trimmedCandidate, "schemaVersion") ?: 1L

        if (currentSchema >= CURRENT_SCHEMA_VERSION && candidateSchema < CURRENT_SCHEMA_VERSION) {
            return mapOf(
                "committed" to false,
                "conflict" to true,
                "currentJson" to currentJson,
                "error" to "Rejected schema downgrade from v$currentSchema to v$candidateSchema",
            )
        }
        if (currentSchema > CURRENT_SCHEMA_VERSION) {
            return mapOf(
                "committed" to false,
                "conflict" to false,
                "error" to "Stored schemaVersion $currentSchema is newer than supported $CURRENT_SCHEMA_VERSION",
            )
        }

        val currentRev = if (currentJson.isNullOrBlank()) {
            0L
        } else {
            extractTopLevelIntField(currentJson, "revision") ?: 0L
        }

        if (expectedRevision != currentRev) {
            return mapOf(
                "committed" to false,
                "conflict" to true,
                "currentRevision" to currentRev,
                "currentJson" to currentJson,
                "error" to "Revision mismatch: expected $expectedRevision, current $currentRev",
            )
        }

        if (nextRevision <= currentRev) {
            return mapOf(
                "committed" to false,
                "conflict" to false,
                "error" to "nextRevision ($nextRevision) must exceed currentRevision ($currentRev)",
            )
        }

        val persisted = writeNew(candidateJson)
        if (!persisted) {
            return mapOf(
                "committed" to false,
                "conflict" to false,
                "ioError" to true,
                "error" to "SharedPreferences commit failed",
            )
        }

        mapOf(
            "committed" to true,
            "conflict" to false,
            "revision" to nextRevision,
        )
    }
}
