package org.opendisplay.opendisplay_studio

/**
 * Focused method-call decoders extracted from [StudioChannelRegistration]
 * (`OD-161` Item 9). Per-messenger capability checks, fenced replies, and
 * close ordering stay owned by [StudioChannelRegistration].
 */
internal class DeviceStoreChannelHandler(
    private val capabilities: StudioChannelCapabilities,
    private val executor: StudioChannelExecutor,
    private val deviceStore: StudioDeviceStoreBackend,
    private val registrationId: Long,
    private val transportOwnerFencing: TransportOwnerFencingRegistry,
    private val isFencedAlive: () -> Boolean,
    private val onAcquireMulticast: () -> Boolean,
    private val onReleaseMulticast: () -> Unit,
) {
    fun handle(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "load" -> result.success(deviceStore.loadDevices())
            "save" -> {
                val payload = call.argument<String>("json")
                val existing = deviceStore.loadDevices()
                if (DeviceStoreRevisionCommitter.isLegacySaveBlocked(existing, payload)) {
                    result.error(
                        "stale_schema",
                        "Legacy whole-list save rejected after v2 registry cutover",
                        null,
                    )
                    return
                }
                deviceStore.saveDevices(payload)
                result.success(true)
            }
            "commitDevices" -> {
                val expectedRev = (call.argument<Number>("expectedRevision"))?.toLong()
                val nextRev = (call.argument<Number>("nextRevision"))?.toLong()
                val payload = call.argument<String>("json")
                if (expectedRev == null || nextRev == null || payload.isNullOrEmpty()) {
                    result.error("invalid_args", "commitDevices requires expectedRevision, nextRevision, and json", null)
                    return
                }
                executor.postIo {
                    val reply = try {
                        deviceStore.commitDevices(expectedRev, nextRev, payload)
                    } catch (err: Exception) {
                        executor.postMain {
                            result.error("io_error", err.message ?: "commitDevices failed", null)
                        }
                        return@postIo
                    }
                    executor.postMain {
                        if (reply["ioError"] == true) {
                            result.error(
                                "io_error",
                                reply["error"] as? String ?: "Device store commit failed",
                                null,
                            )
                        } else {
                            result.success(reply)
                        }
                    }
                }
            }
            "loadMirrorRules" -> result.success(deviceStore.loadMirrorRules())
            "saveMirrorRules" -> {
                deviceStore.saveMirrorRules(
                    call.argument<String>("json"),
                    syncPeriodic = capabilities.syncPeriodicOnRuleSave,
                )
                result.success(true)
            }
            "mutateMirrorRule" -> {
                @Suppress("UNCHECKED_CAST")
                val args = (call.arguments as? Map<String, Any?>) ?: emptyMap()
                result.success(deviceStore.mutateMirrorRule(args))
            }
            "loadMirrorPolicy" -> result.success(deviceStore.loadMirrorPolicy())
            "saveMirrorPolicy" -> {
                deviceStore.saveMirrorPolicy(call.argument<String>("json"))
                result.success(true)
            }
            "loadWidgetLayouts" -> result.success(deviceStore.loadWidgetLayouts())
            "saveWidgetLayouts" -> {
                deviceStore.saveWidgetLayouts(call.argument<String>("json"))
                result.success(true)
            }
            "syncBackgroundMirror" -> {
                if (!capabilities.allowSchedulingControls) {
                    result.notImplemented()
                    return
                }
                val intervalSeconds = call.argument<Int>("intervalSeconds") ?: 900
                result.success(deviceStore.syncBackgroundMirror(intervalSeconds))
            }
            "triggerBackgroundMirrorNow" -> {
                if (!capabilities.allowSchedulingControls) {
                    result.notImplemented()
                    return
                }
                result.success(deviceStore.triggerBackgroundMirrorNow())
            }
            "getBackgroundMirrorStatus" -> result.success(deviceStore.getBackgroundMirrorStatus())
            "getMirrorStatePath" -> result.success(deviceStore.getMirrorStatePath())
            "loadMirrorBootstrap" -> {
                try {
                    result.success(deviceStore.loadMirrorBootstrap())
                } catch (err: Exception) {
                    result.error("bootstrap_failed", err.message, null)
                }
            }
            "reconcileMirrorSchedule" -> {
                val gen = (call.argument<Number>("stateGeneration"))?.toLong()
                result.success(deviceStore.reconcileMirrorSchedule(gen))
            }
            "readMirrorDemandInbox" -> {
                executor.postIo {
                    try {
                        val snap = deviceStore.readMirrorDemandInbox()
                        executor.postMain {
                            if (isFencedAlive()) result.success(snap)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) result.error("inbox_read_failed", err.message, null)
                        }
                    }
                }
            }
            "ackMirrorDemandInbox" -> {
                val epoch = call.argument<String>("epoch") ?: ""
                @Suppress("UNCHECKED_CAST")
                val rawEntries = call.argument<Map<String, Any?>>("ackedEntries") ?: emptyMap()
                val acked = HashMap<String, Long>()
                for ((k, v) in rawEntries) {
                    val n = (v as? Number)?.toLong()
                    if (k.isNotEmpty() && n != null) acked[k] = n
                }
                val rescanNo = (call.argument<Number>("ackedRescanEventNumber"))?.toLong()
                executor.postIo {
                    try {
                        val ok = deviceStore.ackMirrorDemandInbox(epoch, acked, rescanNo)
                        executor.postMain {
                            if (isFencedAlive()) result.success(ok)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) result.error("inbox_ack_failed", err.message, null)
                        }
                    }
                }
            }
            "acquireMulticastLock" -> result.success(onAcquireMulticast())
            "releaseMulticastLock" -> {
                onReleaseMulticast()
                result.success(true)
            }
            "registerTransportOwner" -> {
                val ownerId = (call.argument<Number>("ownerId"))?.toLong()
                if (ownerId == null || ownerId <= 0L) {
                    result.error("invalid_args", "registerTransportOwner requires positive ownerId", null)
                    return
                }
                result.success(transportOwnerFencing.registerOwner(registrationId, ownerId))
            }
            "unregisterTransportOwner" -> {
                val ownerId = (call.argument<Number>("ownerId"))?.toLong()
                if (ownerId == null || ownerId <= 0L) {
                    result.error("invalid_args", "unregisterTransportOwner requires positive ownerId", null)
                    return
                }
                result.success(transportOwnerFencing.unregisterOwner(registrationId, ownerId))
            }
            else -> result.notImplemented()
        }
    }
}

internal class NotificationMirrorChannelHandler(
    private val capabilities: StudioChannelCapabilities,
    private val notifications: StudioNotificationBackend,
    private val isFencedAlive: () -> Boolean,
) {
    fun handle(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "isAccessEnabled" -> result.success(notifications.isAccessEnabled())
            "openAccessSettings" -> {
                if (!capabilities.allowOpenAccessSettings) {
                    result.notImplemented()
                    return
                }
                try {
                    notifications.openAccessSettings()
                    result.success(true)
                } catch (err: Exception) {
                    result.error("settings_failed", err.message, null)
                }
            }
            "getCapturedNotifications" -> result.success(notifications.getCapturedNotifications())
            "getNotificationAssets" -> {
                val key = call.argument<String>("key")
                if (key == null) {
                    result.error("bad_args", "Missing notification key", null)
                    return
                }
                result.success(notifications.getNotificationAssets(key))
            }
            "clearNotifications" -> {
                if (!capabilities.allowClearNotifications) {
                    result.notImplemented()
                    return
                }
                notifications.clearNotifications()
                result.success(true)
            }
            else -> result.notImplemented()
        }
    }
}

internal class WidgetMirrorChannelHandler(
    private val capabilities: StudioChannelCapabilities,
    private val executor: StudioChannelExecutor,
    private val widgets: StudioWidgetBackend,
    private val isFencedAlive: () -> Boolean,
) {
    fun handle(call: StudioChannelCall, result: StudioChannelResult) {
        if (!isFencedAlive()) return
        when (call.method) {
            "listInstalledWidgets" -> {
                if (!capabilities.allowListInstalledWidgets) {
                    result.notImplemented()
                    return
                }
                executor.postIo {
                    if (!isFencedAlive()) return@postIo
                    try {
                        val list = widgets.listInstalledWidgets()
                        executor.postMain {
                            if (isFencedAlive()) result.success(list)
                        }
                    } catch (err: Exception) {
                        executor.postMain {
                            if (isFencedAlive()) {
                                result.error("list_failed", err.message ?: "Unable to list widgets", null)
                            }
                        }
                    }
                }
            }
            "getBoundWidgets" -> result.success(widgets.getBoundWidgets())
            "pickAndBindWidget" -> {
                if (!capabilities.allowWidgetBindingUi) {
                    result.notImplemented()
                    return
                }
                val providerStr = call.argument<String>("provider")
                widgets.launchPickAndBind(providerStr, result)
            }
            "captureWidgetSnapshot" -> {
                val appWidgetId = call.argument<Int>("appWidgetId")
                if (appWidgetId == null) {
                    result.error("bad_args", "Missing appWidgetId", null)
                    return
                }
                val width = call.argument<Int>("width")
                if (width == null) {
                    result.error("bad_args", "Missing width", null)
                    return
                }
                val height = call.argument<Int>("height")
                if (height == null) {
                    result.error("bad_args", "Missing height", null)
                    return
                }
                val scaleFactor = (call.argument<Number>("scaleFactor")?.toDouble() ?: 1.0).toFloat()
                val targetDensity = (call.argument<Number>("targetDensity")?.toDouble() ?: 0.0).toFloat()
                val themeMode = call.argument<String>("themeMode") ?: "light"

                executor.postMain {
                    if (!isFencedAlive()) return@postMain
                    val rendered = try {
                        widgets.renderSnapshotOnMain(
                            appWidgetId,
                            width,
                            height,
                            scaleFactor,
                            targetDensity,
                            themeMode,
                        )
                    } catch (err: Exception) {
                        result.error("snapshot_failed", err.message, null)
                        return@postMain
                    }
                    executor.postIo {
                        try {
                            val png = widgets.encodeSnapshotOffMain(rendered)
                            executor.postMain {
                                if (isFencedAlive()) result.success(png)
                            }
                        } catch (err: Exception) {
                            executor.postMain {
                                if (isFencedAlive()) result.error("snapshot_failed", err.message, null)
                            }
                        }
                    }
                }
            }
            "removeWidget" -> {
                if (!capabilities.allowRemoveWidget) {
                    result.notImplemented()
                    return
                }
                val appWidgetId = call.argument<Int>("appWidgetId")
                if (appWidgetId == null) {
                    result.error("bad_args", "Missing appWidgetId", null)
                    return
                }
                widgets.deleteWidgetId(appWidgetId)
                result.success(true)
            }
            else -> result.notImplemented()
        }
    }
}
