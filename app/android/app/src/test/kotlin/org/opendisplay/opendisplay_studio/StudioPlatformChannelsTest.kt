package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.ArrayDeque

/**
 * JVM unit tests for [StudioChannelRegistration] (`OD-144`):
 * - Method-name, argument, result-shape, and error parity across Activity and Headless engines
 * - Strict headless privilege boundary (no pickers, settings, clears, removals, or scheduling)
 * - Rotation/detach during widget bind (late reply fenced, cannot touch replacement messenger)
 * - Headless engine destruction mid-snapshot (late reply dropped, resources released exactly once)
 * - Dual-engine isolation (Activity + Headless alive simultaneously)
 */
class StudioPlatformChannelsTest {
    private class RecordingResult : StudioChannelResult {
        var successCount = 0
        var errorCount = 0
        var notImplementedCount = 0
        var lastSuccess: Any? = null
        var lastErrorCode: String? = null
        var lastErrorMessage: String? = null

        val totalReplies: Int
            get() = successCount + errorCount + notImplementedCount

        override fun success(result: Any?) {
            successCount++
            lastSuccess = result
        }

        override fun error(errorCode: String, errorMessage: String?, errorDetails: Any?) {
            errorCount++
            lastErrorCode = errorCode
            lastErrorMessage = errorMessage
        }

        override fun notImplemented() {
            notImplementedCount++
        }
    }

    private class FakeMessenger : StudioChannelRegistrar {
        val handlers = HashMap<String, (StudioChannelCall, StudioChannelResult) -> Unit>()
        var unregisterCount = 0

        override fun setHandler(
            channelName: String,
            handler: ((StudioChannelCall, StudioChannelResult) -> Unit)?,
        ) {
            if (handler == null) {
                if (handlers.remove(channelName) != null) {
                    unregisterCount++
                }
            } else {
                handlers[channelName] = handler
            }
        }

        fun invoke(
            channel: String,
            method: String,
            arguments: Any? = null,
        ): RecordingResult {
            val res = RecordingResult()
            val h = handlers[channel]
            if (h == null) {
                res.notImplemented()
            } else {
                h(StudioChannelCall(method, arguments), res)
            }
            return res
        }
    }

    private class ManualExecutor : StudioChannelExecutor {
        val mainQueue = ArrayDeque<Runnable>()
        val ioQueue = ArrayDeque<Runnable>()

        override fun postMain(runnable: Runnable) {
            mainQueue.addLast(runnable)
        }

        override fun postIo(runnable: Runnable) {
            ioQueue.addLast(runnable)
        }

        fun drainAll() {
            while (mainQueue.isNotEmpty() || ioQueue.isNotEmpty()) {
                while (mainQueue.isNotEmpty()) mainQueue.removeFirst().run()
                while (ioQueue.isNotEmpty()) ioQueue.removeFirst().run()
            }
        }
    }

    private class FakeDeviceStore : StudioDeviceStoreBackend {
        var devicesJson: String? = "{\"devices\":[]}"
        var rulesJson: String? = "[]"
        var policyJson: String? = "{\"notificationsEnabled\":true}"
        var layoutsJson: String? = "[]"
        var syncPeriodicCalls = 0
        var lastSyncInterval = -1
        var triggerImmediateCalls = 0
        var lastMutationArgs: Map<String, Any?>? = null
        var storePathValue: String? = "/tmp/mirror_state_v1.json"
        var bootstrapThrows = false

        override fun loadDevices(): String? = devicesJson
        override fun saveDevices(json: String?) { devicesJson = json }
        override fun loadMirrorRules(): String? = rulesJson
        override fun saveMirrorRules(json: String?, syncPeriodic: Boolean) {
            rulesJson = json
            if (syncPeriodic) syncPeriodicCalls++
        }
        override fun mutateMirrorRule(args: Map<String, Any?>): String {
            lastMutationArgs = args
            return "[{\"id\":\"${args["id"]}\"}]"
        }
        override fun loadMirrorPolicy(): String? = policyJson
        override fun saveMirrorPolicy(json: String?) { policyJson = json }
        override fun loadWidgetLayouts(): String? = layoutsJson
        override fun saveWidgetLayouts(json: String?) { layoutsJson = json }
        override fun getMirrorStatePath(): String? {
            if (bootstrapThrows) throw IllegalStateException("prefs unavailable")
            return storePathValue
        }
        override fun syncBackgroundMirror(intervalSeconds: Int): Boolean {
            syncPeriodicCalls++
            lastSyncInterval = intervalSeconds
            return true
        }
        override fun triggerBackgroundMirrorNow(): Boolean {
            triggerImmediateCalls++
            return true
        }
        override fun getBackgroundMirrorStatus(): Map<String, Any?> = mapOf(
            "periodicScheduled" to true,
            "hasEnabledRules" to true,
            "lastStatus" to "ok",
        )
    }

    private class FakeNotifications : StudioNotificationBackend {
        var accessEnabled = true
        var openSettingsCalls = 0
        var openSettingsThrows = false
        var clearCalls = 0

        override fun isAccessEnabled(): Boolean = accessEnabled
        override fun openAccessSettings() {
            openSettingsCalls++
            if (openSettingsThrows) throw IllegalStateException("no settings")
        }
        override fun getCapturedNotifications(): List<Map<String, Any?>> =
            listOf(mapOf("key" to "k1", "packageName" to "com.dexcom.g7"))
        override fun getNotificationAssets(key: String): Map<String, ByteArray?>? =
            if (key == "k1") mapOf("remoteViewPng" to byteArrayOf(1, 2, 3)) else null
        override fun clearNotifications() { clearCalls++ }
    }

    private class FakeWidgets : StudioWidgetBackend {
        var stopListeningCalls = 0
        var deletedIds = mutableListOf<Int>()
        var pendingPickResult: StudioChannelResult? = null
        var lastPickProvider: String? = null
        var listThrows = false
        var renderThrows = false
        var encodeThrows = false
        var encodedTokens = mutableListOf<Any>()

        override fun listInstalledWidgets(): List<Map<String, Any?>> {
            if (listThrows) throw IllegalStateException("pm failed")
            return listOf(mapOf("provider" to "com.example/.W"))
        }
        override fun getBoundWidgets(): List<Map<String, Any?>> =
            listOf(mapOf("appWidgetId" to 7, "label" to "Clock"))
        override fun launchPickAndBind(provider: String?, result: StudioChannelResult) {
            lastPickProvider = provider
            pendingPickResult = result
        }
        override fun renderSnapshotOnMain(
            appWidgetId: Int,
            width: Int,
            height: Int,
            scaleFactor: Float,
            targetDensity: Float,
            themeMode: String,
        ): Any {
            if (renderThrows) throw IllegalStateException("widget missing")
            return "bmp:$appWidgetId:${width}x$height:$scaleFactor:$targetDensity"
        }
        override fun encodeSnapshotOffMain(rendered: Any): ByteArray {
            encodedTokens.add(rendered)
            if (encodeThrows) throw IllegalStateException("encode failed")
            return byteArrayOf(9, 8, 7)
        }
        override fun deleteWidgetId(appWidgetId: Int) {
            deletedIds.add(appWidgetId)
        }
        override fun stopListening() {
            stopListeningCalls++
        }
    }

    private class FakeMulticastLock : StudioMulticastLockBackend {
        var acquireCalls = 0
        var releaseCalls = 0
        var held = false

        override fun acquire(): Boolean {
            acquireCalls++
            held = true
            return true
        }
        override fun release() {
            releaseCalls++
            held = false
        }
    }

    @Test
    fun activityAndHeadlessParityAndPrivilegeBoundary() {
        val actMessenger = FakeMessenger()
        val actExec = ManualExecutor()
        val actStore = FakeDeviceStore()
        val actNotif = FakeNotifications()
        val actWidgets = FakeWidgets()
        val actMulticast = FakeMulticastLock()

        val actReg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.ACTIVITY,
            registrar = actMessenger,
            executor = actExec,
            deviceStore = actStore,
            notifications = actNotif,
            widgets = actWidgets,
            multicastLock = actMulticast,
            ownWidgetHostLifecycle = false,
        )

        val bgMessenger = FakeMessenger()
        val bgExec = ManualExecutor()
        val bgStore = FakeDeviceStore()
        val bgNotif = FakeNotifications()
        val bgWidgets = FakeWidgets()
        val bgMulticast = FakeMulticastLock()

        val bgReg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.HEADLESS,
            registrar = bgMessenger,
            executor = bgExec,
            deviceStore = bgStore,
            notifications = bgNotif,
            widgets = bgWidgets,
            multicastLock = bgMulticast,
            ownWidgetHostLifecycle = true,
        )

        // Shared methods succeed identically on both engines.
        for ((m, store) in listOf(actMessenger to actStore, bgMessenger to bgStore)) {
            val load = m.invoke(StudioChannelNames.DEVICE_STORE, "load")
            assertEquals(1, load.totalReplies)
            assertEquals("{\"devices\":[]}", load.lastSuccess)

            val save = m.invoke(StudioChannelNames.DEVICE_STORE, "save", mapOf("json" to "{\"ok\":1}"))
            assertEquals(true, save.lastSuccess)
            assertEquals("{\"ok\":1}", store.devicesJson)

            val mutate = m.invoke(
                StudioChannelNames.DEVICE_STORE,
                "mutateMirrorRule",
                mapOf("op" to "setEnabled", "id" to "r1", "enabled" to false),
            )
            assertEquals("[{\"id\":\"r1\"}]", mutate.lastSuccess)

            val pol = m.invoke(StudioChannelNames.DEVICE_STORE, "loadMirrorPolicy")
            assertEquals("{\"notificationsEnabled\":true}", pol.lastSuccess)

            val access = m.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "isAccessEnabled")
            assertEquals(true, access.lastSuccess)

            val missingKey = m.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "getNotificationAssets")
            assertEquals(1, missingKey.totalReplies)
            assertEquals("bad_args", missingKey.lastErrorCode)

            val assets = m.invoke(
                StudioChannelNames.NOTIFICATION_MIRROR,
                "getNotificationAssets",
                mapOf("key" to "k1"),
            )
            assertEquals(1, assets.successCount)

            val bound = m.invoke(StudioChannelNames.WIDGET_MIRROR, "getBoundWidgets")
            assertEquals(1, bound.successCount)

            val badSnap = m.invoke(
                StudioChannelNames.WIDGET_MIRROR,
                "captureWidgetSnapshot",
                mapOf("appWidgetId" to 7, "width" to 400),
            )
            assertEquals("bad_args", badSnap.lastErrorCode)
        }

        // saveMirrorRules triggers syncPeriodic on Activity ONLY, never on Headless.
        actMessenger.invoke(StudioChannelNames.DEVICE_STORE, "saveMirrorRules", mapOf("json" to "[1]"))
        bgMessenger.invoke(StudioChannelNames.DEVICE_STORE, "saveMirrorRules", mapOf("json" to "[1]"))
        assertEquals(1, actStore.syncPeriodicCalls)
        assertEquals(0, bgStore.syncPeriodicCalls)

        // Activity-only methods succeed on Activity and return notImplemented on Headless.
        assertEquals(true, actMessenger.invoke(StudioChannelNames.DEVICE_STORE, "syncBackgroundMirror", mapOf("intervalSeconds" to 600)).lastSuccess)
        assertEquals(600, actStore.lastSyncInterval)
        assertEquals(1, bgMessenger.invoke(StudioChannelNames.DEVICE_STORE, "syncBackgroundMirror", mapOf("intervalSeconds" to 600)).notImplementedCount)

        assertEquals(true, actMessenger.invoke(StudioChannelNames.DEVICE_STORE, "triggerBackgroundMirrorNow").lastSuccess)
        assertEquals(1, bgMessenger.invoke(StudioChannelNames.DEVICE_STORE, "triggerBackgroundMirrorNow").notImplementedCount)
        assertEquals(0, bgStore.triggerImmediateCalls)

        assertEquals(true, actMessenger.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "openAccessSettings").lastSuccess)
        assertEquals(1, actNotif.openSettingsCalls)
        assertEquals(1, bgMessenger.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "openAccessSettings").notImplementedCount)
        assertEquals(0, bgNotif.openSettingsCalls)

        assertEquals(true, actMessenger.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "clearNotifications").lastSuccess)
        assertEquals(1, actNotif.clearCalls)
        assertEquals(1, bgMessenger.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "clearNotifications").notImplementedCount)
        assertEquals(0, bgNotif.clearCalls)

        val actList = actMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "listInstalledWidgets")
        actExec.drainAll()
        assertEquals(1, actList.successCount)
        val bgList = bgMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "listInstalledWidgets")
        bgExec.drainAll()
        assertEquals(1, bgList.notImplementedCount)

        actMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "pickAndBindWidget", mapOf("provider" to "com.example/.W"))
        assertEquals("com.example/.W", actWidgets.lastPickProvider)
        val bgPick = bgMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "pickAndBindWidget", mapOf("provider" to "com.example/.W"))
        assertEquals(1, bgPick.notImplementedCount)
        assertNull(bgWidgets.pendingPickResult)

        assertEquals(true, actMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "removeWidget", mapOf("appWidgetId" to 7)).lastSuccess)
        assertEquals(listOf(7), actWidgets.deletedIds)
        assertEquals(1, bgMessenger.invoke(StudioChannelNames.WIDGET_MIRROR, "removeWidget", mapOf("appWidgetId" to 7)).notImplementedCount)
        assertTrue(bgWidgets.deletedIds.isEmpty())

        actReg.close()
        bgReg.close()
    }

    @Test
    fun destroyHeadlessEngineMidSnapshotDropsLateReplyAndReleasesOnce() {
        val messengerA = FakeMessenger()
        val execA = ManualExecutor()
        val widgetsA = FakeWidgets()
        val multicastA = FakeMulticastLock()

        val regA = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.HEADLESS,
            registrar = messengerA,
            executor = execA,
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = widgetsA,
            multicastLock = multicastA,
            ownWidgetHostLifecycle = true,
        )

        // Acquire multicast lock and start a widget snapshot.
        assertEquals(true, messengerA.invoke(StudioChannelNames.DEVICE_STORE, "acquireMulticastLock").lastSuccess)
        assertTrue(multicastA.held)

        val snapResultA = messengerA.invoke(
            StudioChannelNames.WIDGET_MIRROR,
            "captureWidgetSnapshot",
            mapOf("appWidgetId" to 42, "width" to 800, "height" to 480),
        )
        // Run main-thread render step; PNG encode is now queued on IO thread.
        execA.mainQueue.removeFirst().run()
        assertEquals(1, execA.ioQueue.size)

        // Destroy engine A BEFORE IO encode finishes, and call close() twice for idempotency.
        regA.close()
        regA.close()
        assertFalse(regA.isActive)
        assertEquals(3, messengerA.unregisterCount)
        assertEquals(1, widgetsA.stopListeningCalls)
        assertEquals(1, multicastA.releaseCalls)
        assertFalse(multicastA.held)

        // Spin up replacement headless engine B on a new messenger.
        val messengerB = FakeMessenger()
        val execB = ManualExecutor()
        val widgetsB = FakeWidgets()
        val regB = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.HEADLESS,
            registrar = messengerB,
            executor = execB,
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = widgetsB,
            multicastLock = FakeMulticastLock(),
            ownWidgetHostLifecycle = true,
        )

        // Now complete A's queued IO encode and post-main reply.
        execA.drainAll()
        // Bitmap was still encoded/recycled cleanly, but ZERO late replies touched A or B!
        assertEquals(1, widgetsA.encodedTokens.size)
        assertEquals(0, snapResultA.totalReplies)

        // B continues operating cleanly and independently.
        val snapResultB = messengerB.invoke(
            StudioChannelNames.WIDGET_MIRROR,
            "captureWidgetSnapshot",
            mapOf("appWidgetId" to 99, "width" to 400, "height" to 300),
        )
        execB.drainAll()
        assertEquals(1, snapResultB.successCount)
        assertArrayEquals(byteArrayOf(9, 8, 7), snapResultB.lastSuccess as ByteArray)

        regB.close()
        assertEquals(1, widgetsB.stopListeningCalls)
    }

    @Test
    fun rotateDuringBindFencesOldReplyAndDualEnginesStayIsolated() {
        val actMessenger1 = FakeMessenger()
        val actExec = ManualExecutor()
        val actWidgets = FakeWidgets()
        val actMulticast = FakeMulticastLock()

        val actReg1 = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.ACTIVITY,
            registrar = actMessenger1,
            executor = actExec,
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = actWidgets,
            multicastLock = actMulticast,
            ownWidgetHostLifecycle = false,
        )

        // Concurrently attach a headless engine B.
        val bgMessenger = FakeMessenger()
        val bgExec = ManualExecutor()
        val bgWidgets = FakeWidgets()
        val bgMulticast = FakeMulticastLock()
        val bgReg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.HEADLESS,
            registrar = bgMessenger,
            executor = bgExec,
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = bgWidgets,
            multicastLock = bgMulticast,
            ownWidgetHostLifecycle = true,
        )

        // Start widget pick/bind on Activity registration 1.
        val pickResult1 = actMessenger1.invoke(
            StudioChannelNames.WIDGET_MIRROR,
            "pickAndBindWidget",
            mapOf("provider" to "com.example/.Cal"),
        )
        val capturedFencedCallback = actWidgets.pendingPickResult!!
        assertEquals(0, pickResult1.totalReplies)

        // Rotate / detach Activity engine 1 and attach Activity engine 2.
        actReg1.close()
        assertEquals(3, actMessenger1.unregisterCount)
        // Activity does not own widget host stopListening in registration.close().
        assertEquals(0, actWidgets.stopListeningCalls)

        val actMessenger2 = FakeMessenger()
        val actReg2 = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.ACTIVITY,
            registrar = actMessenger2,
            executor = actExec,
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = actWidgets,
            multicastLock = FakeMulticastLock(),
            ownWidgetHostLifecycle = false,
        )

        // Late onActivityResult callback fires for the old registration 1:
        // must be dropped cleanly and cannot touch messenger 1 or 2.
        capturedFencedCallback.success(mapOf("appWidgetId" to 12))
        assertEquals(0, pickResult1.totalReplies)

        // Headless engine B remained completely unaffected by Activity rotation.
        val bgSnap = bgMessenger.invoke(
            StudioChannelNames.WIDGET_MIRROR,
            "captureWidgetSnapshot",
            mapOf("appWidgetId" to 7, "width" to 400, "height" to 300),
        )
        bgExec.drainAll()
        assertEquals(1, bgSnap.successCount)

        // Closing headless B releases B's widget host listening once and never touches Activity 2.
        bgReg.close()
        assertEquals(1, bgWidgets.stopListeningCalls)
        assertTrue(actReg2.isActive)
        assertEquals(true, actMessenger2.invoke(StudioChannelNames.NOTIFICATION_MIRROR, "isAccessEnabled").lastSuccess)

        actReg2.close()
    }

    @Test
    fun restoredWidgetBindRemainsBusyAndCorrelatesSuccessCancelAndMissingId() {
        // Case 1: Restore ID A (101) in PICK step without a callback -> overlapping B is rejected ->
        // mismatched ID is ignored -> A succeeds cleanly and surfaces bound state -> B admitted.
        val state1 = WidgetBindState(invalidId = 0)
        state1.restorePending(101, WidgetBindStep.PICK)
        assertTrue(state1.isBusy)

        var nextAlloc = 200
        val deleted = mutableListOf<Int>()
        val recorded = mutableListOf<Int>()

        val busyRes = RecordingResult()
        assertNull(state1.beginRequest(allocateId = { ++nextAlloc }, result = busyRes))
        assertEquals("widget_picker_busy", busyRes.lastErrorCode)
        assertEquals(200, nextAlloc) // No ID allocated for B!
        assertEquals(101, state1.pendingWidgetId)

        // Mismatched stale cancel for ID 999 must NOT delete or clear A (101).
        state1.onActivityResult(
            step = WidgetBindStep.PICK,
            isOk = false,
            returnedId = 999,
            onNeedsConfigure = { state1.completeSuccess(it, { id -> recorded.add(id); mapOf("id" to id) }, deleted::add) },
            onRecordSuccess = { id -> recorded.add(id); mapOf("id" to id) },
            onDeleteId = deleted::add,
        )
        assertTrue(state1.isBusy)
        assertTrue(deleted.isEmpty())

        // A (101) succeeds after recreation (no callback crossed engines, bound widget persisted).
        state1.onActivityResult(
            step = WidgetBindStep.PICK,
            isOk = true,
            returnedId = 101,
            onNeedsConfigure = { state1.completeSuccess(it, { id -> recorded.add(id); mapOf("id" to id) }, deleted::add) },
            onRecordSuccess = { id -> recorded.add(id); mapOf("id" to id) },
            onDeleteId = deleted::add,
        )
        assertFalse(state1.isBusy)
        assertEquals(listOf(101), recorded)
        assertTrue(deleted.isEmpty())

        // Now B (201) begins in PICK step: stray CONFIGURE cancellations with 101, null, or 0
        // MUST all be ignored without deleting B (Astra review Finding #3).
        val resB = RecordingResult()
        val idB = state1.beginRequest(allocateId = { ++nextAlloc }, result = resB)
        assertEquals(201, idB)
        state1.expectStep(WidgetBindStep.PICK)
        for (strayId in listOf<Int?>(101, null, 0)) {
            state1.onActivityResult(
                step = WidgetBindStep.CONFIGURE,
                isOk = false,
                returnedId = strayId,
                onNeedsConfigure = {},
                onRecordSuccess = { null },
                onDeleteId = deleted::add,
            )
            assertEquals(201, state1.pendingWidgetId)
            assertTrue(deleted.isEmpty())
            assertEquals(0, resB.totalReplies)
        }

        // Positive control: legitimate missing-ID cancellation in the active PICK step cancels B once.
        state1.onActivityResult(
            step = WidgetBindStep.PICK,
            isOk = false,
            returnedId = null,
            onNeedsConfigure = {},
            onRecordSuccess = { null },
            onDeleteId = deleted::add,
        )
        assertFalse(state1.isBusy)
        assertEquals(listOf(201), deleted)
        assertEquals(1, resB.successCount)
        assertNull(resB.lastSuccess)

        // Case 2: Restored ID A (102) receives explicit cancel in matching BIND step -> deleted once.
        val state2 = WidgetBindState(invalidId = 0)
        val deleted2 = mutableListOf<Int>()
        state2.restorePending(102, WidgetBindStep.BIND)
        state2.onActivityResult(
            step = WidgetBindStep.BIND,
            isOk = false,
            returnedId = 102,
            onNeedsConfigure = {},
            onRecordSuccess = { null },
            onDeleteId = deleted2::add,
        )
        assertFalse(state2.isBusy)
        assertEquals(listOf(102), deleted2)
        state2.onDestroy(isChangingConfigurations = false, onDeleteId = deleted2::add)
        assertEquals(listOf(102), deleted2) // Still exactly once!

        // Case 3: Restored ID A (103) receives cancel with missing ID (null) in matching CONFIGURE step -> deleted once.
        val state3 = WidgetBindState(invalidId = 0)
        val deleted3 = mutableListOf<Int>()
        state3.restorePending(103, WidgetBindStep.CONFIGURE)
        state3.onActivityResult(
            step = WidgetBindStep.CONFIGURE,
            isOk = false,
            returnedId = null,
            onNeedsConfigure = {},
            onRecordSuccess = { null },
            onDeleteId = deleted3::add,
        )
        assertFalse(state3.isBusy)
        assertEquals(listOf(103), deleted3)
    }

    @Test
    fun typedMirrorBootstrapReturnsAllFieldsAndSurfacesReadErrors() {
        val messenger = FakeMessenger()
        val store = FakeDeviceStore().apply {
            rulesJson = "[{\"id\":\"r1\"}]"
            policyJson = "{\"notificationsEnabled\":true,\"widgetsEnabled\":false,\"privacyFilter\":\"icon\"}"
            layoutsJson = "[{\"id\":\"default\",\"items\":[]}]"
        }
        val reg = StudioChannelRegistration(
            registrar = messenger,
            capabilities = StudioChannelCapabilities.HEADLESS,
            executor = ManualExecutor(),
            deviceStore = store,
            notifications = FakeNotifications(),
            widgets = FakeWidgets(),
            multicastLock = FakeMulticastLock(),
            ownWidgetHostLifecycle = false,
            isOwnerAlive = { true },
        )

        val okRes = messenger.invoke(StudioChannelNames.DEVICE_STORE, "loadMirrorBootstrap")
        assertEquals(1, okRes.successCount)
        @Suppress("UNCHECKED_CAST")
        val payload = okRes.lastSuccess as Map<String, Any?>
        assertEquals("/tmp/mirror_state_v1.json", payload["storePath"])
        assertEquals(store.rulesJson, payload["legacyRulesJson"])
        assertEquals(store.policyJson, payload["legacyPolicyJson"])
        assertEquals(store.layoutsJson, payload["legacyLayoutsJson"])

        // When reading prefs fails, channel returns explicit error (NOT null!).
        store.bootstrapThrows = true
        val errRes = messenger.invoke(StudioChannelNames.DEVICE_STORE, "loadMirrorBootstrap")
        assertEquals(0, errRes.successCount)
        assertEquals(1, errRes.errorCount)
        assertEquals("bootstrap_failed", errRes.lastErrorCode)

        reg.close()
    }

    @Test
    fun od148CommitDevicesSerializesTwoEnginesRejectsStaleRevisionAndBlocksLegacySaveAfterV2() {
        val sharedStore = FakeDeviceStore().apply {
            devicesJson = """{"schemaVersion":2,"revision":8,"nextMembershipGeneration":3,"targets":[]}"""
        }
        val executor = ManualExecutor()
        val activityMessenger = FakeMessenger()
        val headlessMessenger = FakeMessenger()

        val activityReg = StudioChannelRegistration(
            registrar = activityMessenger,
            capabilities = StudioChannelCapabilities.ACTIVITY,
            executor = executor,
            deviceStore = sharedStore,
            notifications = FakeNotifications(),
            widgets = FakeWidgets(),
            multicastLock = FakeMulticastLock(),
            ownWidgetHostLifecycle = false,
        )
        val headlessReg = StudioChannelRegistration(
            registrar = headlessMessenger,
            capabilities = StudioChannelCapabilities.HEADLESS,
            executor = executor,
            deviceStore = sharedStore,
            notifications = FakeNotifications(),
            widgets = FakeWidgets(),
            multicastLock = FakeMulticastLock(),
            ownWidgetHostLifecycle = false,
        )

        val v9Json = """{"schemaVersion":2,"revision":9,"nextMembershipGeneration":3,"targets":[{"targetId":"A","ignored":true}]}"""
        val staleHeadlessJson = """{"schemaVersion":2,"revision":9,"nextMembershipGeneration":3,"targets":[{"targetId":"A","ignored":false}]}"""

        val actRes = activityMessenger.invoke(
            StudioChannelNames.DEVICE_STORE,
            "commitDevices",
            mapOf("expectedRevision" to 8, "nextRevision" to 9, "json" to v9Json),
        )
        val bgRes = headlessMessenger.invoke(
            StudioChannelNames.DEVICE_STORE,
            "commitDevices",
            mapOf("expectedRevision" to 8, "nextRevision" to 9, "json" to staleHeadlessJson),
        )
        executor.drainAll()

        assertEquals(1, actRes.successCount)
        @Suppress("UNCHECKED_CAST")
        val actMap = actRes.lastSuccess as Map<String, Any?>
        assertEquals(true, actMap["committed"])
        assertEquals(v9Json, sharedStore.devicesJson)

        assertEquals(1, bgRes.successCount)
        @Suppress("UNCHECKED_CAST")
        val bgMap = bgRes.lastSuccess as Map<String, Any?>
        assertEquals(false, bgMap["committed"])
        assertEquals(true, bgMap["conflict"])
        assertEquals(v9Json, bgMap["currentJson"])

        // Legacy whole-list v1 save must be rejected once v2 is stored.
        val legacyRes = headlessMessenger.invoke(
            StudioChannelNames.DEVICE_STORE,
            "save",
            mapOf("json" to """{"claimed":["A"],"ignored":[],"devices":[]}"""),
        )
        assertEquals(0, legacyRes.successCount)
        assertEquals(1, legacyRes.errorCount)
        assertEquals("stale_schema", legacyRes.lastErrorCode)
        assertEquals(v9Json, sharedStore.devicesJson)

        activityReg.close()
        headlessReg.close()
    }

    @Test
    fun deviceStoreRevisionCommitterIgnoresNestedFieldsArraysAndStringValues() {
        val trickyExisting = """
            {
              "note": "\"revision\": 999, \"schemaVersion\": 99",
              "targets": [
                "\"revision\": 888",
                {"targetId": "A", "revision": 777, "schemaVersion": 88}
              ],
              "schemaVersion": 2,
              "revision": 7
            }
        """.trimIndent()
        assertEquals(2L, DeviceStoreRevisionCommitter.extractTopLevelIntField(trickyExisting, "schemaVersion"))
        assertEquals(7L, DeviceStoreRevisionCommitter.extractTopLevelIntField(trickyExisting, "revision"))

        var stored: String? = trickyExisting
        val badAttempt = DeviceStoreRevisionCommitter.commit(
            expectedRevision = 777L,
            nextRevision = 778L,
            candidateJson = """{"schemaVersion":2,"revision":778,"targets":[]}""",
            readCurrent = { stored },
            writeNew = { next -> stored = next; true },
        )
        assertEquals(false, badAttempt["committed"])
        assertEquals(true, badAttempt["conflict"])
        assertEquals(7L, badAttempt["currentRevision"])

        val goodCandidate = """
            {
              "targets": [{"targetId": "A", "revision": 777}],
              "note": "hello, \"revision\": 555",
              "revision": 8,
              "schemaVersion": 2
            }
        """.trimIndent()
        val okAttempt = DeviceStoreRevisionCommitter.commit(
            expectedRevision = 7L,
            nextRevision = 8L,
            candidateJson = goodCandidate,
            readCurrent = { stored },
            writeNew = { next -> stored = next; true },
        )
        assertEquals(true, okAttempt["committed"])
        assertEquals(8L, okAttempt["revision"])
    }

    @Test
    fun overlappingMulticastLockAcquiresStayHeldUntilLastReleaseOrClose() {
        val messenger = FakeMessenger()
        val multicast = FakeMulticastLock()
        val reg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.ACTIVITY,
            registrar = messenger,
            executor = ManualExecutor(),
            deviceStore = FakeDeviceStore(),
            notifications = FakeNotifications(),
            widgets = FakeWidgets(),
            multicastLock = multicast,
            ownWidgetHostLifecycle = false,
        )

        // Two overlapping discoverLanTags() calls acquire multicast lock.
        assertEquals(
            true,
            messenger.invoke(StudioChannelNames.DEVICE_STORE, "acquireMulticastLock").lastSuccess,
        )
        assertEquals(
            true,
            messenger.invoke(StudioChannelNames.DEVICE_STORE, "acquireMulticastLock").lastSuccess,
        )
        assertTrue(multicast.held)
        assertEquals(0, multicast.releaseCalls)

        // First call finishing must NOT drop the Wi-Fi multicast lock while call #2 is active.
        messenger.invoke(StudioChannelNames.DEVICE_STORE, "releaseMulticastLock")
        assertTrue(multicast.held)
        assertEquals(0, multicast.releaseCalls)

        // Second call finishing releases the underlying lock once.
        messenger.invoke(StudioChannelNames.DEVICE_STORE, "releaseMulticastLock")
        assertFalse(multicast.held)
        assertEquals(1, multicast.releaseCalls)

        reg.close()
        assertEquals(1, multicast.releaseCalls)
    }
}
