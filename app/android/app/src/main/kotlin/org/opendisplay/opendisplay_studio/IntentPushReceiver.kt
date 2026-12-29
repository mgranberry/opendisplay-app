package org.opendisplay.opendisplay_studio

import android.content.BroadcastReceiver
import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.ResultReceiver
import org.json.JSONException
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.nio.charset.StandardCharsets
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.Semaphore
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

/**
 * BroadcastReceiver handling external Android Intents and Tasker/Locale plugin
 * triggers (`OD-59`):
 * - `org.opendisplay.studio.ACTION_PUSH_IMAGE`
 * - `org.opendisplay.studio.ACTION_PUSH_ODL`
 * - `com.twofortyfouram.locale.intent.action.FIRE_SETTING`
 *
 * Security & reliability invariants:
 * - Every external push is gated by opt-in [IntentPushAuthStore] shared-token
 *   authentication (disabled by default) and requires an explicit `device_id`.
 * - Content URIs must reject Studio's own authority and carry an explicit
 *   per-intent `FLAG_GRANT_READ_URI_PERMISSION` grant via `intent.data` or
 *   `ClipData` (preventing confused-deputy reads via ambient persistable grants).
 * - Content-provider open/read is bounded by a `5 s` per-request watchdog that
 *   closes stalled descriptors, interrupts the worker, and finishes
 *   `PendingResult` strictly below Android's 10 s broadcast ANR window.
 * - Aggregate payload memory is reserved in [IntentPushQueue] BEFORE reading
 *   so total queued + in-flight + reserved bytes never exceeds 24 MiB.
 */
class IntentPushReceiver : BroadcastReceiver() {
    companion object {
        private const val MAX_OVERFLOW_PROVIDER_THREADS = 16
        private const val MAX_ODL_INTAKE_THREADS = 4
        private const val MAX_ODL_QUEUE_CAPACITY = 16

        /**
         * Isolated intake lanes (`OD-59` R3 P1-1):
         * - [PROVIDER_IMAGE] runs on a dedicated content-provider pool with its
         *   own admission gate so wedged Binder IPC calls can never exhaust
         *   pure-memory ODL intake.
         * - [ODL_MEMORY_ONLY] runs on a separate non-provider executor that
         *   never touches `ContentResolver`.
         */
        internal enum class IntakeLane {
            PROVIDER_IMAGE,
            ODL_MEMORY_ONLY,
        }

        internal fun classifyIntakeLane(
            action: String?,
            localeActionType: String? = null,
        ): IntakeLane = when (action) {
            IntentPushContract.ACTION_PUSH_IMAGE -> IntakeLane.PROVIDER_IMAGE
            IntentPushContract.ACTION_PUSH_ODL -> IntakeLane.ODL_MEMORY_ONLY
            IntentPushContract.ACTION_LOCALE_FIRE_SETTING -> {
                val normalized = localeActionType?.trim()?.lowercase()
                if (normalized == IntentPushContract.ACTION_TYPE_IMAGE) {
                    IntakeLane.PROVIDER_IMAGE
                } else {
                    IntakeLane.ODL_MEMORY_ONLY
                }
            }
            else -> IntakeLane.ODL_MEMORY_ONLY
        }

        internal fun classifyIntentLane(intent: Intent): IntakeLane {
            val action = intent.action
            if (action != IntentPushContract.ACTION_LOCALE_FIRE_SETTING) {
                return classifyIntakeLane(action)
            }
            val bundle = getBundleExtraSafe(intent, IntentPushContract.EXTRA_LOCALE_BUNDLE)
            val actionType = bundle?.let {
                getBundleStringSafe(it, IntentPushContract.KEY_ACTION_TYPE)
            }
            return classifyIntakeLane(action, actionType)
        }

        /**
         * Dual-lane intake router isolating external `ContentResolver` image
         * reads from pure-memory ODL pushes (`OD-59` R3 P1-1).
         */
        internal class IntakeLaneRouter(
            maxProviderConcurrent: Int = IntentPushContract.MAX_CONCURRENT_INTAKE_READS,
            maxProviderOverflowThreads: Int = MAX_OVERFLOW_PROVIDER_THREADS,
            maxOdlConcurrent: Int = IntentPushContract.MAX_CONCURRENT_INTAKE_READS,
            maxOdlThreads: Int = MAX_ODL_INTAKE_THREADS,
            maxOdlQueueCapacity: Int = MAX_ODL_QUEUE_CAPACITY,
        ) {
            private val providerWorkerSeq = AtomicInteger(1)
            private val odlWorkerSeq = AtomicInteger(1)

            internal val providerGate = IntakeAdmissionGate(maxProviderConcurrent)
            internal val odlGate = IntakeAdmissionGate(maxOdlConcurrent)

            private val providerExecutor = ThreadPoolExecutor(
                maxProviderConcurrent,
                maxProviderOverflowThreads,
                30L,
                TimeUnit.SECONDS,
                SynchronousQueue(),
            ) { runnable ->
                Thread(
                    runnable,
                    "od-intent-push-provider-${providerWorkerSeq.getAndIncrement()}",
                ).apply { isDaemon = true }
            }.apply {
                allowCoreThreadTimeOut(true)
            }

            private val odlExecutor = ThreadPoolExecutor(
                maxOdlThreads,
                maxOdlThreads,
                30L,
                TimeUnit.SECONDS,
                LinkedBlockingQueue(maxOdlQueueCapacity),
            ) { runnable ->
                Thread(
                    runnable,
                    "od-intent-push-odl-${odlWorkerSeq.getAndIncrement()}",
                ).apply { isDaemon = true }
            }.apply {
                allowCoreThreadTimeOut(true)
            }

            fun submit(
                lane: IntakeLane,
                onRejected: (status: String, error: String) -> Unit,
                onBeforeExecuteFailed: (() -> Unit)? = null,
                work: (releasePermitOnce: () -> Unit) -> Unit,
            ): Boolean {
                val gate = when (lane) {
                    IntakeLane.PROVIDER_IMAGE -> providerGate
                    IntakeLane.ODL_MEMORY_ONLY -> odlGate
                }
                val executor = when (lane) {
                    IntakeLane.PROVIDER_IMAGE -> providerExecutor
                    IntakeLane.ODL_MEMORY_ONLY -> odlExecutor
                }
                val permit = gate.tryAcquirePermit()
                if (permit == null) {
                    onRejected(
                        "busy",
                        if (lane == IntakeLane.PROVIDER_IMAGE) {
                            "Too many concurrent content-provider image reads in progress"
                        } else {
                            "Too many concurrent ODL intent pushes in progress"
                        },
                    )
                    return false
                }
                val releaseOnce = { permit.releaseOnce() }
                return try {
                    executor.execute {
                        try {
                            work(releaseOnce)
                        } catch (_: Throwable) {
                            // Never allow an uncaught worker exception to terminate the process.
                        } finally {
                            releaseOnce()
                        }
                    }
                    true
                } catch (_: RejectedExecutionException) {
                    releaseOnce()
                    onBeforeExecuteFailed?.invoke()
                    onRejected(
                        "busy",
                        if (lane == IntakeLane.PROVIDER_IMAGE) {
                            "Content-provider image intake worker pool is saturated"
                        } else {
                            "ODL intent push worker pool is saturated"
                        },
                    )
                    false
                } catch (_: Throwable) {
                    releaseOnce()
                    onBeforeExecuteFailed?.invoke()
                    false
                }
            }

            fun shutdownNow() {
                providerExecutor.shutdownNow()
                odlExecutor.shutdownNow()
            }
        }

        private val intakeRouter = IntakeLaneRouter()

        private val deadlineScheduler = Executors.newSingleThreadScheduledExecutor { runnable ->
            Thread(runnable, "od-intent-push-watchdog").apply { isDaemon = true }
        }

        /**
         * Typed admission gate whose permit can be released **at most once**
         * either when the worker finishes OR when the 5 s watchdog fires
         * (`P1-4`), preventing blocked content providers from permanently
         * exhausting intake capacity.
         */
        internal class IntakeAdmissionGate(maxConcurrent: Int) {
            private val semaphore = Semaphore(maxConcurrent)

            fun tryAcquirePermit(): Permit? {
                return if (semaphore.tryAcquire()) Permit(semaphore) else null
            }

            fun availablePermits(): Int = semaphore.availablePermits()

            class Permit(private val semaphore: Semaphore) {
                private val released = AtomicBoolean(false)

                fun releaseOnce() {
                    if (released.compareAndSet(false, true)) {
                        semaphore.release()
                    }
                }

                fun isReleased(): Boolean = released.get()
            }
        }

        /**
         * Exhaustive result of [SingleShotResponder.claimForQueue] (`P1-5`):
         * distinguishes a successful claim with a `null` [ResultReceiver] from
         * a failed claim after a timeout or prior completion.
         */
        internal sealed class ClaimResult {
            data class Claimed(val receiver: ResultReceiver?) : ClaimResult()
            data object AlreadyCompleted : ClaimResult()
        }

        internal class SingleShotResponder(private val receiver: ResultReceiver?) {
            private val completed = AtomicBoolean(false)

            fun send(ok: Boolean, status: String, error: String? = null) {
                if (completed.compareAndSet(false, true)) {
                    IntentPushContract.sendResult(receiver, ok, status, error)
                }
            }

            fun isCompleted(): Boolean = completed.get()

            /**
             * Atomically claims single-completion ownership for queueing ONLY
             * if [timedOut] is false and no response has been sent yet (`P1-5`).
             */
            fun claimForQueue(timedOut: AtomicBoolean): ClaimResult {
                if (timedOut.get()) return ClaimResult.AlreadyCompleted
                return if (completed.compareAndSet(false, true)) {
                    ClaimResult.Claimed(receiver)
                } else {
                    ClaimResult.AlreadyCompleted
                }
            }
        }

        /**
         * Safe cast helper for untrusted `< API 33` Parcelable extras (`P1-2`).
         */
        internal fun safeCastResultReceiver(raw: Any?): ResultReceiver? {
            return raw as? ResultReceiver
        }

        /**
         * Bounded intake entry point for direct [MainActivity] intent pushes
         * (`P1-4` / R3 `P1-1`), routing through [intakeRouter] so pure-memory
         * ODL pushes are isolated from blocked content-provider image reads.
         */
        internal fun submitDirectIntent(context: Context, intent: Intent) {
            val action = intent.action ?: return
            if (action != IntentPushContract.ACTION_PUSH_IMAGE &&
                action != IntentPushContract.ACTION_PUSH_ODL &&
                action != IntentPushContract.ACTION_LOCALE_FIRE_SETTING
            ) {
                return
            }
            val lane = classifyIntentLane(intent)
            val appContext = context.applicationContext
            intakeRouter.submit(
                lane = lane,
                onRejected = { status, error ->
                    IntentPushContract.sendResult(
                        receiver = getResultReceiverCompat(intent),
                        ok = false,
                        status = status,
                        error = error,
                    )
                },
            ) { releasePermitOnce ->
                handleIncomingIntent(
                    context = appContext,
                    intent = intent,
                    onComplete = releasePermitOnce,
                )
            }
        }

        internal fun handleIncomingIntent(
            context: Context,
            intent: Intent,
            onComplete: (() -> Unit)? = null,
        ) {
            val action = intent.action
            if (action == null) {
                onComplete?.invoke()
                return
            }
            var responder: SingleShotResponder? = null
            val activeCloseable = AtomicReference<Closeable?>(null)
            val workerThread = Thread.currentThread()
            val timedOut = AtomicBoolean(false)

            val watchdog = deadlineScheduler.schedule(
                {
                    timedOut.set(true)
                    try {
                        activeCloseable.getAndSet(null)?.close()
                    } catch (_: Throwable) {
                    }
                    workerThread.interrupt()
                    responder?.send(
                        ok = false,
                        status = "read_timeout",
                        error = "Content provider read exceeded ${IntentPushContract.CONTENT_READ_TIMEOUT_MS / 1000}s deadline",
                    )
                    onComplete?.invoke()
                },
                IntentPushContract.CONTENT_READ_TIMEOUT_MS,
                TimeUnit.MILLISECONDS,
            )

            try {
                when (action) {
                    IntentPushContract.ACTION_PUSH_IMAGE -> {
                        val suppliedToken = getStringExtraSafe(intent, IntentPushContract.EXTRA_PUSH_TOKEN)
                        val rawDeviceId = getStringExtraSafe(intent, IntentPushContract.EXTRA_DEVICE_ID)
                        val authOutcome = IntentPushAuthStore.verifyToken(
                            context = context,
                            suppliedToken = suppliedToken,
                            requestActionType = IntentPushContract.ACTION_TYPE_IMAGE,
                            requestDeviceId = rawDeviceId,
                        )
                        val activeResponder = SingleShotResponder(getResultReceiverCompat(intent))
                        responder = activeResponder
                        if (authOutcome is IntentPushAuthStore.AuthOutcome.Rejected) {
                            activeResponder.send(
                                ok = false,
                                status = "unauthorized",
                                error = authOutcome.error,
                            )
                            return
                        }

                        val uri = getUriExtraCompat(intent, Intent.EXTRA_STREAM) ?: intent.data
                        processImagePush(
                            context = context,
                            intent = intent,
                            uri = uri,
                            rawDeviceId = rawDeviceId,
                            rawDitherPreset = getStringExtraSafe(intent, IntentPushContract.EXTRA_DITHER_PRESET)
                                ?: getStringExtraSafe(intent, IntentPushContract.EXTRA_DITHER_MODE),
                            rawRefreshMode = getStringExtraSafe(intent, IntentPushContract.EXTRA_REFRESH_MODE),
                            source = "intent",
                            responder = activeResponder,
                            activeCloseable = activeCloseable,
                            timedOut = timedOut,
                        )
                    }

                    IntentPushContract.ACTION_PUSH_ODL -> {
                        val suppliedToken = getStringExtraSafe(intent, IntentPushContract.EXTRA_PUSH_TOKEN)
                        val rawDeviceId = getStringExtraSafe(intent, IntentPushContract.EXTRA_DEVICE_ID)
                        val authOutcome = IntentPushAuthStore.verifyToken(
                            context = context,
                            suppliedToken = suppliedToken,
                            requestActionType = IntentPushContract.ACTION_TYPE_ODL,
                            requestDeviceId = rawDeviceId,
                        )
                        val activeResponder = SingleShotResponder(getResultReceiverCompat(intent))
                        responder = activeResponder
                        if (authOutcome is IntentPushAuthStore.AuthOutcome.Rejected) {
                            activeResponder.send(
                                ok = false,
                                status = "unauthorized",
                                error = authOutcome.error,
                            )
                            return
                        }

                        processOdlPush(
                            context = context,
                            rawOdlJson = getStringExtraSafe(intent, IntentPushContract.EXTRA_ODL_JSON),
                            rawDeviceId = rawDeviceId,
                            rawRefreshMode = getStringExtraSafe(intent, IntentPushContract.EXTRA_REFRESH_MODE),
                            source = "intent",
                            responder = activeResponder,
                            timedOut = timedOut,
                        )
                    }

                    IntentPushContract.ACTION_LOCALE_FIRE_SETTING -> {
                        val bundle = getBundleExtraSafe(intent, IntentPushContract.EXTRA_LOCALE_BUNDLE)
                        if (bundle == null) {
                            val activeResponder = SingleShotResponder(getResultReceiverCompat(intent))
                            responder = activeResponder
                            activeResponder.send(
                                ok = false,
                                status = "invalid_bundle",
                                error = "Missing Tasker/Locale EXTRA_BUNDLE",
                            )
                            return
                        }
                        val suppliedToken = getBundleStringSafe(bundle, IntentPushContract.EXTRA_PUSH_TOKEN)
                            ?: getStringExtraSafe(intent, IntentPushContract.EXTRA_PUSH_TOKEN)
                        val actionType = getBundleStringSafe(bundle, IntentPushContract.KEY_ACTION_TYPE)
                            ?.trim()
                            ?.lowercase()
                        val rawDeviceId = getBundleStringSafe(bundle, IntentPushContract.EXTRA_DEVICE_ID)
                        val authOutcome = IntentPushAuthStore.verifyToken(
                            context = context,
                            suppliedToken = suppliedToken,
                            requestActionType = actionType,
                            requestDeviceId = rawDeviceId,
                        )
                        val activeResponder = SingleShotResponder(getResultReceiverCompat(intent))
                        responder = activeResponder
                        if (authOutcome is IntentPushAuthStore.AuthOutcome.Rejected) {
                            activeResponder.send(
                                ok = false,
                                status = "unauthorized",
                                error = authOutcome.error,
                            )
                            return
                        }

                        processLocaleFireSetting(
                            context = context,
                            intent = intent,
                            bundle = bundle,
                            responder = activeResponder,
                            activeCloseable = activeCloseable,
                            timedOut = timedOut,
                        )
                    }
                }
            } catch (_: Throwable) {
                responder?.send(
                    ok = false,
                    status = "malformed_intent",
                    error = "Malformed or unreadable intent extras",
                )
            } finally {
                watchdog.cancel(false)
                // Clear interrupt flag on pooled worker thread before reuse.
                Thread.interrupted()
                onComplete?.invoke()
            }
        }

        private fun processLocaleFireSetting(
            context: Context,
            intent: Intent,
            bundle: Bundle,
            responder: SingleShotResponder,
            activeCloseable: AtomicReference<Closeable?>,
            timedOut: AtomicBoolean,
        ) {
            val actionType = bundle.getString(IntentPushContract.KEY_ACTION_TYPE)
                ?.trim()
                ?.lowercase()
            val rawDeviceId = bundle.getString(IntentPushContract.EXTRA_DEVICE_ID)
            val rawRefreshMode = bundle.getString(IntentPushContract.EXTRA_REFRESH_MODE)

            when (actionType) {
                IntentPushContract.ACTION_TYPE_IMAGE -> {
                    val uriStr = bundle.getString(IntentPushContract.KEY_IMAGE_URI)?.trim()
                    val uri = if (uriStr.isNullOrEmpty()) null else Uri.parse(uriStr)
                    processImagePush(
                        context = context,
                        intent = intent,
                        uri = uri,
                        rawDeviceId = rawDeviceId,
                        rawDitherPreset = bundle.getString(IntentPushContract.EXTRA_DITHER_PRESET)
                            ?: bundle.getString(IntentPushContract.EXTRA_DITHER_MODE),
                        rawRefreshMode = rawRefreshMode,
                        source = "tasker",
                        responder = responder,
                        activeCloseable = activeCloseable,
                        timedOut = timedOut,
                    )
                }

                IntentPushContract.ACTION_TYPE_ODL -> {
                    processOdlPush(
                        context = context,
                        rawOdlJson = getBundleStringSafe(bundle, IntentPushContract.EXTRA_ODL_JSON),
                        rawDeviceId = rawDeviceId,
                        rawRefreshMode = rawRefreshMode,
                        source = "tasker",
                        responder = responder,
                        timedOut = timedOut,
                    )
                }

                else -> {
                    responder.send(
                        ok = false,
                        status = "invalid_action",
                        error = "Unsupported Tasker action_type: ${actionType ?: "<missing>"}",
                    )
                }
            }
        }

        private fun collectClipDataUriStrings(intent: Intent): List<String> {
            val clip = intent.clipData ?: return emptyList()
            val out = ArrayList<String>(clip.itemCount)
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i)?.uri?.toString()?.let { out.add(it) }
            }
            return out
        }

        private fun processImagePush(
            context: Context,
            intent: Intent,
            uri: Uri?,
            rawDeviceId: String?,
            rawDitherPreset: String?,
            rawRefreshMode: String?,
            source: String,
            responder: SingleShotResponder,
            activeCloseable: AtomicReference<Closeable?>,
            timedOut: AtomicBoolean,
        ) {
            if (uri == null) {
                responder.send(
                    ok = false,
                    status = "missing_uri",
                    error = "Image push requires a content:// URI via EXTRA_STREAM or intent.data",
                )
                return
            }
            if (!IntentPushContract.isAllowedContentUriScheme(uri.scheme)) {
                responder.send(
                    ok = false,
                    status = "invalid_uri_scheme",
                    error = "Only content:// URIs are allowed (got scheme '${uri.scheme ?: "none"}')",
                )
                return
            }
            if (IntentPushContract.isForbiddenUriAuthority(uri.authority, context.packageName)) {
                responder.send(
                    ok = false,
                    status = "forbidden_uri_authority",
                    error = "Content URI authority '${uri.authority ?: "<missing>"}' is not permitted",
                )
                return
            }
            val hasExplicitGrant = IntentPushContract.hasExplicitGrantForUri(
                intentFlags = intent.flags,
                flagGrantReadUriPermission = Intent.FLAG_GRANT_READ_URI_PERMISSION,
                targetUriString = uri.toString(),
                intentDataUriString = intent.data?.toString(),
                clipDataUriStrings = collectClipDataUriStrings(intent),
            )
            if (!hasExplicitGrant) {
                responder.send(
                    ok = false,
                    status = "uri_grant_required",
                    error = "Image content:// URI requires FLAG_GRANT_READ_URI_PERMISSION on intent.data or ClipData",
                )
                return
            }

            val (deviceId, deviceErr) = IntentPushContract.normalizeDeviceId(rawDeviceId, required = true)
            if (deviceErr != null || deviceId == null) {
                val status = if (rawDeviceId.isNullOrBlank()) "missing_device_id" else "invalid_device_id"
                responder.send(false, status, deviceErr ?: "device_id is required")
                return
            }
            val (ditherPreset, ditherErr) = IntentPushContract.normalizeDitherPreset(rawDitherPreset)
            if (ditherErr != null) {
                responder.send(false, "invalid_dither_preset", ditherErr)
                return
            }
            val (refreshMode, refreshErr) = IntentPushContract.normalizeRefreshMode(rawRefreshMode)
            if (refreshErr != null) {
                responder.send(false, "invalid_refresh_mode", refreshErr)
                return
            }

            // Pre-flight queue capacity before opening the content provider.
            if (!IntentPushQueue.canAcceptNewRequest()) {
                responder.send(
                    ok = false,
                    status = "queue_full",
                    error = "Intent push queue memory or item budget exceeded",
                )
                return
            }

            val resolver = context.applicationContext.contentResolver
            val mimeType = try {
                resolver.getType(uri)
            } catch (_: SecurityException) {
                null
            }
            if (mimeType != null && !mimeType.startsWith("image/")) {
                responder.send(
                    ok = false,
                    status = "unsupported_mime",
                    error = "Unsupported MIME type: $mimeType",
                )
                return
            }

            // Reserve 0 bytes up front to track incremental allocations against
            // IntentPushQueue's 24 MiB aggregate budget.
            val reservationToken = IntentPushQueue.tryReserveBytes(0)
            if (reservationToken == null) {
                responder.send(
                    ok = false,
                    status = "queue_full",
                    error = "Intent push queue memory or item budget exceeded",
                )
                return
            }

            var reservationConsumed = false
            try {
                val readOutcome = readBoundedContentUri(
                    resolver = resolver,
                    uri = uri,
                    maxBytes = IntentPushContract.MAX_IMAGE_BYTES,
                    reservationToken = reservationToken,
                    activeCloseable = activeCloseable,
                    timedOut = timedOut,
                )
                if (timedOut.get() || responder.isCompleted()) return

                val bytes = readOutcome.bytes
                if (bytes == null) {
                    responder.send(
                        ok = false,
                        status = readOutcome.errorStatus ?: "read_failed",
                        error = readOutcome.errorMessage ?: "Unable to read image content URI",
                    )
                    return
                }
                if (bytes.isEmpty()) {
                    responder.send(
                        ok = false,
                        status = "empty_image",
                        error = "Image payload is empty",
                    )
                    return
                }
                if (!IntentPushContract.hasSupportedImageMagic(bytes)) {
                    responder.send(
                        ok = false,
                        status = "invalid_image_format",
                        error = "Payload does not match a supported image format (PNG, JPEG, GIF, WebP, BMP)",
                    )
                    return
                }

                val claimed = responder.claimForQueue(timedOut)
                if (claimed !is ClaimResult.Claimed) return
                val args = linkedMapOf<String, Any?>(
                    "image_bytes" to bytes,
                    "device_id" to deviceId,
                    "dither_preset" to ditherPreset,
                    "refresh_mode" to refreshMode,
                    "mime_type" to mimeType,
                    "source" to source,
                )
                reservationConsumed = true
                enqueueAndWakeIfNeeded(
                    context = context,
                    request = QueuedIntentPushRequest(
                        method = "pushImage",
                        arguments = args,
                        payloadBytes = bytes.size,
                        resultReceiver = claimed.receiver,
                    ),
                    reservationToken = reservationToken,
                )
            } finally {
                if (!reservationConsumed) {
                    IntentPushQueue.releaseReservation(reservationToken)
                }
            }
        }

        private fun processOdlPush(
            context: Context,
            rawOdlJson: String?,
            rawDeviceId: String?,
            rawRefreshMode: String?,
            source: String,
            responder: SingleShotResponder,
            timedOut: AtomicBoolean,
        ) {
            if (timedOut.get() || responder.isCompleted()) return
            val (deviceId, deviceErr) = IntentPushContract.normalizeDeviceId(rawDeviceId, required = true)
            if (deviceErr != null || deviceId == null) {
                val status = if (rawDeviceId.isNullOrBlank()) "missing_device_id" else "invalid_device_id"
                responder.send(false, status, deviceErr ?: "device_id is required")
                return
            }
            val (validatedJson, odlErr) = IntentPushContract.validateOdlJsonBytes(rawOdlJson)
            if (odlErr != null || validatedJson == null) {
                responder.send(
                    ok = false,
                    status = odlErr?.first ?: "invalid_odl_json",
                    error = odlErr?.second ?: "Invalid ODL JSON payload",
                )
                return
            }
            try {
                JSONObject(validatedJson)
            } catch (err: JSONException) {
                responder.send(
                    ok = false,
                    status = "invalid_odl_json",
                    error = err.message ?: "Malformed ODL JSON object",
                )
                return
            }

            val (refreshMode, refreshErr) = IntentPushContract.normalizeRefreshMode(rawRefreshMode)
            if (refreshErr != null) {
                responder.send(false, "invalid_refresh_mode", refreshErr)
                return
            }

            val payloadSize = validatedJson.toByteArray(StandardCharsets.UTF_8).size
            val claimed = responder.claimForQueue(timedOut)
            if (claimed !is ClaimResult.Claimed) return
            val args = linkedMapOf<String, Any?>(
                "odl_json" to validatedJson,
                "device_id" to deviceId,
                "refresh_mode" to refreshMode,
                "source" to source,
            )
            enqueueAndWakeIfNeeded(
                context = context,
                request = QueuedIntentPushRequest(
                    method = "pushOdl",
                    arguments = args,
                    payloadBytes = payloadSize,
                    resultReceiver = claimed.receiver,
                ),
            )
        }

        private fun enqueueAndWakeIfNeeded(
            context: Context,
            request: QueuedIntentPushRequest,
            reservationToken: Long? = null,
        ) {
            when (IntentPushQueue.enqueue(request, reservationToken)) {
                IntentPushEnqueueResult.ENQUEUED_LIVE_ENGINE -> Unit
                IntentPushEnqueueResult.REJECTED_BUDGET_EXCEEDED -> Unit
                IntentPushEnqueueResult.REJECTED_FENCE_BROKEN -> Unit
                IntentPushEnqueueResult.ENQUEUED_NEEDS_HEADLESS -> {
                    val startError = IntentPushBackgroundService.startForQueuedWork(context)
                    if (startError != null) {
                        IntentPushQueue.failPendingRequest(
                            request = request,
                            status = "background_restricted",
                            error = startError,
                        )
                    }
                }
            }
        }

        private data class BoundedReadResult(
            val bytes: ByteArray? = null,
            val errorStatus: String? = null,
            val errorMessage: String? = null,
        )

        private fun readBoundedContentUri(
            resolver: ContentResolver,
            uri: Uri,
            maxBytes: Int,
            reservationToken: Long,
            activeCloseable: AtomicReference<Closeable?>,
            timedOut: AtomicBoolean,
        ): BoundedReadResult {
            return try {
                val afd = try {
                    resolver.openAssetFileDescriptor(uri, "r")
                } catch (_: FileNotFoundException) {
                    null
                }
                if (afd != null) {
                    activeCloseable.set(afd)
                    try {
                        afd.use { descriptor ->
                            if (timedOut.get()) {
                                return BoundedReadResult(
                                    errorStatus = "read_timeout",
                                    errorMessage = "Content provider read timed out",
                                )
                            }
                            val declaredLength = descriptor.length
                            if (declaredLength > maxBytes.toLong()) {
                                return BoundedReadResult(
                                    errorStatus = "payload_too_large",
                                    errorMessage = "Image exceeds 16 MiB limit ($declaredLength bytes)",
                                )
                            }
                            if (declaredLength > 0 && declaredLength > IntentPushQueue.remainingByteBudget().toLong()) {
                                return BoundedReadResult(
                                    errorStatus = "queue_full",
                                    errorMessage = "Image exceeds remaining queue memory budget",
                                )
                            }
                            descriptor.createInputStream().use { input ->
                                activeCloseable.set(input)
                                readBoundedStream(input, maxBytes, reservationToken, timedOut)
                            }
                        }
                    } finally {
                        activeCloseable.set(null)
                    }
                } else {
                    val stream = resolver.openInputStream(uri)
                        ?: return BoundedReadResult(
                            errorStatus = "stream_unavailable",
                            errorMessage = "Content URI stream unavailable",
                        )
                    activeCloseable.set(stream)
                    try {
                        stream.use { input ->
                            readBoundedStream(input, maxBytes, reservationToken, timedOut)
                        }
                    } finally {
                        activeCloseable.set(null)
                    }
                }
            } catch (sec: SecurityException) {
                BoundedReadResult(
                    errorStatus = "permission_denied",
                    errorMessage = sec.message ?: "Permission denied reading content URI",
                )
            } catch (io: IOException) {
                if (timedOut.get()) {
                    BoundedReadResult(
                        errorStatus = "read_timeout",
                        errorMessage = "Content provider read timed out",
                    )
                } else {
                    BoundedReadResult(
                        errorStatus = "read_failed",
                        errorMessage = io.message ?: "I/O error reading content URI",
                    )
                }
            }
        }

        private fun readBoundedStream(
            input: InputStream,
            maxBytes: Int,
            reservationToken: Long,
            timedOut: AtomicBoolean,
        ): BoundedReadResult {
            val out = ByteArrayOutputStream()
            val buf = ByteArray(16 * 1024)
            var total = 0
            while (!timedOut.get() && !Thread.currentThread().isInterrupted) {
                val read = input.read(buf)
                if (read < 0) break
                total += read
                if (total > maxBytes) {
                    return BoundedReadResult(
                        errorStatus = "payload_too_large",
                        errorMessage = "Image exceeds 16 MiB limit",
                    )
                }
                if (!IntentPushQueue.growReservation(reservationToken, read)) {
                    return BoundedReadResult(
                        errorStatus = "queue_full",
                        errorMessage = "Intent push queue memory budget exceeded while reading",
                    )
                }
                out.write(buf, 0, read)
            }
            if (timedOut.get() || Thread.currentThread().isInterrupted) {
                return BoundedReadResult(
                    errorStatus = "read_timeout",
                    errorMessage = "Content provider read timed out",
                )
            }
            return BoundedReadResult(bytes = out.toByteArray())
        }

        private fun getStringExtraSafe(intent: Intent, key: String): String? {
            return try {
                intent.getStringExtra(key)
            } catch (_: Throwable) {
                null
            }
        }

        private fun getBundleExtraSafe(intent: Intent, key: String): Bundle? {
            return try {
                intent.getBundleExtra(key)
            } catch (_: Throwable) {
                null
            }
        }

        private fun getBundleStringSafe(bundle: Bundle, key: String): String? {
            return try {
                bundle.getString(key)
            } catch (_: Throwable) {
                null
            }
        }

        @Suppress("DEPRECATION")
        private fun getUriExtraCompat(intent: Intent, key: String): Uri? {
            return try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(key, Uri::class.java)
                } else {
                    intent.extras?.get(key) as? Uri
                }
            } catch (_: Throwable) {
                null
            }
        }

        @Suppress("DEPRECATION")
        private fun getResultReceiverCompat(intent: Intent): ResultReceiver? {
            return try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(
                        IntentPushContract.EXTRA_RESULT_RECEIVER,
                        ResultReceiver::class.java,
                    )
                } else {
                    safeCastResultReceiver(
                        intent.extras?.get(IntentPushContract.EXTRA_RESULT_RECEIVER),
                    )
                }
            } catch (_: Throwable) {
                null
            }
        }
    }

    override fun onReceive(context: Context, intent: Intent?) {
        if (intent == null) return
        val action = intent.action ?: return
        if (action != IntentPushContract.ACTION_PUSH_IMAGE &&
            action != IntentPushContract.ACTION_PUSH_ODL &&
            action != IntentPushContract.ACTION_LOCALE_FIRE_SETTING
        ) {
            return
        }

        val lane = classifyIntentLane(intent)
        val pendingResult = goAsync()
        val finished = AtomicBoolean(false)
        val finishPendingResultOnce = {
            if (finished.compareAndSet(false, true)) {
                try {
                    pendingResult.finish()
                } catch (_: Throwable) {
                }
            }
        }
        val appContext = context.applicationContext
        val accepted = intakeRouter.submit(
            lane = lane,
            onRejected = { status, error ->
                finishPendingResultOnce()
                IntentPushContract.sendResult(
                    receiver = getResultReceiverCompat(intent),
                    ok = false,
                    status = status,
                    error = error,
                )
            },
            onBeforeExecuteFailed = finishPendingResultOnce,
        ) { releasePermitOnce ->
            val finishAndReleaseOnce = {
                finishPendingResultOnce()
                releasePermitOnce()
            }
            try {
                handleIncomingIntent(
                    context = appContext,
                    intent = intent,
                    onComplete = finishAndReleaseOnce,
                )
            } finally {
                finishAndReleaseOnce()
            }
        }
        if (!accepted) {
            finishPendingResultOnce()
        }
    }
}
