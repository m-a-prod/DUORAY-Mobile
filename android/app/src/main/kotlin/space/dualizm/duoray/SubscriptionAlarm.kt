package space.dualizm.duoray

import android.app.AlarmManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log

/**
 * AlarmManager wake-up for background subscription refresh (inspired by MaterialXray).
 *
 * Periodic JobScheduler alone is deferred for hours or days under Android Doze and
 * App Standby Buckets (RARE). An exact/allow-while-idle alarm wakes the app at the
 * subscription's next due time and hands the network work off to an expedited JobService.
 */
object SubscriptionAlarm {
    private const val PREFS = "duoray_sub_alarm"
    private const val KEY_NEXT_AT = "next_at_ms"
    private const val ACTION_FIRE = "space.dualizm.duoray.ACTION_SUBSCRIPTION_ALARM"
    private const val MIN_DELAY_MS = 5_000L

    fun canScheduleExact(context: Context): Boolean =
        Build.VERSION.SDK_INT < 31 || context.getSystemService(AlarmManager::class.java)?.canScheduleExactAlarms() == true

    @Synchronized
    fun schedule(context: Context, nextAtMs: Long) {
        val app = context.applicationContext
        val prefs = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val alarm = app.getSystemService(AlarmManager::class.java) ?: return
        val pi = pendingIntent(app)
        if (nextAtMs <= 0L) {
            alarm.cancel(pi)
            prefs.edit().remove(KEY_NEXT_AT).apply()
            SubscriptionJob.cancelNow(app)
            return
        }
        prefs.edit().putLong(KEY_NEXT_AT, nextAtMs).apply()
        val triggerAt = nextAtMs.coerceAtLeast(System.currentTimeMillis() + MIN_DELAY_MS)
        if (Build.VERSION.SDK_INT < 31 || alarm.canScheduleExactAlarms()) {
            try {
                alarm.setExactAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, triggerAt, pi)
                return
            } catch (_: SecurityException) {
                // Permission can be revoked between checking and scheduling.
            }
        }
        runCatching { alarm.setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, triggerAt, pi) }
            .onFailure { Log.w("DUORAY", "Unable to arm subscription alarm", it) }
    }

    /** An alarm is one-shot. Keep a wake-up even if the job is killed,
     * refused by the scheduler, or the activity opens while it runs. A
     * completed refresh replaces this fallback with its actual deadline. */
    @Synchronized
    fun onAlarm(context: Context) {
        val due = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getLong(KEY_NEXT_AT, 0L)
        val now = System.currentTimeMillis()
        if (due <= 0L || due > now) return
        schedule(context, now + 10 * 60_000L)
        SubscriptionJob.enqueueNow(context)
    }

    fun restore(context: Context) {
        val app = context.applicationContext
        val next = runCatching {
            Native.boot(app)
            Native.nextRefreshAtMs()
        }.getOrElse {
            app.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getLong(KEY_NEXT_AT, 0L)
        }
        schedule(app, next)
    }

    private fun pendingIntent(context: Context): PendingIntent = PendingIntent.getBroadcast(
        context,
        5175,
        Intent(context, SubscriptionAlarmReceiver::class.java).setAction(ACTION_FIRE),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )
}

class SubscriptionAlarmReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val pending = goAsync()
        Thread {
            try {
                SubscriptionAlarm.onAlarm(context.applicationContext)
            } catch (e: Throwable) {
                Log.w("DUORAY", "Subscription alarm receiver failed", e)
            } finally {
                pending.finish()
            }
        }.start()
    }
}
