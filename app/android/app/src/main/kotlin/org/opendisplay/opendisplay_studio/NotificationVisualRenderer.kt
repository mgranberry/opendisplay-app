package org.opendisplay.opendisplay_studio

import android.app.Notification
import android.content.Context
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.drawable.Icon
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.View
import android.widget.FrameLayout
import android.widget.RemoteViews
import java.io.ByteArrayOutputStream
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.math.roundToInt

/**
 * Isolated main-thread renderer for notification visual assets (`OD-161`).
 *
 * Renders custom notification `RemoteViews`, `EXTRA_PICTURE`, and large icons
 * into bounded, e-paper-normalized PNG bytes. Never mutates inbox state or
 * schedules mirroring work.
 */
internal class NotificationVisualRenderer(
    private val appContext: Context,
    private val mainHandler: Handler,
) {
    companion object {
        const val MAX_PICTURE_WIDTH = 800
        const val MAX_PICTURE_HEIGHT = 600
        const val MAX_ICON_SIZE = 96
        private const val MAIN_THREAD_RENDER_TIMEOUT_MS = 1_200L

        /**
         * Optimizes ARGB pixel values for e-paper:
         * - Snaps low-saturation light-gray background bands (luma >= 210) to pure white.
         * - Deepens neutral mid/dark text and chart strokes (luma < 175) toward black.
         * - Leaves vivid chromatic pixels (chroma >= 32, e.g. red warning icons) intact.
         */
        internal fun normalizePixelsForEpaper(pixels: IntArray) {
            for (i in pixels.indices) {
                val c = pixels[i]
                val r = (c ushr 16) and 0xFF
                val g = (c ushr 8) and 0xFF
                val b = c and 0xFF
                val maxC = maxOf(r, g, b)
                val minC = minOf(r, g, b)
                val chroma = maxC - minC
                if (chroma >= 32) continue
                val luma = (r * 77 + g * 150 + b * 29) ushr 8
                pixels[i] = when {
                    luma >= 210 -> Color.WHITE
                    luma < 120 -> {
                        val d = (luma * 0.45f).roundToInt().coerceIn(0, 255)
                        (0xFF shl 24) or (d shl 16) or (d shl 8) or d
                    }
                    luma < 175 -> {
                        val d = ((luma - 120) * 1.4f + 54f).roundToInt().coerceIn(0, 255)
                        (0xFF shl 24) or (d shl 16) or (d shl 8) or d
                    }
                    else -> c
                }
            }
        }
    }

    fun extractRemoteViewPngOnMain(notification: Notification): ByteArray? {
        val bitmap = if (Looper.myLooper() == Looper.getMainLooper()) {
            renderRemoteViewBitmap(notification)
        } else {
            val handoffLock = Any()
            var timedOut = false
            var handedOff: Bitmap? = null
            val latch = CountDownLatch(1)
            mainHandler.post {
                val rendered = renderRemoteViewBitmap(notification)
                var recycleNow = false
                synchronized(handoffLock) {
                    if (timedOut) {
                        recycleNow = true
                    } else {
                        handedOff = rendered
                    }
                }
                if (recycleNow) {
                    rendered?.recycle()
                }
                latch.countDown()
            }
            if (!latch.await(MAIN_THREAD_RENDER_TIMEOUT_MS, TimeUnit.MILLISECONDS)) {
                val leaked = synchronized(handoffLock) {
                    timedOut = true
                    val prev = handedOff
                    handedOff = null
                    prev
                }
                leaked?.recycle()
                return null
            }
            synchronized(handoffLock) {
                val out = handedOff
                handedOff = null
                out
            }
        } ?: return null

        // Run pixel normalization (up to 800x600) and PNG compression off the
        // main thread so Android's UI Looper is only held for view inflation/draw.
        return try {
            normalizeForEpaper(bitmap)
            val out = ByteArrayOutputStream()
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
        } catch (_: Exception) {
            null
        } finally {
            bitmap.recycle()
        }
    }

    fun extractPicturePng(notification: Notification): ByteArray? {
        val extras = notification.extras ?: return null
        val bitmap: Bitmap? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_PICTURE, Bitmap::class.java)
        } else {
            @Suppress("DEPRECATION")
            extras.getParcelable(Notification.EXTRA_PICTURE)
        }
        if (bitmap != null) {
            return encodeScaledPng(bitmap, MAX_PICTURE_WIDTH, MAX_PICTURE_HEIGHT)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val icon = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                extras.getParcelable(Notification.EXTRA_PICTURE_ICON, Icon::class.java)
            } else {
                @Suppress("DEPRECATION")
                extras.getParcelable(Notification.EXTRA_PICTURE_ICON)
            }
            if (icon != null) {
                return encodeIconPng(icon, MAX_PICTURE_WIDTH, MAX_PICTURE_HEIGHT)
            }
        }
        return null
    }

    fun extractLargeIconPng(notification: Notification): ByteArray? {
        val icon = notification.getLargeIcon()
        if (icon != null) {
            return encodeIconPng(icon, MAX_ICON_SIZE, MAX_ICON_SIZE)
        }
        val extras = notification.extras ?: return null
        @Suppress("DEPRECATION")
        val legacy = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            extras.getParcelable(Notification.EXTRA_LARGE_ICON, Bitmap::class.java)
        } else {
            extras.getParcelable(Notification.EXTRA_LARGE_ICON)
        }
        return legacy?.let { encodeScaledPng(it, MAX_ICON_SIZE, MAX_ICON_SIZE) }
    }

    @Suppress("DEPRECATION")
    private fun renderRemoteViewBitmap(notification: Notification): Bitmap? {
        val rv: RemoteViews = notification.bigContentView ?: notification.contentView ?: return null
        return try {
            val lightConfig = Configuration(appContext.resources.configuration).apply {
                uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
                    Configuration.UI_MODE_NIGHT_NO
            }
            val lightContext = appContext.createConfigurationContext(lightConfig)
            val parent = FrameLayout(lightContext)
            val view = rv.apply(lightContext, parent)
            val phoneDensity = appContext.resources.displayMetrics.density.coerceAtLeast(1f)
            val shadeWidthPx = (390f * phoneDensity).roundToInt().coerceIn(MAX_PICTURE_WIDTH, 1440)
            val shadeMaxHeightPx = (480f * phoneDensity).roundToInt().coerceIn(MAX_PICTURE_HEIGHT, 1440)
            val widthSpec = View.MeasureSpec.makeMeasureSpec(shadeWidthPx, View.MeasureSpec.EXACTLY)
            val heightSpec = View.MeasureSpec.makeMeasureSpec(shadeMaxHeightPx, View.MeasureSpec.AT_MOST)
            view.measure(widthSpec, heightSpec)
            val measuredW = view.measuredWidth.coerceIn(1, shadeWidthPx)
            val measuredH = view.measuredHeight.coerceIn(1, shadeMaxHeightPx)
            view.layout(0, 0, measuredW, measuredH)

            val bitmap = Bitmap.createBitmap(measuredW, measuredH, Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.drawColor(Color.WHITE)
                view.draw(canvas)
                bitmap
            } catch (_: Exception) {
                bitmap.recycle()
                null
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun normalizeForEpaper(bitmap: Bitmap) {
        val w = bitmap.width
        val h = bitmap.height
        val total = w * h
        if (total <= 0) return
        val pixels = IntArray(total)
        bitmap.getPixels(pixels, 0, w, 0, 0, w, h)
        normalizePixelsForEpaper(pixels)
        bitmap.setPixels(pixels, 0, w, 0, 0, w, h)
    }

    private fun encodeIconPng(icon: Icon, maxW: Int, maxH: Int): ByteArray? {
        return try {
            val drawable = icon.loadDrawable(appContext) ?: return null
            val intrinsicW = if (drawable.intrinsicWidth > 0) drawable.intrinsicWidth else maxW.coerceAtMost(96)
            val intrinsicH = if (drawable.intrinsicHeight > 0) drawable.intrinsicHeight else maxH.coerceAtMost(96)
            val scale = minOf(1f, maxW.toFloat() / intrinsicW, maxH.toFloat() / intrinsicH)
            val w = (intrinsicW * scale).roundToInt().coerceIn(1, maxW)
            val h = (intrinsicH * scale).roundToInt().coerceIn(1, maxH)
            val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
            try {
                val canvas = Canvas(bitmap)
                canvas.drawColor(Color.WHITE)
                drawable.setBounds(0, 0, w, h)
                drawable.draw(canvas)
                val out = ByteArrayOutputStream()
                if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
            } finally {
                bitmap.recycle()
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun encodeScaledPng(src: Bitmap, maxW: Int, maxH: Int): ByteArray? {
        if (src.width <= 0 || src.height <= 0) return null
        val scale = minOf(1f, maxW.toFloat() / src.width, maxH.toFloat() / src.height)
        val w = (src.width * scale).roundToInt().coerceIn(1, maxW)
        val h = (src.height * scale).roundToInt().coerceIn(1, maxH)
        val bitmap = if (w == src.width && h == src.height) {
            src
        } else {
            Bitmap.createScaledBitmap(src, w, h, true)
        }
        return try {
            val out = ByteArrayOutputStream()
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) null else out.toByteArray()
        } finally {
            if (bitmap !== src) {
                bitmap.recycle()
            }
        }
    }
}
