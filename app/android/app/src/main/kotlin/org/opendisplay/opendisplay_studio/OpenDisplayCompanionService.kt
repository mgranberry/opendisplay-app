package org.opendisplay.opendisplay_studio

import android.companion.AssociationInfo
import android.companion.CompanionDeviceService
import android.os.Build
import androidx.annotation.RequiresApi

/**
 * Android `CompanionDeviceService` (`OD-142`) that receives OS-managed BLE
 * presence callbacks for CDM-associated OpenDisplay tags without app-side
 * BLE scanning or a permanent standby notification.
 *
 * When a previously out-of-range tag returns to BLE range, records durable
 * rescan demand (`OD-146`) and triggers an immediate catch-up flush via
 * [MirrorBackgroundService] (exercising CDM's background-start exemption).
 */
@RequiresApi(Build.VERSION_CODES.S)
class OpenDisplayCompanionService : CompanionDeviceService() {

    override fun onDeviceAppeared(associationInfo: AssociationInfo) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            handleAppeared(associationInfo.deviceMacAddress?.toString())
        }
    }

    @Deprecated("Deprecated in Android API 33")
    override fun onDeviceAppeared(address: String) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            handleAppeared(address)
        }
    }

    override fun onDeviceDisappeared(associationInfo: AssociationInfo) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            handleDisappeared(associationInfo.deviceMacAddress?.toString())
        }
    }

    @Deprecated("Deprecated in Android API 33")
    override fun onDeviceDisappeared(address: String) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            handleDisappeared(address)
        }
    }

    private fun handleDisappeared(rawAddress: String?) {
        val mac = CompanionPresenceTracker.onDisappeared(rawAddress) ?: return
        CompanionObservationTracker.markIndependentlyConfirmed(mac)
        MirrorBackgroundService.syncPersistent(applicationContext)
    }

    private fun handleAppeared(rawAddress: String?) {
        val mac = CompanionPresenceTracker.onAppeared(rawAddress) ?: return
        CompanionObservationTracker.markIndependentlyConfirmed(mac)
        val appCtx = applicationContext
        MirrorBackgroundService.syncPersistent(appCtx)
        if (!MirrorJobScheduler.hasEnabledRules(appCtx)) {
            return
        }
        // Record durable target-appeared demand (`OD-142` + `OD-146`) so Rust
        // clears any out-of-range failure backoff for this MAC and flushes immediately.
        MirrorDemandInbox.recordTargetAppeared(appCtx, mac)
        if (MainActivity.isInForeground) {
            // Wake the attached foreground scheduler immediately after the durable write (`M4`).
            ForegroundWorkBridge.notifyWorkAvailable()
        } else if (!MirrorBackgroundService.triggerImmediate(appCtx)) {
            MirrorJobScheduler.scheduleImmediate(appCtx, force = true)
        }
    }
}
