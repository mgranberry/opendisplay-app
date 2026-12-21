package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class MirrorDemandInboxTest {
    private fun tempFile(name: String): File {
        val dir = Files.createTempDirectory("od146_inbox_$name").toFile()
        dir.deleteOnExit()
        return File(dir, MirrorDemandInbox.FILE_NAME)
    }

    @Test
    fun monotonicEventsPersistAcrossRestartsAndAckPreservesNewerArrivals() {
        val file = tempFile("ack")
        val s1 = MirrorDemandInbox.recordPackageChangeToFile(
            file, "com.dexcom.g7", MirrorDemandInbox.CHANGE_UPDATED, captureVersion = 10L, nowMs = 1000L,
        )
        val s2 = MirrorDemandInbox.recordPackageChangeToFile(
            file, "com.dexcom.g7", MirrorDemandInbox.CHANGE_UPDATED, captureVersion = 11L, nowMs = 2000L,
        )
        assertEquals(s1.epoch, s2.epoch)
        assertTrue(s2.entries["com.dexcom.g7"]!!.eventNumber > s1.entries["com.dexcom.g7"]!!.eventNumber)

        // Conditional ack with OLD eventNumber (from s1) MUST NOT remove newer s2 entry!
        assertTrue(
            MirrorDemandInbox.acknowledgeInFile(
                file,
                s1.epoch,
                mapOf("com.dexcom.g7" to s1.entries["com.dexcom.g7"]!!.eventNumber),
                null,
            ),
        )
        val afterOldAck = MirrorDemandInbox.readSnapshotFromFile(file)
        assertEquals(
            s2.entries["com.dexcom.g7"]!!.eventNumber,
            afterOldAck.entries["com.dexcom.g7"]?.eventNumber,
        )

        // Conditional ack with wrong epoch is rejected!
        assertFalse(
            MirrorDemandInbox.acknowledgeInFile(
                file,
                "wrong-epoch",
                mapOf("com.dexcom.g7" to s2.entries["com.dexcom.g7"]!!.eventNumber),
                null,
            ),
        )

        // Exact matching ack removes the entry cleanly!
        assertTrue(
            MirrorDemandInbox.acknowledgeInFile(
                file,
                s2.epoch,
                mapOf("com.dexcom.g7" to s2.entries["com.dexcom.g7"]!!.eventNumber),
                null,
            ),
        )
        val afterExactAck = MirrorDemandInbox.readSnapshotFromFile(file)
        assertTrue(afterExactAck.isEmpty)
    }

    @Test
    fun exceedingMaxEntriesCoalescesToRescanAndCorruptFileCreatesFreshEpochWithRescan() {
        val file = tempFile("overflow")
        var snap = MirrorDemandInbox.readSnapshotFromFile(file)
        val initialEpoch = snap.epoch
        for (i in 0 until MirrorDemandInbox.MAX_ENTRIES) {
            snap = MirrorDemandInbox.recordPackageChangeToFile(
                file, "pkg.$i", MirrorDemandInbox.CHANGE_UPDATED, i.toLong(), 1000L + i,
            )
        }
        assertFalse(snap.rescanRequired)
        assertEquals(MirrorDemandInbox.MAX_ENTRIES, snap.entries.size)

        // One more distinct package triggers bounded rescan coalescing!
        val overflowed = MirrorDemandInbox.recordPackageChangeToFile(
            file, "pkg.overflow", MirrorDemandInbox.CHANGE_UPDATED, 999L, 5000L,
        )
        assertTrue(overflowed.rescanRequired)
        assertTrue(overflowed.entries.isEmpty())

        // Corrupting the file allocates a new epoch and marks rescanRequired!
        file.writeText("{not valid json")
        val recovered = MirrorDemandInbox.readSnapshotFromFile(file)
        assertNotEquals(initialEpoch, recovered.epoch)
        assertTrue(recovered.rescanRequired)
    }

    @Test
    fun earliestDirtyDelayMatchesWakePlanEligibilityAndIgnoresUnrelatedPackages() {
        val file = tempFile("elig")
        val snap = MirrorDemandInbox.recordPackageChangeToFile(
            file, "com.dexcom.g7", MirrorDemandInbox.CHANGE_UPDATED, 1L, 30_000L,
        )
        val plan = MirrorWakePlan(
            schemaVersion = 1,
            stateGeneration = 5,
            hasEnabledRules = true,
            notificationsEnabled = true,
            widgetsEnabled = true,
            nextGlobalWakeAtMs = 300_000L,
            packageEligibilityAtMs = mapOf("com.dexcom.g7" to 60_000L),
        )
        // At t=30s -> 30s delay; at t=75s -> 0ms (admit immediately!).
        assertEquals(30_000L, MirrorDemandInbox.earliestDirtyDelayMs(snap, plan, nowMs = 30_000L))
        assertEquals(0L, MirrorDemandInbox.earliestDirtyDelayMs(snap, plan, nowMs = 75_000L))

        val unrelatedPlan = plan.copy(packageEligibilityAtMs = mapOf("other.pkg" to 60_000L))
        assertNull(MirrorDemandInbox.earliestDirtyDelayMs(snap, unrelatedPlan, nowMs = 30_000L))
    }
}
