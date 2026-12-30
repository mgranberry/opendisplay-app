package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TransportOwnerFencingTest {

    private class FakeRetirementBackend : TransportOwnerRetirementBackend {
        val retiredOwners = mutableListOf<Long>()
        val leaseCountsByOwner = mutableMapOf<Long, Int>()

        override fun retireOwnerLeases(ownerId: Long): Int {
            retiredOwners.add(ownerId)
            return leaseCountsByOwner.remove(ownerId) ?: 0
        }
    }

    private class NoopDeviceStore : StudioDeviceStoreBackend {
        override fun loadDevices(): String? = null
        override fun saveDevices(json: String?) {}
        override fun loadMirrorRules(): String? = null
        override fun saveMirrorRules(json: String?, syncPeriodic: Boolean) {}
        override fun mutateMirrorRule(args: Map<String, Any?>): String = "{}"
        override fun loadMirrorPolicy(): String? = null
        override fun saveMirrorPolicy(json: String?) {}
        override fun loadWidgetLayouts(): String? = null
        override fun saveWidgetLayouts(json: String?) {}
        override fun syncBackgroundMirror(intervalSeconds: Int): Boolean = true
        override fun triggerBackgroundMirrorNow(): Boolean = true
        override fun getBackgroundMirrorStatus(): Map<String, Any?> = emptyMap()
    }

    private class NoopNotifications : StudioNotificationBackend {
        override fun isAccessEnabled(): Boolean = false
        override fun openAccessSettings() {}
        override fun getCapturedNotifications(): List<Map<String, Any?>> = emptyList()
        override fun getNotificationAssets(key: String): Map<String, ByteArray?>? = null
        override fun clearNotifications() {}
    }

    private class NoopWidgets : StudioWidgetBackend {
        override fun listInstalledWidgets(): List<Map<String, Any?>> = emptyList()
        override fun getBoundWidgets(): List<Map<String, Any?>> = emptyList()
        override fun launchPickAndBind(provider: String?, result: StudioChannelResult) {}
        override fun renderSnapshotOnMain(
            appWidgetId: Int,
            width: Int,
            height: Int,
            scaleFactor: Float,
            targetDensity: Float,
            themeMode: String,
        ): Any = Unit
        override fun encodeSnapshotOffMain(rendered: Any): ByteArray = ByteArray(0)
        override fun deleteWidgetId(appWidgetId: Int) {}
        override fun stopListening() {}
    }

    private class NoopMulticast : StudioMulticastLockBackend {
        override fun acquire(): Boolean = true
        override fun release() {}
    }

    private class DirectExecutor : StudioChannelExecutor {
        override fun postMain(runnable: Runnable) = runnable.run()
        override fun postIo(runnable: Runnable) = runnable.run()
    }

    private class CapturingResult : StudioChannelResult {
        var successValue: Any? = null
        var errorCode: String? = null
        var notImplementedCalled = false

        override fun success(result: Any?) {
            successValue = result
        }

        override fun error(errorCode: String, errorMessage: String?, errorDetails: Any?) {
            this.errorCode = errorCode
        }

        override fun notImplemented() {
            notImplementedCalled = true
        }
    }

    @Test
    fun destroyingHeadlessRegistrationRetiresOnlyHeadlessOwnersAndPreservesActivityEngine() {
        val backend = FakeRetirementBackend()
        backend.leaseCountsByOwner[101L] = 1
        backend.leaseCountsByOwner[202L] = 2
        val fencing = TransportOwnerFencingRegistry(backend)

        val activityHandlers = mutableMapOf<String, ((StudioChannelCall, StudioChannelResult) -> Unit)?>()
        val headlessHandlers = mutableMapOf<String, ((StudioChannelCall, StudioChannelResult) -> Unit)?>()

        val activityReg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.ACTIVITY,
            registrar = StudioChannelRegistrar { name, h -> activityHandlers[name] = h },
            executor = DirectExecutor(),
            deviceStore = NoopDeviceStore(),
            notifications = NoopNotifications(),
            widgets = NoopWidgets(),
            multicastLock = NoopMulticast(),
            ownWidgetHostLifecycle = false,
            transportOwnerFencing = fencing,
        )
        val headlessReg = StudioChannelRegistration(
            capabilities = StudioChannelCapabilities.HEADLESS,
            registrar = StudioChannelRegistrar { name, h -> headlessHandlers[name] = h },
            executor = DirectExecutor(),
            deviceStore = NoopDeviceStore(),
            notifications = NoopNotifications(),
            widgets = NoopWidgets(),
            multicastLock = NoopMulticast(),
            ownWidgetHostLifecycle = true,
            transportOwnerFencing = fencing,
        )

        // Register owner 101 on Activity engine and owner 202 on Headless engine.
        val r1 = CapturingResult()
        activityHandlers[StudioChannelNames.DEVICE_STORE]!!.invoke(
            StudioChannelCall("registerTransportOwner", mapOf("ownerId" to 101L)),
            r1,
        )
        assertEquals(true, r1.successValue)

        val r2 = CapturingResult()
        headlessHandlers[StudioChannelNames.DEVICE_STORE]!!.invoke(
            StudioChannelCall("registerTransportOwner", mapOf("ownerId" to 202L)),
            r2,
        )
        assertEquals(true, r2.successValue)
        assertEquals(2, fencing.activeOwnerCount())

        // Simulate MirrorBackgroundService watchdog destroying headless engine before Dart dispose().
        headlessReg.close()

        assertEquals(listOf(202L), backend.retiredOwners)
        assertEquals(0, fencing.activeOwnerCount(headlessReg.registrationId))
        assertEquals(1, fencing.activeOwnerCount(activityReg.registrationId))
        assertEquals(setOf(101L), fencing.registeredOwners(activityReg.registrationId))

        // Repeated close is idempotent and does not re-invoke backend.
        headlessReg.close()
        assertEquals(listOf(202L), backend.retiredOwners)

        // Activity engine remains active and can cleanly unregister its owner on normal close.
        val r3 = CapturingResult()
        activityHandlers[StudioChannelNames.DEVICE_STORE]!!.invoke(
            StudioChannelCall("unregisterTransportOwner", mapOf("ownerId" to 101L)),
            r3,
        )
        assertEquals(true, r3.successValue)
        assertEquals(0, fencing.activeOwnerCount())

        activityReg.close()
        // Already unregistered owner does not trigger redundant forced retirement.
        assertEquals(listOf(202L), backend.retiredOwners)
    }

    @Test
    fun lateOwnerRegistrationAfterCloseIsImmediatelyRetired() {
        val backend = FakeRetirementBackend()
        val fencing = TransportOwnerFencingRegistry(backend)

        fencing.retireRegistration(77L)
        val registered = fencing.registerOwner(77L, 303L)
        assertFalse(registered)
        assertEquals(listOf(303L), backend.retiredOwners)
        assertEquals(0, fencing.activeOwnerCount())
    }

    @Test
    fun cleanupHookExceptionsDoNotPreventRustLeaseRetirement() {
        val backend = FakeRetirementBackend()
        backend.leaseCountsByOwner[404L] = 1
        val fencing = TransportOwnerFencingRegistry(backend)
        var hookRan = false

        assertTrue(
            fencing.registerOwner(88L, 404L) {
                hookRan = true
                throw IllegalStateException("simulated native disconnect failure")
            },
        )

        val retired = fencing.retireRegistration(88L)
        assertTrue(hookRan)
        assertEquals(1, retired)
        assertEquals(listOf(404L), backend.retiredOwners)
    }
}
