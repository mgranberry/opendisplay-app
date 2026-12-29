package org.opendisplay.opendisplay_studio

import android.app.Activity
import android.bluetooth.le.ScanFilter
import android.companion.AssociationInfo
import android.companion.AssociationRequest
import android.companion.BluetoothLeDeviceFilter
import android.companion.CompanionDeviceManager
import android.content.Context
import android.content.Intent
import android.content.IntentSender
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelUuid
import java.util.Collections
import java.util.Locale
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

/**
 * Pure, JVM-testable policy helpers for `OD-142` CompanionDeviceManager
 * standby-notification decisions and BLE MAC normalization.
 */
object CompanionStandbyPolicy {
    private val MAC_REGEX = Regex("^[0-9A-F]{2}(:[0-9A-F]{2}){5}$")

    /**
     * Extracts a canonical uppercase BLE MAC (`AA:BB:CC:DD:EE:FF`) from either
     * a raw MAC or a `ble:`-prefixed target key, returning `null` for LAN,
     * simulated, or malformed keys.
     */
    fun normalizeMac(raw: String?): String? {
        if (raw.isNullOrBlank()) return null
        val trimmed = raw.trim()
        val stripped = when {
            trimmed.startsWith("ble:", ignoreCase = true) -> trimmed.substring(4).trim()
            trimmed.startsWith("lan:", ignoreCase = true) -> return null
            trimmed.startsWith("sim:", ignoreCase = true) -> return null
            else -> trimmed
        }
        val upper = stripped.uppercase(Locale.US)
        return if (MAC_REGEX.matches(upper)) upper else null
    }

    /**
     * Returns `true` when [MirrorBackgroundService] MUST keep a persistent
     * `connectedDevice` standby notification alive, and `false` when CDM
     * presence + background-start exemptions cover every active target.
     *
     * Rules:
     * - If no targets are enabled -> `false` (no standby needed).
     * - If **every** enabled target is a BLE MAC present in [associatedMacs]
     *   -> `false` (CDM covers presence and background wakeups without a
     *   permanent standby notification).
     * - If **any** enabled target is LAN or a non-associated BLE tag -> `true`
     *   (preserve full fallback to persistent `connectedDevice` FGS).
     */
    fun requiresPersistentStandbyNotification(
        enabledTargetKeys: Collection<String>,
        associatedMacs: Set<String>,
    ): Boolean {
        if (enabledTargetKeys.isEmpty()) return false
        val normalizedAssociated = associatedMacs.mapNotNull { normalizeMac(it) }.toSet()
        for (target in enabledTargetKeys) {
            val mac = normalizeMac(target) ?: return true
            if (!normalizedAssociated.contains(mac)) {
                return true
            }
        }
        return false
    }
}

/**
 * Process-wide in-memory tracker of CDM-associated BLE tags currently reported
 * as present by [OpenDisplayCompanionService].
 */
object CompanionPresenceTracker {
    private val presentMacs = Collections.newSetFromMap(ConcurrentHashMap<String, Boolean>())
    private val lastAppearedMs = ConcurrentHashMap<String, Long>()

    fun onAppeared(rawAddress: String?, nowMs: Long = System.currentTimeMillis()): String? {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return null
        presentMacs.add(mac)
        lastAppearedMs[mac] = nowMs
        return mac
    }

    fun onDisappeared(rawAddress: String?): String? {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return null
        presentMacs.remove(mac)
        return mac
    }

    fun presentAddresses(): List<String> = presentMacs.toList().sorted()

    fun isPresent(rawAddress: String?): Boolean {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return false
        return presentMacs.contains(mac)
    }

    fun clearForTests() {
        presentMacs.clear()
        lastAppearedMs.clear()
    }
}

/**
 * Process-wide tracker of CDM-associated BLE MACs whose presence observation
 * is actually confirmed active (`M2` / `OD-142`), either because
 * `startObservingDevicePresence(mac)` succeeded without throwing or because
 * [OpenDisplayCompanionService] delivered a live presence callback for that
 * currently-associated MAC.
 *
 * Association alone is never sufficient to drop persistent standby: if
 * `startObservingDevicePresence` throws an unknown exception, the MAC is not
 * counted as covered until registration succeeds or presence is independently
 * confirmed.
 */
object CompanionObservationTracker {
    private val confirmedRegisteredMacs =
        Collections.newSetFromMap(ConcurrentHashMap<String, Boolean>())
    private val independentlyConfirmedMacs =
        Collections.newSetFromMap(ConcurrentHashMap<String, Boolean>())

    fun recordRegistrationResult(rawAddress: String?, succeeded: Boolean) {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return
        if (succeeded) {
            confirmedRegisteredMacs.add(mac)
        } else {
            confirmedRegisteredMacs.remove(mac)
        }
    }

    fun markIndependentlyConfirmed(rawAddress: String?) {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return
        independentlyConfirmedMacs.add(mac)
    }

    fun onStoppedOrDisassociated(rawAddress: String?) {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return
        confirmedRegisteredMacs.remove(mac)
        independentlyConfirmedMacs.remove(mac)
    }

    fun pruneToAssociated(associatedMacs: Set<String>) {
        val normalized = associatedMacs.mapNotNull { CompanionStandbyPolicy.normalizeMac(it) }.toSet()
        confirmedRegisteredMacs.retainAll(normalized)
        independentlyConfirmedMacs.retainAll(normalized)
    }

    fun confirmedObservedMacs(associatedMacs: Set<String>): Set<String> {
        val normalized = associatedMacs.mapNotNull { CompanionStandbyPolicy.normalizeMac(it) }.toSet()
        val covered = HashSet<String>()
        for (mac in normalized) {
            if (confirmedRegisteredMacs.contains(mac) || independentlyConfirmedMacs.contains(mac)) {
                covered.add(mac)
            }
        }
        return covered
    }

    fun clearForTests() {
        confirmedRegisteredMacs.clear()
        independentlyConfirmedMacs.clear()
    }
}

/**
 * Pure, JVM-testable standby coordinator (`M2` / `OD-142`) that binds
 * observation registration outcomes directly to the persistent-standby
 * decision.
 */
object CompanionStandbyCoordinator {
    fun evaluateStandby(
        hasEnabledRules: Boolean,
        hasBluetoothConnectPermission: Boolean,
        enabledTargetKeys: Collection<String>?,
        associatedMacs: Set<String>,
        registerObserver: (String) -> Boolean,
        tracker: CompanionObservationTracker = CompanionObservationTracker,
    ): Boolean {
        val normalizedAssociated =
            associatedMacs.mapNotNull { CompanionStandbyPolicy.normalizeMac(it) }.toSet()
        tracker.pruneToAssociated(normalizedAssociated)
        val alreadyConfirmed = tracker.confirmedObservedMacs(normalizedAssociated)
        for (mac in normalizedAssociated) {
            if (mac in alreadyConfirmed) continue
            val ok = try {
                registerObserver(mac)
            } catch (_: Exception) {
                false
            }
            tracker.recordRegistrationResult(mac, ok)
        }
        if (!hasEnabledRules || !hasBluetoothConnectPermission) {
            return false
        }
        if (enabledTargetKeys.isNullOrEmpty()) {
            return true
        }
        val confirmedObserved = tracker.confirmedObservedMacs(normalizedAssociated)
        return CompanionStandbyPolicy.requiresPersistentStandbyNotification(
            enabledTargetKeys,
            confirmedObserved,
        )
    }
}

/**
 * Android API 31+ / 33+ wrapper around [CompanionDeviceManager] (`OD-142`).
 */
object CompanionDeviceBridge {
    const val REQUEST_CODE_CDM_ASSOCIATE = 0x4F44C0
    private val OD_SERVICE_UUID = UUID.fromString("00002446-0000-1000-8000-00805f9b34fb")

    private val pendingLock = Any()
    private var pendingCallback: ((Map<String, Any?>) -> Unit)? = null
    private var pendingRequestedMac: String? = null

    fun isSupported(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return false
        return context.packageManager.hasSystemFeature(PackageManager.FEATURE_COMPANION_DEVICE_SETUP)
    }

    private fun manager(context: Context): CompanionDeviceManager? {
        if (!isSupported(context)) return null
        return context.getSystemService(CompanionDeviceManager::class.java)
    }

    @Suppress("DEPRECATION")
    fun getAssociatedAddresses(context: Context): Set<String> {
        val cdm = manager(context) ?: return emptySet()
        return try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                cdm.myAssociations
                    .mapNotNull { CompanionStandbyPolicy.normalizeMac(it.deviceMacAddress?.toString()) }
                    .toSet()
            } else {
                cdm.associations
                    .mapNotNull { CompanionStandbyPolicy.normalizeMac(it) }
                    .toSet()
            }
        } catch (_: Exception) {
            emptySet()
        }
    }

    fun startObservingPresence(context: Context, rawAddress: String): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return false
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return false
        val cdm = manager(context) ?: run {
            CompanionObservationTracker.recordRegistrationResult(mac, false)
            return false
        }
        val ok = try {
            cdm.startObservingDevicePresence(mac)
            true
        } catch (_: Exception) {
            false
        }
        CompanionObservationTracker.recordRegistrationResult(mac, ok)
        return ok
    }

    fun stopObservingPresence(context: Context, rawAddress: String) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return
        CompanionObservationTracker.onStoppedOrDisassociated(mac)
        val cdm = manager(context) ?: return
        try {
            cdm.stopObservingDevicePresence(mac)
        } catch (_: Exception) {
        }
    }

    /**
     * Attempts to register OS presence observation for every currently
     * associated BLE MAC and returns the subset whose observation is confirmed
     * active (either by a successful registration call or by an independent
     * [OpenDisplayCompanionService] presence callback).
     */
    fun startObservingAllAssociated(context: Context): Set<String> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return emptySet()
        val associated = getAssociatedAddresses(context)
        CompanionObservationTracker.pruneToAssociated(associated)
        val alreadyConfirmed = CompanionObservationTracker.confirmedObservedMacs(associated)
        for (mac in associated) {
            if (mac !in alreadyConfirmed) {
                startObservingPresence(context, mac)
            }
        }
        return CompanionObservationTracker.confirmedObservedMacs(associated)
    }

    fun getConfirmedObservedAddresses(context: Context): Set<String> {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return emptySet()
        val associated = getAssociatedAddresses(context)
        CompanionObservationTracker.pruneToAssociated(associated)
        return CompanionObservationTracker.confirmedObservedMacs(associated)
    }

    @Suppress("DEPRECATION")
    fun disassociate(context: Context, rawAddress: String): Boolean {
        val mac = CompanionStandbyPolicy.normalizeMac(rawAddress) ?: return false
        val cdm = manager(context) ?: return false
        stopObservingPresence(context, mac)
        CompanionPresenceTracker.onDisappeared(mac)
        val removed = try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val match = cdm.myAssociations.firstOrNull {
                    CompanionStandbyPolicy.normalizeMac(it.deviceMacAddress?.toString()) == mac
                }
                if (match != null) {
                    cdm.disassociate(match.id)
                    true
                } else {
                    false
                }
            } else {
                cdm.disassociate(mac)
                true
            }
        } catch (_: Exception) {
            false
        }
        MirrorBackgroundService.syncPersistent(context.applicationContext)
        return removed
    }

    @Suppress("DEPRECATION")
    fun associate(
        activity: Activity,
        rawAddress: String?,
        onResult: (Map<String, Any?>) -> Unit,
    ) {
        val appCtx = activity.applicationContext
        val cdm = manager(appCtx)
        if (cdm == null) {
            onResult(mapOf("associated" to false, "error" to "unsupported"))
            return
        }
        val normalizedMac = CompanionStandbyPolicy.normalizeMac(rawAddress)
        if (normalizedMac != null && getAssociatedAddresses(appCtx).contains(normalizedMac)) {
            startObservingPresence(appCtx, normalizedMac)
            MirrorBackgroundService.syncPersistent(appCtx)
            onResult(mapOf("associated" to true, "address" to normalizedMac, "alreadyAssociated" to true))
            return
        }

        val scanFilterBuilder = ScanFilter.Builder()
            .setServiceUuid(ParcelUuid(OD_SERVICE_UUID))
        if (normalizedMac != null) {
            scanFilterBuilder.setDeviceAddress(normalizedMac)
        }
        val leFilter = BluetoothLeDeviceFilter.Builder()
            .setScanFilter(scanFilterBuilder.build())
            .build()
        val request = AssociationRequest.Builder()
            .addDeviceFilter(leFilter)
            .setSingleDevice(normalizedMac != null)
            .build()

        synchronized(pendingLock) {
            pendingCallback?.invoke(mapOf("associated" to false, "error" to "superseded"))
            pendingCallback = onResult
            pendingRequestedMac = normalizedMac
        }

        val mainHandler = Handler(Looper.getMainLooper())
        val callback = object : CompanionDeviceManager.Callback() {
            override fun onAssociationPending(intentSender: IntentSender) {
                mainHandler.post {
                    try {
                        activity.startIntentSenderForResult(
                            intentSender,
                            REQUEST_CODE_CDM_ASSOCIATE,
                            null,
                            0,
                            0,
                            0,
                        )
                    } catch (err: Exception) {
                        completePending(
                            mapOf("associated" to false, "error" to "launch_failed:${err.message}"),
                        )
                    }
                }
            }

            override fun onDeviceFound(chooserLauncher: IntentSender) {
                onAssociationPending(chooserLauncher)
            }

            override fun onAssociationCreated(associationInfo: AssociationInfo) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    val mac = CompanionStandbyPolicy.normalizeMac(
                        associationInfo.deviceMacAddress?.toString(),
                    ) ?: pendingRequestedMac
                    if (mac != null) {
                        startObservingPresence(appCtx, mac)
                    }
                    MirrorBackgroundService.syncPersistent(appCtx)
                    completePending(mapOf("associated" to true, "address" to mac))
                }
            }

            override fun onFailure(error: CharSequence?) {
                completePending(
                    mapOf("associated" to false, "error" to (error?.toString() ?: "associate_failed")),
                )
            }
        }

        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                cdm.associate(request, { r -> mainHandler.post(r) }, callback)
            } else {
                cdm.associate(request, callback, mainHandler)
            }
        } catch (err: Exception) {
            completePending(mapOf("associated" to false, "error" to "associate_exception:${err.message}"))
        }
    }

    @Suppress("DEPRECATION")
    fun handleActivityResult(context: Context, requestCode: Int, resultCode: Int, data: Intent?): Boolean {
        if (requestCode != REQUEST_CODE_CDM_ASSOCIATE) return false
        val appCtx = context.applicationContext
        if (resultCode != Activity.RESULT_OK) {
            completePending(mapOf("associated" to false, "error" to "cancelled"))
            return true
        }
        // On API 33+, onAssociationCreated may already have fired; handle API 31-32 or late result.
        val mac = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val info = data?.getParcelableExtra(
                CompanionDeviceManager.EXTRA_ASSOCIATION,
                AssociationInfo::class.java,
            )
            CompanionStandbyPolicy.normalizeMac(info?.deviceMacAddress?.toString())
                ?: pendingRequestedMac
        } else {
            val scanResult = data?.getParcelableExtra<android.bluetooth.le.ScanResult>(
                CompanionDeviceManager.EXTRA_DEVICE,
            )
            CompanionStandbyPolicy.normalizeMac(scanResult?.device?.address)
                ?: pendingRequestedMac
        }
        if (mac != null) {
            startObservingPresence(appCtx, mac)
        }
        MirrorBackgroundService.syncPersistent(appCtx)
        completePending(mapOf("associated" to true, "address" to mac))
        return true
    }

    private fun completePending(payload: Map<String, Any?>) {
        val cb = synchronized(pendingLock) {
            val c = pendingCallback
            pendingCallback = null
            pendingRequestedMac = null
            c
        }
        cb?.invoke(payload)
    }
}
