package org.opendisplay.opendisplay_studio

import android.content.Context
import android.os.Handler
import android.os.PowerManager
import io.flutter.FlutterInjector
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.embedding.engine.dart.DartExecutor
import io.flutter.plugin.common.MethodChannel
import java.util.concurrent.ExecutorService

/**
 * Immutable completion payload produced by one [HeadlessMirrorRunSession]
 * generation and fed into [HeadlessRunLifecyclePolicy.onRunCompleted].
 */
internal data class HeadlessRunOutcome(
    val generation: Long,
    val status: String,
    val summary: String,
    val nextDelayMs: Long? = null,
)

/**
 * Platform resource boundary owned exclusively by a single
 * [HeadlessMirrorRunSession] generation (`OD-161` Item 5).
 *
 * Production uses [AndroidHeadlessRunResources]; JVM tests inject a
 * deterministic fake to verify teardown ordering, timeout races, and zero
 * retained engines or wake locks when idle.
 */
internal interface HeadlessRunResources {
    fun acquireWakeLock(timeoutMs: Long)
    fun releaseWakeLock()

    fun scheduleTimeout(delayMs: Long, onTimeout: () -> Unit)
    fun cancelTimeout()

    fun postToMain(action: () -> Unit)

    /**
     * Launches the headless engine and binds its platform channels for
     * [generation]. Any partially allocated resources must be tracked internally
     * so [teardownResources] releases them cleanly if launch throws mid-way.
     */
    fun launchEngine(
        generation: Long,
        isOwnerAlive: () -> Boolean,
        onFinishRunCall: (status: String, summary: String, nextDelayMs: Long?) -> Boolean,
    )

    /**
     * Releases all engine/channel/widget resources in strict order:
     * detach `bg_mirror` channel -> close channel registration (fencing late
     * async replies and stopping widget host + multicast lock) -> destroy
     * FlutterEngine. Must be safe to call after a partial launch failure.
     */
    fun teardownResources()
}

/**
 * Single-run resource owner for one headless mirror generation (`OD-161` Item 5).
 *
 * State machine (exhaustive `sealed interface`):
 * - [RunState.Active]: owns wake lock, timeout, channels, widget host, and engine.
 * - [RunState.Completing]: `finishRun` was accepted and replied `true` to Dart;
 *   teardown + [onCompleted] is posted to main looper. Timeout can no longer
 *   steal this run; an explicit [close] (service stop/destroy) still preempts
 *   and tears down immediately without firing [onCompleted].
 * - [RunState.Closed]: terminal. All resources have been released exactly once;
 *   every subsequent call is an idempotent no-op.
 */
internal class HeadlessMirrorRunSession(
    val generation: Long,
    private val resources: HeadlessRunResources,
    private val safetyTimeoutMs: Long,
    private val onStatusRecorded: (status: String, summary: String) -> Unit,
    private val onCompleted: (HeadlessRunOutcome) -> Unit,
) {
    private sealed interface RunState {
        data object Active : RunState
        data class Completing(val outcome: HeadlessRunOutcome) : RunState
        data class Closed(val outcome: HeadlessRunOutcome?) : RunState
    }

    private val lock = Any()
    private var state: RunState = RunState.Active
    private var resourcesReleased = false

    val isAlive: Boolean
        get() = synchronized(lock) { state is RunState.Active }

    val isClosed: Boolean
        get() = synchronized(lock) { state is RunState.Closed }

    /**
     * Acquires the bounded wake lock, arms the safety timeout, and launches the
     * headless engine. If launch throws, tears down all resources synchronously
     * and delivers an `"error"` outcome once.
     */
    fun start(wakeLockTimeoutMs: Long) {
        try {
            resources.acquireWakeLock(wakeLockTimeoutMs)
            resources.scheduleTimeout(safetyTimeoutMs) { onTimeout() }
            resources.launchEngine(
                generation = generation,
                isOwnerAlive = { isAlive },
                onFinishRunCall = ::acceptChannelCompletion,
            )
        } catch (err: Throwable) {
            val msg = err.message ?: "Failed to start headless Flutter engine"
            val outcome = HeadlessRunOutcome(
                generation = generation,
                status = "error",
                summary = msg,
            )
            if (transitionToClosedFromActive(outcome)) {
                try {
                    onStatusRecorded("error", msg)
                } finally {
                    teardownOnce()
                }
                onCompleted(outcome)
            }
        }
    }

    /**
     * Called synchronously on the `bg_mirror` channel when Dart invokes
     * `"finishRun"`. Returns `true` iff this session was [RunState.Active] and
     * claimed completion; schedules teardown + [onCompleted] on the next main
     * looper turn so the MethodChannel reply flushes before engine destruction.
     */
    internal fun acceptChannelCompletion(
        status: String,
        summary: String,
        nextDelayMs: Long?,
    ): Boolean {
        val outcome = HeadlessRunOutcome(
            generation = generation,
            status = status,
            summary = summary,
            nextDelayMs = nextDelayMs,
        )
        val accepted = synchronized(lock) {
            when (state) {
                RunState.Active -> {
                    state = RunState.Completing(outcome)
                    true
                }
                is RunState.Completing,
                is RunState.Closed,
                -> false
            }
        }
        if (!accepted) return false
        onStatusRecorded(status, summary)
        resources.postToMain { finalizeAcceptedCompletion() }
        return true
    }

    private fun finalizeAcceptedCompletion() {
        val outcome = synchronized(lock) {
            when (val current = state) {
                is RunState.Completing -> {
                    state = RunState.Closed(current.outcome)
                    current.outcome
                }
                RunState.Active,
                is RunState.Closed,
                -> null
            }
        } ?: return
        teardownOnce()
        onCompleted(outcome)
    }

    /**
     * Fires when the safety timeout elapses. No-op if the session is already
     * [RunState.Completing] or [RunState.Closed].
     */
    internal fun onTimeout() {
        val msg = "Headless mirror run timed out after ${safetyTimeoutMs / 1000}s"
        val outcome = HeadlessRunOutcome(
            generation = generation,
            status = "timeout",
            summary = msg,
        )
        if (!transitionToClosedFromActive(outcome)) return
        onStatusRecorded("timeout", msg)
        teardownOnce()
        onCompleted(outcome)
    }

    /**
     * Idempotently aborts this session (service stop / destroy) and releases
     * every resource immediately without invoking [onCompleted].
     */
    fun close() {
        val shouldTeardown = synchronized(lock) {
            when (state) {
                RunState.Active,
                is RunState.Completing,
                -> {
                    state = RunState.Closed(null)
                    true
                }
                is RunState.Closed -> false
            }
        }
        if (shouldTeardown) {
            teardownOnce()
        }
    }

    private fun transitionToClosedFromActive(outcome: HeadlessRunOutcome): Boolean {
        return synchronized(lock) {
            when (state) {
                RunState.Active -> {
                    state = RunState.Closed(outcome)
                    true
                }
                is RunState.Completing,
                is RunState.Closed,
                -> false
            }
        }
    }

    private fun teardownOnce() {
        val doRelease = synchronized(lock) {
            if (resourcesReleased) {
                false
            } else {
                resourcesReleased = true
                true
            }
        }
        if (!doRelease) return
        try {
            resources.cancelTimeout()
        } finally {
            try {
                resources.teardownResources()
            } finally {
                resources.releaseWakeLock()
            }
        }
    }
}

/**
 * Android production implementation of [HeadlessRunResources] scoped to a
 * single [HeadlessMirrorRunSession] generation.
 */
internal class AndroidHeadlessRunResources(
    private val appContext: Context,
    private val mainHandler: Handler,
    private val ioExecutor: ExecutorService,
) : HeadlessRunResources {
    companion object {
        private const val BG_CHANNEL = "org.opendisplay.studio/bg_mirror"
    }

    private var flutterEngine: FlutterEngine? = null
    private var bgChannel: MethodChannel? = null
    private var channelRegistration: StudioChannelRegistration? = null
    private var widgetMirrorHost: AppWidgetMirrorHost? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var timeoutRunnable: Runnable? = null

    override fun acquireWakeLock(timeoutMs: Long) {
        try {
            val pm = appContext.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
            val lock = wakeLock ?: pm.newWakeLock(
                PowerManager.PARTIAL_WAKE_LOCK,
                "opendisplay:bg_mirror",
            ).also {
                it.setReferenceCounted(false)
                wakeLock = it
            }
            if (!lock.isHeld) {
                lock.acquire(timeoutMs)
            }
        } catch (_: Exception) {
        }
    }

    override fun releaseWakeLock() {
        try {
            wakeLock?.let { if (it.isHeld) it.release() }
        } catch (_: Exception) {
        }
        wakeLock = null
    }

    override fun scheduleTimeout(delayMs: Long, onTimeout: () -> Unit) {
        cancelTimeout()
        val runnable = Runnable { onTimeout() }
        timeoutRunnable = runnable
        mainHandler.postDelayed(runnable, delayMs)
    }

    override fun cancelTimeout() {
        timeoutRunnable?.let { mainHandler.removeCallbacks(it) }
        timeoutRunnable = null
    }

    override fun postToMain(action: () -> Unit) {
        mainHandler.post(action)
    }

    override fun launchEngine(
        generation: Long,
        isOwnerAlive: () -> Boolean,
        onFinishRunCall: (status: String, summary: String, nextDelayMs: Long?) -> Boolean,
    ) {
        val loader = FlutterInjector.instance().flutterLoader()
        if (!loader.initialized()) {
            loader.startInitialization(appContext)
        }
        loader.ensureInitializationComplete(appContext, null)

        val host = AppWidgetMirrorHost(appContext).also {
            it.startListening()
            widgetMirrorHost = it
        }

        val engine = FlutterEngine(appContext)
        flutterEngine = engine
        val messenger = engine.dartExecutor.binaryMessenger

        bgChannel = MethodChannel(messenger, BG_CHANNEL).also { ch ->
            ch.setMethodCallHandler { call, result ->
                when (call.method) {
                    "finishRun" -> {
                        val status = call.argument<String>("status") ?: "ok"
                        val summary = call.argument<String>("summary") ?: ""
                        val nextDelayMs = (call.argument<Number>("nextDelayMs"))?.toLong()
                        val accepted = onFinishRunCall(status, summary, nextDelayMs)
                        result.success(accepted)
                    }
                    else -> result.notImplemented()
                }
            }
        }

        channelRegistration = StudioPlatformChannels.attach(
            context = appContext,
            messenger = messenger,
            capabilities = StudioChannelCapabilities.HEADLESS,
            widgetMirrorHost = host,
            mainHandler = mainHandler,
            ioExecutor = ioExecutor,
            multicastTag = "od_bg_mdns",
            ownWidgetHostLifecycle = true,
            isOwnerAlive = isOwnerAlive,
        )

        val entrypoint = DartExecutor.DartEntrypoint(
            loader.findAppBundlePath(),
            "package:opendisplay_studio/main.dart",
            "backgroundMirrorEntrypoint",
        )
        engine.dartExecutor.executeDartEntrypoint(entrypoint)
    }

    override fun teardownResources() {
        try {
            bgChannel?.setMethodCallHandler(null)
        } catch (_: Throwable) {
        }
        bgChannel = null
        try {
            // Close channel registration BEFORE destroying the engine so late async
            // replies are fenced and multicast + widget listening are released once.
            val reg = channelRegistration
            channelRegistration = null
            if (reg != null) {
                try {
                    reg.close()
                } catch (_: Throwable) {
                }
            } else {
                try {
                    widgetMirrorHost?.stopListening()
                } catch (_: Throwable) {
                }
            }
            widgetMirrorHost = null
        } finally {
            try {
                flutterEngine?.destroy()
            } catch (_: Throwable) {
            }
            flutterEngine = null
        }
    }
}
