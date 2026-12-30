package org.opendisplay.opendisplay_studio

import android.content.Context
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
        themeMode: String = "light",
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
    private val multicastSync = Any()
    private var multicastHoldCount = 0
    private var multicastClosed = false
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

    private val deviceStoreHandler = DeviceStoreChannelHandler(
        capabilities = capabilities,
        executor = executor,
        deviceStore = deviceStore,
        registrationId = registrationId,
        transportOwnerFencing = transportOwnerFencing,
        isFencedAlive = ::isFencedAlive,
        onAcquireMulticast = ::acquireMulticastRef,
        onReleaseMulticast = ::releaseMulticastRef,
    )

    private val notificationHandler = NotificationMirrorChannelHandler(
        capabilities = capabilities,
        notifications = notifications,
        isFencedAlive = ::isFencedAlive,
    )

    private val widgetHandler = WidgetMirrorChannelHandler(
        capabilities = capabilities,
        executor = executor,
        widgets = widgets,
        isFencedAlive = ::isFencedAlive,
    )

    init {
        registrar.setHandler(StudioChannelNames.DEVICE_STORE) { call, rawResult ->
            deviceStoreHandler.handle(call, fenceResult(rawResult))
        }
        registrar.setHandler(StudioChannelNames.NOTIFICATION_MIRROR) { call, rawResult ->
            notificationHandler.handle(call, fenceResult(rawResult))
        }
        registrar.setHandler(StudioChannelNames.WIDGET_MIRROR) { call, rawResult ->
            widgetHandler.handle(call, fenceResult(rawResult))
        }
    }

    private fun acquireMulticastRef(): Boolean = synchronized(multicastSync) {
        if (multicastClosed || !active.get()) return false
        if (multicastHoldCount > 0) {
            multicastHoldCount += 1
            return true
        }
        val acquired = multicastLock.acquire()
        if (acquired) {
            multicastHoldCount = 1
        }
        acquired
    }

    private fun releaseMulticastRef(): Unit = synchronized(multicastSync) {
        if (multicastHoldCount <= 0) return
        multicastHoldCount -= 1
        if (multicastHoldCount == 0) {
            try {
                multicastLock.release()
            } catch (_: Exception) {
            }
        }
    }

    private fun forceReleaseMulticastOnClose() = synchronized(multicastSync) {
        multicastClosed = true
        if (multicastHoldCount > 0) {
            multicastHoldCount = 0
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
            forceReleaseMulticastOnClose()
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

        return StudioChannelRegistration(
            capabilities = capabilities,
            registrar = registrar,
            executor = executor,
            deviceStore = AndroidDeviceStoreBackend(appCtx),
            notifications = AndroidNotificationBackend(appCtx, openAccessSettings),
            widgets = AndroidWidgetBackend(widgetMirrorHost, launchPickAndBindWidget),
            multicastLock = AndroidMulticastLockBackend(appCtx, multicastTag),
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
