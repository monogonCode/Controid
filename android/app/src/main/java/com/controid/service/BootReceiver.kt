package com.controid.service

import android.Manifest
import android.app.ForegroundServiceStartNotAllowedException
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import androidx.core.content.ContextCompat

/**
 * Starts [EcosystemForegroundService] on device boot or package update when Bluetooth
 * connected-device permissions are already granted.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context?, intent: Intent?) {
        if (context == null || intent == null) return
        val action = intent.action ?: return
        if (action != Intent.ACTION_BOOT_COMPLETED && action != Intent.ACTION_MY_PACKAGE_REPLACED) {
            return
        }

        if (!hasConnectedDevicePermissions(context)) {
            Log.i(TAG, "Skipping auto-start on $action: missing Bluetooth permissions")
            return
        }

        val serviceIntent = Intent(context, EcosystemForegroundService::class.java)
        runCatching {
            ContextCompat.startForegroundService(context, serviceIntent)
        }.onFailure { err ->
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                err is ForegroundServiceStartNotAllowedException
            ) {
                Log.w(TAG, "Foreground service start not allowed on $action: ${err.message}")
            } else if (err is SecurityException) {
                Log.w(TAG, "SecurityException starting service on $action: ${err.message}")
            } else {
                Log.w(TAG, "Failed starting service on $action: ${err.message}")
            }
        }
    }

    private fun hasConnectedDevicePermissions(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return true
        val connectGranted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.BLUETOOTH_CONNECT
        ) == PackageManager.PERMISSION_GRANTED
        val advertiseGranted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.BLUETOOTH_ADVERTISE
        ) == PackageManager.PERMISSION_GRANTED
        return connectGranted && advertiseGranted
    }

    companion object {
        private const val TAG = "BootReceiver"
    }
}
