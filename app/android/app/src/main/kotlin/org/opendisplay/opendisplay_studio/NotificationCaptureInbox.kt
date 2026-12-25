package org.opendisplay.opendisplay_studio

import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.atomic.AtomicLong

/**
 * Single authoritative owner of captured notification snapshot readiness,
 * ring-buffer deduplication, eviction/removal, listeners, and per-version
 * RemoteViews recapture budgets (`OD-161`).
 *
 * Accepts immutable [CapturedNotification] results. Owns zero Android service
 * lifecycle, view rendering, or background job scheduling.
 */
internal class NotificationCaptureInbox(
    private val maxCaptured: Int = DEFAULT_MAX_CAPTURED,
    private val maxRecaptureAttempts: Int = NotificationMirrorService.MAX_REMOTE_VIEW_RECAPTURE_ATTEMPTS,
    private val minRecaptureIntervalMs: Long = NotificationMirrorService.MIN_RECAPTURE_INTERVAL_MS,
) {
    companion object {
        const val DEFAULT_MAX_CAPTURED = 25
    }

    internal data class RecaptureState(
        val captureVersion: Long,
        val attempts: Int,
        val lastAttemptMs: Long,
    )

    @Volatile
    private var snapshotReady: Boolean = false

    private val lock = Any()
    private val seq = AtomicLong(0L)
    private val captured = ArrayDeque<Map<String, Any?>>()
    private val assetsByKey = ConcurrentHashMap<String, NotificationMirrorService.NotificationAssets>()
    private val fingerprintByKey = ConcurrentHashMap<String, String>()
    private val recaptureStateByKey = ConcurrentHashMap<String, RecaptureState>()
    private val listeners = CopyOnWriteArraySet<(Long, List<Map<String, Any?>>) -> Unit>()

    fun isSnapshotReady(): Boolean = snapshotReady

    fun currentVersion(): Long = seq.get()

    internal fun setSnapshotReadyForTests(ready: Boolean) {
        snapshotReady = ready
    }

    fun markUnavailableAndClear() {
        snapshotReady = false
        clearCaptured()
    }

    fun markUnavailable() {
        snapshotReady = false
    }

    fun getCaptured(): List<Map<String, Any?>> = synchronized(lock) {
        captured.toList()
    }

    fun getCapturedOrNull(): List<Map<String, Any?>>? = synchronized(lock) {
        if (!snapshotReady) null else captured.toList()
    }

    fun getAssets(key: String): Map<String, ByteArray?>? {
        val assets = assetsByKey[key] ?: return null
        return mapOf(
            "remoteViewPng" to assets.remoteViewPng,
            "picturePng" to assets.picturePng,
            "largeIconPng" to assets.largeIconPng,
        )
    }

    fun clearCaptured() {
        val (version, snapshot) = synchronized(lock) {
            captured.clear()
            assetsByKey.clear()
            fingerprintByKey.clear()
            recaptureStateByKey.clear()
            seq.incrementAndGet() to emptyList<Map<String, Any?>>()
        }
        notifyListeners(version, snapshot)
    }

    fun addListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
        listeners.add(listener)
    }

    fun removeListener(listener: (Long, List<Map<String, Any?>>) -> Unit) {
        listeners.remove(listener)
    }

    fun replaceAll(
        items: List<CapturedNotification>,
        nowMs: Long = System.currentTimeMillis(),
    ) {
        val (version, snapshot) = synchronized(lock) {
            captured.clear()
            assetsByKey.clear()
            fingerprintByKey.clear()
            recaptureStateByKey.clear()
            val nextVer = seq.incrementAndGet()
            for (item in items.take(maxCaptured)) {
                captured.addLast(item.meta)
                val key = item.meta["key"] as? String
                val fp = item.meta["contentFingerprint"] as? String
                if (key != null && item.assets != null) {
                    assetsByKey[key] = item.assets
                }
                if (key != null && fp != null) {
                    fingerprintByKey[key] = fp
                }
                if (key != null && item.meta["expectsRemoteView"] == true && item.meta["hasRemoteView"] != true) {
                    recaptureStateByKey[key] = RecaptureState(
                        captureVersion = nextVer,
                        attempts = 0,
                        lastAttemptMs = nowMs,
                    )
                }
            }
            snapshotReady = true
            nextVer to captured.toList()
        }
        notifyListeners(version, snapshot)
    }

    /**
     * Stores [item]. Returns `true` iff this notification's content fingerprint
     * actually changed compared to the previous post for the same key.
     */
    fun pushIfChanged(
        item: CapturedNotification,
        nowMs: Long = System.currentTimeMillis(),
    ): Boolean = pushIfChangedWithVersion(item, nowMs = nowMs) != null

    /**
     * Stores [item] and returns the committed monotonic capture version when
     * the notification's content fingerprint changed, or `null` when unchanged.
     */
    fun pushIfChangedWithVersion(
        item: CapturedNotification,
        nowMs: Long = System.currentTimeMillis(),
    ): Long? {
        val key = item.meta["key"] as? String
        val fp = item.meta["contentFingerprint"] as? String
        val (version, snapshot) = synchronized(lock) {
            if (key != null && fp != null && fingerprintByKey[key] == fp) {
                return null
            }
            if (key != null) {
                captured.removeAll { it["key"] == key }
                assetsByKey.remove(key)
                recaptureStateByKey.remove(key)
                if (fp != null) fingerprintByKey[key] = fp
            }
            captured.addFirst(item.meta)
            if (key != null && item.assets != null) {
                assetsByKey[key] = item.assets
            }
            while (captured.size > maxCaptured) {
                val evicted = captured.removeLast()
                val evictedKey = evicted["key"] as? String
                if (evictedKey != null) {
                    assetsByKey.remove(evictedKey)
                    fingerprintByKey.remove(evictedKey)
                    recaptureStateByKey.remove(evictedKey)
                }
            }
            val nextVer = seq.incrementAndGet()
            if (key != null && item.meta["expectsRemoteView"] == true && item.meta["hasRemoteView"] != true) {
                recaptureStateByKey[key] = RecaptureState(
                    captureVersion = nextVer,
                    attempts = 0,
                    lastAttemptMs = nowMs,
                )
            }
            nextVer to captured.toList()
        }
        notifyListeners(version, snapshot)
        return version
    }

    fun removeByKey(key: String?): Boolean = removeByKeyWithVersion(key) != null

    fun removeByKeyWithVersion(key: String?): Long? {
        if (key == null) return null
        val (version, snapshot) = synchronized(lock) {
            val removedMeta = captured.removeAll { it["key"] == key }
            val removedAssets = assetsByKey.remove(key) != null
            fingerprintByKey.remove(key)
            recaptureStateByKey.remove(key)
            if (!removedMeta && !removedAssets) return null
            seq.incrementAndGet() to captured.toList()
        }
        notifyListeners(version, snapshot)
        return version
    }

    /**
     * Bounded, version- and time-gated recapture helper (`M3c`).
     */
    fun recaptureMissingRemoteViews(
        nowMs: Long = System.currentTimeMillis(),
        recapture: (String) -> NotificationMirrorService.RecaptureLookupResult,
    ): Boolean {
        val eligible = synchronized(lock) {
            captured.mapNotNull { item ->
                val key = item["key"] as? String ?: return@mapNotNull null
                if (item["expectsRemoteView"] != true || item["hasRemoteView"] == true) {
                    return@mapNotNull null
                }
                val state = recaptureStateByKey[key] ?: RecaptureState(
                    captureVersion = seq.get(),
                    attempts = 0,
                    lastAttemptMs = 0L,
                )
                if (state.attempts >= maxRecaptureAttempts) {
                    return@mapNotNull null
                }
                if (nowMs - state.lastAttemptMs < minRecaptureIntervalMs) {
                    return@mapNotNull null
                }
                // Reserve this window atomically under `lock` so concurrent
                // `getCapturedOrNull()` readers cannot burn two attempts at once.
                recaptureStateByKey[key] = state.copy(lastAttemptMs = nowMs)
                key to state.captureVersion
            }
        }
        if (eligible.isEmpty()) return false
        var anyUpdated = false
        for ((key, expectedVersion) in eligible) {
            val outcome = recapture(key)
            val (updated, version, snapshot) = synchronized(lock) {
                val idx = captured.indexOfFirst { it["key"] == key }
                val curState = recaptureStateByKey[key]
                if (idx < 0 || curState == null || curState.captureVersion != expectedVersion) {
                    Triple(false, 0L, emptyList<Map<String, Any?>>())
                } else {
                    when (outcome) {
                        is NotificationMirrorService.RecaptureLookupResult.Recovered -> {
                            captured.removeAt(idx)
                            captured.add(idx, outcome.meta)
                            if (outcome.assets != null) {
                                assetsByKey[key] = outcome.assets
                            }
                            val fp = outcome.meta["contentFingerprint"] as? String
                            if (fp != null) {
                                fingerprintByKey[key] = fp
                            }
                            recaptureStateByKey.remove(key)
                            Triple(true, seq.incrementAndGet(), captured.toList())
                        }
                        NotificationMirrorService.RecaptureLookupResult.Removed -> {
                            captured.removeAt(idx)
                            assetsByKey.remove(key)
                            fingerprintByKey.remove(key)
                            recaptureStateByKey.remove(key)
                            Triple(true, seq.incrementAndGet(), captured.toList())
                        }
                        NotificationMirrorService.RecaptureLookupResult.StillMissing,
                        NotificationMirrorService.RecaptureLookupResult.Unavailable -> {
                            val nextAttempts = curState.attempts + 1
                            recaptureStateByKey[key] = curState.copy(
                                attempts = nextAttempts,
                                lastAttemptMs = nowMs,
                            )
                            val existing = captured.removeAt(idx).toMutableMap()
                            existing["remoteViewRecaptureAttempts"] = nextAttempts
                            existing["remoteViewRecaptureExhausted"] =
                                nextAttempts >= maxRecaptureAttempts
                            captured.add(idx, existing)
                            Triple(true, seq.incrementAndGet(), captured.toList())
                        }
                    }
                }
            }
            if (updated) {
                anyUpdated = true
                notifyListeners(version, snapshot)
            }
        }
        return anyUpdated
    }

    /**
     * Pure, JVM-testable admission path for posted notifications (`M1` + `M3`).
     */
    fun ingestPosted(
        item: CapturedNotification,
        nowMs: Long = System.currentTimeMillis(),
        recordDemand: (packageName: String, captureVersion: Long) -> Unit,
    ): Boolean {
        val pkg = item.meta["packageName"] as? String ?: return false
        val committedVer = pushIfChangedWithVersion(item, nowMs = nowMs)
            ?: return false
        recordDemand(pkg, committedVer)
        return true
    }

    private fun notifyListeners(version: Long, snapshot: List<Map<String, Any?>>) {
        for (listener in listeners) {
            listener(version, snapshot)
        }
    }
}
