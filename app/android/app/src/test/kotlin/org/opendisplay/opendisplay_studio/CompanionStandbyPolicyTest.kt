package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

class CompanionStandbyPolicyTest {
    @Before
    fun setUp() {
        CompanionPresenceTracker.clearForTests()
        CompanionObservationTracker.clearForTests()
    }

    @Test
    fun normalizeMac_acceptsRawAndBlePrefixed_andRejectsLanOrInvalid() {
        assertEquals(
            "AA:BB:CC:DD:EE:01",
            CompanionStandbyPolicy.normalizeMac("aa:bb:cc:dd:ee:01"),
        )
        assertEquals(
            "AA:BB:CC:DD:EE:02",
            CompanionStandbyPolicy.normalizeMac("ble:aa:bb:cc:dd:ee:02"),
        )
        assertNull(CompanionStandbyPolicy.normalizeMac("lan:192.168.88.10:2446"))
        assertNull(CompanionStandbyPolicy.normalizeMac("sim:demo"))
        assertNull(CompanionStandbyPolicy.normalizeMac("not-a-mac"))
        assertNull(CompanionStandbyPolicy.normalizeMac(null))
    }

    @Test
    fun requiresPersistentStandby_dropsNotificationOnlyWhenAllEnabledTargetsAreCdmAssociated() {
        val assoc = setOf("AA:BB:CC:DD:EE:01", "AA:BB:CC:DD:EE:02")

        // No enabled targets -> no standby needed.
        assertFalse(
            CompanionStandbyPolicy.requiresPersistentStandbyNotification(emptyList(), assoc),
        )

        // All enabled targets are CDM-associated BLE tags -> standby notification can drop!
        assertFalse(
            CompanionStandbyPolicy.requiresPersistentStandbyNotification(
                listOf("ble:aa:bb:cc:dd:ee:01", "AA:BB:CC:DD:EE:02"),
                assoc,
            ),
        )

        // One unassociated BLE target -> must keep persistent standby FGS fallback.
        assertTrue(
            CompanionStandbyPolicy.requiresPersistentStandbyNotification(
                listOf("ble:AA:BB:CC:DD:EE:01", "ble:AA:BB:CC:DD:EE:99"),
                assoc,
            ),
        )

        // Any LAN target -> must keep persistent standby FGS fallback.
        assertTrue(
            CompanionStandbyPolicy.requiresPersistentStandbyNotification(
                listOf("ble:AA:BB:CC:DD:EE:01", "lan:192.168.88.50:2446"),
                assoc,
            ),
        )
    }

    @Test
    fun presenceTracker_tracksAppearedAndDisappearedNormalizedMacs() {
        assertEquals("AA:BB:CC:DD:EE:01", CompanionPresenceTracker.onAppeared("aa:bb:cc:dd:ee:01", 1000L))
        assertTrue(CompanionPresenceTracker.isPresent("ble:AA:BB:CC:DD:EE:01"))
        assertEquals(listOf("AA:BB:CC:DD:EE:01"), CompanionPresenceTracker.presentAddresses())

        assertEquals("AA:BB:CC:DD:EE:01", CompanionPresenceTracker.onDisappeared("ble:aa:bb:cc:dd:ee:01"))
        assertFalse(CompanionPresenceTracker.isPresent("AA:BB:CC:DD:EE:01"))
        assertEquals(emptyList<String>(), CompanionPresenceTracker.presentAddresses())
    }

    @Test
    fun wakePlanReader_parsesEnabledTargetKeys() {
        val json = """
            {
              "schemaVersion": 1,
              "stateGeneration": 7,
              "wakePlan": {
                "schemaVersion": 1,
                "stateGeneration": 7,
                "hasEnabledRules": true,
                "notificationsEnabled": true,
                "widgetsEnabled": false,
                "nextGlobalWakeAtMs": 5000,
                "packageEligibilityAtMs": {"com.example.app": 0},
                "enabledTargetKeys": ["ble:AA:BB:CC:DD:EE:01", "lan:192.168.88.50:2446"],
                "packageWatchRegions": {
                  "com.dexcom.g7": {"left": 0.1, "top": 0.2, "right": 0.6, "bottom": 0.8}
                }
              },
              "state": {}
            }
        """.trimIndent()
        val result = MirrorWakePlanReader.parseHeaderFromString(json)
        assertTrue(result is WakePlanReadResult.Valid)
        val plan = (result as WakePlanReadResult.Valid).plan
        assertEquals(
            listOf("ble:AA:BB:CC:DD:EE:01", "lan:192.168.88.50:2446"),
            plan.enabledTargetKeys,
        )
        val wr = plan.packageWatchRegions["com.dexcom.g7"]!!
        assertEquals(0.1, wr.left, 1e-6)
        assertEquals(0.2, wr.top, 1e-6)
        assertEquals(0.6, wr.right, 1e-6)
        assertEquals(0.8, wr.bottom, 1e-6)
    }

    @Test
    fun demandInbox_targetAppeared_schedulesImmediateCatchUpEvenWithoutNotifications() {
        val tmp = java.io.File.createTempFile("od142_inbox_", ".json")
        tmp.delete()
        try {
            val snap = MirrorDemandInbox.recordTargetAppearedToFile(
                tmp,
                "aa:bb:cc:dd:ee:01",
                nowMs = 5_000L,
            )
            val plan = MirrorWakePlan(
                schemaVersion = 1,
                stateGeneration = 1,
                hasEnabledRules = true,
                notificationsEnabled = false,
                widgetsEnabled = true,
                nextGlobalWakeAtMs = null,
                packageEligibilityAtMs = emptyMap(),
                enabledTargetKeys = listOf("ble:AA:BB:CC:DD:EE:01"),
            )
            assertEquals(0L, MirrorDemandInbox.earliestDirtyDelayMs(snap, plan, 5_000L))
        } finally {
            tmp.delete()
        }
    }

    @Test
    fun murmur3RegionDigest_detectsSinglePixelAndCropBoundChanges() {
        val base = intArrayOf(0xFFFFFFFF.toInt(), 0xFF000000.toInt(), 0xFFFFFFFF.toInt(), 0xFFFFFFFF.toInt())
        val d1 = WatchRegionHasher.hashArgbRegion(10, 20, 2, 2, base)
        val d1Again = WatchRegionHasher.hashArgbRegion(10, 20, 2, 2, base.clone())
        assertEquals(d1, d1Again)

        val mutated = base.clone()
        mutated[2] = 0xFF010101.toInt()
        val d2 = WatchRegionHasher.hashArgbRegion(10, 20, 2, 2, mutated)
        assertTrue(d1 != d2)

        val shiftedCrop = WatchRegionHasher.hashArgbRegion(11, 20, 2, 2, base)
        assertTrue(d1 != shiftedCrop)
    }

    @Test
    fun standbyCoordinator_keepsStandbyWhenObserverRegistrationThrowsOnSoleAssociatedMac() {
        val mac = "AA:BB:CC:DD:EE:01"
        val needsStandby = CompanionStandbyCoordinator.evaluateStandby(
            hasEnabledRules = true,
            hasBluetoothConnectPermission = true,
            enabledTargetKeys = listOf("ble:$mac"),
            associatedMacs = setOf(mac),
            registerObserver = { throw SecurityException("CDM observer registration failed") },
        )
        assertTrue("failed registration must keep persistent standby", needsStandby)
    }

    @Test
    fun standbyCoordinator_distinguishesIndependentConfirmationFromUnknownFailureAndResetsOnRestart() {
        val mac = "AA:BB:CC:DD:EE:01"

        // Unknown registration failure -> keep standby.
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = { false },
            ),
        )

        // Independent live presence callback from OpenDisplayCompanionService confirms
        // the OS observer is actually active -> standby can drop even if re-registration throws.
        CompanionObservationTracker.markIndependentlyConfirmed(mac)
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = { throw IllegalStateException("already observing") },
            ),
        )

        // Association removal / disassociation revokes coverage -> standby restored.
        CompanionObservationTracker.onStoppedOrDisassociated(mac)
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = { false },
            ),
        )

        // Successful registration drops standby; simulated service/process restart clears
        // in-memory confirmation and requires fresh confirmation.
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = { true },
            ),
        )
        CompanionObservationTracker.clearForTests()
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = { false },
            ),
        )
    }

    @Test
    fun standbyCoordinator_handlesMixedLanUnpairedAndSuccessfulBleTargets() {
        val ble1 = "AA:BB:CC:DD:EE:01"
        val ble2 = "AA:BB:CC:DD:EE:02"

        // Mixed LAN + confirmed BLE -> must keep standby.
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$ble1", "lan:192.168.88.50:2446"),
                associatedMacs = setOf(ble1),
                registerObserver = { true },
            ),
        )

        // Unpaired BLE + confirmed BLE -> must keep standby.
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$ble1", "ble:$ble2"),
                associatedMacs = setOf(ble1),
                registerObserver = { true },
            ),
        )

        // Both BLE targets associated, but one registration fails -> must keep standby.
        assertTrue(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$ble1", "ble:$ble2"),
                associatedMacs = setOf(ble1, ble2),
                registerObserver = { it == ble1 },
            ),
        )

        // Both BLE targets associated and confirmed -> standby can drop.
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$ble1", "ble:$ble2"),
                associatedMacs = setOf(ble1, ble2),
                registerObserver = { true },
            ),
        )
    }

    @Test
    fun evaluateStandbySkipsAlreadyConfirmedMacsAndReRegistersAfterStopOrRestart() {
        val mac = "AA:BB:CC:DD:EE:11"
        val calls = mutableListOf<String>()

        // First evaluation registers the MAC.
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = {
                    calls.add(it)
                    true
                },
            ),
        )
        assertEquals(listOf(mac), calls)

        // Repeated evaluation (e.g. 10s syncPersistent while dozing) skips re-registration.
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = {
                    calls.add(it)
                    true
                },
            ),
        )
        assertEquals(listOf(mac), calls)

        // Stopping/disassociating clears confirmation so next evaluation re-registers.
        CompanionObservationTracker.onStoppedOrDisassociated(mac)
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = {
                    calls.add(it)
                    true
                },
            ),
        )
        assertEquals(listOf(mac, mac), calls)

        // Process restart (clearForTests) also triggers fresh registration.
        CompanionObservationTracker.clearForTests()
        assertFalse(
            CompanionStandbyCoordinator.evaluateStandby(
                hasEnabledRules = true,
                hasBluetoothConnectPermission = true,
                enabledTargetKeys = listOf("ble:$mac"),
                associatedMacs = setOf(mac),
                registerObserver = {
                    calls.add(it)
                    true
                },
            ),
        )
        assertEquals(listOf(mac, mac, mac), calls)
    }
}
