package org.opendisplay.opendisplay_studio

import android.graphics.SurfaceTexture
import android.util.Log
import android.view.Surface
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import io.flutter.view.TextureRegistry

/**
 * JNI bridge for registering Android `SurfaceTexture`-backed [Surface]s with
 * Rust `od-bridge` so dithered e-paper previews are written directly into the
 * GPU texture via `ANativeWindow_lock` / `ANativeWindow_unlockAndPost` without
 * FFI byte copies.
 */
object PreviewSurfaceNativeBridge {
    private const val TAG = "PreviewSurfaceBridge"

    @Volatile
    private var libraryLoaded = false

    private fun ensureLoaded(): Boolean {
        if (libraryLoaded) return true
        return synchronized(this) {
            if (libraryLoaded) return@synchronized true
            try {
                System.loadLibrary("od_bridge")
                libraryLoaded = true
                true
            } catch (err: Throwable) {
                Log.w(TAG, "Failed to load libod_bridge.so for preview surfaces", err)
                false
            }
        }
    }

    fun register(surfaceId: Long, surface: Surface): Boolean {
        if (!ensureLoaded()) return false
        return nativeRegisterSurface(surfaceId, surface) != 0
    }

    fun unregister(surfaceId: Long) {
        if (!ensureLoaded()) return
        nativeUnregisterSurface(surfaceId)
    }

    @JvmStatic
    private external fun nativeRegisterSurface(surfaceId: Long, surface: Surface): Int

    @JvmStatic
    private external fun nativeUnregisterSurface(surfaceId: Long)
}

/**
 * Owns Flutter [TextureRegistry.SurfaceTextureEntry] + [Surface] instances for
 * the Photo Editor and exposes `create` / `resize` / `dispose` over a
 * [MethodChannel].
 *
 * Uses [TextureRegistry.createSurfaceTexture] (rather than `createSurfaceProducer`,
 * which uses `ImageFormat.PRIVATE` on Impeller Vulkan and rejects CPU
 * `ANativeWindow_lock` with `WINDOW_FORMAT_RGBA_8888`).
 */
class PreviewSurfaceManager(
    private val textureRegistry: TextureRegistry,
    messenger: BinaryMessenger,
) {
    private data class BoundSurface(
        val entry: TextureRegistry.SurfaceTextureEntry,
        val surfaceTexture: SurfaceTexture,
        val surface: Surface,
    )

    private val channel = MethodChannel(messenger, CHANNEL_NAME)
    private val surfaces = HashMap<Long, BoundSurface>()

    init {
        channel.setMethodCallHandler(::handleCall)
    }

    private fun handleCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "create" -> {
                val width = (call.argument<Int>("width") ?: 0).coerceAtLeast(1)
                val height = (call.argument<Int>("height") ?: 0).coerceAtLeast(1)
                try {
                    val entry = textureRegistry.createSurfaceTexture()
                    val st = entry.surfaceTexture()
                    st.setDefaultBufferSize(width, height)
                    val surface = Surface(st)
                    val id = entry.id()
                    val ok = PreviewSurfaceNativeBridge.register(id, surface)
                    if (!ok) {
                        surface.release()
                        entry.release()
                        result.error("REGISTER_FAILED", "ANativeWindow_fromSurface failed", null)
                        return
                    }
                    surfaces[id] = BoundSurface(entry, st, surface)
                    result.success(id)
                } catch (err: Throwable) {
                    result.error("CREATE_FAILED", err.message ?: err.toString(), null)
                }
            }

            "resize" -> {
                val id = (call.argument<Number>("textureId"))?.toLong()
                val width = (call.argument<Int>("width") ?: 0).coerceAtLeast(1)
                val height = (call.argument<Int>("height") ?: 0).coerceAtLeast(1)
                val bound = if (id != null) surfaces[id] else null
                if (id == null || bound == null) {
                    result.error("NOT_FOUND", "Unknown preview surface $id", null)
                    return
                }
                try {
                    bound.surfaceTexture.setDefaultBufferSize(width, height)
                    result.success(true)
                } catch (err: Throwable) {
                    result.error("RESIZE_FAILED", err.message ?: err.toString(), null)
                }
            }

            "dispose" -> {
                val id = (call.argument<Number>("textureId"))?.toLong()
                if (id != null) {
                    releaseOne(id)
                }
                result.success(null)
            }

            else -> result.notImplemented()
        }
    }

    private fun releaseOne(id: Long) {
        PreviewSurfaceNativeBridge.unregister(id)
        surfaces.remove(id)?.let { bound ->
            bound.surface.release()
            bound.entry.release()
        }
    }

    fun disposeAll() {
        channel.setMethodCallHandler(null)
        val ids = surfaces.keys.toList()
        for (id in ids) {
            releaseOne(id)
        }
    }

    companion object {
        const val CHANNEL_NAME = "org.opendisplay.studio/preview_surface"
    }
}
