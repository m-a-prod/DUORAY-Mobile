package space.dualizm.duoray

import android.app.AppOpsManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Process
import android.provider.Settings
import java.util.Locale

/**
 * Direct intents into OEM "Autostart / Background launch" settings screens
 * (Xiaomi/HyperOS, Realme/OPPO/OnePlus, Vivo/iQOO, Huawei/Honor, Samsung, ASUS,
 * Tecno/Infinix/Itel, Nokia/HMD), ported from MaterialXray's OemAutostartManager.
 */
object OemAutostart {
    private data class Target(
        val pkg: String,
        val cls: String? = null,
        val action: String? = null,
        val dataUri: String? = null,
        val intExtras: Map<String, Int> = emptyMap(),
    ) {
        fun toIntent(): Intent = Intent(action)
            .setPackage(pkg)
            .apply { cls?.let { component = ComponentName(pkg, it) } }
            .apply { dataUri?.let { data = Uri.parse(it) } }
            .apply { intExtras.forEach { (k, v) -> putExtra(k, v) } }
    }

    private fun isXiaomi(m: String): Boolean = m.matchesOem("xiaomi", "redmi", "poco")

    private fun String.matchesOem(vararg names: String): Boolean {
        val low = lowercase(Locale.ROOT)
        return names.any { low.contains(it) }
    }

    private fun targets(manufacturer: String = Build.MANUFACTURER.orEmpty()): List<Target> = when {
        isXiaomi(manufacturer) -> listOf(
            Target("com.miui.securitycenter", "com.miui.permcenter.autostart.AutoStartManagementActivity"),
        )
        manufacturer.matchesOem("oppo", "realme", "oneplus") -> listOf(
            Target("com.oplus.battery", "com.oplus.startupapp.view.StartupAppListActivity"),
            Target("com.coloros.safecenter", "com.coloros.safecenter.permission.startup.StartupAppListActivity"),
            Target("com.coloros.safecenter", "com.coloros.safecenter.startupapp.StartupAppListActivity"),
            Target("com.oppo.safe", "com.oppo.safe.permission.startup.StartupAppListActivity"),
            Target("com.oneplus.security", "com.oneplus.security.chainlaunch.view.ChainLaunchAppListActivity"),
        )
        manufacturer.matchesOem("vivo", "iqoo") -> listOf(
            Target("com.vivo.permissionmanager", "com.vivo.permissionmanager.activity.BgStartUpManagerActivity"),
            Target("com.iqoo.secure", "com.iqoo.secure.ui.phoneoptimize.AddWhiteListActivity"),
            Target("com.iqoo.secure", "com.iqoo.secure.ui.phoneoptimize.BgStartUpManager"),
        )
        manufacturer.matchesOem("huawei", "honor") -> listOf(
            Target("com.hihonor.systemmanager", "com.hihonor.systemmanager.startupmgr.ui.StartupNormalAppListActivity"),
            Target("com.huawei.systemmanager", "com.huawei.systemmanager.startupmgr.ui.StartupNormalAppListActivity"),
            Target("com.huawei.systemmanager", "com.huawei.systemmanager.appcontrol.activity.StartupAppControlActivity"),
            Target("com.huawei.systemmanager", "com.huawei.systemmanager.optimize.process.ProtectActivity"),
        )
        manufacturer.matchesOem("asus") -> listOf(
            Target("com.asus.mobilemanager", "com.asus.mobilemanager.autostart.AutoStartActivity"),
            Target(
                "com.asus.mobilemanager",
                "com.asus.mobilemanager.entry.FunctionActivity",
                dataUri = "mobilemanager://function/entry/AutoStart",
            ),
        )
        manufacturer.matchesOem("samsung") -> listOf(
            Target(
                pkg = "com.samsung.android.lool",
                action = "com.samsung.android.sm.ACTION_OPEN_CHECKABLE_LISTACTIVITY",
                intExtras = mapOf("activity_type" to 2),
            ),
            Target("com.samsung.android.lool", "com.samsung.android.sm.battery.ui.usage.CheckableAppListActivity"),
            Target("com.samsung.android.lool", "com.samsung.android.sm.ui.battery.BatteryActivity"),
            Target("com.samsung.android.sm", "com.samsung.android.sm.ui.battery.BatteryActivity"),
            Target("com.samsung.android.sm_cn", "com.samsung.android.sm.ui.battery.BatteryActivity"),
        )
        manufacturer.matchesOem("tecno", "infinix", "itel") -> listOf(
            Target("com.transsion.phonemaster", "com.cyin.himgr.autostart.AutoStartActivity"),
            Target("com.transsion.phonemanager", "com.itel.autobootmanager.activity.AutoBootMgrActivity"),
        )
        else -> emptyList()
    }

    fun required(): Boolean = targets().isNotEmpty()

    /**
     * Checks Xiaomi's hidden AppOps OP_AUTO_START (10008). On other restricted
     * OEMs there is no public status API, so returns false to keep the shortcut visible.
     */
    fun granted(context: Context): Boolean {
        if (!required()) return true
        if (!isXiaomi(Build.MANUFACTURER.orEmpty())) return false
        return runCatching {
            val appOps = context.getSystemService(AppOpsManager::class.java) ?: return false
            val method = AppOpsManager::class.java.getMethod(
                "checkOpNoThrow",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                String::class.java,
            )
            val mode = method.invoke(appOps, 10008, Process.myUid(), context.packageName) as? Int
            mode == AppOpsManager.MODE_ALLOWED
        }.getOrDefault(false)
    }

    fun openSettings(context: Context) {
        for (target in targets()) {
            val intent = target.toIntent()
            if (!canLaunch(context, intent)) continue
            if (runCatching { context.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }.isSuccess) {
                return
            }
        }
        runCatching {
            context.startActivity(
                Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:${context.packageName}"))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            )
        }
    }

    private fun canLaunch(context: Context, intent: Intent): Boolean {
        val info = context.packageManager.resolveActivity(intent, 0)?.activityInfo ?: return false
        return info.exported && (
            info.permission == null ||
                context.checkSelfPermission(info.permission) == PackageManager.PERMISSION_GRANTED
            )
    }
}
