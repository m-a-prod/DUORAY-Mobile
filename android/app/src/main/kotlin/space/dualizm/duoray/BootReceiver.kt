package space.dualizm.duoray

import android.app.AlarmManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import java.io.File

/**
 * Restores background subscription refresh alarms/jobs after reboot, APK update
 * or exact-alarm permission changes, and recovers the VPN connection if it was
 * running before an app update or when autoconnect is enabled.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        if (action != Intent.ACTION_BOOT_COMPLETED &&
            action != Intent.ACTION_MY_PACKAGE_REPLACED &&
            action != AlarmManager.ACTION_SCHEDULE_EXACT_ALARM_PERMISSION_STATE_CHANGED
        ) {
            return
        }
        val app = context.applicationContext
        val pending = goAsync()
        Thread {
            try {
                Native.boot(app)
                SubscriptionJob.schedule(app)
                SubscriptionAlarm.restore(app)

                if (action == Intent.ACTION_BOOT_COMPLETED || action == Intent.ACTION_MY_PACKAGE_REPLACED) {
                    if (action == Intent.ACTION_MY_PACKAGE_REPLACED) {
                        SubscriptionJob.enqueueNow(app)
                    }
                    val wasRunning = action == Intent.ACTION_MY_PACKAGE_REPLACED &&
                        File(app.filesDir, "run/vpn-active").exists()
                    val canStartVpn = DuorayVpnService.tunnelMode(app) == "proxy" ||
                        DuorayVpnService.needsConsent(app) == null
                    if (canStartVpn) {
                        Native.autoConnectOnBoot(wasRunning)
                    }
                }
            } catch (e: Throwable) {
                Log.w("DUORAY", "BootReceiver failed for $action", e)
            } finally {
                pending.finish()
            }
        }.start()
    }
}
