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
    val payloadBytes: Int = 0,
    val resultReceiver: ResultReceiver? = null,
)

/**
 * Outcome of [IntentPushQueue.enqueue].
 */
enum class IntentPushEnqueueResult {
    /** Enqueued and a live Flutter engine is attached (or draining into one). */
    ENQUEUED_LIVE_ENGINE,

    /** Enqueued and caller should start [IntentPushBackgroundService]. */
    ENQUEUED_NEEDS_HEADLESS,

    /** Rejected before queueing because item-count or aggregate byte budget is full. */
    REJECTED_BUDGET_EXCEEDED,

    /**
     * Rejected fail-closed because a prior headless transfer failed to
     * acknowledge physical BLE cancellation/close (`OD-59` R3 P1-2).
     */
    REJECTED_FENCE_BROKEN,
}

/**
 * Process-wide single-owner queue bridging Android BroadcastReceiver/Activity
 * intent pushes to either the foreground [MainActivity] or the headless
 * [IntentPushBackgroundService] `MethodChannel`.
 *
 * Guarantees:
 * - Cold-start intents are buffered until Dart registers its handler and
 *   signals `"ready"` on `org.opendisplay.studio/intent_push`.
 * - Strict bounded capacity: max [IntentPushContract.MAX_QUEUED_REQUESTS] items
 *   AND max [IntentPushContract.MAX_TOTAL_BUFFERED_BYTES] aggregate bytes across
 *   queued, in-flight, and pre-read reserved payloads.
 * - Non-null channel ownership on [detachChannel] so headless teardown can
 *   NEVER detach an unrelated foreground [MainActivity] engine.
 * - Draining engine handoff: when a new engine attaches while another engine
 *   has an [inFlightRequest], the queue parks the replacement engine in a
 *   pending handoff slot until the active transfer finishes and the retiring
 *   engine detaches (preventing overlapping physical BLE I/O).
 */
object IntentPushQueue {
    private val lock = Any()
    private val pending = ArrayDeque<QueuedIntentPushRequest>()
    private val reservations = HashMap<Long, Int>()
    private val mainHandler: Handler by lazy { Handler(Looper.getMainLooper()) }

    private var attachedChannel: MethodChannel? = null
    private var attachedIsHeadless: Boolean = false
    private var onHeadlessIdleCallback: (() -> Unit)? = null
    private var dartReady: Boolean = false

    // Replacement channel parked while `inFlightRequest` drains on `attachedChannel`.
    private var pendingChannel: MethodChannel? = null
    private var pendingIsHeadless: Boolean = false
    private var pendingOnHeadlessIdle: (() -> Unit)? = null
    private var pendingDartReady: Boolean = false

    private var inFlightRequest: QueuedIntentPushRequest? = null
    private var activeDispatchToken: Long = 0L
    private var nextReservationToken: Long = 1L
    private var transferFenceBroken: Boolean = false
    private var transferFenceBrokenReason: String? = null
    private var strandedInFlightNotified: Boolean = false

    private var queuedBytes: Int = 0
    private var inFlightBytes: Int = 0
    private var reservedBytes: Int = 0

    // Injectable poster for deterministic JVM unit tests (defaults to mainLooper).
    @Volatile
    internal var mainThreadPoster: (Runnable) -> Unit = { runnable ->
        mainHandler.post(runnable)
    }

    fun hasLiveForegroundEngine(): Boolean = synchronized(lock) {
        (attachedChannel != null && !attachedIsHeadless) ||
            (pendingChannel != null && !pendingIsHeadless)
    }

    fun hasPendingWork(): Boolean = synchronized(lock) {
        pending.isNotEmpty() || inFlightRequest != null
    }

    fun hasInFlightRequest(): Boolean = synchronized(lock) {
        inFlightRequest != null
    }

    fun isTransferFenceBroken(): Boolean = synchronized(lock) {
        transferFenceBroken
    }

    fun totalBufferedBytes(): Int = synchronized(lock) {
        queuedBytes + inFlightBytes + reservedBytes
    }

    fun remainingByteBudget(): Int = synchronized(lock) {
        (IntentPushContract.MAX_TOTAL_BUFFERED_BYTES - (queuedBytes + inFlightBytes + reservedBytes))
            .coerceAtLeast(0)
    }

    fun canAcceptNewRequest(): Boolean = synchronized(lock) {
        pending.size < IntentPushContract.MAX_QUEUED_REQUESTS &&
            (queuedBytes + inFlightBytes + reservedBytes) < IntentPushContract.MAX_TOTAL_BUFFERED_BYTES
    }

    /**
     * Reserves [bytes] against the aggregate [IntentPushContract.MAX_TOTAL_BUFFERED_BYTES]
     * budget BEFORE reading/allocating a payload from a content provider.
     *
     * Returns a positive reservation token on success, or `null` if the queue
     * count or aggregate byte budget would be exceeded.
     */
    fun tryReserveBytes(bytes: Int): Long? = synchronized(lock) {
        if (bytes < 0) return null
        if (pending.size >= IntentPushContract.MAX_QUEUED_REQUESTS) return null
        if (queuedBytes + inFlightBytes + reservedBytes + bytes > IntentPushContract.MAX_TOTAL_BUFFERED_BYTES) {
            return null
        }
        val token = nextReservationToken++
        reservations[token] = bytes
        reservedBytes += bytes
        token
    }

    /**
     * Grows an existing reservation [token] by [additionalBytes] during streaming
     * reads. Returns `false` if the aggregate budget would be exceeded.
     */
    fun growReservation(token: Long, additionalBytes: Int): Boolean = synchronized(lock) {
        if (additionalBytes <= 0) return true
        val current = reservations[token] ?: return false
        if (queuedBytes + inFlightBytes + reservedBytes + additionalBytes >
            IntentPushContract.MAX_TOTAL_BUFFERED_BYTES
        ) {
            return false
        }
        reservations[token] = current + additionalBytes
        reservedBytes += additionalBytes
        true
    }

    /**
     * Releases an uncommitted reservation (e.g. if reading/validation failed).
     */
    fun releaseReservation(token: Long) = synchronized(lock) {
        val prev = reservations.remove(token) ?: return
        reservedBytes = (reservedBytes - prev).coerceAtLeast(0)
    }

    fun attachChannel(
        channel: MethodChannel,
        isHeadless: Boolean = false,
        onHeadlessIdle: (() -> Unit)? = null,
    ) {
        var idleToNotify: (() -> Unit)? = null
        synchronized(lock) {
            if (attachedChannel === channel) {
                attachedIsHeadless = isHeadless
                onHeadlessIdleCallback = if (isHeadless) onHeadlessIdle else null
                return
            }

            // If another engine currently has an in-flight physical transfer OR
            // the physical BLE transfer fence was broken by an unacknowledged
            // forced teardown, park the replacement channel in pending state
            // rather than abandoning the active transfer or promoting a second
            // engine onto the same physical BLE radio (`OD-59` R3 P1-2).
            if (transferFenceBroken || (attachedChannel != null && inFlightRequest != null)) {
                pendingChannel = channel
                pendingIsHeadless = isHeadless
                pendingOnHeadlessIdle = if (isHeadless) onHeadlessIdle else null
                pendingDartReady = false
                return
            }

            // No in-flight transfer on the old engine. If the old engine was
            // headless, notify it to shut down cleanly and immediately switch.
            if (attachedChannel != null && attachedIsHeadless) {
                idleToNotify = onHeadlessIdleCallback
            }
            attachedChannel = channel
            attachedIsHeadless = isHeadless
            onHeadlessIdleCallback = if (isHeadless) onHeadlessIdle else null
            dartReady = false
            pendingChannel = null
            pendingIsHeadless = false
            pendingOnHeadlessIdle = null
            pendingDartReady = false
        }
        if (idleToNotify != null) {
            mainThreadPoster(Runnable { idleToNotify?.invoke() })
        }
    }

    /**
     * Detaches [channel] ONLY if it is the currently attached or pending-handoff
     * channel. Requires a non-null [MethodChannel] so headless teardown can never
     * detach an unrelated foreground engine.
     *
     * When [cancellationAcknowledged] is `false` while an [inFlightRequest] is
     * still active (e.g. forced timeout teardown or `cancelAndShutdown` channel
     * error without Dart confirming `ble.close()`), the queue latches
     * [transferFenceBroken], preserves [inFlightRequest], fails queued requests
     * fail-closed, and NEVER promotes a waiting foreground engine onto the same
     * physical BLE radio (`OD-59` R3 P1-2).
     */
    fun detachChannel(
        channel: MethodChannel,
        strandedStatus: String = "engine_detached",
        strandedError: String = "Flutter engine detached while push was in flight",
        cancellationAcknowledged: Boolean = true,
    ) {
        var stranded: QueuedIntentPushRequest? = null
        var failedQueued: List<QueuedIntentPushRequest> = emptyList()
        var shouldDrainPromoted = false
        var promotedIdleCallback: (() -> Unit)? = null

        synchronized(lock) {
            if (pendingChannel === channel) {
                pendingChannel = null
                pendingIsHeadless = false
                pendingOnHeadlessIdle = null
                pendingDartReady = false
                return
            }
            if (attachedChannel !== channel) {
                return
            }

            activeDispatchToken += 1L

            if (inFlightRequest != null && !cancellationAcknowledged) {
                transferFenceBroken = true
                transferFenceBrokenReason = strandedError
                if (!strandedInFlightNotified) {
                    strandedInFlightNotified = true
                    stranded = inFlightRequest
                }
                // Detach the dead channel, but do NOT clear inFlightRequest and
                // do NOT promote pendingChannel onto the physical BLE radio.
                attachedChannel = null
                attachedIsHeadless = false
                onHeadlessIdleCallback = null
                dartReady = false

                if (pending.isNotEmpty()) {
                    val drained = ArrayList<QueuedIntentPushRequest>(pending.size)
                    while (pending.isNotEmpty()) {
                        val item = pending.removeFirst()
                        queuedBytes = (queuedBytes - item.payloadBytes.coerceAtLeast(0))
                            .coerceAtLeast(0)
                        drained.add(item)
                    }
                    failedQueued = drained
                }
            } else {
                stranded = inFlightRequest
                inFlightRequest = null
                inFlightBytes = 0
                strandedInFlightNotified = false

                val nextCh = pendingChannel
                if (!transferFenceBroken && nextCh != null) {
                    attachedChannel = nextCh
                    attachedIsHeadless = pendingIsHeadless
                    onHeadlessIdleCallback = pendingOnHeadlessIdle
                    dartReady = pendingDartReady
                    pendingChannel = null
                    pendingIsHeadless = false
                    pendingOnHeadlessIdle = null
                    pendingDartReady = false

                    if (dartReady) {
                        if (pending.isNotEmpty()) {
                            shouldDrainPromoted = true
                        } else if (attachedIsHeadless) {
                            promotedIdleCallback = onHeadlessIdleCallback
                        }
                    }
                } else {
                    attachedChannel = null
                    attachedIsHeadless = false
                    onHeadlessIdleCallback = null
                    dartReady = false
                }
            }
        }

        if (stranded != null) {
            IntentPushContract.sendResult(
                receiver = stranded!!.resultReceiver,
                ok = false,
                status = strandedStatus,
                error = strandedError,
            )
        }
        for (req in failedQueued) {
            IntentPushContract.sendResult(
                receiver = req.resultReceiver,
                ok = false,
                status = "transfer_fence_broken",
                error = strandedError,
            )
        }
        if (shouldDrainPromoted) {
            mainThreadPoster(Runnable { drainNextOnMain() })
        } else if (promotedIdleCallback != null) {
            mainThreadPoster(Runnable { promotedIdleCallback?.invoke() })
        }
    }

    fun markDartReady(channel: MethodChannel) {
        var shouldDrain = false
        var idleCallback: (() -> Unit)? = null
        synchronized(lock) {
            if (pendingChannel === channel) {
                pendingDartReady = true
                return
            }
            if (attachedChannel !== channel) return
            dartReady = true
            if (transferFenceBroken) return
            if (inFlightRequest == null && pending.isNotEmpty()) {
                shouldDrain = true
            } else if (inFlightRequest == null && pending.isEmpty() && attachedIsHeadless) {
                idleCallback = onHeadlessIdleCallback
            }
        }
        if (shouldDrain) {
            mainThreadPoster(Runnable { drainNextOnMain() })
        } else if (idleCallback != null) {
            mainThreadPoster(Runnable { idleCallback?.invoke() })
        }
    }

    /**
     * Enqueues a validated push request, optionally consuming a pre-read
     * [reservationToken]. Rejects cleanly without allocating/evicting past
     * [IntentPushContract.MAX_QUEUED_REQUESTS] or
     * [IntentPushContract.MAX_TOTAL_BUFFERED_BYTES].
     */
    fun enqueue(
        request: QueuedIntentPushRequest,
        reservationToken: Long? = null,
    ): IntentPushEnqueueResult {
        val result: IntentPushEnqueueResult
        val shouldDispatchNow: Boolean
        var fenceReason: String? = null

        synchronized(lock) {
            if (reservationToken != null) {
                val prev = reservations.remove(reservationToken)
                if (prev != null) {
                    reservedBytes = (reservedBytes - prev).coerceAtLeast(0)
                }
            }

            if (transferFenceBroken) {
                result = IntentPushEnqueueResult.REJECTED_FENCE_BROKEN
                shouldDispatchNow = false
                fenceReason = transferFenceBrokenReason
            } else {
                val reqBytes = request.payloadBytes.coerceAtLeast(0)
                if (pending.size >= IntentPushContract.MAX_QUEUED_REQUESTS ||
                    queuedBytes + inFlightBytes + reservedBytes + reqBytes >
                    IntentPushContract.MAX_TOTAL_BUFFERED_BYTES
                ) {
                    result = IntentPushEnqueueResult.REJECTED_BUDGET_EXCEEDED
                    shouldDispatchNow = false
                } else {
                    pending.addLast(request)
                    queuedBytes += reqBytes
                    val hasEngine = attachedChannel != null || pendingChannel != null
                    result = if (hasEngine) {
                        IntentPushEnqueueResult.ENQUEUED_LIVE_ENGINE
                    } else {
                        IntentPushEnqueueResult.ENQUEUED_NEEDS_HEADLESS
                    }
                    shouldDispatchNow = attachedChannel != null &&
                        pendingChannel == null &&
                        dartReady &&
                        inFlightRequest == null
                }
            }
        }

        if (result == IntentPushEnqueueResult.REJECTED_FENCE_BROKEN) {
            IntentPushContract.sendResult(
                receiver = request.resultReceiver,
                ok = false,
                status = "transfer_fence_broken",
                error = fenceReason
                    ?: "Previous headless BLE transfer did not acknowledge cancellation",
            )
        } else if (result == IntentPushEnqueueResult.REJECTED_BUDGET_EXCEEDED) {
            IntentPushContract.sendResult(
                receiver = request.resultReceiver,
                ok = false,
                status = "queue_full",
                error = "Intent push queue memory or item budget exceeded",
            )
        } else if (shouldDispatchNow) {
            mainThreadPoster(Runnable { drainNextOnMain() })
        }
        return result
    }

    /**
     * Removes [request] from the pending queue if it has not yet started and
     * notifies its [ResultReceiver] with [status]/[error].
     */
    fun failPendingRequest(
        request: QueuedIntentPushRequest,
        status: String,
        error: String,
    ) {
        val removed = synchronized(lock) {
            val ok = pending.remove(request)
            if (ok) {
                queuedBytes = (queuedBytes - request.payloadBytes.coerceAtLeast(0)).coerceAtLeast(0)
            }
            ok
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
     * Fails all remaining pending items ONLY if no live foreground engine is
     * attached (preventing headless service teardown from failing requests
     * owned by a live foreground [MainActivity]).
     */
    fun failAllPendingIfNoForegroundEngine(status: String, error: String) {
        val drained = ArrayList<QueuedIntentPushRequest>()
        synchronized(lock) {
            if ((attachedChannel != null && !attachedIsHeadless) ||
                (pendingChannel != null && !pendingIsHeadless)
            ) {
                return
            }
            while (pending.isNotEmpty()) {
                val item = pending.removeFirst()
                queuedBytes = (queuedBytes - item.payloadBytes.coerceAtLeast(0)).coerceAtLeast(0)
                drained.add(item)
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
            if (transferFenceBroken ||
                active == null ||
                pendingChannel != null ||
                !dartReady ||
                inFlightRequest != null ||
                pending.isEmpty()
            ) {
                return
            }
            channel = active
            next = pending.removeFirst()
            val bytes = next.payloadBytes.coerceAtLeast(0)
            queuedBytes = (queuedBytes - bytes).coerceAtLeast(0)
            inFlightBytes = bytes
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
            inFlightBytes = 0
            true
        } else {
            false
        }
    }

    private fun scheduleNextOrIdle() {
        var hasMore = false
        var idleCallback: (() -> Unit)? = null
        synchronized(lock) {
            if (transferFenceBroken || inFlightRequest != null) return

            // If a replacement engine is waiting for the old engine to drain:
            // - If the old engine is headless, invoke its idle callback so Dart
            //   runs `ble.close()` and detaches via `detachChannel(oldChannel)`,
            //   which will then promote `pendingChannel`.
            // - If the old engine is NOT headless (e.g. foreground replaced by
            //   a new Activity engine), promote immediately now that the
            //   in-flight transfer has completed cleanly.
            val waiting = pendingChannel
            if (waiting != null) {
                if (attachedIsHeadless) {
                    idleCallback = onHeadlessIdleCallback
                } else {
                    attachedChannel = waiting
                    attachedIsHeadless = pendingIsHeadless
                    onHeadlessIdleCallback = pendingOnHeadlessIdle
                    dartReady = pendingDartReady
                    pendingChannel = null
                    pendingIsHeadless = false
                    pendingOnHeadlessIdle = null
                    pendingDartReady = false
                    if (dartReady) {
                        if (pending.isNotEmpty()) {
                            hasMore = true
                        } else if (attachedIsHeadless) {
                            idleCallback = onHeadlessIdleCallback
                        }
                    }
                }
            } else if (attachedChannel != null && dartReady) {
                if (pending.isNotEmpty()) {
                    hasMore = true
                } else if (attachedIsHeadless) {
                    idleCallback = onHeadlessIdleCallback
                }
            }
        }
        if (hasMore) {
            mainThreadPoster(Runnable { drainNextOnMain() })
        } else if (idleCallback != null) {
            mainThreadPoster(Runnable { idleCallback?.invoke() })
        }
    }

    internal fun resetForTest() = synchronized(lock) {
        pending.clear()
        reservations.clear()
        attachedChannel = null
        attachedIsHeadless = false
        onHeadlessIdleCallback = null
        dartReady = false
        pendingChannel = null
        pendingIsHeadless = false
        pendingOnHeadlessIdle = null
        pendingDartReady = false
        inFlightRequest = null
        activeDispatchToken = 0L
        nextReservationToken = 1L
        transferFenceBroken = false
        transferFenceBrokenReason = null
        strandedInFlightNotified = false
        queuedBytes = 0
        inFlightBytes = 0
        reservedBytes = 0
    }
}
