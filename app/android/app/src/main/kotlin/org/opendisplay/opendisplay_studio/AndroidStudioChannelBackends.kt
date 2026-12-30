package org.opendisplay.opendisplay_studio

import android.content.Context
import android.graphics.Bitmap
import android.net.wifi.WifiManager

/**
 * Android SharedPreferences / [MirrorJobScheduler] / [MirrorDemandInbox]
 * implementation of [StudioDeviceStoreBackend] extracted from
 * `StudioPlatformChannels.attach` (`OD-161` Item 9).
 */
internal class AndroidDeviceStoreBackend(
    private val appCtx: Context,
) : StudioDeviceStoreBackend {
    private fun prefs() =
        appCtx.getSharedPreferences(MirrorJobScheduler.PREFS_NAME, Context.MODE_PRIVATE)

    override fun loadDevices(): String? = synchronized(DeviceStoreRevisionCommitter.PROCESS_LOCK) {
        prefs().getString(StudioChannelNames.DEVICE_STORE_KEY, null)
    }

    override fun saveDevices(json: String?) {
        synchronized(DeviceStoreRevisionCommitter.PROCESS_LOCK) {
            prefs().edit().putString(StudioChannelNames.DEVICE_STORE_KEY, json).commit()
        }
    }

    override fun commitDevices(
        expectedRevision: Long,
        nextRevision: Long,
        json: String,
    ): Map<String, Any?> = DeviceStoreRevisionCommitter.commit(
        expectedRevision = expectedRevision,
        nextRevision = nextRevision,
        candidateJson = json,
        readCurrent = { prefs().getString(StudioChannelNames.DEVICE_STORE_KEY, null) },
        writeNew = { next ->
            prefs().edit().putString(StudioChannelNames.DEVICE_STORE_KEY, next).commit()
        },
    )

    override fun loadMirrorRules(): String? =
        prefs().getString(MirrorJobScheduler.KEY_MIRROR_RULES, null)

    override fun saveMirrorRules(json: String?, syncPeriodic: Boolean) {
        prefs().edit().putString(MirrorJobScheduler.KEY_MIRROR_RULES, json).apply()
        if (syncPeriodic) {
            MirrorJobScheduler.syncPeriodic(appCtx)
        }
    }

    override fun mutateMirrorRule(args: Map<String, Any?>): String =
        MirrorJobScheduler.applyRuleMutation(appCtx, args)

    override fun loadMirrorPolicy(): String? =
        prefs().getString(MirrorJobScheduler.KEY_MIRROR_POLICY, null)

    override fun saveMirrorPolicy(json: String?) {
        prefs().edit().putString(MirrorJobScheduler.KEY_MIRROR_POLICY, json).apply()
    }

    override fun loadWidgetLayouts(): String? =
        prefs().getString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, null)

    override fun saveWidgetLayouts(json: String?) {
        prefs().edit().putString(MirrorJobScheduler.KEY_WIDGET_LAYOUTS, json).apply()
    }

    override fun syncBackgroundMirror(intervalSeconds: Int): Boolean =
        MirrorJobScheduler.syncPeriodic(appCtx, intervalSeconds)

    override fun triggerBackgroundMirrorNow(): Boolean =
        MirrorJobScheduler.scheduleImmediate(appCtx, force = true)

    override fun getBackgroundMirrorStatus(): Map<String, Any?> =
        MirrorJobScheduler.getStatus(appCtx)

    override fun getMirrorStatePath(): String =
        MirrorWakePlanReader.stateFile(appCtx).absolutePath

    override fun reconcileMirrorSchedule(stateGeneration: Long?): Boolean {
        MirrorJobScheduler.reconcileFromCommittedPlan(appCtx)
        return true
    }

    override fun readMirrorDemandInbox(): Map<String, Any?> =
        MirrorDemandInbox.readSnapshot(appCtx).toMap()

    override fun ackMirrorDemandInbox(
        epoch: String,
        ackedEntries: Map<String, Long>,
        ackedRescanEventNumber: Long?,
    ): Boolean = MirrorDemandInbox.acknowledge(
        appCtx,
        epoch,
        ackedEntries,
        ackedRescanEventNumber,
    )
}

/** Android [NotificationMirrorService] adapter for [StudioNotificationBackend]. */
internal class AndroidNotificationBackend(
    private val appCtx: Context,
    private val openAccessSettingsLauncher: (() -> Unit)?,
) : StudioNotificationBackend {
    override fun isAccessEnabled(): Boolean =
        NotificationMirrorService.isAccessEnabled(appCtx)

    override fun openAccessSettings() {
        val launcher = openAccessSettingsLauncher
            ?: throw IllegalStateException("openAccessSettings unavailable")
        launcher()
    }

    override fun getCapturedNotifications(): List<Map<String, Any?>>? =
        NotificationMirrorService.getCapturedOrNull()

    override fun getNotificationAssets(key: String): Map<String, ByteArray?>? =
        NotificationMirrorService.getAssets(key)

    override fun clearNotifications() {
        NotificationMirrorService.clearCaptured()
    }
}

/** Android [AppWidgetMirrorHost] adapter for [StudioWidgetBackend]. */
internal class AndroidWidgetBackend(
    private val widgetMirrorHost: AppWidgetMirrorHost,
    private val launchPickAndBindWidget: ((provider: String?, result: StudioChannelResult) -> Unit)?,
) : StudioWidgetBackend {
    override fun listInstalledWidgets(): List<Map<String, Any?>> =
        widgetMirrorHost.listInstalledWidgets()

    override fun getBoundWidgets(): List<Map<String, Any?>> =
        widgetMirrorHost.getBoundWidgets()

    override fun launchPickAndBind(provider: String?, result: StudioChannelResult) {
        val launcher = launchPickAndBindWidget
        if (launcher == null) {
            result.notImplemented()
            return
        }
        launcher(provider, result)
    }

    override fun renderSnapshotOnMain(
        appWidgetId: Int,
        width: Int,
        height: Int,
        scaleFactor: Float,
        targetDensity: Float,
        themeMode: String,
    ): Any = widgetMirrorHost.renderSnapshotBitmap(
        appWidgetId,
        width,
        height,
        scaleFactor = scaleFactor,
        targetDensityOverride = targetDensity,
        themeMode = themeMode,
    )

    override fun encodeSnapshotOffMain(rendered: Any): ByteArray =
        widgetMirrorHost.encodeAndRecyclePng(rendered as Bitmap)

    override fun deleteWidgetId(appWidgetId: Int) {
        widgetMirrorHost.deleteWidgetId(appWidgetId)
    }

    override fun stopListening() {
        widgetMirrorHost.stopListening()
    }
}

/** Android [WifiManager.MulticastLock] adapter for [StudioMulticastLockBackend]. */
internal class AndroidMulticastLockBackend(
    private val appCtx: Context,
    private val multicastTag: String,
) : StudioMulticastLockBackend {
    private var lock: WifiManager.MulticastLock? = null

    override fun acquire(): Boolean {
        return try {
            val wm = appCtx.getSystemService(Context.WIFI_SERVICE) as? WifiManager
                ?: return false
            val existing = lock ?: wm.createMulticastLock(multicastTag).also {
                it.setReferenceCounted(false)
                lock = it
            }
            if (!existing.isHeld) {
                existing.acquire()
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    override fun release() {
        try {
            lock?.let { l ->
                if (l.isHeld) {
                    l.release()
                }
            }
        } catch (_: Exception) {
        }
    }
}
