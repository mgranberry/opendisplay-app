package org.opendisplay.opendisplay_studio

import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

class QuickSendTileService : TileService() {
    companion object {
        const val ACTION_QUICK_SEND = "org.opendisplay.studio.ACTION_QUICK_SEND"
        const val PREFS_NAME = "opendisplay_studio_devices"
        const val KEY_TARGET_NAME = "quick_send_target_name"
        const val KEY_STATE = "quick_send_state"
    }

    override fun onTileAdded() {
        super.onTileAdded()
        refreshTile()
    }

    override fun onStartListening() {
        super.onStartListening()
        refreshTile()
    }

    private fun refreshTile() {
        val tile = qsTile ?: return
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val targetName = prefs.getString(KEY_TARGET_NAME, null)
        val state = prefs.getString(KEY_STATE, "idle") ?: "idle"

        tile.label = "OpenDisplay"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.subtitle = when (state) {
                "uploading" -> "Sending…"
                "permission_denied" -> "Permission needed"
                "no_device" -> "No display"
                else -> targetName ?: "Quick Send"
            }
        }
        tile.state = when (state) {
            "uploading" -> Tile.STATE_ACTIVE
            "no_device", "permission_denied" -> Tile.STATE_INACTIVE
            else -> if (targetName != null) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        }
        tile.updateTile()
    }

    override fun onClick() {
        super.onClick()
        val intent = Intent(this, MainActivity::class.java).apply {
            action = ACTION_QUICK_SEND
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        }
        val launch = Runnable {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                val pi = PendingIntent.getActivity(
                    this,
                    4109,
                    intent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                startActivityAndCollapse(pi)
            } else {
                @Suppress("DEPRECATION")
                startActivityAndCollapse(intent)
            }
        }
        if (isLocked) {
            unlockAndRun(launch)
        } else {
            launch.run()
        }
    }
}
