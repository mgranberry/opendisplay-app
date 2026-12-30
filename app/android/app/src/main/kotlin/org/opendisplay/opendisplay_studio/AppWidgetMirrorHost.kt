package org.opendisplay.opendisplay_studio

import android.appwidget.AppWidgetHost
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProviderInfo
import android.content.ComponentName
import android.content.Context
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.util.SizeF
import android.view.View
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import kotlin.math.roundToInt

/**
 * Hosts third-party Android home-screen widgets off-screen so OpenDisplay can
 * snapshot them at the target e-paper tag's exact pixel dimensions.
 */
class AppWidgetMirrorHost(context: Context) {
    companion object {
        const val HOST_ID = 0x4F44 // "OD"
        const val MAX_SNAPSHOT_DIM = 2048
        private const val PREFS_NAME = "opendisplay_widget_mirror"
        private const val PREFS_BOUND_KEY = "bound_widgets_json"
    }

    // Retain applicationContext so AppWidgetHost.mViews never pins a destroyed Activity.
    private val appContext: Context = context.applicationContext
    val widgetManager: AppWidgetManager = AppWidgetManager.getInstance(appContext)
    val widgetHost: AppWidgetHost = AppWidgetHost(appContext, HOST_ID)

    fun startListening() {
        try {
            widgetHost.startListening()
        } catch (_: Exception) {
            // Host may already be listening or blocked by OEM policy.
        }
    }

    fun stopListening() {
        try {
            widgetHost.stopListening()
        } catch (_: Exception) {
        }
    }

    fun listInstalledWidgets(): List<Map<String, Any?>> {
        val pm = appContext.packageManager
        return widgetManager.installedProviders.map { info ->
            mapOf(
                "provider" to info.provider.flattenToString(),
                "packageName" to info.provider.packageName,
                "label" to info.loadLabel(pm),
                "minWidth" to info.minWidth,
                "minHeight" to info.minHeight,
            )
        }.sortedBy { (it["label"] as? String ?: "").lowercase() }
    }

    fun allocateWidgetId(): Int = widgetHost.allocateAppWidgetId()

    fun deleteWidgetId(appWidgetId: Int) {
        if (appWidgetId == AppWidgetManager.INVALID_APPWIDGET_ID) return
        try {
            widgetHost.deleteAppWidgetId(appWidgetId)
        } catch (_: Exception) {
        }
        removeBoundRecord(appWidgetId)
    }

    fun bindProviderIfAllowed(appWidgetId: Int, provider: ComponentName): Boolean {
        return try {
            widgetManager.bindAppWidgetIdIfAllowed(appWidgetId, provider)
        } catch (_: Exception) {
            false
        }
    }

    fun getProviderInfo(appWidgetId: Int): AppWidgetProviderInfo? =
        widgetManager.getAppWidgetInfo(appWidgetId)

    fun recordBoundWidget(appWidgetId: Int) {
        val info = widgetManager.getAppWidgetInfo(appWidgetId) ?: return
        val label = info.loadLabel(appContext.packageManager)
        val provider = info.provider.flattenToString()
        val list = getBoundWidgets().toMutableList()
        list.removeAll { (it["appWidgetId"] as? Int) == appWidgetId }
        list.add(
            mapOf(
                "appWidgetId" to appWidgetId,
                "label" to label,
                "provider" to provider,
                "packageName" to info.provider.packageName,
            ),
        )
        saveBoundWidgets(list)
    }

    /**
     * Returns bound widgets still installed on the device and prunes any stale
     * IDs from SharedPreferences + `AppWidgetHost`.
     */
    fun getBoundWidgets(): List<Map<String, Any?>> {
        val raw = appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(PREFS_BOUND_KEY, null) ?: return emptyList()
        val out = ArrayList<Map<String, Any?>>()
        var pruned = false
        try {
            val arr = JSONArray(raw)
            for (i in 0 until arr.length()) {
                val obj = arr.getJSONObject(i)
                val id = obj.getInt("appWidgetId")
                if (widgetManager.getAppWidgetInfo(id) != null) {
                    out.add(
                        mapOf(
                            "appWidgetId" to id,
                            "label" to obj.optString("label", "Widget"),
                            "provider" to obj.optString("provider", ""),
                            "packageName" to obj.optString("packageName", ""),
                        ),
                    )
                } else {
                    pruned = true
                    try {
                        widgetHost.deleteAppWidgetId(id)
                    } catch (_: Exception) {
                    }
                }
            }
        } catch (_: Exception) {
            return emptyList()
        }
        if (pruned) {
            saveBoundWidgets(out)
        }
        return out
    }

    private fun removeBoundRecord(appWidgetId: Int) {
        val list = getBoundWidgets().toMutableList()
        val removed = list.removeAll { (it["appWidgetId"] as? Int) == appWidgetId }
        if (removed) {
            saveBoundWidgets(list)
        }
    }

    private fun saveBoundWidgets(list: List<Map<String, Any?>>) {
        val arr = JSONArray()
        for (item in list) {
            val obj = JSONObject()
            obj.put("appWidgetId", item["appWidgetId"])
            obj.put("label", item["label"])
            obj.put("provider", item["provider"])
            obj.put("packageName", item["packageName"])
            arr.put(obj)
        }
        appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(PREFS_BOUND_KEY, arr.toString())
            .apply()
    }

    /**
     * Renders [appWidgetId]'s `AppWidgetHostView` off-screen at exact pixel
     * dimensions ([widthPx] x [heightPx], clamped to `1..MAX_SNAPSHOT_DIM`) on a
     * white e-paper background and returns the rendered [Bitmap] for off-main
     * PNG compression.
     *
     * [targetDensity] controls the logical Android dp density used when
     * measuring and scaling the widget (e.g., derived from the tag's physical
     * PPI so widgets scale cleanly across 4.3" vs 7.5" panels instead of using
     * the phone's 2.6–3.5× display density, which clips text and padding).
     *
     * Must be invoked on the main/UI thread. Caller owns and must recycle the
     * returned [Bitmap].
     */
    fun renderSnapshotBitmap(
        appWidgetId: Int,
        widthPx: Int,
        heightPx: Int,
        scaleFactor: Float = 1.0f,
        targetDensityOverride: Float = 0f,
        themeMode: String = "light",
    ): Bitmap {
        require(widthPx in 1..MAX_SNAPSHOT_DIM && heightPx in 1..MAX_SNAPSHOT_DIM) {
            "Snapshot dimensions must be between 1 and $MAX_SNAPSHOT_DIM px"
        }
        val info = widgetManager.getAppWidgetInfo(appWidgetId)
            ?: throw IllegalStateException("Widget $appWidgetId is no longer bound")

        val normalizedTheme = themeMode.lowercase()
        val systemIsNight = (
            appContext.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
            ) == Configuration.UI_MODE_NIGHT_YES
        val useDarkTheme = when (normalizedTheme) {
            "dark" -> true
            "system" -> systemIsNight
            else -> false
        }
        val themedConfig = Configuration(appContext.resources.configuration).apply {
            uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
                if (useDarkTheme) Configuration.UI_MODE_NIGHT_YES else Configuration.UI_MODE_NIGHT_NO
        }
        val renderContext = appContext.createConfigurationContext(themedConfig)

        val phoneDensity = appContext.resources.displayMetrics.density.coerceAtLeast(1f)
        val clampedScale = scaleFactor.coerceIn(0.6f, 2.2f)
        val baseDensity = if (targetDensityOverride > 0.25f) {
            targetDensityOverride.coerceIn(0.75f, 3.0f)
        } else {
            // Default balanced e-paper density (~1.35× -> ~590×355 dp on 800×480).
            1.35f
        }
        val effectiveDensity = (baseDensity * clampedScale).coerceIn(0.75f, 3.5f)
        val widthDp = (widthPx / effectiveDensity).roundToInt().coerceAtLeast(1)
        val heightDp = (heightPx / effectiveDensity).roundToInt().coerceAtLeast(1)

        val options = Bundle().apply {
            putInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH, widthDp)
            putInt(AppWidgetManager.OPTION_APPWIDGET_MAX_WIDTH, widthDp)
            putInt(AppWidgetManager.OPTION_APPWIDGET_MIN_HEIGHT, heightDp)
            putInt(AppWidgetManager.OPTION_APPWIDGET_MAX_HEIGHT, heightDp)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                putParcelableArrayList(
                    AppWidgetManager.OPTION_APPWIDGET_SIZES,
                    arrayListOf(SizeF(widthDp.toFloat(), heightDp.toFloat())),
                )
            }
        }
        try {
            widgetManager.updateAppWidgetOptions(appWidgetId, options)
        } catch (_: Exception) {
            // Some OEM widgets ignore option updates when restricted.
        }

        val hostView = widgetHost.createView(renderContext, appWidgetId, info)
        hostView.setAppWidget(appWidgetId, info)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            try {
                hostView.updateAppWidgetSize(
                    options,
                    listOf(SizeF(widthDp.toFloat(), heightDp.toFloat())),
                )
            } catch (_: Exception) {
            }
        }

        // Measure in phone-density pixels corresponding to (widthDp, heightDp),
        // respecting the widget's natural minWidth/minHeight so widgets taller
        // or wider than a compact panel (e.g. 4.3" X4) scale cleanly to fit
        // instead of getting hard-clipped on the right or bottom edge.
        val maxMeasure = (MAX_SNAPSHOT_DIM * 2).toFloat()
        val rawScale = effectiveDensity / phoneDensity
        val minScaleForCap = maxOf(widthPx / maxMeasure, heightPx / maxMeasure)
        val renderScale = maxOf(rawScale, minScaleForCap)
        val baseMeasureW = (widthPx / renderScale).roundToInt().coerceIn(1, MAX_SNAPSHOT_DIM * 2)
        val baseMeasureH = (heightPx / renderScale).roundToInt().coerceIn(1, MAX_SNAPSHOT_DIM * 2)
        val measureW = maxOf(baseMeasureW, info.minWidth.coerceIn(0, MAX_SNAPSHOT_DIM * 2))
        val measureH = maxOf(baseMeasureH, info.minHeight.coerceIn(0, MAX_SNAPSHOT_DIM * 2))
        val widthSpec = View.MeasureSpec.makeMeasureSpec(measureW, View.MeasureSpec.EXACTLY)
        val heightSpec = View.MeasureSpec.makeMeasureSpec(measureH, View.MeasureSpec.EXACTLY)
        hostView.measure(widthSpec, heightSpec)
        hostView.layout(0, 0, measureW, measureH)

        val bitmap = Bitmap.createBitmap(widthPx, heightPx, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bitmap)
        if (useDarkTheme) {
            canvas.drawColor(android.graphics.Color.BLACK)
        }
        val fitScale = minOf(
            widthPx.toFloat() / measureW.toFloat(),
            heightPx.toFloat() / measureH.toFloat(),
        )
        val dx = (widthPx - measureW * fitScale) / 2f
        val dy = (heightPx - measureH * fitScale) / 2f
        canvas.translate(dx, dy)
        canvas.scale(fitScale, fitScale)
        hostView.draw(canvas)
        if (!useDarkTheme) {
            normalizeLightInkOnTransparent(bitmap)
        }
        return bitmap
    }

    /**
     * Preserves true alpha transparency for widgets (rounded corners, transparent
     * clocks/overlays) while preventing white-text-on-transparent home-screen
     * widgets from becoming invisible on a white e-paper canvas.
     *
     * Only inverts foreground RGB when:
     * - The background is genuinely transparent (`>= 25%` transparent pixels),
     * - The widget is NOT a white rounded-corner card (`opaque near-white <= 40%`
     *   of the total canvas — white cards with small dark text would otherwise
     *   invert to solid black!), and
     * - The visible foreground is overwhelmingly near-white (`avgLuma >= 220`,
     *   `< 5%` dark pixels).
     */
    internal fun normalizeLightInkOnTransparent(bitmap: Bitmap) {
        val w = bitmap.width
        val h = bitmap.height
        val total = w * h
        if (total <= 0) return
        val pixels = IntArray(total)
        bitmap.getPixels(pixels, 0, w, 0, 0, w, h)

        var transparentCount = 0
        var visibleCount = 0
        var opaqueNearWhiteCount = 0
        var darkCount = 0
        var lumaSum = 0L
        for (px in pixels) {
            val a = (px ushr 24) and 0xFF
            if (a < 16) {
                transparentCount++
            } else if (a >= 64) {
                val r = (px ushr 16) and 0xFF
                val g = (px ushr 8) and 0xFF
                val b = px and 0xFF
                val luma = (299 * r + 587 * g + 114 * b) / 1000
                lumaSum += luma
                visibleCount++
                if (luma < 128) darkCount++
                if (a >= 220 && luma >= 235) opaqueNearWhiteCount++
            }
        }
        if (visibleCount == 0) return
        if (transparentCount * 4 < total) return // Opaque/card widget: leave untouched.
        if (opaqueNearWhiteCount * 10 > total * 4) return // White rounded-corner card: do NOT invert!
        val avgLuma = lumaSum / visibleCount
        if (avgLuma < 220 || darkCount * 100 >= visibleCount * 5) return

        for (i in pixels.indices) {
            val px = pixels[i]
            val a = (px ushr 24) and 0xFF
            if (a == 0) continue
            val r = 255 - ((px ushr 16) and 0xFF)
            val g = 255 - ((px ushr 8) and 0xFF)
            val b = 255 - (px and 0xFF)
            pixels[i] = (a shl 24) or (r shl 16) or (g shl 8) or b
        }
        bitmap.setPixels(pixels, 0, w, 0, 0, w, h)
    }

    /** Compresses [bitmap] to PNG bytes and recycles [bitmap]. Safe off the main thread. */
    fun encodeAndRecyclePng(bitmap: Bitmap): ByteArray {
        try {
            val out = ByteArrayOutputStream()
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) {
                throw IllegalStateException("PNG compression failed")
            }
            return out.toByteArray()
        } finally {
            bitmap.recycle()
        }
    }
}
