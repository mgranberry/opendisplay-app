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
            val recorded1 = NotificationMirrorService.ingestPosted(
                sampleMeta(postTimeMs = 1000L, fingerprint = "4:0:0:aaa"),
                assets1,
                nowMs = 1000L,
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
                sampleMeta(postTimeMs = 2000L, fingerprint = "4:0:0:aaa"),
                assets1,
                nowMs = 2000L,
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
            assertEquals(
                ev1,
                MirrorDemandInbox.readSnapshotFromFile(inboxFile).entries["com.dexcom.g7"]!!.eventNumber,
            )

            // Changed RemoteViews bitmap -> MUST record durable demand.
            val assets2 = NotificationMirrorService.NotificationAssets(
                remoteViewPng = byteArrayOf(1, 2, 3, 99),
                picturePng = null,
                largeIconPng = null,
            )
            val recorded2 = NotificationMirrorService.ingestPosted(
                sampleMeta(postTimeMs = 3000L, fingerprint = "4:0:0:bbb"),
                assets2,
                nowMs = 3000L,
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
    fun m3c_immediateReadsDoNotBurnBudget_spacedRetriesRecoverAndCoalesce() {
        val inboxFile = File.createTempFile("od_m3c_inbox_", ".json")
        inboxFile.delete()
        try {
            val t0 = 10_000L
            assertTrue(
                NotificationMirrorService.ingestPosted(
                    sampleMeta(
                        postTimeMs = t0,
                        expectsRemoteView = true,
                        hasRemoteView = false,
                        fingerprint = "0:0:0:empty",
                    ),
                    assets = null,
                    nowMs = t0,
                ) { pkg, ver ->
                    MirrorDemandInbox.recordPackageChangeToFile(
                        inboxFile,
                        pkg,
                        MirrorDemandInbox.CHANGE_UPDATED,
                        ver,
                        nowMs = t0,
                    )
                },
            )
            assertEquals(1, MirrorDemandInbox.readSnapshotFromFile(inboxFile).entries.size)

            // Three immediate reads right after post (e.g. 3 targets in one dispatch)
            // MUST NOT burn recapture attempts!
            var calls = 0
            repeat(3) { i ->
                assertFalse(
                    NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + i * 100L) {
                        calls++
                        NotificationMirrorService.RecaptureLookupResult.StillMissing
                    },
                )
            }
            assertEquals(0, calls)
            assertEquals(0, NotificationMirrorService.getCaptured().single()["remoteViewRecaptureAttempts"])

            // At t0 + 5000ms (first retry), 3 back-to-back reads coalesce to 1 attempt.
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + 5_000L) {
                    calls++
                    NotificationMirrorService.RecaptureLookupResult.StillMissing
                },
            )
            repeat(2) {
                assertFalse(
                    NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + 5_050L) {
                        calls++
                        NotificationMirrorService.RecaptureLookupResult.StillMissing
                    },
                )
            }
            assertEquals(1, calls)
            assertEquals(1, NotificationMirrorService.getCaptured().single()["remoteViewRecaptureAttempts"])
            assertEquals(false, NotificationMirrorService.getCaptured().single()["remoteViewRecaptureExhausted"])

            // At t0 + 10000ms, recapture succeeds -> asset stored, hasRemoteView=true.
            val recoveredPng = byteArrayOf(9, 8, 7, 6)
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + 10_000L) { key ->
                    calls++
                    NotificationMirrorService.RecaptureLookupResult.Recovered(
                        sampleMeta(
                            key = key,
                            postTimeMs = t0,
                            expectsRemoteView = true,
                            hasRemoteView = true,
                            fingerprint = "4:0:0:rec",
                        ),
                        NotificationMirrorService.NotificationAssets(recoveredPng, null, null),
                    )
                },
            )
            assertEquals(2, calls)
            val current = NotificationMirrorService.getCaptured().single()
            assertEquals(true, current["hasRemoteView"])
            assertNotNull(NotificationMirrorService.getAssets(current["key"] as String)?.get("remoteViewPng"))
        } finally {
            inboxFile.delete()
        }
    }

    @Test
    fun m3c_emptyActiveListEvictsRemovedNotification_andPermissionFailureConvergesToExhaustion() {
        val keyRemoved = "0|com.dexcom.g7|removed|null|10001"
        val t0 = 20_000L
        NotificationMirrorService.ingestPosted(
            sampleMeta(
                key = keyRemoved,
                postTimeMs = t0,
                expectsRemoteView = true,
                hasRemoteView = false,
                fingerprint = "0:0:0:rem",
            ),
            assets = null,
            nowMs = t0,
        ) { _, _ -> }

        // Empty active notification list -> Removed -> stale entry evicted cleanly.
        assertTrue(
            NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + 5_000L) {
                NotificationMirrorService.RecaptureLookupResult.Removed
            },
        )
        assertTrue(NotificationMirrorService.getCaptured().isEmpty())

        // Permission failure (Unavailable) advances attempts to exhaustion and stops.
        val keyDenied = "0|com.dexcom.g7|denied|null|10001"
        NotificationMirrorService.ingestPosted(
            sampleMeta(
                key = keyDenied,
                postTimeMs = t0,
                expectsRemoteView = true,
                hasRemoteView = false,
                fingerprint = "0:0:0:denied",
            ),
            assets = null,
            nowMs = t0,
        ) { _, _ -> }

        var calls = 0
        for (i in 1..NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS) {
            assertTrue(
                NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + i * 5_000L) {
                    calls++
                    NotificationMirrorService.RecaptureLookupResult.Unavailable
                },
            )
        }
        assertEquals(NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS, calls)
        assertEquals(true, NotificationMirrorService.getCaptured().single()["remoteViewRecaptureExhausted"])

        // Further spaced attempts are no-ops once exhausted.
        assertFalse(
            NotificationMirrorService.recaptureMissingRemoteViews(nowMs = t0 + 50_000L) {
                calls++
                NotificationMirrorService.RecaptureLookupResult.Unavailable
            },
        )
        assertEquals(NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS, calls)

        // Later healthy repost resets exhausted state cleanly.
        assertTrue(
            NotificationMirrorService.ingestPosted(
                sampleMeta(
                    key = keyDenied,
                    postTimeMs = t0 + 60_000L,
                    expectsRemoteView = true,
                    hasRemoteView = true,
                    fingerprint = "4:0:0:healthy",
                ),
                NotificationMirrorService.NotificationAssets(byteArrayOf(7, 7, 7, 7), null, null),
                nowMs = t0 + 60_000L,
            ) { _, _ -> },
        )
        val latest = NotificationMirrorService.getCaptured().single()
        assertEquals(true, latest["hasRemoteView"])
        assertEquals(false, latest["remoteViewRecaptureExhausted"])
    }

    @Test
    fun m4_headlessRunLifecycle_coalescesForegroundTriggerWhileActiveAndHandsOffOnCompletion() {
        // 1. Short-lived CDM run starts in background.
        assertEquals(
            HeadlessTriggerDecision.START_RUN,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = false,
                isInForeground = false,
                persistentMode = false,
            ),
        )

        // 2. User opens Studio mid-transfer, then a second trigger arrives ->
        //    MUST coalesce active run, NEVER stop/destroy engine mid-upload!
        assertEquals(
            HeadlessTriggerDecision.COALESCE_ACTIVE_RUN,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = true,
                isInForeground = true,
                persistentMode = false,
            ),
        )

        // 3. Active send finishes while Studio is visible with pendingRerun=true ->
        //    hand off subsequent demand to foreground runner and stop short-lived service.
        assertEquals(
            HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_AND_STOP,
            HeadlessRunLifecyclePolicy.onRunCompleted(
                pendingRerun = true,
                isInForeground = true,
                keepPersistent = false,
            ),
        )

        // 4. When no run is active and Studio is in foreground -> defer & stop (non-persistent)
        //    or defer & keep persistent (persistent).
        assertEquals(
            HeadlessTriggerDecision.DEFER_TO_FOREGROUND_AND_STOP,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = false,
                isInForeground = true,
                persistentMode = false,
            ),
        )
        assertEquals(
            HeadlessTriggerDecision.DEFER_TO_FOREGROUND_KEEP_PERSISTENT,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = false,
                isInForeground = true,
                persistentMode = true,
            ),
        )

        // 5. Rule revocation still stops immediately even if a run is active.
        assertEquals(
            HeadlessTriggerDecision.STOP_REVOKED,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = false,
                runActive = true,
                isInForeground = false,
                persistentMode = false,
            ),
        )
    }

    @Test
    fun m4_foregroundWorkBridge_coalescesWhileDetachedAndDeliversOnceAcrossListenerReplacement() {
        ForegroundWorkBridge.resetForTests()
        val queue = ArrayDeque<Runnable>()
        ForegroundWorkBridge.setPosterForTests { queue.addLast(it) }

        // 1. Two signals while detached coalesce into a single delivery on attach.
        ForegroundWorkBridge.notifyWorkAvailable()
        ForegroundWorkBridge.notifyWorkAvailable()
        assertTrue(queue.isEmpty())

        var callsA = 0
        var callsB = 0
        val listenerA: () -> Unit = { callsA++ }
        val listenerB: () -> Unit = { callsB++ }

        ForegroundWorkBridge.attach(listenerA)
        assertEquals(1, queue.size)
        queue.removeFirst().run()
        assertEquals(1, callsA)
        assertEquals(0, callsB)

        // 2. Enqueue for A, detach A before runnable executes, attach B, then drain:
        //    A MUST get 0 calls and B MUST receive the preserved hint exactly once.
        ForegroundWorkBridge.notifyWorkAvailable()
        assertEquals(1, queue.size)
        ForegroundWorkBridge.detach(listenerA)
        ForegroundWorkBridge.attach(listenerB)
        while (queue.isNotEmpty()) {
            queue.removeFirst().run()
        }
        assertEquals(1, callsA)
        assertEquals(1, callsB)
        ForegroundWorkBridge.resetForTests()
    }

    @Test
    fun m5_getCapturedOrNull_distinguishesDisconnectedListenerFromConfirmedEmpty() {
        NotificationMirrorService.setSnapshotReadyForTests(false)
        NotificationMirrorService.clearCaptured()
        assertEquals(null, NotificationMirrorService.getCapturedOrNull())

        NotificationMirrorService.setSnapshotReadyForTests(true)
        assertEquals(emptyList<Map<String, Any?>>(), NotificationMirrorService.getCapturedOrNull())
        NotificationMirrorService.setSnapshotReadyForTests(false)
    }

    @Test
    fun m5_initialEnumerationRetry_recoversFromNullWithoutSecondConnectCallback() {
        NotificationMirrorService.setSnapshotReadyForTests(false)
        NotificationMirrorService.clearCaptured()

        var reads = 0
        var readyInsideListener: Boolean? = null
        var snapshotInsideListener: List<Map<String, Any?>>? = null
        val listener: (Long, List<Map<String, Any?>>) -> Unit = { _, _ ->
            readyInsideListener = NotificationMirrorService.isSnapshotReady()
            snapshotInsideListener = NotificationMirrorService.getCapturedOrNull()
        }
        NotificationMirrorService.addListener(listener)
        val (ready, attempts) = try {
            NotificationMirrorService.retryEnumerationUntilReadyForTests(
                readActive = {
                    reads++
                    if (reads < 3) {
                        assertEquals(null, NotificationMirrorService.getCapturedOrNull())
                        null
                    } else {
                        emptyList()
                    }
                },
            )
        } finally {
            NotificationMirrorService.removeListener(listener)
        }
        assertTrue(ready)
        assertEquals(3, attempts)
        assertEquals(true, readyInsideListener)
        assertEquals(emptyList<Map<String, Any?>>(), snapshotInsideListener)
        assertEquals(emptyList<Map<String, Any?>>(), NotificationMirrorService.getCapturedOrNull())
        NotificationMirrorService.setSnapshotReadyForTests(false)

        // Bounded exhaustion leaves snapshots unavailable.
        val (exhaustedReady, exhaustedAttempts) = NotificationMirrorService.retryEnumerationUntilReadyForTests(
            readActive = { null },
        )
        assertFalse(exhaustedReady)
        assertEquals(5, exhaustedAttempts)
        assertEquals(null, NotificationMirrorService.getCapturedOrNull())
    }

    @Test
    fun od161_encoder_sensitiveTitleAndSecretFiltering_andRendererChromaticPreservation() {
        // Secret notifications and group summaries are rejected; self-package is rejected.
        assertEquals(
            false to null,
            NotificationCaptureEncoder.filterAndNormalizeSender(
                isSelfPackage = true,
                flags = 0,
                visibility = android.app.Notification.VISIBILITY_PUBLIC,
                structuredPersonName = "Alice",
            ),
        )
        assertEquals(
            false to null,
            NotificationCaptureEncoder.filterAndNormalizeSender(
                isSelfPackage = false,
                flags = android.app.Notification.FLAG_GROUP_SUMMARY,
                visibility = android.app.Notification.VISIBILITY_PUBLIC,
                structuredPersonName = "Alice",
            ),
        )
        assertEquals(
            false to null,
            NotificationCaptureEncoder.filterAndNormalizeSender(
                isSelfPackage = false,
                flags = 0,
                visibility = android.app.Notification.VISIBILITY_SECRET,
                structuredPersonName = "Alice",
            ),
        )

        // When no structured Person exists (e.g. sensitive/untrusted title), sender stays null.
        assertEquals(
            true to null,
            NotificationCaptureEncoder.filterAndNormalizeSender(
                isSelfPackage = false,
                flags = 0,
                visibility = android.app.Notification.VISIBILITY_PRIVATE,
                structuredPersonName = "   ",
            ),
        )
        assertEquals(
            true to "Dr. Ada",
            NotificationCaptureEncoder.filterAndNormalizeSender(
                isSelfPackage = false,
                flags = 0,
                visibility = android.app.Notification.VISIBILITY_PUBLIC,
                structuredPersonName = "  Dr. Ada  ",
            ),
        )

        // Deterministic content fingerprint distinguishes sender/title/body and PNG bytes.
        val fp1 = NotificationCaptureEncoder.computeContentFingerprint(
            sender = null,
            title = "Sensitive OTP 123456",
            body = "Body",
            subText = "",
            remoteViewPng = byteArrayOf(1, 2, 3),
            picturePng = null,
            largeIconPng = null,
        )
        val fp2 = NotificationCaptureEncoder.computeContentFingerprint(
            sender = null,
            title = "Sensitive OTP 654321",
            body = "Body",
            subText = "",
            remoteViewPng = byteArrayOf(1, 2, 3),
            picturePng = null,
            largeIconPng = null,
        )
        assertFalse(fp1 == fp2)

        // E-paper normalization snaps light gray -> pure white, deepens dark neutral text,
        // and preserves vivid chromatic warning pixels untouched.
        val lightGray = (0xFF shl 24) or (220 shl 16) or (220 shl 8) or 220
        val darkText = (0xFF shl 24) or (80 shl 16) or (80 shl 8) or 80
        val vividRed = (0xFF shl 24) or (220 shl 16) or (20 shl 8) or 20
        val pixels = intArrayOf(lightGray, darkText, vividRed)
        NotificationVisualRenderer.normalizePixelsForEpaper(pixels)
        assertEquals(0xFFFFFFFF.toInt(), pixels[0])
        assertTrue(((pixels[1] ushr 16) and 0xFF) < 80)
        assertEquals(vividRed, pixels[2])
    }

    @Test
    fun od161_inbox_removalOrHealthyRepostDuringRecapture_rejectsStaleCompletion() {
        val inbox = NotificationCaptureInbox()
        val key = "0|com.dexcom.g7|race|null|10001"
        val t0 = 100_000L

        // 1. Removal during in-flight recapture must NOT resurrect the removed notification.
        assertTrue(
            inbox.pushIfChanged(
                CapturedNotification(
                    sampleMeta(
                        key = key,
                        postTimeMs = t0,
                        expectsRemoteView = true,
                        hasRemoteView = false,
                        fingerprint = "0:0:0:v1",
                    ),
                    assets = null,
                ),
                nowMs = t0,
            ),
        )
        assertFalse(
            inbox.recaptureMissingRemoteViews(nowMs = t0 + 5_000L) {
                assertTrue(inbox.removeByKey(key))
                NotificationMirrorService.RecaptureLookupResult.Recovered(
                    sampleMeta(
                        key = key,
                        postTimeMs = t0,
                        expectsRemoteView = true,
                        hasRemoteView = true,
                        fingerprint = "4:0:0:stale",
                    ),
                    NotificationMirrorService.NotificationAssets(byteArrayOf(1, 2, 3, 4), null, null),
                )
            },
        )
        assertTrue(inbox.getCaptured().isEmpty())
        assertEquals(null, inbox.getAssets(key))

        // 2. Healthy repost during in-flight recapture clears recaptureState; stale
        //    StillMissing or Recovered MUST NOT overwrite the newer healthy entry.
        assertTrue(
            inbox.pushIfChanged(
                CapturedNotification(
                    sampleMeta(
                        key = key,
                        postTimeMs = t0 + 10_000L,
                        expectsRemoteView = true,
                        hasRemoteView = false,
                        fingerprint = "0:0:0:v2",
                    ),
                    assets = null,
                ),
                nowMs = t0 + 10_000L,
            ),
        )
        assertFalse(
            inbox.recaptureMissingRemoteViews(nowMs = t0 + 15_000L) {
                assertTrue(
                    inbox.pushIfChanged(
                        CapturedNotification(
                            sampleMeta(
                                key = key,
                                postTimeMs = t0 + 15_000L,
                                expectsRemoteView = true,
                                hasRemoteView = true,
                                fingerprint = "4:0:0:fresh",
                            ),
                            assets = NotificationMirrorService.NotificationAssets(
                                byteArrayOf(9, 9, 9, 9),
                                null,
                                null,
                            ),
                        ),
                        nowMs = t0 + 15_000L,
                    ),
                )
                NotificationMirrorService.RecaptureLookupResult.StillMissing
            },
        )
        val afterHealthy = inbox.getCaptured().single()
        assertEquals("4:0:0:fresh", afterHealthy["contentFingerprint"])
        assertEquals(true, afterHealthy["hasRemoteView"])
        assertEquals(0, afterHealthy["remoteViewRecaptureAttempts"])
    }

    @Test
    fun od161_inbox_exhaustiveInterleavingsDuringInFlightRecapture_preserveAllInvariants() {
        val key = "0|com.dexcom.g7|exhaustive|null|10001"
        val t0 = 200_000L
        val outcomes = listOf(
            NotificationMirrorService.RecaptureLookupResult.Recovered(
                sampleMeta(
                    key = key,
                    postTimeMs = t0,
                    expectsRemoteView = true,
                    hasRemoteView = true,
                    fingerprint = "4:0:0:stale-rec",
                ),
                NotificationMirrorService.NotificationAssets(byteArrayOf(1, 2, 3, 4), null, null),
            ),
            NotificationMirrorService.RecaptureLookupResult.Removed,
            NotificationMirrorService.RecaptureLookupResult.StillMissing,
            NotificationMirrorService.RecaptureLookupResult.Unavailable,
        )

        // Exhaustively test every concurrent mutation (remove, healthy repost,
        // newer missing-RV repost, clear) x every recapture completion outcome.
        for (concurrentOp in listOf("remove", "healthy_repost", "newer_missing_repost", "clear")) {
            for (outcome in outcomes) {
                val inbox = NotificationCaptureInbox()
                assertTrue(
                    inbox.pushIfChanged(
                        CapturedNotification(
                            sampleMeta(
                                key = key,
                                postTimeMs = t0,
                                expectsRemoteView = true,
                                hasRemoteView = false,
                                fingerprint = "0:0:0:init",
                            ),
                            assets = null,
                        ),
                        nowMs = t0,
                    ),
                )

                val applied = inbox.recaptureMissingRemoteViews(nowMs = t0 + 5_000L) {
                    when (concurrentOp) {
                        "remove" -> assertTrue(inbox.removeByKey(key))
                        "clear" -> inbox.clearCaptured()
                        "healthy_repost" -> assertTrue(
                            inbox.pushIfChanged(
                                CapturedNotification(
                                    sampleMeta(
                                        key = key,
                                        postTimeMs = t0 + 5_000L,
                                        expectsRemoteView = true,
                                        hasRemoteView = true,
                                        fingerprint = "4:0:0:healthy",
                                    ),
                                    assets = NotificationMirrorService.NotificationAssets(
                                        byteArrayOf(9, 9, 9, 9),
                                        null,
                                        null,
                                    ),
                                ),
                                nowMs = t0 + 5_000L,
                            ),
                        )
                        "newer_missing_repost" -> assertTrue(
                            inbox.pushIfChanged(
                                CapturedNotification(
                                    sampleMeta(
                                        key = key,
                                        postTimeMs = t0 + 5_000L,
                                        expectsRemoteView = true,
                                        hasRemoteView = false,
                                        fingerprint = "0:0:0:newer-missing",
                                    ),
                                    assets = null,
                                ),
                                nowMs = t0 + 5_000L,
                            ),
                        )
                    }
                    outcome
                }

                // Every stale completion MUST be rejected regardless of outcome variant.
                assertFalse(
                    "stale completion ($outcome) must be rejected after $concurrentOp",
                    applied,
                )
                when (concurrentOp) {
                    "remove", "clear" -> {
                        assertTrue(inbox.getCaptured().isEmpty())
                        assertEquals(null, inbox.getAssets(key))
                    }
                    "healthy_repost" -> {
                        val cur = inbox.getCaptured().single()
                        assertEquals("4:0:0:healthy", cur["contentFingerprint"])
                        assertEquals(true, cur["hasRemoteView"])
                        assertEquals(0, cur["remoteViewRecaptureAttempts"])
                    }
                    "newer_missing_repost" -> {
                        val cur = inbox.getCaptured().single()
                        assertEquals("0:0:0:newer-missing", cur["contentFingerprint"])
                        assertEquals(false, cur["hasRemoteView"])
                        assertEquals(0, cur["remoteViewRecaptureAttempts"])
                    }
                }
            }
        }
    }

    @Test
    fun od161_boundaries_rendererNeverSchedulesAndInboxHasNoAndroidServiceDeps() {
        fun stripComments(src: String): String = src
            .replace(Regex("/\\*.*?\\*/", RegexOption.DOT_MATCHES_ALL), "")
            .replace(Regex("//.*"), "")

        val mainDir = File("src/main/kotlin/org/opendisplay/opendisplay_studio")
        val rendererCode = stripComments(File(mainDir, "NotificationVisualRenderer.kt").readText())
        for (forbidden in listOf(
            "MirrorJobScheduler",
            "MirrorBackgroundService",
            "MirrorDemandInbox",
            "ForegroundWorkBridge",
            "NotificationCaptureInbox",
            "NotificationMirrorService",
        )) {
            assertFalse(
                "NotificationVisualRenderer must not reference $forbidden",
                Regex("\\b$forbidden\\b").containsMatchIn(rendererCode),
            )
        }

        val inboxCode = stripComments(File(mainDir, "NotificationCaptureInbox.kt").readText())
        for (forbidden in listOf(
            "NotificationListenerService",
            "MirrorJobScheduler",
            "MirrorBackgroundService",
            "MirrorDemandInbox",
            "NotificationVisualRenderer",
            "RemoteViews",
        )) {
            assertFalse(
                "NotificationCaptureInbox must not reference $forbidden",
                Regex("\\b$forbidden\\b").containsMatchIn(inboxCode),
            )
        }
    }

    @Test
    fun od161_overlappingListenerTeardownPreservesNewInstanceSnapshot_andConcurrentRecaptureReservesWindow() {
        val s1 = Any()
        val s2 = Any()
        NotificationMirrorService.onListenerTokenConnected(s1)
        NotificationMirrorService.inbox.replaceAll(
            listOf(
                CapturedNotification(
                    meta = mapOf(
                        "key" to "0|pkg.a|1",
                        "packageName" to "pkg.a",
                        "contentFingerprint" to "fp1",
                    ),
                    assets = null,
                ),
            ),
        )
        assertTrue(NotificationMirrorService.isSnapshotReady())

        // Replacement listener instance S2 connects and enumerates BEFORE S1's
        // delayed onListenerDisconnected() / onDestroy() runs.
        NotificationMirrorService.onListenerTokenConnected(s2)
        NotificationMirrorService.onListenerTokenDisconnected(s1)
        NotificationMirrorService.onListenerTokenDestroyed(s1)
        assertTrue(
            "Stale S1 teardown must not mark S2's shared inbox unavailable",
            NotificationMirrorService.isSnapshotReady(),
        )
        assertEquals(1, NotificationMirrorService.getCapturedOrNull()?.size)

        // S2's own disconnect marks inbox unavailable as expected.
        NotificationMirrorService.onListenerTokenDisconnected(s2)
        assertFalse(NotificationMirrorService.isSnapshotReady())
        assertEquals(null, NotificationMirrorService.getCapturedOrNull())

        // Concurrent recapture calls within one interval window burn at most 1 attempt.
        val inbox = NotificationCaptureInbox(
            maxRecaptureAttempts = 3,
            minRecaptureIntervalMs = 4_000L,
        )
        inbox.replaceAll(
            listOf(
                CapturedNotification(
                    meta = mapOf(
                        "key" to "0|pkg.rv|1",
                        "packageName" to "pkg.rv",
                        "contentFingerprint" to "fp-rv",
                        "expectsRemoteView" to true,
                        "hasRemoteView" to false,
                    ),
                    assets = null,
                ),
            ),
            nowMs = 1_000L,
        )
        var calls = 0
        inbox.recaptureMissingRemoteViews(nowMs = 6_000L) {
            calls += 1
            // Re-entrant / concurrent reader arriving before the first recapture commits.
            val nested = inbox.recaptureMissingRemoteViews(nowMs = 6_050L) {
                calls += 1
                NotificationMirrorService.RecaptureLookupResult.StillMissing
            }
            assertFalse("Second reader in same window must be gated by reserved timestamp", nested)
            NotificationMirrorService.RecaptureLookupResult.StillMissing
        }
        assertEquals(1, calls)
        assertEquals(1, inbox.getCaptured().single()["remoteViewRecaptureAttempts"])
    }
}
