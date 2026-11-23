package io.github.gabrielesantangelo.plusone

import android.app.AlarmManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.SystemClock
import android.util.Log

/**
 * The service back after Android took it: the process killed (low memory, One
 * UI's deep sleep, the user's swipe in Recents, days of idle), or frozen, or
 * a restart (START_STICKY) that Android refused because a foreground service
 * may not start from the background. An inexact alarm, on the clock that goes
 * on in deep sleep and not waking the tablet for it (ELAPSED_REALTIME: nothing
 * to pay while it sleeps): it comes due while the tablet is carried and woken
 * somewhere else, which is when it matters, and is always set again here.
 * Alarms survive the process, not a reboot (BootReceiver) nor a force-stop.
 */
object Revival {
    const val EVERY = 30 * 60_000L   // ms between checks
    const val SOON = 60_000L         // ms: after the service could not start, or the task was removed
    private const val ACTION = "io.github.gabrielesantangelo.plusone.REVIVE"

    /** What the alarm does when it comes. */
    enum class Do { NOTHING, REARM, START }

    /** Not always ready: nothing, and no alarm after. Running: its networks are looked at again (it may have
     * been frozen). Not running: started. */
    fun decide(alwaysReady: Boolean, running: Boolean): Do = when {
        !alwaysReady -> Do.NOTHING
        running -> Do.REARM
        else -> Do.START
    }

    fun schedule(context: Context, afterMs: Long = EVERY) {
        if (!Options.alwaysReady(context)) return
        try {
            context.getSystemService(AlarmManager::class.java).setAndAllowWhileIdle(
                AlarmManager.ELAPSED_REALTIME, SystemClock.elapsedRealtime() + afterMs, pending(context))
        } catch (e: Exception) {
            Log.w(CompanionService.TAG, "revival not set: $e")
        }
    }

    fun cancel(context: Context) {
        try { context.getSystemService(AlarmManager::class.java).cancel(pending(context)) } catch (e: Exception) { /* none */ }
    }

    private fun pending(context: Context) = PendingIntent.getBroadcast(context, 0,
        Intent(context, RevivalReceiver::class.java).setAction(ACTION),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
}

class RevivalReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val service = CompanionService.instance
        when (Revival.decide(Options.alwaysReady(context), service != null)) {
            Revival.Do.NOTHING -> return
            Revival.Do.REARM -> service?.rearm()
            Revival.Do.START -> try {
                CompanionService.start(context)
            } catch (e: Exception) {  // not allowed from the background (the user did not exempt the app from battery limits)
                Log.w(CompanionService.TAG, "revival: the service did not start: $e")
                Revival.schedule(context, Revival.SOON * 10)
                return
            }
        }
        Revival.schedule(context)
    }
}
