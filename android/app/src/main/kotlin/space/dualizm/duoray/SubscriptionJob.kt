package space.dualizm.duoray

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.util.concurrent.atomic.AtomicInteger

class SubscriptionJob : JobService() {
    private var running: JobParameters? = null

    override fun onStartJob(params: JobParameters): Boolean {
        // Periodic and one-shot jobs check the same subscriptions. A second
        // start must not invalidate the token of a fetch already in flight.
        if (running != null) return false
        val token = generation.incrementAndGet()
        running = params
        Native.subscriptionJobToken(token)
        Thread {
            val success = runCatching {
                Native.boot(this)
                Native.refreshSubscriptions(token)
            }.onFailure { Log.w("DUORAY", "Subscription job failed", it) }.getOrDefault(false)
            Handler(Looper.getMainLooper()).post {
                if (running === params) {
                    running = null
                    jobFinished(params, !success)
                }
            }
        }.start()
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        if (running?.jobId != params.jobId) return false
        running = null
        Native.subscriptionJobToken(generation.incrementAndGet())
        return true
    }

    companion object {
        private const val ID_PERIODIC = 5173
        private const val ID_NOW = 5174
        private val generation = AtomicInteger()

        /** Periodic safety net (15 min), kept alongside AlarmManager wake-ups. */
        fun schedule(context: Context) {
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return
            if (scheduler.getPendingJob(ID_PERIODIC) != null) return
            val job = JobInfo.Builder(ID_PERIODIC, ComponentName(context, SubscriptionJob::class.java))
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                .setPeriodic(15 * 60_000L)
                .setPersisted(true)
                .build()
            scheduler.schedule(job)
        }

        /**
         * Immediate expedited one-shot refresh triggered by AlarmManager (even out of Doze)
         * with exponential backoff on failure.
         */
        fun enqueueNow(context: Context) {
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return
            if (scheduler.getPendingJob(ID_NOW) != null) return
            val component = ComponentName(context, SubscriptionJob::class.java)
            if (Build.VERSION.SDK_INT >= 31) {
                val expedited = runCatching {
                    JobInfo.Builder(ID_NOW, component)
                        .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                        .setExpedited(true)
                        .setBackoffCriteria(5 * 60_000L, JobInfo.BACKOFF_POLICY_EXPONENTIAL)
                        .build()
                }.getOrNull()
                if (expedited != null && runCatching { scheduler.schedule(expedited) }.getOrDefault(JobScheduler.RESULT_FAILURE) == JobScheduler.RESULT_SUCCESS) {
                    return
                }
            }
            val fallback = JobInfo.Builder(ID_NOW, component)
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                .setBackoffCriteria(5 * 60_000L, JobInfo.BACKOFF_POLICY_EXPONENTIAL)
                .build()
            runCatching { scheduler.schedule(fallback) }
        }

        fun cancelNow(context: Context) {
            context.getSystemService(JobScheduler::class.java)?.cancel(ID_NOW)
        }
    }
}
