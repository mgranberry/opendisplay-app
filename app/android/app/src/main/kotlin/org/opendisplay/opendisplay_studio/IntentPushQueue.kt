package org.opendisplay.opendisplay_studio

import android.os.Handler
import android.os.Looper
import android.os.ResultReceiver
import io.flutter.plugin.common.MethodChannel
import java.util.ArrayDeque

/**
 * Validated, ready-to-deliver intent push request queued for Flutter's
 * `org.opendisplay.studio/intent_push` channel (`OD-59`).
 */
data class QueuedIntentPushRequest(
    val method: String,
    val arguments: Map<String, Any?>,
    val resultReceiver: ResultReceiver? = null,
)

/**
 * Process-wide single-owner queue bridging Android BroadcastReceiver/Activity
 * intent pushes to either the foreground [MainActivity] or the headless
 * [IntentPushBackgroundService] `MethodChannel`.
 *
 * Guarantees:
 * - Cold-start intents are buffered until Dart registers its handler and
 *   signals `"ready"` on `org.opendisplay.studio/intent_push`.
 * - Bounded FIFO capacity (`IntentPushContract.MAX_QUEUED_REQUESTS`) prevents
 *   unbounded memory growth.
 * - Generation-token fencing on [inFlightRequest] guarantees each caller's
 *   [ResultReceiver] is completed at most once and is NEVER stranded if the
 *   Flutter engine detaches mid-flight (`status = "engine_detached"`).
 */
object IntentPushQueue {
    private val lock = Any()
    private val pending = ArrayDeque<QueuedIntentPushRequest>()
    private val mainHandler = Handler(Looper.getMainLooper())

    private var attachedChannel: MethodChannel? = null
    private var attachedIsHeadless: Boolean = false
    private var onHeadlessIdleCallback: (() -> Unit)? = null
    private var dartReady: Boolean = false
    private var inFlightRequest: QueuedIntentPushRequest? = null
    private var activeDispatchToken: Long = 0L

    fun hasLiveForegroundEngine(): Boolean = synchronized(lock) {
        attachedChannel != null && !attachedIsHeadless
    }

    fun hasPendingWork(): Boolean = synchronized(lock) {
        pending.isNotEmpty() || inFlightRequest != null
    }

    fun attachChannel(
        channel: MethodChannel,
        isHeadless: Boolean = false,
        onHeadlessIdle: (() -> Unit)? = null,
    ) {
        val stranded: QueuedIntentPushRequest?
        synchronized(lock) {
            stranded = inFlightRequest
            inFlightRequest = null
            activeDispatchToken += 1L
            attachedChannel = channel
            attachedIsHeadless = isHeadless
            onHeadlessIdleCallback = if (isHeadless) onHeadlessIdle else null
            dartReady = false
        }
        if (stranded != null) {
            IntentPushContract.sendResult(
                receiver = stranded.resultReceiver,
                ok = false,
                status = "engine_detached",
                error = "Previous Flutter engine was replaced while push was in flight",
            )
        }
    }

    fun detachChannel(channel: MethodChannel?) {
        val stranded: QueuedIntentPushRequest?
        synchronized(lock) {
            if (channel != null && attachedChannel !== channel) {
                return
            }
            stranded = inFlightRequest
            inFlightRequest = null
            activeDispatchToken += 1L
            attachedChannel = null
            attachedIsHeadless = false
            onHeadlessIdleCallback = null
            dartReady = false
        }
        if (stranded != null) {
            IntentPushContract.sendResult(
                receiver = stranded.resultReceiver,
                ok = false,
                status = "engine_detached",
                error = "Flutter engine detached while push was in flight",
            )
        }
    }

    fun markDartReady(channel: MethodChannel) {
        val shouldDrain: Boolean
        val idleCallback: (() -> Unit)?
        synchronized(lock) {
            if (attachedChannel !== channel) return
            dartReady = true
            if (inFlightRequest == null && pending.isNotEmpty()) {
                shouldDrain = true
                idleCallback = null
            } else if (inFlightRequest == null && pending.isEmpty() && attachedIsHeadless) {
                shouldDrain = false
                idleCallback = onHeadlessIdleCallback
            } else {
                shouldDrain = false
                idleCallback = null
            }
        }
        if (shouldDrain) {
            mainHandler.post { drainNextOnMain() }
        } else if (idleCallback != null) {
            mainHandler.post { idleCallback.invoke() }
        }
    }

    /**
     * Enqueues a validated push request.
     *
     * Returns `true` when an attached Flutter engine (foreground or headless)
     * will handle it, or `false` when the caller should start
     * [IntentPushBackgroundService] for headless execution.
     */
    fun enqueue(request: QueuedIntentPushRequest): Boolean {
        var overflowed: QueuedIntentPushRequest? = null
        val hasAttachedEngine: Boolean
        val shouldDispatchNow: Boolean

        synchronized(lock) {
            if (pending.size >= IntentPushContract.MAX_QUEUED_REQUESTS) {
                overflowed = pending.removeFirst()
            }
            pending.addLast(request)
            hasAttachedEngine = attachedChannel != null
            shouldDispatchNow = hasAttachedEngine && dartReady && inFlightRequest == null
        }

        overflowed?.let { dropped ->
            IntentPushContract.sendResult(
                receiver = dropped.resultReceiver,
                ok = false,
                status = "queue_overflow",
                error = "Intent push queue exceeded ${IntentPushContract.MAX_QUEUED_REQUESTS} pending items",
            )
        }

        if (shouldDispatchNow) {
            mainHandler.post { drainNextOnMain() }
        }
        return hasAttachedEngine
    }

    /**
     * Removes [request] from the pending queue if it has not yet started and
     * notifies its [ResultReceiver] with [status]/[error]. Used when the OS
     * rejects starting [IntentPushBackgroundService] under background limits.
     */
    fun failPendingRequest(
        request: QueuedIntentPushRequest,
        status: String,
        error: String,
    ) {
        val removed = synchronized(lock) {
            pending.remove(request)
        }
        if (removed) {
            IntentPushContract.sendResult(
                receiver = request.resultReceiver,
                ok = false,
                status = status,
                error = error,
            )
        }
    }

    /**
     * Fails all remaining pending items (e.g. headless timeout or service
     * teardown) so no caller [ResultReceiver] is left stranded.
     */
    fun failAllPending(status: String, error: String) {
        val drained = ArrayList<QueuedIntentPushRequest>()
        synchronized(lock) {
            while (pending.isNotEmpty()) {
                drained.add(pending.removeFirst())
            }
        }
        for (req in drained) {
            IntentPushContract.sendResult(
                receiver = req.resultReceiver,
                ok = false,
                status = status,
                error = error,
            )
        }
    }

    private fun drainNextOnMain() {
        val channel: MethodChannel
        val next: QueuedIntentPushRequest
        val token: Long
        synchronized(lock) {
            val active = attachedChannel
            if (active == null || !dartReady || inFlightRequest != null || pending.isEmpty()) {
                return
            }
            channel = active
            next = pending.removeFirst()
            activeDispatchToken += 1L
            token = activeDispatchToken
            inFlightRequest = next
        }

        try {
            channel.invokeMethod(
                next.method,
                next.arguments,
                object : MethodChannel.Result {
                    override fun success(result: Any?) {
                        if (!claimInFlightCompletion(token, next)) return
                        val map = result as? Map<*, *>
                        val ok = map?.get("ok") as? Boolean ?: false
                        val status = map?.get("status") as? String
                            ?: if (ok) "sent" else "failed"
                        val error = map?.get("error") as? String
                        IntentPushContract.sendResult(next.resultReceiver, ok, status, error)
                        scheduleNextOrIdle()
                    }

                    override fun error(
                        errorCode: String,
                        errorMessage: String?,
                        errorDetails: Any?,
                    ) {
                        if (!claimInFlightCompletion(token, next)) return
                        IntentPushContract.sendResult(
                            next.resultReceiver,
                            ok = false,
                            status = errorCode,
                            error = errorMessage ?: "Flutter intent push handler error",
                        )
                        scheduleNextOrIdle()
                    }

                    override fun notImplemented() {
                        if (!claimInFlightCompletion(token, next)) return
                        IntentPushContract.sendResult(
                            next.resultReceiver,
                            ok = false,
                            status = "not_implemented",
                            error = "Intent push method ${next.method} is not implemented",
                        )
                        scheduleNextOrIdle()
                    }
                },
            )
        } catch (err: Exception) {
            if (!claimInFlightCompletion(token, next)) return
            IntentPushContract.sendResult(
                next.resultReceiver,
                ok = false,
                status = "channel_error",
                error = err.message ?: "Failed to invoke Flutter intent push channel",
            )
            scheduleNextOrIdle()
        }
    }

    private fun claimInFlightCompletion(
        token: Long,
        expected: QueuedIntentPushRequest,
    ): Boolean = synchronized(lock) {
        if (activeDispatchToken == token && inFlightRequest === expected) {
            inFlightRequest = null
            true
        } else {
            false
        }
    }

    private fun scheduleNextOrIdle() {
        val hasMore: Boolean
        val idleCallback: (() -> Unit)?
        synchronized(lock) {
            if (attachedChannel != null && dartReady && inFlightRequest == null) {
                if (pending.isNotEmpty()) {
                    hasMore = true
                    idleCallback = null
                } else {
                    hasMore = false
                    idleCallback = if (attachedIsHeadless) onHeadlessIdleCallback else null
                }
            } else {
                hasMore = false
                idleCallback = null
            }
        }
        if (hasMore) {
            mainHandler.post { drainNextOnMain() }
        } else if (idleCallback != null) {
            mainHandler.post { idleCallback.invoke() }
        }
    }
}
