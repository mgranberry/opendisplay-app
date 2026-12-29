package org.opendisplay.opendisplay_studio

import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodChannel
import io.flutter.plugin.common.StandardMethodCodec
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.nio.ByteBuffer

/**
 * JVM unit tests covering Astra P1-1, P1-2, P1-4, P1-5, P1-6, and P1-7
 * security & lifecycle hardening for Android OD-59 Intent Push.
 */
class IntentPushHardeningTest {
    @Before
    fun setUp() {
        IntentPushQueue.resetForTest()
        IntentPushQueue.mainThreadPoster = { runnable -> runnable.run() }
    }

    private class CapturingBinaryMessenger : BinaryMessenger {
        val dispatchedMethods = mutableListOf<String>()
        val pendingReplies = ArrayDeque<BinaryMessenger.BinaryReply>()

        override fun send(channel: String, message: ByteBuffer?) {
            send(channel, message, null)
        }

        override fun send(
            channel: String,
            message: ByteBuffer?,
            callback: BinaryMessenger.BinaryReply?,
        ) {
            if (message != null) {
                val dup = message.duplicate()
                dup.flip()
                val call = StandardMethodCodec.INSTANCE.decodeMethodCall(dup)
                dispatchedMethods.add(call.method)
            }
            if (callback != null) {
                pendingReplies.addLast(callback)
            }
        }

        override fun setMessageHandler(
            channel: String,
            handler: BinaryMessenger.BinaryMessageHandler?,
        ) = Unit

        fun replyNextSuccess(payload: Map<String, Any?>) {
            val reply = pendingReplies.removeFirst()
            val encoded = StandardMethodCodec.INSTANCE.encodeSuccessEnvelope(payload)
            encoded.flip()
            reply.reply(encoded)
        }
    }

    @Test
    fun p1_4_and_p1_5_nonNullDetachOwnershipAndDrainingEngineHandoffWithoutOverlappingIo() {
        val headlessMessenger = CapturingBinaryMessenger()
        val foregroundMessenger = CapturingBinaryMessenger()
        val unrelatedMessenger = CapturingBinaryMessenger()

        val headlessChannel = MethodChannel(headlessMessenger, IntentPushContract.CHANNEL_NAME)
        val foregroundChannel = MethodChannel(foregroundMessenger, IntentPushContract.CHANNEL_NAME)
        val unrelatedChannel = MethodChannel(unrelatedMessenger, IntentPushContract.CHANNEL_NAME)

        var headlessIdleInvocations = 0
        IntentPushQueue.attachChannel(
            channel = headlessChannel,
            isHeadless = true,
            onHeadlessIdle = { headlessIdleInvocations++ },
        )
        assertFalse(IntentPushQueue.hasLiveForegroundEngine())

        // Enqueue 2 requests and mark headless Dart ready -> req1 becomes in-flight.
        val req1 = QueuedIntentPushRequest(
            method = "pushOdl",
            arguments = mapOf("device_id" to "tag-1"),
            payloadBytes = 512,
        )
        val req2 = QueuedIntentPushRequest(
            method = "pushImage",
            arguments = mapOf("device_id" to "tag-2"),
            payloadBytes = 4096,
        )
        IntentPushQueue.enqueue(req1)
        IntentPushQueue.enqueue(req2)
        IntentPushQueue.markDartReady(headlessChannel)

        assertEquals(listOf("pushOdl"), headlessMessenger.dispatchedMethods)
        assertEquals(512 + 4096, IntentPushQueue.totalBufferedBytes())

        // P1-4: Detaching an unrelated channel MUST NOT disturb the active session.
        IntentPushQueue.detachChannel(unrelatedChannel)
        assertTrue(IntentPushQueue.hasPendingWork())

        // P1-5: Foreground MainActivity attaches while req1 is STILL in-flight on headless!
        // Foreground channel must park in pending handoff WITHOUT overlapping req2 dispatch.
        IntentPushQueue.attachChannel(channel = foregroundChannel, isHeadless = false)
        IntentPushQueue.markDartReady(foregroundChannel)
        assertTrue(IntentPushQueue.hasLiveForegroundEngine())
        assertTrue(foregroundMessenger.dispatchedMethods.isEmpty())

        // P1-4: If headless service calls failAllPendingIfNoForegroundEngine, req2 is PROTECTED!
        IntentPushQueue.failAllPendingIfNoForegroundEngine("service_destroyed", "should not fail")
        assertTrue(IntentPushQueue.hasPendingWork())

        // Now req1 finishes on headless -> queue requests headless shutdown (for ble.close()),
        // still holding req2 until headlessChannel explicitly detaches!
        headlessMessenger.replyNextSuccess(mapOf("ok" to true, "status" to "sent"))
        assertEquals(1, headlessIdleInvocations)
        assertTrue(foregroundMessenger.dispatchedMethods.isEmpty())
        assertEquals(4096, IntentPushQueue.totalBufferedBytes())

        // Headless finishes ble.close() and detaches its channel -> foreground promotes and
        // immediately dispatches req2 with zero BLE overlap!
        IntentPushQueue.detachChannel(headlessChannel)
        assertEquals(listOf("pushImage"), foregroundMessenger.dispatchedMethods)

        // Detaching unrelated headlessChannel again is a strict no-op on foregroundChannel.
        IntentPushQueue.detachChannel(headlessChannel)
        assertTrue(IntentPushQueue.hasLiveForegroundEngine())

        foregroundMessenger.replyNextSuccess(mapOf("ok" to true, "status" to "sent"))
        assertFalse(IntentPushQueue.hasPendingWork())
        assertEquals(0, IntentPushQueue.totalBufferedBytes())
    }

    @Test
    fun p1_1_authStoreDisabledByDefaultAndConstantTimeTokenVerification() {
        // Disabled by default rejects even with a matching token.
        val disabled = IntentPushAuthStore.verifyTokenRaw(
            enabled = false,
            expectedToken = "0123456789abcdef0123456789abcdef",
            suppliedToken = "0123456789abcdef0123456789abcdef",
        )
        assertTrue(disabled is IntentPushAuthStore.AuthOutcome.Rejected)

        // Missing or blank supplied token is rejected.
        val missing = IntentPushAuthStore.verifyTokenRaw(
            enabled = true,
            expectedToken = "0123456789abcdef0123456789abcdef",
            suppliedToken = "   ",
        )
        assertTrue(missing is IntentPushAuthStore.AuthOutcome.Rejected)

        // Wrong token is rejected.
        val wrong = IntentPushAuthStore.verifyTokenRaw(
            enabled = true,
            expectedToken = "0123456789abcdef0123456789abcdef",
            suppliedToken = "0123456789abcdef0123456789abcde0",
        )
        assertTrue(wrong is IntentPushAuthStore.AuthOutcome.Rejected)

        // Exact matching token is authorized.
        val ok = IntentPushAuthStore.verifyTokenRaw(
            enabled = true,
            expectedToken = "0123456789abcdef0123456789abcdef",
            suppliedToken = "0123456789abcdef0123456789abcdef",
        )
        assertTrue(ok is IntentPushAuthStore.AuthOutcome.Authorized)

        // Explicit device_id is required by default.
        val (missingDev, missingErr) = IntentPushContract.normalizeDeviceId(null)
        assertNull(missingDev)
        assertNotNull(missingErr)

        val (blankDev, blankErr) = IntentPushContract.normalizeDeviceId("   ")
        assertNull(blankDev)
        assertNotNull(blankErr)

        val (validDev, validErr) = IntentPushContract.normalizeDeviceId("AA:BB:CC:DD:EE:01")
        assertEquals("AA:BB:CC:DD:EE:01", validDev)
        assertNull(validErr)
    }

    @Test
    fun p1_2_contentUriAuthorityAndExplicitGrantPolicy() {
        val ownPkg = "org.opendisplay.opendisplay_studio"
        assertTrue(IntentPushContract.isForbiddenUriAuthority(ownPkg, ownPkg))
        assertTrue(IntentPushContract.isForbiddenUriAuthority("$ownPkg.fileprovider", ownPkg))
        assertTrue(IntentPushContract.isForbiddenUriAuthority("", ownPkg))
        assertTrue(IntentPushContract.isForbiddenUriAuthority(null, ownPkg))
        assertFalse(IntentPushContract.isForbiddenUriAuthority("media", ownPkg))
        assertFalse(IntentPushContract.isForbiddenUriAuthority("com.thirdparty.provider", ownPkg))

        val flagRead = 0x00000001
        val uri = "content://com.thirdparty.provider/image/42"

        // Missing FLAG_GRANT_READ_URI_PERMISSION -> rejected even if in intent.data.
        assertFalse(
            IntentPushContract.hasExplicitGrantForUri(
                intentFlags = 0,
                flagGrantReadUriPermission = flagRead,
                targetUriString = uri,
                intentDataUriString = uri,
                clipDataUriStrings = emptyList(),
            ),
        )

        // Flag set, but URI only in string extra (neither data nor ClipData) -> rejected.
        assertFalse(
            IntentPushContract.hasExplicitGrantForUri(
                intentFlags = flagRead,
                flagGrantReadUriPermission = flagRead,
                targetUriString = uri,
                intentDataUriString = null,
                clipDataUriStrings = emptyList(),
            ),
        )

        // Flag set AND URI in intent.data -> allowed.
        assertTrue(
            IntentPushContract.hasExplicitGrantForUri(
                intentFlags = flagRead,
                flagGrantReadUriPermission = flagRead,
                targetUriString = uri,
                intentDataUriString = uri,
                clipDataUriStrings = emptyList(),
            ),
        )

        // Flag set AND URI in ClipData -> allowed.
        assertTrue(
            IntentPushContract.hasExplicitGrantForUri(
                intentFlags = flagRead,
                flagGrantReadUriPermission = flagRead,
                targetUriString = uri,
                intentDataUriString = null,
                clipDataUriStrings = listOf(uri),
            ),
        )
    }

    @Test
    fun p1_6_contentProviderReadTimeoutStrictlyBelowAndroidBroadcastAnrWindow() {
        assertTrue(IntentPushContract.CONTENT_READ_TIMEOUT_MS in 1_000L..5_000L)
        assertTrue(IntentPushContract.MAX_CONCURRENT_INTAKE_READS >= 2)
    }

    @Test
    fun p1_7_queueEnforcesStrictItemCountAndTotalByteBudgetWithPreReadReservation() {
        assertEquals(4, IntentPushContract.MAX_QUEUED_REQUESTS)
        assertEquals(24 * 1024 * 1024, IntentPushContract.MAX_TOTAL_BUFFERED_BYTES)

        // Reserve 16 MiB before reading first image, then commit it.
        val token1 = IntentPushQueue.tryReserveBytes(16 * 1024 * 1024)
        assertNotNull(token1)
        assertEquals(16 * 1024 * 1024, IntentPushQueue.totalBufferedBytes())
        assertEquals(8 * 1024 * 1024, IntentPushQueue.remainingByteBudget())

        // A second 16 MiB reservation MUST fail BEFORE allocating!
        assertNull(IntentPushQueue.tryReserveBytes(16 * 1024 * 1024))

        // Enqueue first 16 MiB item consuming token1.
        val req1 = QueuedIntentPushRequest(
            method = "pushImage",
            arguments = mapOf("device_id" to "dev1"),
            payloadBytes = 16 * 1024 * 1024,
        )
        assertEquals(
            IntentPushEnqueueResult.ENQUEUED_NEEDS_HEADLESS,
            IntentPushQueue.enqueue(req1, reservationToken = token1),
        )
        assertEquals(16 * 1024 * 1024, IntentPushQueue.totalBufferedBytes())

        // Streaming growReservation rejects when exceeding remaining 8 MiB budget.
        val token2 = IntentPushQueue.tryReserveBytes(0)
        assertNotNull(token2)
        assertTrue(IntentPushQueue.growReservation(token2!!, 4 * 1024 * 1024))
        assertFalse(IntentPushQueue.growReservation(token2, 5 * 1024 * 1024))
        IntentPushQueue.releaseReservation(token2)
        assertEquals(16 * 1024 * 1024, IntentPushQueue.totalBufferedBytes())

        // Fail req1 releases its 16 MiB budget immediately.
        IntentPushQueue.failPendingRequest(req1, "cancelled", "test")
        assertEquals(0, IntentPushQueue.totalBufferedBytes())

        // Enforce item-count cap (max 4 items even when small).
        for (i in 1..4) {
            val r = QueuedIntentPushRequest(
                method = "pushOdl",
                arguments = mapOf("device_id" to "dev$i"),
                payloadBytes = 1024,
            )
            assertEquals(
                IntentPushEnqueueResult.ENQUEUED_NEEDS_HEADLESS,
                IntentPushQueue.enqueue(r),
            )
        }
        val fifth = QueuedIntentPushRequest(
            method = "pushOdl",
            arguments = mapOf("device_id" to "dev5"),
            payloadBytes = 1024,
        )
        assertEquals(
            IntentPushEnqueueResult.REJECTED_BUDGET_EXCEEDED,
            IntentPushQueue.enqueue(fifth),
        )
    }

    @Test
    fun r2_p1_1_scopedRuleTokensCannotAuthorizeOtherTargetsOrActions() {
        val globalToken = "global0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        val scopedToken = "scoped0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        val scoped = listOf(
            IntentPushAuthStore.ScopedPushToken(
                token = scopedToken,
                actionType = IntentPushContract.ACTION_TYPE_IMAGE,
                deviceId = "Kitchen-Tag",
                callerPackage = "net.dinglisch.android.taskerm",
            ),
        )

        // Exact matching actionType + deviceId is authorized.
        assertTrue(
            IntentPushAuthStore.verifyTokenRaw(
                enabled = true,
                expectedToken = globalToken,
                suppliedToken = scopedToken,
                scopedTokens = scoped,
                requestActionType = IntentPushContract.ACTION_TYPE_IMAGE,
                requestDeviceId = "Kitchen-Tag",
            ) is IntentPushAuthStore.AuthOutcome.Authorized,
        )

        // Different target display MUST be rejected!
        assertTrue(
            IntentPushAuthStore.verifyTokenRaw(
                enabled = true,
                expectedToken = globalToken,
                suppliedToken = scopedToken,
                scopedTokens = scoped,
                requestActionType = IntentPushContract.ACTION_TYPE_IMAGE,
                requestDeviceId = "Bedroom-Tag",
            ) is IntentPushAuthStore.AuthOutcome.Rejected,
        )

        // Different action type MUST be rejected!
        assertTrue(
            IntentPushAuthStore.verifyTokenRaw(
                enabled = true,
                expectedToken = globalToken,
                suppliedToken = scopedToken,
                scopedTokens = scoped,
                requestActionType = IntentPushContract.ACTION_TYPE_ODL,
                requestDeviceId = "Kitchen-Tag",
            ) is IntentPushAuthStore.AuthOutcome.Rejected,
        )

        // Disabled external push rejects scoped tokens too.
        assertTrue(
            IntentPushAuthStore.verifyTokenRaw(
                enabled = false,
                expectedToken = globalToken,
                suppliedToken = scopedToken,
                scopedTokens = scoped,
                requestActionType = IntentPushContract.ACTION_TYPE_IMAGE,
                requestDeviceId = "Kitchen-Tag",
            ) is IntentPushAuthStore.AuthOutcome.Rejected,
        )

        // JSON round-trip preserves scoped tokens cleanly.
        val encoded = IntentPushAuthStore.encodeScopedTokens(scoped)
        val decoded = IntentPushAuthStore.decodeScopedTokens(encoded)
        assertEquals(scoped, decoded)
    }

    @Test
    fun r2_p1_2_safeCastResultReceiverRejectsMalformedParcelableWithoutClassCastException() {
        assertNull(IntentPushReceiver.safeCastResultReceiver(null))
        assertNull(IntentPushReceiver.safeCastResultReceiver("not-a-result-receiver"))
        assertNull(IntentPushReceiver.safeCastResultReceiver(42))
        assertNull(IntentPushReceiver.safeCastResultReceiver(Any()))
    }

    @Test
    fun r2_p1_4_intakeAdmissionGateReleasesOnceOnTimeoutAndDoesNotStarveSubsequentRequests() {
        val gate = IntentPushReceiver.Companion.IntakeAdmissionGate(maxConcurrent = 4)
        val permits = (1..4).map { gate.tryAcquirePermit() }
        assertTrue(permits.all { it != null })
        assertNull(gate.tryAcquirePermit())
        assertEquals(0, gate.availablePermits())

        // Simulate 4 blocked content providers hitting the 5s watchdog timeout.
        for (permit in permits) {
            permit!!.releaseOnce()
        }
        assertEquals(4, gate.availablePermits())

        // A 5th legitimate request succeeds immediately instead of receiving `busy`.
        val legitimate = gate.tryAcquirePermit()
        assertNotNull(legitimate)
        assertEquals(3, gate.availablePermits())

        // Even if the wedged workers eventually return and call releaseOnce()
        // again in their `finally` blocks, permits are never double-released.
        for (permit in permits) {
            permit!!.releaseOnce()
        }
        assertEquals(3, gate.availablePermits())
        legitimate!!.releaseOnce()
        assertEquals(4, gate.availablePermits())
    }

    @Test
    fun r2_p1_5_claimForQueueDistinguishesNullReceiverFromTimedOutOrCompletedRequest() {
        // 1) Not timed out, receiver == null -> Claimed(null)
        val timedOut1 = java.util.concurrent.atomic.AtomicBoolean(false)
        val responder1 = IntentPushReceiver.Companion.SingleShotResponder(null)
        val claim1 = responder1.claimForQueue(timedOut1)
        assertTrue(claim1 is IntentPushReceiver.Companion.ClaimResult.Claimed)
        assertNull((claim1 as IntentPushReceiver.Companion.ClaimResult.Claimed).receiver)
        // Second claim on same responder fails.
        assertTrue(
            responder1.claimForQueue(timedOut1)
                is IntentPushReceiver.Companion.ClaimResult.AlreadyCompleted,
        )

        // 2) Timed out before claim, receiver == null -> AlreadyCompleted (MUST NOT enqueue!)
        val timedOut2 = java.util.concurrent.atomic.AtomicBoolean(true)
        val responder2 = IntentPushReceiver.Companion.SingleShotResponder(null)
        assertTrue(
            responder2.claimForQueue(timedOut2)
                is IntentPushReceiver.Companion.ClaimResult.AlreadyCompleted,
        )

        // 3) Watchdog already sent `read_timeout`, receiver == null -> AlreadyCompleted
        val timedOut3 = java.util.concurrent.atomic.AtomicBoolean(false)
        val responder3 = IntentPushReceiver.Companion.SingleShotResponder(null)
        responder3.send(ok = false, status = "read_timeout", error = "timed out")
        assertTrue(
            responder3.claimForQueue(timedOut3)
                is IntentPushReceiver.Companion.ClaimResult.AlreadyCompleted,
        )
    }

    @Test
    fun r3_p1_1_blockedContentProvidersNeverStarveOdlIntakeLane() {
        // Verify lane classification routes pure-memory ODL off the provider pool.
        assertEquals(
            IntentPushReceiver.Companion.IntakeLane.PROVIDER_IMAGE,
            IntentPushReceiver.classifyIntakeLane(IntentPushContract.ACTION_PUSH_IMAGE),
        )
        assertEquals(
            IntentPushReceiver.Companion.IntakeLane.ODL_MEMORY_ONLY,
            IntentPushReceiver.classifyIntakeLane(IntentPushContract.ACTION_PUSH_ODL),
        )
        assertEquals(
            IntentPushReceiver.Companion.IntakeLane.PROVIDER_IMAGE,
            IntentPushReceiver.classifyIntakeLane(
                IntentPushContract.ACTION_LOCALE_FIRE_SETTING,
                IntentPushContract.ACTION_TYPE_IMAGE,
            ),
        )
        assertEquals(
            IntentPushReceiver.Companion.IntakeLane.ODL_MEMORY_ONLY,
            IntentPushReceiver.classifyIntakeLane(
                IntentPushContract.ACTION_LOCALE_FIRE_SETTING,
                IntentPushContract.ACTION_TYPE_ODL,
            ),
        )

        val router = IntentPushReceiver.Companion.IntakeLaneRouter(
            maxProviderConcurrent = 2,
            maxProviderOverflowThreads = 4,
            maxOdlConcurrent = 2,
            maxOdlThreads = 2,
        )
        val unblockProviders = java.util.concurrent.CountDownLatch(1)
        val providersEntered = java.util.concurrent.CountDownLatch(4)
        try {
            // Saturate ALL 4 overflow provider threads across 2 batches of 2
            // (simulating blocked Binder calls whose 5s watchdog released permits).
            for (batch in 1..2) {
                val batchReleases = java.util.concurrent.CopyOnWriteArrayList<() -> Unit>()
                val batchStarted = java.util.concurrent.CountDownLatch(2)
                for (i in 1..2) {
                    val accepted = router.submit(
                        lane = IntentPushReceiver.Companion.IntakeLane.PROVIDER_IMAGE,
                        onRejected = { _, _ -> },
                    ) { releasePermitOnce ->
                        batchReleases.add(releasePermitOnce)
                        batchStarted.countDown()
                        providersEntered.countDown()
                        try {
                            unblockProviders.await(5, java.util.concurrent.TimeUnit.SECONDS)
                        } catch (_: InterruptedException) {
                        }
                    }
                    assertTrue("Provider batch $batch item $i should be accepted", accepted)
                }
                assertTrue(batchStarted.await(2, java.util.concurrent.TimeUnit.SECONDS))
                // Simulate watchdog releasing admission permits while threads stay wedged.
                for (release in batchReleases) {
                    release()
                }
            }
            assertTrue(providersEntered.await(2, java.util.concurrent.TimeUnit.SECONDS))

            // Provider pool is now 100% saturated -> 5th provider request is rejected as busy.
            var providerRejectedStatus: String? = null
            val fifthProviderAccepted = router.submit(
                lane = IntentPushReceiver.Companion.IntakeLane.PROVIDER_IMAGE,
                onRejected = { status, _ -> providerRejectedStatus = status },
            ) { _ -> }
            assertFalse(fifthProviderAccepted)
            assertEquals("busy", providerRejectedStatus)

            // Pure-memory ODL requests MUST STILL succeed immediately on the dedicated ODL lane!
            val odlCompleted = java.util.concurrent.CountDownLatch(3)
            for (i in 1..3) {
                val odlAccepted = router.submit(
                    lane = IntentPushReceiver.Companion.IntakeLane.ODL_MEMORY_ONLY,
                    onRejected = { status, err ->
                        throw AssertionError("ODL request $i unexpectedly rejected: $status ($err)")
                    },
                ) { releasePermitOnce ->
                    odlCompleted.countDown()
                    releasePermitOnce()
                }
                assertTrue("ODL request $i must be accepted while providers are wedged", odlAccepted)
            }
            assertTrue(
                "ODL requests must complete immediately despite saturated provider pool",
                odlCompleted.await(2, java.util.concurrent.TimeUnit.SECONDS),
            )
        } finally {
            unblockProviders.countDown()
            router.shutdownNow()
        }
    }

    @Test
    fun r3_p1_2_unacknowledgedCancelAndShutdownNeverPromotesWaitingForegroundEngine() {
        val headlessMessenger = CapturingBinaryMessenger()
        val foregroundMessenger = CapturingBinaryMessenger()
        val lateForegroundMessenger = CapturingBinaryMessenger()

        val headlessChannel = MethodChannel(headlessMessenger, IntentPushContract.CHANNEL_NAME)
        val foregroundChannel = MethodChannel(foregroundMessenger, IntentPushContract.CHANNEL_NAME)
        val lateForegroundChannel = MethodChannel(lateForegroundMessenger, IntentPushContract.CHANNEL_NAME)

        IntentPushQueue.attachChannel(
            channel = headlessChannel,
            isHeadless = true,
            onHeadlessIdle = {},
        )

        val req1 = QueuedIntentPushRequest(
            method = "pushOdl",
            arguments = mapOf("device_id" to "tag-1"),
            payloadBytes = 512,
        )
        val req2 = QueuedIntentPushRequest(
            method = "pushImage",
            arguments = mapOf("device_id" to "tag-2"),
            payloadBytes = 2048,
        )
        IntentPushQueue.enqueue(req1)
        IntentPushQueue.enqueue(req2)
        IntentPushQueue.markDartReady(headlessChannel)

        assertEquals(listOf("pushOdl"), headlessMessenger.dispatchedMethods)
        assertTrue(IntentPushQueue.hasInFlightRequest())
        assertFalse(IntentPushQueue.isTransferFenceBroken())

        // Foreground engine attaches while req1 is in-flight on headless -> parked.
        IntentPushQueue.attachChannel(channel = foregroundChannel, isHeadless = false)
        IntentPushQueue.markDartReady(foregroundChannel)
        assertTrue(foregroundMessenger.dispatchedMethods.isEmpty())

        // Headless force-teardown occurs WITHOUT physical cancellation/close ack
        // (e.g. cancelAndShutdown channel error or 10s grace window expiry).
        IntentPushQueue.detachChannel(
            channel = headlessChannel,
            strandedStatus = "timeout",
            strandedError = "Headless engine did not acknowledge ble.close()",
            cancellationAcknowledged = false,
        )

        // Fence MUST be broken, inFlightRequest MUST NOT be cleared, and waiting
        // foreground engine MUST NEVER be promoted onto the physical BLE radio!
        assertTrue(IntentPushQueue.isTransferFenceBroken())
        assertTrue(IntentPushQueue.hasInFlightRequest())
        assertTrue(foregroundMessenger.dispatchedMethods.isEmpty())

        // Subsequent pushes MUST fail closed with REJECTED_FENCE_BROKEN.
        val req3 = QueuedIntentPushRequest(
            method = "pushOdl",
            arguments = mapOf("device_id" to "tag-3"),
            payloadBytes = 256,
        )
        assertEquals(
            IntentPushEnqueueResult.REJECTED_FENCE_BROKEN,
            IntentPushQueue.enqueue(req3),
        )

        // Even attaching a brand-new foreground engine cannot bypass the broken fence.
        IntentPushQueue.attachChannel(channel = lateForegroundChannel, isHeadless = false)
        IntentPushQueue.markDartReady(lateForegroundChannel)
        assertTrue(lateForegroundMessenger.dispatchedMethods.isEmpty())
    }
}
