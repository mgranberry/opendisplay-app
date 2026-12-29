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
 * intent pushes to the attached Flutter `MethodChannel`.
 *
 * Guarantees:
 * - Cold-start intents are buffered until Dart registers its handler and
 *   signals `"ready"` on `org.opendisplay.studio/intent_push`.
 * - Bounded FIFO capacity (`IntentPushContract.MAX_QUEUED_REQUESTS`) prevents
 *   unbounded memory growth if the UI is never attached.
 * - Detaching the channel clears the active channel reference immediately so
 *   no post-teardown callbacks can touch a stale messenger.
 */
object IntentPushQueue {
    private val lock = Any()
    private val pending = ArrayDeque<QueuedIntentPushRequest>()
    private val mainHandler = Handler(Looper.getMainLooper())

    private var attachedChannel: MethodChannel? = null
    private var dartReady: Boolean = false
    private var dispatchInFlight: Boolean = false

    fun attachChannel(channel: MethodChannel) {
        synchronized(lock) {
            attachedChannel = channel
            dartReady = false
            dispatchInFlight = false
        }
    }

    fun detachChannel(channel: MethodChannel?) {
        synchronized(lock) {
            if (channel == null || attachedChannel === channel) {
                attachedChannel = null
                dartReady = false
                dispatchInFlight = false
            }
        }
    }

    fun markDartReady(channel: MethodChannel) {
        val shouldDrain = synchronized(lock) {
            if (attachedChannel !== channel) return
            dartReady = true
            !dispatchInFlight && pending.isNotEmpty()
        }
        if (shouldDrain) {
            mainHandler.post { drainNextOnMain() }
        }
    }

    /**
     * Enqueues a validated push request.
     *
     * Returns `true` when an attached Flutter engine is already ready to
     * receive it, or `false` when the caller should wake [MainActivity] for
     * cold-start delivery.
     */
    fun enqueue(request: QueuedIntentPushRequest): Boolean {
        var overflowed: QueuedIntentPushRequest? = null
        val isAttachedAndReady: Boolean
        val shouldDispatchNow: Boolean

        synchronized(lock) {
            if (pending.size >= IntentPushContract.MAX_QUEUED_REQUESTS) {
                overflowed = pending.removeFirst()
            }
            pending.addLast(request)
            isAttachedAndReady = attachedChannel != null && dartReady
            shouldDispatchNow = isAttachedAndReady && !dispatchInFlight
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
        return isAttachedAndReady
    }

    private fun drainNextOnMain() {
        val channel: MethodChannel
        val next: QueuedIntentPushRequest
        synchronized(lock) {
            val active = attachedChannel
            if (active == null || !dartReady || dispatchInFlight || pending.isEmpty()) {
                return
            }
            channel = active
            next = pending.removeFirst()
            dispatchInFlight = true
        }

        try {
            channel.invokeMethod(
                next.method,
                next.arguments,
                object : MethodChannel.Result {
                    override fun success(result: Any?) {
                        val map = result as? Map<*, *>
                        val ok = map?.get("ok") as? Boolean ?: false
                        val status = map?.get("status") as? String
                            ?: if (ok) "sent" else "failed"
                        val error = map?.get("error") as? String
                        IntentPushContract.sendResult(next.resultReceiver, ok, status, error)
                        onDispatchFinished()
                    }

                    override fun error(
                        errorCode: String,
                        errorMessage: String?,
                        errorDetails: Any?,
                    ) {
                        IntentPushContract.sendResult(
                            next.resultReceiver,
                            ok = false,
                            status = errorCode,
                            error = errorMessage ?: "Flutter intent push handler error",
                        )
                        onDispatchFinished()
                    }

                    override fun notImplemented() {
                        IntentPushContract.sendResult(
                            next.resultReceiver,
                            ok = false,
                            status = "not_implemented",
                            error = "Intent push method ${next.method} is not implemented",
                        )
                        onDispatchFinished()
                    }
                },
            )
        } catch (err: Exception) {
            IntentPushContract.sendResult(
                next.resultReceiver,
                ok = false,
                status = "channel_error",
                error = err.message ?: "Failed to invoke Flutter intent push channel",
            )
            onDispatchFinished()
        }
    }

    private fun onDispatchFinished() {
        val hasMore = synchronized(lock) {
            dispatchInFlight = false
            attachedChannel != null && dartReady && pending.isNotEmpty()
        }
        if (hasMore) {
            mainHandler.post { drainNextOnMain() }
        }
    }
}
