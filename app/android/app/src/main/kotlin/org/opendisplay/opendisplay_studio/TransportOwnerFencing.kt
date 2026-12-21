package org.opendisplay.opendisplay_studio

import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Backend that retires process-wide Rust transport leases when an Android
 * Flutter engine (headless or Activity) is torn down before Dart cleanup can run
 * (`OD-149`).
 */
interface TransportOwnerRetirementBackend {
    fun retireOwnerLeases(ownerId: Long): Int
}

/**
 * Production JNI bridge into `libod_bridge.so` (`transport_retire_owner_leases`).
 *
 * Safe to reference in plain JVM unit tests where `libod_bridge.so` is absent:
 * `UnsatisfiedLinkError` is caught and reported as 0 retired leases.
 */
object TransportOwnerNativeBridge : TransportOwnerRetirementBackend {
    private val loadAttempted = AtomicBoolean(false)
    @Volatile
    private var libraryLoaded = false

    private fun ensureLoaded(): Boolean {
        if (libraryLoaded) return true
        if (loadAttempted.compareAndSet(false, true)) {
            libraryLoaded = try {
                System.loadLibrary("od_bridge")
                true
            } catch (_: UnsatisfiedLinkError) {
                false
            } catch (_: SecurityException) {
                false
            }
        }
        return libraryLoaded
    }

    private external fun nativeRetireOwnerLeases(ownerId: Long): Int

    override fun retireOwnerLeases(ownerId: Long): Int {
        if (ownerId <= 0L) return 0
        if (!ensureLoaded()) return 0
        return try {
            nativeRetireOwnerLeases(ownerId)
        } catch (_: UnsatisfiedLinkError) {
            0
        }
    }
}

/**
 * Engine-independent process-wide owner registry that binds each Flutter
 * engine's `StudioChannelRegistration.registrationId` to the Rust transport
 * `ownerId`s allocated by its `BleBridgeController`s (`OD-149`).
 *
 * When a headless engine is destroyed by the watchdog or an Activity finishes
 * before Dart `dispose()` completes, [retireRegistration] cancels active Rust
 * jobs, disconnects live `BleLink` handles, and releases all leases owned by
 * that registration without touching any surviving engine.
 */
class TransportOwnerFencingRegistry(
    private val backend: TransportOwnerRetirementBackend = TransportOwnerNativeBridge,
) {
    private val lock = Any()
    private val ownersByRegistration = HashMap<Long, MutableSet<Long>>()
    private val closedRegistrations = ConcurrentHashMap.newKeySet<Long>()
    private val cleanupHooks = HashMap<Pair<Long, Long>, () -> Unit>()

    fun registerOwner(
        registrationId: Long,
        ownerId: Long,
        onForceRetire: (() -> Unit)? = null,
    ): Boolean {
        if (registrationId <= 0L || ownerId <= 0L) return false
        synchronized(lock) {
            if (closedRegistrations.contains(registrationId)) {
                // Registration already tore down; immediately retire this late owner.
                backend.retireOwnerLeases(ownerId)
                return false
            }
            val set = ownersByRegistration.getOrPut(registrationId) { LinkedHashSet() }
            val added = set.add(ownerId)
            if (onForceRetire != null) {
                cleanupHooks[registrationId to ownerId] = onForceRetire
            }
            return added
        }
    }

    fun unregisterOwner(registrationId: Long, ownerId: Long): Boolean {
        if (registrationId <= 0L || ownerId <= 0L) return false
        synchronized(lock) {
            cleanupHooks.remove(registrationId to ownerId)
            val set = ownersByRegistration[registrationId] ?: return false
            val removed = set.remove(ownerId)
            if (set.isEmpty()) {
                ownersByRegistration.remove(registrationId)
            }
            return removed
        }
    }

    /**
     * Idempotently retires every transport owner bound to [registrationId].
     * Invokes platform cleanup hooks and Rust lease retirement outside [lock]
     * so no lock inversion can occur.
     */
    fun retireRegistration(registrationId: Long): Int {
        val ownersToRetire: List<Long>
        val hooksToRun: List<() -> Unit>
        synchronized(lock) {
            closedRegistrations.add(registrationId)
            val removed = ownersByRegistration.remove(registrationId) ?: return 0
            ownersToRetire = removed.toList()
            hooksToRun = ownersToRetire.mapNotNull { ownerId ->
                cleanupHooks.remove(registrationId to ownerId)
            }
        }

        for (hook in hooksToRun) {
            try {
                hook()
            } catch (_: Exception) {
            }
        }

        var retiredLeases = 0
        for (ownerId in ownersToRetire) {
            try {
                retiredLeases += backend.retireOwnerLeases(ownerId)
            } catch (_: Exception) {
            }
        }
        return retiredLeases
    }

    fun activeOwnerCount(registrationId: Long? = null): Int = synchronized(lock) {
        if (registrationId == null) {
            ownersByRegistration.values.sumOf { it.size }
        } else {
            ownersByRegistration[registrationId]?.size ?: 0
        }
    }

    fun registeredOwners(registrationId: Long): Set<Long> = synchronized(lock) {
        ownersByRegistration[registrationId]?.toSet() ?: emptySet()
    }
}

/** Process-wide singleton used by `StudioPlatformChannels` for all Android engines. */
object ProcessTransportOwnerFencing {
    val registry: TransportOwnerFencingRegistry = TransportOwnerFencingRegistry()
}
