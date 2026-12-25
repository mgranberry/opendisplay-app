package org.opendisplay.opendisplay_studio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

private class FakeHeadlessRunResources(
    private val throwOnLaunch: Throwable? = null,
    private val throwOnCancelTimeout: Throwable? = null,
    private val throwOnTeardownResources: Throwable? = null,
) : HeadlessRunResources {
    val events = mutableListOf<String>()
    var wakeLockHeld = false
    var wakeLockAcquires = 0
    var wakeLockReleases = 0
    var retainedEngines = 0
    var timeoutCallback: (() -> Unit)? = null
    val mainQueue = ArrayDeque<() -> Unit>()
    var lastIsOwnerAlive: (() -> Boolean)? = null
    var lastOnFinishRunCall: ((String, String, Long?) -> Boolean)? = null

    override fun acquireWakeLock(timeoutMs: Long) {
        events.add("acquireWakeLock:$timeoutMs")
        wakeLockHeld = true
        wakeLockAcquires += 1
    }

    override fun releaseWakeLock() {
        events.add("releaseWakeLock")
        wakeLockHeld = false
        wakeLockReleases += 1
    }

    override fun scheduleTimeout(delayMs: Long, onTimeout: () -> Unit) {
        events.add("scheduleTimeout:$delayMs")
        timeoutCallback = onTimeout
    }

    override fun cancelTimeout() {
        events.add("cancelTimeout")
        timeoutCallback = null
        throwOnCancelTimeout?.let { throw it }
    }

    override fun postToMain(action: () -> Unit) {
        events.add("postToMain")
        mainQueue.addLast(action)
    }

    override fun launchEngine(
        generation: Long,
        isOwnerAlive: () -> Boolean,
        onFinishRunCall: (status: String, summary: String, nextDelayMs: Long?) -> Boolean,
    ) {
        events.add("launchEngine:$generation")
        retainedEngines += 1
        lastIsOwnerAlive = isOwnerAlive
        lastOnFinishRunCall = onFinishRunCall
        throwOnLaunch?.let { throw it }
    }

    override fun teardownResources() {
        events.add("teardownResources")
        retainedEngines = 0
        throwOnTeardownResources?.let { throw it }
    }

    fun drainMainQueue() {
        while (mainQueue.isNotEmpty()) {
            mainQueue.removeFirst().invoke()
        }
    }

    fun assertIdleWithZeroRetainedResources() {
        assertEquals("zero retained engines when idle", 0, retainedEngines)
        assertFalse("wake lock must be released when idle", wakeLockHeld)
        assertEquals("timeout must be cleared when idle", null, timeoutCallback)
    }
}

class HeadlessMirrorRunSessionTest {

    @Test
    fun `normal completion tears down in strict order and leaves zero retained resources`() {
        val fake = FakeHeadlessRunResources()
        val statuses = mutableListOf<Pair<String, String>>()
        val outcomes = mutableListOf<HeadlessRunOutcome>()
        val session = HeadlessMirrorRunSession(
            generation = 7L,
            resources = fake,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { s, m -> statuses.add(s to m) },
            onCompleted = { outcomes.add(it) },
        )

        session.start(wakeLockTimeoutMs = 95_000L)
        assertTrue(session.isAlive)
        assertFalse(session.isClosed)
        assertEquals(1, fake.retainedEngines)
        assertTrue(fake.wakeLockHeld)

        // Dart invokes finishRun -> returns true, posts teardown to main looper.
        assertTrue(fake.lastOnFinishRunCall!!.invoke("ok", "Sent 1 tag", 60_000L))
        // Duplicate finishRun must be rejected immediately.
        assertFalse(fake.lastOnFinishRunCall!!.invoke("ok", "Duplicate", null))
        // Owner liveness is already false while Completing.
        assertFalse(fake.lastIsOwnerAlive!!.invoke())

        fake.drainMainQueue()

        assertTrue(session.isClosed)
        assertEquals(1, outcomes.size)
        assertEquals(HeadlessRunOutcome(7L, "ok", "Sent 1 tag", 60_000L), outcomes.single())
        assertEquals(listOf("ok" to "Sent 1 tag"), statuses)
        assertEquals(
            listOf("cancelTimeout", "teardownResources", "releaseWakeLock"),
            fake.events.takeLast(3),
        )
        fake.assertIdleWithZeroRetainedResources()
        assertEquals(1, fake.wakeLockReleases)

        // Idempotent close after completion touches nothing.
        session.close()
        assertEquals(1, fake.wakeLockReleases)
    }

    @Test
    fun `timeout firing after finishRun accepted cannot overwrite ok completion`() {
        val fake = FakeHeadlessRunResources()
        val statuses = mutableListOf<Pair<String, String>>()
        val outcomes = mutableListOf<HeadlessRunOutcome>()
        val session = HeadlessMirrorRunSession(
            generation = 11L,
            resources = fake,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { s, m -> statuses.add(s to m) },
            onCompleted = { outcomes.add(it) },
        )

        session.start(wakeLockTimeoutMs = 95_000L)
        val timeoutCb = fake.timeoutCallback!!

        // 1. Normal completion is accepted on bg_mirror channel (Completing state).
        assertTrue(fake.lastOnFinishRunCall!!.invoke("ok", "Delivered", null))
        // 2. Safety timeout races BEFORE the posted main-looper teardown runs.
        timeoutCb.invoke()
        // 3. Main looper drains posted finalization.
        fake.drainMainQueue()

        assertEquals(1, outcomes.size)
        assertEquals("ok", outcomes.single().status)
        assertEquals(listOf("ok" to "Delivered"), statuses)
        assertEquals(1, fake.wakeLockReleases)
        fake.assertIdleWithZeroRetainedResources()
    }

    @Test
    fun `normal completion arriving after timeout is rejected and resources stay released`() {
        val fake = FakeHeadlessRunResources()
        val statuses = mutableListOf<Pair<String, String>>()
        val outcomes = mutableListOf<HeadlessRunOutcome>()
        val session = HeadlessMirrorRunSession(
            generation = 12L,
            resources = fake,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { s, m -> statuses.add(s to m) },
            onCompleted = { outcomes.add(it) },
        )

        session.start(wakeLockTimeoutMs = 95_000L)
        fake.timeoutCallback!!.invoke()

        // Late Dart finishRun arrives after timeout already closed the session.
        assertFalse(fake.lastOnFinishRunCall!!.invoke("ok", "Too late", null))
        fake.drainMainQueue()

        assertEquals(1, outcomes.size)
        assertEquals("timeout", outcomes.single().status)
        assertEquals(1, statuses.size)
        assertEquals("timeout", statuses.single().first)
        assertEquals(1, fake.wakeLockReleases)
        fake.assertIdleWithZeroRetainedResources()
    }

    @Test
    fun `explicit close preempts completing session without invoking onCompleted`() {
        val fake = FakeHeadlessRunResources()
        val outcomes = mutableListOf<HeadlessRunOutcome>()
        val session = HeadlessMirrorRunSession(
            generation = 13L,
            resources = fake,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { _, _ -> },
            onCompleted = { outcomes.add(it) },
        )

        session.start(wakeLockTimeoutMs = 95_000L)
        assertTrue(fake.lastOnFinishRunCall!!.invoke("ok", "Done", null))

        // Service stops/destroys before main looper drains finalizeAcceptedCompletion.
        session.close()
        session.close() // idempotent
        fake.drainMainQueue()

        assertTrue(outcomes.isEmpty())
        assertEquals(1, fake.wakeLockReleases)
        fake.assertIdleWithZeroRetainedResources()
    }

    @Test
    fun `launch failure tears down partial resources and delivers single error outcome`() {
        val fake = FakeHeadlessRunResources(throwOnLaunch = IllegalStateException("boom"))
        val statuses = mutableListOf<Pair<String, String>>()
        val outcomes = mutableListOf<HeadlessRunOutcome>()
        val session = HeadlessMirrorRunSession(
            generation = 14L,
            resources = fake,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { s, m -> statuses.add(s to m) },
            onCompleted = { outcomes.add(it) },
        )

        session.start(wakeLockTimeoutMs = 95_000L)

        assertTrue(session.isClosed)
        assertEquals(1, outcomes.size)
        assertEquals("error", outcomes.single().status)
        assertEquals("boom", outcomes.single().summary)
        assertEquals(listOf("error" to "boom"), statuses)
        assertEquals(1, fake.wakeLockReleases)
        fake.assertIdleWithZeroRetainedResources()
    }

    @Test
    fun `overlapping trigger coalesces and hands off cleanly to foreground on completion`() {
        // 1. Trigger while idle starts a run.
        assertEquals(
            HeadlessTriggerDecision.START_RUN,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = false,
                isInForeground = false,
                persistentMode = true,
            ),
        )
        // 2. Overlapping trigger while run is active coalesces (even if Studio opened in foreground).
        assertEquals(
            HeadlessTriggerDecision.COALESCE_ACTIVE_RUN,
            HeadlessRunLifecyclePolicy.onTrigger(
                hasEnabledRules = true,
                runActive = true,
                isInForeground = true,
                persistentMode = true,
            ),
        )
        // 3. When the active session completes while Studio is now in foreground,
        //    policy hands off to foreground instead of spawning a second headless run.
        assertEquals(
            HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_KEEP_PERSISTENT,
            HeadlessRunLifecyclePolicy.onRunCompleted(
                pendingRerun = true,
                isInForeground = true,
                keepPersistent = true,
            ),
        )
        assertEquals(
            HeadlessCompletionDecision.HANDOFF_TO_FOREGROUND_AND_STOP,
            HeadlessRunLifecyclePolicy.onRunCompleted(
                pendingRerun = true,
                isInForeground = true,
                keepPersistent = false,
            ),
        )
        // 4. If still in background when coalesced run finishes, schedule rerun.
        assertEquals(
            HeadlessCompletionDecision.SCHEDULE_RERUN_AND_KEEP_PERSISTENT,
            HeadlessRunLifecyclePolicy.onRunCompleted(
                pendingRerun = true,
                isInForeground = false,
                keepPersistent = true,
            ),
        )
    }

    @Test
    fun `MirrorBackgroundService delegates engine and wakelock ownership to HeadlessMirrorRunSession`() {
        val serviceFile = sequenceOf(
            File("src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorBackgroundService.kt"),
            File("app/src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorBackgroundService.kt"),
            File("app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorBackgroundService.kt"),
        ).first { it.exists() }
        val stripped = serviceFile.readText()
            .replace(Regex("/\\*.*?\\*/", RegexOption.DOT_MATCHES_ALL), "")
            .replace(Regex("//.*"), "")
        for (forbidden in listOf(
            "FlutterEngine",
            "PowerManager",
            "MethodChannel",
            "StudioPlatformChannels",
            "AppWidgetMirrorHost",
        )) {
            assertFalse(
                "MirrorBackgroundService.kt must not own $forbidden directly (use HeadlessMirrorRunSession)",
                Regex("\\b$forbidden\\b").containsMatchIn(stripped),
            )
        }
    }

    @Test
    fun `teardownOnce still releases wakeLock when cancelTimeout or teardownResources throws Throwable, and start catches Error`() {
        // 1. JNI Error during launchEngine still releases wake lock and records error outcome.
        val jniLaunchError = FakeHeadlessRunResources(
            throwOnLaunch = UnsatisfiedLinkError("missing native symbol"),
        )
        val outcomes1 = mutableListOf<HeadlessRunOutcome>()
        val s1 = HeadlessMirrorRunSession(
            generation = 101L,
            resources = jniLaunchError,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { _, _ -> },
            onCompleted = { outcomes1.add(it) },
        )
        s1.start(95_000L)
        assertTrue(s1.isClosed)
        assertEquals(1, outcomes1.size)
        assertEquals("error", outcomes1.single().status)
        jniLaunchError.assertIdleWithZeroRetainedResources()

        // 2. Exception in teardownResources still releases wakeLock via finally.
        val throwingTeardown = FakeHeadlessRunResources(
            throwOnTeardownResources = IllegalStateException("channel close boom"),
        )
        val s2 = HeadlessMirrorRunSession(
            generation = 102L,
            resources = throwingTeardown,
            safetyTimeoutMs = 85_000L,
            onStatusRecorded = { _, _ -> },
            onCompleted = {},
        )
        s2.start(95_000L)
        assertTrue(throwingTeardown.wakeLockHeld)
        var caught = false
        try {
            s2.close()
        } catch (_: IllegalStateException) {
            caught = true
        }
        assertTrue(caught)
        throwingTeardown.assertIdleWithZeroRetainedResources()
    }

    @Test
    fun `overlapping ServiceInstanceFlagTracker ignores stale oldService onDestroy after replacement starts`() {
        val tracker = ServiceInstanceFlagTracker<Any>()
        val oldService = Any()
        val newService = Any()

        tracker.claimOwner(oldService, persistentAlive = true)
        tracker.setRunning(oldService, true)
        assertTrue(tracker.isPersistentAlive)
        assertTrue(tracker.isRunning)

        // Replacement service starts before Android delivers oldService.onDestroy().
        tracker.claimOwner(newService, persistentAlive = true)
        tracker.setRunning(newService, true)

        // Stale oldService teardown must not clear newService's running/persistent flags.
        tracker.setRunning(oldService, false)
        tracker.stopOwner(oldService, releaseOwnership = true)
        assertTrue(tracker.isPersistentAlive)
        assertTrue(tracker.isRunning)

        // Current owner teardown clears flags cleanly.
        tracker.stopOwner(newService, releaseOwnership = true)
        assertFalse(tracker.isPersistentAlive)
        assertFalse(tracker.isRunning)
    }
}
