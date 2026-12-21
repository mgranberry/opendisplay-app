package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.io.File

class NotificationMirrorInboxPolicyTest {
    @Before
    fun setUp() {
        NotificationMirrorService.clearCaptured()
    }

    private fun sampleMeta(
        key: String = "0|com.dexcom.g7|1|null|10001",
        pkg: String = "com.dexcom.g7",
        postTimeMs: Long = 1000L,
        expectsRemoteView: Boolean = true,
        hasRemoteView: Boolean = true,
        fingerprint: String = "fp-1",
    ): Map<String, Any?> = mapOf(
        "key" to key,
        "packageName" to pkg,
        "appLabel" to "Dexcom",
        "title" to "",
        "text" to "",
        "subText" to "",
        "postTimeMs" to postTimeMs,
        "expectsRemoteView" to expectsRemoteView,
        "hasRemoteView" to hasRemoteView,
        "hasPicture" to false,
        "hasLargeIcon" to false,
        "contentFingerprint" to fingerprint,
        "remoteViewRecaptureAttempts" to 0,
        "remoteViewRecaptureExhausted" to false,
    )

    @Test
    fun m1_changedRemoteViewAlwaysRecordsDurableDemand_whileUnchangedRepostIsSuppressed() {
        val inboxFile = File.createTempFile("od_m1_inbox_", ".json")
        inboxFile.delete()
        try {
            val assets1 = NotificationMirrorService.NotificationAssets(
                remoteViewPng = byteArrayOf(1, 2, 3, 4),
                picturePng = null,
                largeIconPng = null,
            )
            // First post records durable demand.
            val recorded1 = NotificationMirrorService.ingestPosted(
                sampleMeta(postTimeMs = 1000L, fingerprint = "4:0:aaa"),
                assets1,
            ) { pkg, ver ->
                MirrorDemandInbox.recordPackageChangeToFile(
                    inboxFile,
                    pkg,
                    MirrorDemandInbox.CHANGE_UPDATED,
                    ver,
                    nowMs = 1000L,
                )
            }
            assertTrue(recorded1)
            val snap1 = MirrorDemandInbox.readSnapshotFromFile(inboxFile)
            assertEquals(1, snap1.entries.size)
            val ev1 = snap1.entries["com.dexcom.g7"]!!.eventNumber

            // Unchanged control (same contentFingerprint, bumped postTimeMs) -> no new demand.
            val recordedUnchanged = NotificationMirrorService.ingestPosted(
                sampleMeta(postTimeMs = 2000L, fingerprint = "4:0:aaa"),
                assets1,
            ) { pkg, ver ->
                MirrorDemandInbox.recordPackageChangeToFile(
                    inboxFile,
                    pkg,
                    MirrorDemandInbox.CHANGE_UPDATED,
                    ver,
                    nowMs = 2000L,
                )
            }
            assertFalse(recordedUnchanged)
            assertEquals(ev1, MirrorDemandInbox.readSnapshotFromFile(inboxFile).entries["com.dexcom.g7"]!!.eventNumber)

            // Changed RemoteViews bitmap (e.g. changed pixel outside naive source crop,
            // inside target-scaled watch region) -> MUST record durable demand.
            val assets2 = NotificationMirrorService.NotificationAssets(
                remoteViewPng = byteArrayOf(1, 2, 3, 99),
                picturePng = null,
                largeIconPng = null,
            )
            val recorded2 = NotificationMirrorService.ingestPosted(
                sampleMeta(postTimeMs = 3000L, fingerprint = "4:0:bbb"),
                assets2,
            ) { pkg, ver ->
                MirrorDemandInbox.recordPackageChangeToFile(
                    inboxFile,
                    pkg,
                    MirrorDemandInbox.CHANGE_UPDATED,
                    ver,
                    nowMs = 3000L,
                )
            }
            assertTrue(recorded2)
            val snap2 = MirrorDemandInbox.readSnapshotFromFile(inboxFile)
            assertEquals(1, snap2.entries.size)
            assertTrue(snap2.entries["com.dexcom.g7"]!!.eventNumber > ev1)
        } finally {
            inboxFile.delete()
        }
    }

    @Test
    fun m3_failedRemoteViewRecordsDurableDemand_andBoundedRecaptureRecoversThenStops() {
        val inboxFile = File.createTempFile("od_m3_inbox_", ".json")
        inboxFile.delete()
        try {
            // 1. Initial post with failed RemoteViews inflation -> MUST still record durable demand.
            val recorded = NotificationMirrorService.ingestPosted(
                sampleMeta(
                    postTimeMs = 1000L,
                    expectsRemoteView = true,
                    hasRemoteView = false,
                    fingerprint = "0:0:empty",
                ),
                assets = null,
            ) { pkg, ver ->
                MirrorDemandInbox.recordPackageChangeToFile(
                    inboxFile,
                    pkg,
                    MirrorDemandInbox.CHANGE_UPDATED,
                    ver,
                    nowMs = 1000L,
                )
            }
            assertTrue(recorded)
            assertEquals(1, MirrorDemandInbox.readSnapshotFromFile(inboxFile).entries.size)

            // 2. First recapture attempt still fails -> increments count, not yet exhausted.
            var calls = 0
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews {
                    calls++
                    null
                },
            )
            assertEquals(1, calls)
            var current = NotificationMirrorService.getCaptured().single()
            assertEquals(false, current["hasRemoteView"])
            assertEquals(1, current["remoteViewRecaptureAttempts"])
            assertEquals(false, current["remoteViewRecaptureExhausted"])

            // 3. Second recapture succeeds -> asset stored, hasRemoteView=true, no further recapture.
            val recoveredPng = byteArrayOf(9, 8, 7, 6)
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews { key ->
                    calls++
                    sampleMeta(
                        key = key,
                        postTimeMs = 1000L,
                        expectsRemoteView = true,
                        hasRemoteView = true,
                        fingerprint = "4:0:rec",
                    ) to NotificationMirrorService.NotificationAssets(recoveredPng, null, null)
                },
            )
            assertEquals(2, calls)
            current = NotificationMirrorService.getCaptured().single()
            assertEquals(true, current["hasRemoteView"])
            assertNotNull(NotificationMirrorService.getAssets(current["key"] as String)?.get("remoteViewPng"))
            assertFalse(NotificationMirrorService.recaptureMissingRemoteViews {
                calls++
                null
            })
            assertEquals(2, calls)
        } finally {
            inboxFile.delete()
        }
    }

    @Test
    fun m3_boundedRecaptureExhaustsAfterMaxAttempts_andLaterHealthyRepostResets() {
        val key = "0|com.dexcom.g7|2|null|10001"
        NotificationMirrorService.ingestPosted(
            sampleMeta(
                key = key,
                postTimeMs = 1000L,
                expectsRemoteView = true,
                hasRemoteView = false,
                fingerprint = "0:0:fail",
            ),
            assets = null,
        ) { _, _ -> }

        var calls = 0
        repeat(NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS) {
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews {
                    calls++
                    null
                },
            )
        }
        assertEquals(NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS, calls)
        assertEquals(true, NotificationMirrorService.getCaptured().single()["remoteViewRecaptureExhausted"])

        // Further recapture calls are bounded no-ops.
        assertFalse(
            NotificationMirrorService.recaptureMissingRemoteViews {
                calls++
                null
            },
        )
        assertEquals(NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS, calls)

        // A later healthy repost resets state and delivers cleanly.
        var demandRecorded = false
        assertTrue(
            NotificationMirrorService.ingestPosted(
                sampleMeta(
                    key = key,
                    postTimeMs = 9000L,
                    expectsRemoteView = true,
                    hasRemoteView = true,
                    fingerprint = "4:0:healthy",
                ),
                NotificationMirrorService.NotificationAssets(byteArrayOf(7, 7, 7, 7), null, null),
            ) { _, _ -> demandRecorded = true },
        )
        assertTrue(demandRecorded)
        val latest = NotificationMirrorService.getCaptured().single()
        assertEquals(true, latest["hasRemoteView"])
        assertEquals(false, latest["remoteViewRecaptureExhausted"])
    }
}
