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
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.util.concurrent.Executors

/**
 * BroadcastReceiver handling external Android Intents and Tasker/Locale plugin
 * triggers (`OD-59`):
 * - `org.opendisplay.studio.ACTION_PUSH_IMAGE`
 * - `org.opendisplay.studio.ACTION_PUSH_ODL`
 * - `com.twofortyfouram.locale.intent.action.FIRE_SETTING`
 *
 * All payload validation (URI scheme, byte caps, image magic, ODL JSON syntax)
 * happens before waking Flutter or touching device I/O. All `InputStream` and
 * `AssetFileDescriptor` handles are closed deterministically via `.use {}`.
 */
class IntentPushReceiver : BroadcastReceiver() {
    companion object {
        private val ioExecutor = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "od-intent-push-io").apply { isDaemon = true }
        }

        internal fun handleIncomingIntent(context: Context, intent: Intent) {
            val action = intent.action ?: return
            val receiver = getResultReceiverCompat(intent)
            when (action) {
                IntentPushContract.ACTION_PUSH_IMAGE -> {
                    val uri = getUriExtraCompat(intent, Intent.EXTRA_STREAM) ?: intent.data
                    processImagePush(
                        context = context,
                        uri = uri,
                        rawDeviceId = intent.getStringExtra(IntentPushContract.EXTRA_DEVICE_ID),
                        rawDitherPreset = intent.getStringExtra(IntentPushContract.EXTRA_DITHER_PRESET)
                            ?: intent.getStringExtra(IntentPushContract.EXTRA_DITHER_MODE),
                        rawRefreshMode = intent.getStringExtra(IntentPushContract.EXTRA_REFRESH_MODE),
                        source = "intent",
                        resultReceiver = receiver,
                    )
                }

                IntentPushContract.ACTION_PUSH_ODL -> {
                    processOdlPush(
                        context = context,
                        rawOdlJson = intent.getStringExtra(IntentPushContract.EXTRA_ODL_JSON),
                        rawDeviceId = intent.getStringExtra(IntentPushContract.EXTRA_DEVICE_ID),
                        rawRefreshMode = intent.getStringExtra(IntentPushContract.EXTRA_REFRESH_MODE),
                        source = "intent",
                        resultReceiver = receiver,
                    )
                }

                IntentPushContract.ACTION_LOCALE_FIRE_SETTING -> {
                    val bundle = intent.getBundleExtra(IntentPushContract.EXTRA_LOCALE_BUNDLE)
                    if (bundle == null) {
                        IntentPushContract.sendResult(
                            receiver,
                            ok = false,
                            status = "invalid_bundle",
                            error = "Missing Tasker/Locale EXTRA_BUNDLE",
                        )
                        return
                    }
                    processLocaleFireSetting(context, bundle, receiver)
                }
            }
        }

        private fun processLocaleFireSetting(
            context: Context,
            bundle: Bundle,
            resultReceiver: ResultReceiver?,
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
                        uri = uri,
                        rawDeviceId = rawDeviceId,
                        rawDitherPreset = bundle.getString(IntentPushContract.EXTRA_DITHER_PRESET)
                            ?: bundle.getString(IntentPushContract.EXTRA_DITHER_MODE),
                        rawRefreshMode = rawRefreshMode,
                        source = "tasker",
                        resultReceiver = resultReceiver,
                    )
                }

                IntentPushContract.ACTION_TYPE_ODL -> {
                    processOdlPush(
                        context = context,
                        rawOdlJson = bundle.getString(IntentPushContract.EXTRA_ODL_JSON),
                        rawDeviceId = rawDeviceId,
                        rawRefreshMode = rawRefreshMode,
                        source = "tasker",
                        resultReceiver = resultReceiver,
                    )
                }

                else -> {
                    IntentPushContract.sendResult(
                        resultReceiver,
                        ok = false,
                        status = "invalid_action",
                        error = "Unsupported Tasker action_type: ${actionType ?: "<missing>"}",
                    )
                }
            }
        }

        private fun processImagePush(
            context: Context,
            uri: Uri?,
            rawDeviceId: String?,
            rawDitherPreset: String?,
            rawRefreshMode: String?,
            source: String,
            resultReceiver: ResultReceiver?,
        ) {
            if (uri == null) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "missing_uri",
                    error = "Image push requires a content:// URI via EXTRA_STREAM or intent.data",
                )
                return
            }
            if (!IntentPushContract.isAllowedContentUriScheme(uri.scheme)) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "invalid_uri_scheme",
                    error = "Only content:// URIs are allowed (got scheme '${uri.scheme ?: "none"}')",
                )
                return
            }
            val (deviceId, deviceErr) = IntentPushContract.normalizeDeviceId(rawDeviceId)
            if (deviceErr != null) {
                IntentPushContract.sendResult(resultReceiver, false, "invalid_device_id", deviceErr)
                return
            }
            val (ditherPreset, ditherErr) = IntentPushContract.normalizeDitherPreset(rawDitherPreset)
            if (ditherErr != null) {
                IntentPushContract.sendResult(resultReceiver, false, "invalid_dither_preset", ditherErr)
                return
            }
            val (refreshMode, refreshErr) = IntentPushContract.normalizeRefreshMode(rawRefreshMode)
            if (refreshErr != null) {
                IntentPushContract.sendResult(resultReceiver, false, "invalid_refresh_mode", refreshErr)
                return
            }

            val resolver = context.applicationContext.contentResolver
            val mimeType = try {
                resolver.getType(uri)
            } catch (_: SecurityException) {
                null
            }
            if (mimeType != null && !mimeType.startsWith("image/")) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "unsupported_mime",
                    error = "Unsupported MIME type: $mimeType",
                )
                return
            }

            val readOutcome = readBoundedContentUri(resolver, uri, IntentPushContract.MAX_IMAGE_BYTES)
            val bytes = readOutcome.bytes
            if (bytes == null) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = readOutcome.errorStatus ?: "read_failed",
                    error = readOutcome.errorMessage ?: "Unable to read image content URI",
                )
                return
            }
            if (bytes.isEmpty()) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "empty_image",
                    error = "Image payload is empty",
                )
                return
            }
            if (!IntentPushContract.hasSupportedImageMagic(bytes)) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "invalid_image_format",
                    error = "Payload does not match a supported image format (PNG, JPEG, GIF, WebP, BMP)",
                )
                return
            }

            val args = linkedMapOf<String, Any?>(
                "image_bytes" to bytes,
                "device_id" to deviceId,
                "dither_preset" to ditherPreset,
                "refresh_mode" to refreshMode,
                "mime_type" to mimeType,
                "source" to source,
            )
            enqueueAndWakeIfNeeded(
                context = context,
                request = QueuedIntentPushRequest(
                    method = "pushImage",
                    arguments = args,
                    resultReceiver = resultReceiver,
                ),
            )
        }

        private fun processOdlPush(
            context: Context,
            rawOdlJson: String?,
            rawDeviceId: String?,
            rawRefreshMode: String?,
            source: String,
            resultReceiver: ResultReceiver?,
        ) {
            val (validatedJson, odlErr) = IntentPushContract.validateOdlJsonBytes(rawOdlJson)
            if (odlErr != null || validatedJson == null) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = odlErr?.first ?: "invalid_odl_json",
                    error = odlErr?.second ?: "Invalid ODL JSON payload",
                )
                return
            }
            try {
                JSONObject(validatedJson)
            } catch (err: JSONException) {
                IntentPushContract.sendResult(
                    resultReceiver,
                    ok = false,
                    status = "invalid_odl_json",
                    error = err.message ?: "Malformed ODL JSON object",
                )
                return
            }

            val (deviceId, deviceErr) = IntentPushContract.normalizeDeviceId(rawDeviceId)
            if (deviceErr != null) {
                IntentPushContract.sendResult(resultReceiver, false, "invalid_device_id", deviceErr)
                return
            }
            val (refreshMode, refreshErr) = IntentPushContract.normalizeRefreshMode(rawRefreshMode)
            if (refreshErr != null) {
                IntentPushContract.sendResult(resultReceiver, false, "invalid_refresh_mode", refreshErr)
                return
            }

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
                    resultReceiver = resultReceiver,
                ),
            )
        }

        private fun enqueueAndWakeIfNeeded(
            context: Context,
            request: QueuedIntentPushRequest,
        ) {
            val deliveredToLiveEngine = IntentPushQueue.enqueue(request)
            if (!deliveredToLiveEngine) {
                val appCtx = context.applicationContext
                val launch = Intent(appCtx, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                    putExtra(IntentPushContract.EXTRA_WAKE_FOR_QUEUED_PUSH, true)
                }
                try {
                    appCtx.startActivity(launch)
                } catch (err: Exception) {
                    IntentPushContract.sendResult(
                        request.resultReceiver,
                        ok = false,
                        status = "wake_failed",
                        error = err.message ?: "Unable to launch Studio activity for cold-start push",
                    )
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
        ): BoundedReadResult {
            return try {
                val afd = try {
                    resolver.openAssetFileDescriptor(uri, "r")
                } catch (_: FileNotFoundException) {
                    null
                }
                if (afd != null) {
                    afd.use { descriptor ->
                        val declaredLength = descriptor.length
                        if (declaredLength > maxBytes.toLong()) {
                            return BoundedReadResult(
                                errorStatus = "payload_too_large",
                                errorMessage = "Image exceeds 16 MiB limit ($declaredLength bytes)",
                            )
                        }
                        descriptor.createInputStream().use { input ->
                            readBoundedStream(input, maxBytes)
                        }
                    }
                } else {
                    val stream = resolver.openInputStream(uri)
                        ?: return BoundedReadResult(
                            errorStatus = "stream_unavailable",
                            errorMessage = "Content URI stream unavailable",
                        )
                    stream.use { input ->
                        readBoundedStream(input, maxBytes)
                    }
                }
            } catch (sec: SecurityException) {
                BoundedReadResult(
                    errorStatus = "permission_denied",
                    errorMessage = sec.message ?: "Permission denied reading content URI",
                )
            } catch (io: IOException) {
                BoundedReadResult(
                    errorStatus = "read_failed",
                    errorMessage = io.message ?: "I/O error reading content URI",
                )
            }
        }

        private fun readBoundedStream(input: InputStream, maxBytes: Int): BoundedReadResult {
            val out = ByteArrayOutputStream()
            val buf = ByteArray(16 * 1024)
            var total = 0
            while (true) {
                val read = input.read(buf)
                if (read < 0) break
                total += read
                if (total > maxBytes) {
                    return BoundedReadResult(
                        errorStatus = "payload_too_large",
                        errorMessage = "Image exceeds 16 MiB limit",
                    )
                }
                out.write(buf, 0, read)
            }
            return BoundedReadResult(bytes = out.toByteArray())
        }

        @Suppress("DEPRECATION")
        private fun getUriExtraCompat(intent: Intent, key: String): Uri? {
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(key, Uri::class.java)
            } else {
                intent.getParcelableExtra(key)
            }
        }

        @Suppress("DEPRECATION")
        private fun getResultReceiverCompat(intent: Intent): ResultReceiver? {
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(
                    IntentPushContract.EXTRA_RESULT_RECEIVER,
                    ResultReceiver::class.java,
                )
            } else {
                intent.getParcelableExtra(IntentPushContract.EXTRA_RESULT_RECEIVER)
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

        val pendingResult = goAsync()
        val appContext = context.applicationContext
        ioExecutor.execute {
            try {
                handleIncomingIntent(appContext, intent)
            } finally {
                pendingResult.finish()
            }
        }
    }
}
