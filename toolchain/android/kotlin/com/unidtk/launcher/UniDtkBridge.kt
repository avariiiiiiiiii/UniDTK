package com.unidtk.launcher

import android.Manifest
import android.app.Activity
import android.app.WallpaperManager
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ResolveInfo
import android.database.ContentObserver
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.drawable.Drawable
import android.location.Location
import android.location.LocationManager
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.net.VpnService
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.telephony.TelephonyManager
import android.util.Log
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.lang.ref.WeakReference
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONArray
import org.json.JSONObject

/**
 * The single Kotlin-to-Rust door of the Android launcher.
 *
 * Every method is `@JvmStatic`, so the Rust side resolves them with one
 * `FindClass("com/unidtk/launcher/UniDtkBridge")` plus a plain `GetStaticMethodID`/`CallStatic*`
 * pair - no `INSTANCE` field, no per-call object lookup, no `AttachCurrentThread` gymnastics.
 *
 * Every method is defensive: a revoked permission, a vanished package, a dying system service or an
 * unregistered native symbol must degrade into an empty/default answer, never into a crashed home
 * application. Native events are emitted through [notifySystemEvent], which swallows
 * `UnsatisfiedLinkError` so the launcher works before (and without) the Rust callbacks being
 * registered.
 */
object UniDtkBridge {

    private const val TAG = "UniDtkBridge"
    private const val SELF_PACKAGE = "com.unidtk.launcher"
    private const val ACTION_VOLUME_CHANGED = "android.media.VOLUME_CHANGED_ACTION"

    /** Not public API in `android.jar`, but a stable system broadcast since API 23. */
    private const val ACTION_STREAM_MUTE_CHANGED = "android.media.STREAM_MUTE_CHANGED_ACTION"
    private const val ICON_CACHE_LIMIT = 128
    private const val ICON_CACHE_DIR = "app_icons"
    private const val CUSTOM_WALLPAPER_NAME = "custom_wallpaper.png"
    private const val WALLPAPER_MAX_EDGE = 1280

    /** Request codes shared with [UniDtkLauncherActivity.onActivityResult]. */
    const val REQUEST_VPN_CONSENT: Int = 0x5544
    const val REQUEST_WALLPAPER_PICK: Int = 0x5545
    private const val REQUEST_STORAGE_PERMISSION: Int = 0x5546

    @Volatile
    private var appContext: Context? = null

    @Volatile
    private var hostActivity: WeakReference<Activity>? = null

    @Volatile
    private var systemReceiversInstalled: Boolean = false

    @Volatile
    private var pendingVpnConfig: String? = null

    private val appsRevision = AtomicLong(0L)

    private val iconCacheLock = Any()
    private val iconCache = LinkedHashMap<String, ByteArray>(16, 0.75f, true)

    /**
     * Wires the bridge to the process before `RuneView` loads `libunidtk_android.so`, so the Rust
     * startup sees real Android directories (`filesDir`, `cacheDir`, `nativeLibraryDir`, external
     * storage) instead of guesses, and so package/volume events already reach Rust.
     */
    @JvmStatic
    fun init(context: Context, activity: Activity?) {
        val application = context.applicationContext ?: context
        appContext = application
        hostActivity = activity?.let { WeakReference(it) }
        installSystemReceivers(application)
        ensureIconCacheDir(application)
    }

    /** Keeps the host reference alive across activity recreation without leaking the activity. */
    @JvmStatic
    fun attachHost(activity: Activity) {
        hostActivity = WeakReference(activity)
        if (appContext == null) {
            appContext = activity.applicationContext ?: activity
        }
    }

    /** Drops the host reference; the process-level services keep working without an activity. */
    @JvmStatic
    fun detachHost() {
        hostActivity = null
    }

    // ---------------------------------------------------------------- storage layout

    /** `{ "filesDir", "cacheDir", "nativeLibDir", "externalStorageDir" }` for the Rust path root. */
    @JvmStatic
    fun getPathsJson(): String {
        val context = appContext ?: return "{}"
        return try {
            JSONObject()
                .put("filesDir", context.filesDir?.absolutePath ?: "")
                .put("cacheDir", context.cacheDir?.absolutePath ?: "")
                .put("nativeLibDir", context.applicationInfo?.nativeLibraryDir ?: "")
                .put("externalStorageDir", externalStorageDir())
                .toString()
        } catch (_: Throwable) {
            "{}"
        }
    }

    @Suppress("DEPRECATION")
    private fun externalStorageDir(): String {
        return try {
            Environment.getExternalStorageDirectory()?.absolutePath ?: ""
        } catch (_: Throwable) {
            ""
        }
    }

    // ---------------------------------------------------------------- installed apps

    /**
     * Every launchable activity except this launcher, sorted by lowercased label:
     * `[{"name","packageName","activityName","component"}]`.
     */
    @JvmStatic
    fun listAppsJson(): String {
        val context = appContext ?: return "[]"
        return try {
            val manager = context.packageManager
            val intent = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
            @Suppress("DEPRECATION")
            val resolved = manager.queryIntentActivities(intent, 0)
            val entries = ArrayList<Pair<String, JSONObject>>(resolved.size)
            val seen = HashSet<String>(resolved.size)
            for (info in resolved) {
                val activityInfo = info.activityInfo ?: continue
                val packageName = activityInfo.packageName ?: continue
                if (packageName == SELF_PACKAGE) continue
                val activityName = activityInfo.name ?: continue
                val component = "$packageName/$activityName"
                if (!seen.add(component)) continue
                val label = loadLabel(manager, info) ?: packageName
                entries.add(
                    label to JSONObject()
                        .put("name", label)
                        .put("packageName", packageName)
                        .put("activityName", activityName)
                        .put("component", component),
                )
            }
            entries.sortBy { it.first.lowercase() }
            val array = JSONArray()
            for (entry in entries) {
                array.put(entry.second)
            }
            array.toString()
        } catch (_: Throwable) {
            "[]"
        }
    }

    private fun loadLabel(manager: PackageManager, info: ResolveInfo): String? {
        return try {
            val label = info.loadLabel(manager).toString().trim()
            label.ifEmpty { null }
        } catch (_: Throwable) {
            null
        }
    }

    /** Monotonic revision of the installed-app set; Rust re-lists when it changes. */
    @JvmStatic
    fun getAppsRevision(): Long = appsRevision.get()

    /**
     * ARGB icon bytes: `[width:u32 LE][height:u32 LE][RGBA pixels]`, memoized in a 128-entry
     * access-ordered LRU and mirrored into `cacheDir/app_icons` so a cold start does not re-render
     * a hundred adaptive icons.
     */
    @JvmStatic
    fun getAppIconRgba(component: String, sizePx: Int): ByteArray? {
        if (component.isEmpty()) return null
        val context = appContext ?: return null
        val size = sizePx.coerceIn(16, 512)
        val key = "$component@$size"
        synchronized(iconCacheLock) { iconCache[key] }?.let { return it }
        val cached = readDiskIcon(context, key, size)
        if (cached != null) {
            rememberIcon(key, cached)
            return cached
        }
        val rendered = try {
            renderIconRgba(context, component, size)
        } catch (_: SecurityException) {
            null
        } catch (_: Throwable) {
            null
        } ?: return null
        rememberIcon(key, rendered)
        persistIcon(context, key, rendered)
        return rendered
    }

    private fun rememberIcon(key: String, bytes: ByteArray) {
        synchronized(iconCacheLock) {
            iconCache[key] = bytes
            trimIconCache()
        }
    }

    private fun trimIconCache() {
        while (iconCache.size > ICON_CACHE_LIMIT) {
            val iterator = iconCache.entries.iterator()
            if (!iterator.hasNext()) return
            iterator.next()
            iterator.remove()
        }
    }

    private fun ensureIconCacheDir(context: Context): File? {
        return try {
            val dir = File(context.cacheDir, ICON_CACHE_DIR)
            if (dir.isDirectory || dir.mkdirs()) dir else null
        } catch (_: Throwable) {
            null
        }
    }

    private fun diskIconFile(context: Context, key: String): File? {
        val dir = ensureIconCacheDir(context) ?: return null
        return File(dir, "${fnv1a64(key).toULong().toString(16)}-${key.length}.rgba")
    }

    /** Stable 64-bit FNV-1a, so two components never share a cache file in practice. */
    private fun fnv1a64(value: String): Long {
        var hash = -0x340d631b7bdddcdbL
        for (character in value) {
            hash = hash xor character.code.toLong()
            hash *= 0x100000001b3L
        }
        return hash
    }

    private fun readDiskIcon(context: Context, key: String, size: Int): ByteArray? {
        val file = diskIconFile(context, key) ?: return null
        if (!file.isFile) return null
        return try {
            val bytes = file.readBytes()
            if (bytes.size != 8 + size * size * 4) return null
            if (readIntLe(bytes, 0) != size || readIntLe(bytes, 4) != size) return null
            bytes
        } catch (_: Throwable) {
            null
        }
    }

    private fun persistIcon(context: Context, key: String, bytes: ByteArray) {
        val file = diskIconFile(context, key) ?: return
        try {
            FileOutputStream(file).use { out -> out.write(bytes) }
        } catch (_: Throwable) {
            // A full cache partition must not break icon delivery.
        }
    }

    private fun renderIconRgba(context: Context, component: String, size: Int): ByteArray? {
        val drawable = loadAppIconDrawable(context, component) ?: return null
        val bitmap = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        try {
            val canvas = Canvas(bitmap)
            drawable.setBounds(0, 0, size, size)
            drawable.draw(canvas)
            val raw = ByteBuffer.allocate(size * size * 4)
            raw.order(ByteOrder.nativeOrder())
            bitmap.copyPixelsToBuffer(raw)
            val pixels = raw.array()
            val out = ByteArray(8 + pixels.size)
            writeIntLe(out, 0, size)
            writeIntLe(out, 4, size)
            System.arraycopy(pixels, 0, out, 8, pixels.size)
            return out
        } finally {
            bitmap.recycle()
        }
    }

    private fun loadAppIconDrawable(context: Context, component: String): Drawable? {
        val manager = context.packageManager
        val name = ComponentName.unflattenFromString(component)
        if (name != null) {
            try {
                return manager.getActivityIcon(name)
            } catch (_: Throwable) {
                // Fall through to the application icon.
            }
            try {
                return manager.getApplicationIcon(name.packageName)
            } catch (_: Throwable) {
                return null
            }
        }
        return try {
            manager.getApplicationIcon(component)
        } catch (_: Throwable) {
            null
        }
    }

    private fun writeIntLe(target: ByteArray, offset: Int, value: Int) {
        target[offset] = (value and 0xFF).toByte()
        target[offset + 1] = ((value ushr 8) and 0xFF).toByte()
        target[offset + 2] = ((value ushr 16) and 0xFF).toByte()
        target[offset + 3] = ((value ushr 24) and 0xFF).toByte()
    }

    private fun readIntLe(source: ByteArray, offset: Int): Int {
        return (source[offset].toInt() and 0xFF) or
            ((source[offset + 1].toInt() and 0xFF) shl 8) or
            ((source[offset + 2].toInt() and 0xFF) shl 16) or
            ((source[offset + 3].toInt() and 0xFF) shl 24)
    }

    // ---------------------------------------------------------------- app actions

    /** Starts the given `package/activity` component through the real launcher window. */
    @JvmStatic
    fun launchApp(component: String): Boolean {
        if (component.isEmpty()) return false
        val context = appContext ?: return false
        val target = ComponentName.unflattenFromString(component)
        val intent = if (target != null) {
            Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER).setComponent(target)
        } else {
            try {
                context.packageManager.getLaunchIntentForPackage(component)
            } catch (_: Throwable) {
                null
            }
        } ?: return false
        return startIntent(intent)
    }

    @JvmStatic
    fun openAppInfo(pkg: String): Boolean {
        if (pkg.isEmpty()) return false
        val intent = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS)
            .setData(Uri.fromParts("package", pkg, null))
        return startIntent(intent)
    }

    @JvmStatic
    fun uninstallApp(pkg: String): Boolean {
        if (pkg.isEmpty() || pkg == SELF_PACKAGE) return false
        val intent = Intent(Intent.ACTION_DELETE).setData(Uri.fromParts("package", pkg, null))
        return startIntent(intent)
    }

    private fun startIntent(intent: Intent): Boolean {
        val context = appContext ?: return false
        val activity = hostActivity?.get()
        return try {
            if (activity != null) {
                activity.startActivity(intent)
            } else {
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                context.startActivity(intent)
            }
            true
        } catch (_: ActivityNotFoundException) {
            false
        } catch (_: SecurityException) {
            false
        } catch (_: Throwable) {
            false
        }
    }

    // ---------------------------------------------------------------- OTA updates

    /** Version code of this launcher package, or 0 when it cannot be read. */
    @JvmStatic
    fun getAppVersionCode(): Long {
        val context = appContext ?: return 0L
        return try {
            @Suppress("DEPRECATION")
            val info = context.packageManager.getPackageInfo(SELF_PACKAGE, 0)
            if (Build.VERSION.SDK_INT >= 28) {
                info.longVersionCode
            } else {
                @Suppress("DEPRECATION")
                info.versionCode.toLong()
            }
        } catch (_: Throwable) {
            0L
        }
    }

    /**
     * Whether the user granted "Install unknown apps" for this package. Below API 26 there is
     * no such gate, so the answer is `true`; a missing context answers `false` defensively.
     */
    @JvmStatic
    fun canRequestPackageInstalls(): Boolean {
        val context = appContext ?: return false
        return try {
            if (Build.VERSION.SDK_INT >= 26) {
                context.packageManager.canRequestPackageInstalls()
            } else {
                true
            }
        } catch (_: Throwable) {
            false
        }
    }

    /**
     * Installs a staged OTA APK through the system package installer.
     *
     * Returns `"ok"`, `"permission_required"` (the "Install unknown apps" settings page was
     * opened - the user must grant it and press Install again), or `"error:..."`.
     * The path must canonicalize to a regular `.apk` under this app's `filesDir` or `cacheDir`;
     * an arbitrary external path is refused as a security boundary.
     */
    @JvmStatic
    fun installApk(path: String): String {
        val context = appContext ?: return "error:android context unavailable"
        return try {
            val file = File(path).canonicalFile
            if (!file.isFile) return "error:apk not found"
            if (!file.name.endsWith(".apk", ignoreCase = true)) return "error:not an apk file"
            if (!isUnderAppRoot(file, context)) return "error:apk outside app storage"
            if (!canRequestPackageInstalls()) {
                val intent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:$SELF_PACKAGE"),
                ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                startIntent(intent)
                return "permission_required"
            }
            val uri = UniDtkFileProvider.uriFor(file.path)
            val intent = Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK,
                )
            val activity = hostActivity?.get()
            if (activity != null) {
                activity.startActivity(intent)
            } else {
                context.startActivity(intent)
            }
            "ok"
        } catch (error: Throwable) {
            "error:${describe(error)}"
        }
    }

    /** The canonical path lives under this app's `filesDir` or `cacheDir`. */
    private fun isUnderAppRoot(file: File, context: Context): Boolean {
        val target = file.path
        for (dir in arrayOf(context.filesDir, context.cacheDir)) {
            val root = try {
                dir?.canonicalPath.orEmpty()
            } catch (_: Throwable) {
                ""
            }
            if (root.isEmpty()) continue
            if (target == root) return true
            if (target.startsWith("$root/")) return true
        }
        return false
    }

    // ---------------------------------------------------------------- volume

    /** The reading a dead or unfinished bridge answers: an empty, unmuted bar. */
    private const val IDLE_VOLUME_JSON = "{\"level\":0,\"muted\":false}"

    /** The last reading handed to Rust, so an unchanged one never wakes the interface. */
    private val lastVolumeJson = AtomicReference<String?>(null)

    /** `{"level":0..100,"muted":bool}` for `AudioManager.STREAM_MUSIC`. */
    @JvmStatic
    fun getVolumeJson(): String {
        val context = appContext ?: return IDLE_VOLUME_JSON
        return try {
            val manager = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
                ?: return IDLE_VOLUME_JSON
            volumeJson(manager)
        } catch (error: SecurityException) {
            Log.w(TAG, "reading STREAM_MUSIC was refused", error)
            IDLE_VOLUME_JSON
        } catch (error: Throwable) {
            Log.w(TAG, "reading STREAM_MUSIC failed", error)
            IDLE_VOLUME_JSON
        }
    }

    private fun volumeJson(manager: AudioManager): String {
        val max = manager.getStreamMaxVolume(AudioManager.STREAM_MUSIC).coerceAtLeast(1)
        val current = manager.getStreamVolume(AudioManager.STREAM_MUSIC).coerceIn(0, max)
        val level = percentOf(current, max)
        val muted = isMuted(manager, current)
        return JSONObject().put("level", level).put("muted", muted).toString()
    }

    /**
     * `index` → 0..100. Rounded, not truncated, so it inverts [indexFor] on a device whose
     * `STREAM_MUSIC` has 160 fine steps (ColorOS/OnePlus) instead of losing a step per read.
     */
    private fun percentOf(index: Int, max: Int): Int {
        val rounded = (index.toLong() * 100L + max / 2L) / max.toLong()
        return rounded.toInt().coerceIn(0, 100)
    }

    /** 0..100 → a `STREAM_MUSIC` index; rounding, so 90 % of 160 steps is 144, not 143. */
    private fun indexFor(level: Int, max: Int): Int {
        val rounded = (level.toLong() * max.toLong() + 50L) / 100L
        return rounded.toInt().coerceIn(0, max)
    }

    private fun isMuted(manager: AudioManager, current: Int): Boolean {
        return try {
            manager.isStreamMute(AudioManager.STREAM_MUSIC)
        } catch (error: Throwable) {
            Log.w(TAG, "isStreamMute failed; reading an empty stream as the mute state", error)
            current == 0
        }
    }

    /**
     * Writes one `STREAM_MUSIC` index and reports whether the system kept it.
     *
     * `setStreamVolume` needs `android.permission.MODIFY_AUDIO_SETTINGS`: without it Android
     * accepts the call and *silently drops it* — no exception, no index change — so the read-back
     * is the only proof that the write landed. A stream muted by Do Not Disturb can swallow the
     * first attempt as well, so a non-zero index retries once after `ADJUST_UNMUTE`; an unmute the
     * device refuses must never fail the whole write.
     */
    private fun writeStreamIndex(manager: AudioManager, index: Int): Boolean {
        if (applyIndex(manager, index)) return true
        if (index <= 0) return false
        try {
            manager.adjustStreamVolume(AudioManager.STREAM_MUSIC, AudioManager.ADJUST_UNMUTE, 0)
        } catch (error: Throwable) {
            Log.w(TAG, "ADJUST_UNMUTE before raising the media volume failed; retrying anyway", error)
        }
        if (applyIndex(manager, index)) return true
        val actual = try {
            manager.getStreamVolume(AudioManager.STREAM_MUSIC)
        } catch (_: Throwable) {
            -1
        }
        Log.w(
            TAG,
            "STREAM_MUSIC index $index was not applied (device reports $actual): " +
                "Do Not Disturb or a fixed-volume policy is blocking the write",
        )
        return false
    }

    /** One `setStreamVolume` plus its read-back; `false` on a refusal or a silently dropped write. */
    private fun applyIndex(manager: AudioManager, index: Int): Boolean {
        return try {
            manager.setStreamVolume(AudioManager.STREAM_MUSIC, index, 0)
            manager.getStreamVolume(AudioManager.STREAM_MUSIC) == index
        } catch (error: SecurityException) {
            Log.w(
                TAG,
                "setStreamVolume($index) was refused: MODIFY_AUDIO_SETTINGS is missing " +
                    "or an audio policy forbids it",
                error,
            )
            false
        } catch (error: Throwable) {
            Log.w(TAG, "setStreamVolume($index) failed", error)
            false
        }
    }

    @JvmStatic
    fun setVolume(level: Int): Boolean {
        val context = appContext ?: return false
        return try {
            val manager = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return false
            val max = manager.getStreamMaxVolume(AudioManager.STREAM_MUSIC).coerceAtLeast(1)
            // A non-zero index unmutes STREAM_MUSIC on Android by itself, so no separate
            // `ADJUST_UNMUTE` is needed up front — and the one in the retry cannot fail the write.
            writeStreamIndex(manager, indexFor(level.coerceIn(0, 100), max))
        } catch (error: Throwable) {
            Log.w(TAG, "setVolume($level) failed", error)
            false
        }
    }

    @JvmStatic
    fun setMuted(muted: Boolean): Boolean {
        val context = appContext ?: return false
        return try {
            val manager = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager ?: return false
            val direction = if (muted) AudioManager.ADJUST_MUTE else AudioManager.ADJUST_UNMUTE
            try {
                manager.adjustStreamVolume(AudioManager.STREAM_MUSIC, direction, 0)
            } catch (error: SecurityException) {
                Log.w(
                    TAG,
                    "adjustStreamVolume($direction) was refused: MODIFY_AUDIO_SETTINGS is missing " +
                        "or an audio policy forbids it",
                    error,
                )
                return false
            } catch (error: Throwable) {
                Log.w(TAG, "adjustStreamVolume($direction) failed", error)
                return false
            }
            val current = manager.getStreamVolume(AudioManager.STREAM_MUSIC)
            val mutedNow = isMuted(manager, current)
            // Some ROMs mute by dropping the index to 0 instead of setting the mute flag, so both
            // are accepted as "muted" rather than reporting a refusal the device never made.
            val applied = if (muted) mutedNow || current == 0 else !mutedNow
            if (!applied) {
                Log.w(TAG, "STREAM_MUSIC mute=$muted was not applied (mute=$mutedNow, index=$current)")
            }
            applied
        } catch (error: Throwable) {
            Log.w(TAG, "setMuted($muted) failed", error)
            false
        }
    }

    // ---------------------------------------------------------------- network and location

    /** `{"connected":bool,"kind":"wifi"|"cellular"|"ethernet"|"none","name":"..."}`. */
    @JvmStatic
    fun getNetworkJson(): String {
        val context = appContext ?: return offlineNetworkJson()
        return try {
            val manager = context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
                ?: return offlineNetworkJson()
            val network = manager.activeNetwork ?: return offlineNetworkJson()
            val capabilities = manager.getNetworkCapabilities(network) ?: return offlineNetworkJson()
            var kind = transportKind(capabilities)
            if (kind == KIND_NONE && capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) {
                kind = underlyingTransportKind(manager)
            }
            val connected = capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            val interfaceName = try {
                manager.getLinkProperties(network)?.interfaceName.orEmpty()
            } catch (_: Throwable) {
                ""
            }
            val name = when (kind) {
                KIND_WIFI -> wifiName(context).ifEmpty { interfaceName }
                KIND_CELLULAR -> cellularName(context).ifEmpty { interfaceName }
                else -> interfaceName
            }
            JSONObject()
                .put("connected", connected)
                .put("kind", kind)
                .put("name", name)
                .toString()
        } catch (_: SecurityException) {
            offlineNetworkJson()
        } catch (_: Throwable) {
            offlineNetworkJson()
        }
    }

    private const val KIND_WIFI = "wifi"
    private const val KIND_CELLULAR = "cellular"
    private const val KIND_ETHERNET = "ethernet"
    private const val KIND_NONE = "none"

    private fun offlineNetworkJson(): String {
        return JSONObject()
            .put("connected", false)
            .put("kind", KIND_NONE)
            .put("name", "")
            .toString()
    }

    private fun transportKind(capabilities: NetworkCapabilities): String {
        return when {
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> KIND_WIFI
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> KIND_CELLULAR
            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> KIND_ETHERNET
            else -> KIND_NONE
        }
    }

    /**
     * A VPN reports only the VPN transport, so the kind comes from the tunnel's carrier network.
     * `allNetworks` is deprecated for streaming clients, but it is still the only synchronous
     * enumeration the framework offers, which is exactly what a status query needs.
     */
    @Suppress("DEPRECATION")
    private fun underlyingTransportKind(manager: ConnectivityManager): String {
        return try {
            for (network in manager.allNetworks) {
                val capabilities = manager.getNetworkCapabilities(network) ?: continue
                if (!capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) continue
                val kind = transportKind(capabilities)
                if (kind != KIND_NONE) return kind
            }
            KIND_NONE
        } catch (_: Throwable) {
            KIND_NONE
        }
    }

    @Suppress("DEPRECATION")
    private fun wifiName(context: Context): String {
        return try {
            if (context.checkSelfPermission(Manifest.permission.ACCESS_FINE_LOCATION) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                return ""
            }
            val manager = context.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return ""
            val ssid = manager.connectionInfo?.ssid?.trim()?.trim('"').orEmpty()
            if (ssid.isEmpty() || ssid == "<unknown ssid>") "" else ssid
        } catch (_: Throwable) {
            ""
        }
    }

    private fun cellularName(context: Context): String {
        return try {
            val manager = context.getSystemService(Context.TELEPHONY_SERVICE) as? TelephonyManager
                ?: return ""
            manager.networkOperatorName?.trim().orEmpty()
        } catch (_: Throwable) {
            ""
        }
    }

    /** `{"ok":true,"lat":..,"lon":..}` from the last known fix, or `{"ok":false}`. */
    @JvmStatic
    fun getLocationJson(): String {
        val context = appContext ?: return "{\"ok\":false}"
        return try {
            if (context.checkSelfPermission(Manifest.permission.ACCESS_COARSE_LOCATION) !=
                PackageManager.PERMISSION_GRANTED
            ) {
                return "{\"ok\":false}"
            }
            val manager = context.getSystemService(Context.LOCATION_SERVICE) as? LocationManager
                ?: return "{\"ok\":false}"
            val location = lastKnownLocation(manager) ?: return "{\"ok\":false}"
            JSONObject()
                .put("ok", true)
                .put("lat", location.latitude)
                .put("lon", location.longitude)
                .toString()
        } catch (_: SecurityException) {
            "{\"ok\":false}"
        } catch (_: Throwable) {
            "{\"ok\":false}"
        }
    }

    private fun lastKnownLocation(manager: LocationManager): Location? {
        val providers = arrayOf(
            LocationManager.GPS_PROVIDER,
            LocationManager.NETWORK_PROVIDER,
            LocationManager.PASSIVE_PROVIDER,
        )
        for (provider in providers) {
            try {
                val location = manager.getLastKnownLocation(provider)
                if (location != null) return location
            } catch (_: SecurityException) {
                // Provider disabled or permission revoked between the check and the query.
            } catch (_: Throwable) {
                // Ignore a dying provider.
            }
        }
        return null
    }

    // ---------------------------------------------------------------- wallpaper

    private fun customWallpaperFile(context: Context): File = File(context.filesDir, CUSTOM_WALLPAPER_NAME)

    /**
     * The desk wallpaper as PNG bytes: the user's `filesDir/custom_wallpaper.png` first, otherwise
     * the live system wallpaper scaled to at most 1280 px on its long edge.
     */
    @JvmStatic
    fun getWallpaperBytes(): ByteArray? {
        val context = appContext ?: return null
        try {
            val custom = customWallpaperFile(context)
            if (custom.isFile && custom.length() > 0L) {
                val bytes = custom.readBytes()
                if (bytes.isNotEmpty()) return bytes
            }
        } catch (_: Throwable) {
            // Fall through to the system wallpaper.
        }
        return try {
            systemWallpaperPng(context)
        } catch (_: SecurityException) {
            null
        } catch (_: Throwable) {
            null
        }
    }

    @Suppress("DEPRECATION")
    private fun systemWallpaperPng(context: Context): ByteArray? {
        val manager = WallpaperManager.getInstance(context) ?: return null
        val drawable = manager.drawable ?: return null
        val sourceWidth = drawable.intrinsicWidth.coerceAtLeast(1)
        val sourceHeight = drawable.intrinsicHeight.coerceAtLeast(1)
        val scale = WALLPAPER_MAX_EDGE.toFloat() /
            maxOf(sourceWidth, sourceHeight).toFloat()
        val width = (sourceWidth * scale).toInt().coerceAtLeast(1)
        val height = (sourceHeight * scale).toInt().coerceAtLeast(1)
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        try {
            drawable.setBounds(0, 0, width, height)
            drawable.draw(Canvas(bitmap))
            val out = ByteArrayOutputStream()
            if (!bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)) return null
            return out.toByteArray()
        } finally {
            bitmap.recycle()
        }
    }

    /** Opens `ACTION_OPEN_DOCUMENT` restricted to image MIME types on the launcher window. */
    @JvmStatic
    fun pickCustomWallpaper(): Boolean {
        val activity = hostActivity?.get() ?: return false
        return try {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("image/*")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            activity.startActivityForResult(intent, REQUEST_WALLPAPER_PICK)
            true
        } catch (_: ActivityNotFoundException) {
            false
        } catch (_: SecurityException) {
            false
        } catch (_: Throwable) {
            false
        }
    }

    /**
     * Copies the picked image into `filesDir/custom_wallpaper.png` and tells Rust the wallpaper
     * changed. Returns `false` for a cancelled pick or an unreadable stream.
     */
    @JvmStatic
    fun handleWallpaperPickResult(resultCode: Int, data: Intent?): Boolean {
        if (resultCode != Activity.RESULT_OK) return false
        val context = appContext ?: return false
        val uri = data?.data ?: return false
        return try {
            val input = context.contentResolver.openInputStream(uri) ?: return false
            input.use { stream ->
                FileOutputStream(customWallpaperFile(context)).use { out ->
                    stream.copyTo(out)
                }
            }
            onWallpaperChanged()
            true
        } catch (_: SecurityException) {
            false
        } catch (_: Throwable) {
            false
        }
    }

    @JvmStatic
    fun clearCustomWallpaper(): Boolean {
        val context = appContext ?: return false
        return try {
            val file = customWallpaperFile(context)
            val removed = !file.exists() || file.delete()
            if (removed) onWallpaperChanged()
            removed
        } catch (_: Throwable) {
            false
        }
    }

    /** Announces a wallpaper change to Rust; the desk then reloads [getWallpaperBytes]. */
    @JvmStatic
    fun onWallpaperChanged() {
        val context = appContext
        val custom = if (context == null) {
            false
        } else {
            try {
                customWallpaperFile(context).isFile
            } catch (_: Throwable) {
                false
            }
        }
        notifySystemEvent(
            "wallpaper-changed",
            JSONObject().put("custom", custom).toString(),
        )
    }

    // ---------------------------------------------------------------- files

    /** Serves the file through [UniDtkFileProvider] and opens it with the user's own viewer. */
    @JvmStatic
    fun openFileExternal(path: String): Boolean {
        if (path.isEmpty()) return false
        val context = appContext ?: return false
        return try {
            val file = File(path).canonicalFile
            if (!file.isFile) return false
            val uri = UniDtkFileProvider.uriFor(file.absolutePath)
            val intent = Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, UniDtkFileProvider.mimeTypeFor(file))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            val activity = hostActivity?.get()
            if (activity != null) {
                activity.startActivity(intent)
            } else {
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                context.startActivity(intent)
            }
            true
        } catch (_: ActivityNotFoundException) {
            false
        } catch (_: SecurityException) {
            false
        } catch (_: Throwable) {
            false
        }
    }

    @JvmStatic
    fun hasAllFilesAccess(): Boolean {
        val context = appContext ?: return false
        return try {
            if (Build.VERSION.SDK_INT >= 30) {
                Environment.isExternalStorageManager()
            } else {
                context.checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) ==
                    PackageManager.PERMISSION_GRANTED
            }
        } catch (_: Throwable) {
            false
        }
    }

    @JvmStatic
    fun requestAllFilesAccess(): Boolean {
        val context = appContext ?: return false
        if (hasAllFilesAccess()) return true
        if (Build.VERSION.SDK_INT >= 30) {
            val intents = listOf(
                Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
                    .setData(Uri.fromParts("package", context.packageName, null)),
                Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
            )
            for (intent in intents) {
                if (startIntent(intent)) return true
            }
            return false
        }
        val activity = hostActivity?.get() ?: return false
        return try {
            activity.requestPermissions(
                arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE),
                REQUEST_STORAGE_PERMISSION,
            )
            true
        } catch (_: Throwable) {
            false
        }
    }

    // ---------------------------------------------------------------- clipboard

    @JvmStatic
    fun getClipboardText(): String {
        val context = appContext ?: return ""
        return try {
            val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                ?: return ""
            val clip = manager.primaryClip ?: return ""
            if (clip.itemCount <= 0) return ""
            clip.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
        } catch (_: SecurityException) {
            ""
        } catch (_: Throwable) {
            ""
        }
    }

    @JvmStatic
    fun setClipboardText(text: String): Boolean {
        val context = appContext ?: return false
        return try {
            val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
                ?: return false
            manager.setPrimaryClip(ClipData.newPlainText("UniDTK", text))
            true
        } catch (_: SecurityException) {
            false
        } catch (_: Throwable) {
            false
        }
    }

    // ---------------------------------------------------------------- VPN

    /**
     * `"ok"` when the tunnel is being established, `"consent_required"` when the system dialog was
     * launched (the service starts from [onVpnConsentResult]), or `"error:..."`.
     */
    @JvmStatic
    fun startVpn(configJson: String): String {
        val context = appContext ?: return "error:bridge not initialized"
        return try {
            val consent = VpnService.prepare(context)
            if (consent != null) {
                val activity = hostActivity?.get() ?: return "error:no host activity for VPN consent"
                pendingVpnConfig = configJson
                activity.startActivityForResult(consent, REQUEST_VPN_CONSENT)
                "consent_required"
            } else {
                UniDtkVpnService.start(context, configJson)
                "ok"
            }
        } catch (error: Throwable) {
            pendingVpnConfig = null
            "error:${describe(error)}"
        }
    }

    /** Called by [UniDtkLauncherActivity] once the `VpnService.prepare` dialog returns. */
    @JvmStatic
    fun onVpnConsentResult(resultCode: Int): Boolean {
        val config = pendingVpnConfig
        pendingVpnConfig = null
        val context = appContext ?: return false
        if (resultCode != Activity.RESULT_OK) {
            notifySystemEvent("vpn-state", JSONObject().put("running", false).toString())
            return false
        }
        if (config == null) return false
        return try {
            UniDtkVpnService.start(context, config)
            true
        } catch (error: Throwable) {
            Log.w(TAG, "VPN start after consent failed", error)
            false
        }
    }

    @JvmStatic
    fun stopVpn(): String {
        val context = appContext ?: return "error:bridge not initialized"
        return try {
            UniDtkVpnService.stop(context)
            "ok"
        } catch (error: Throwable) {
            "error:${describe(error)}"
        }
    }

    @JvmStatic
    fun isVpnRunning(): Boolean = UniDtkVpnService.isRunning()

    // ---------------------------------------------------------------- media session

    @JvmStatic
    fun updateMediaPlayback(
        title: String,
        artist: String,
        playing: Boolean,
        durationMs: Long,
        positionMs: Long,
    ) {
        val context = appContext ?: return
        try {
            UniDtkMediaService.update(context, title, artist, playing, durationMs, positionMs)
        } catch (error: Throwable) {
            Log.w(TAG, "media notification update failed", error)
        }
    }

    @JvmStatic
    fun stopMediaService() {
        val context = appContext ?: return
        try {
            UniDtkMediaService.stop(context)
        } catch (error: Throwable) {
            Log.w(TAG, "media service stop failed", error)
        }
    }

    // ---------------------------------------------------------------- system events

    /** The Home button was pressed while this launcher was already the foreground home. */
    @JvmStatic
    fun onHomePressed() {
        notifySystemEvent("home-pressed", "{}")
    }

    /** Emits one event to Rust, tolerating a native library that registered no callbacks yet. */
    @JvmStatic
    fun notifySystemEvent(event: String, payloadJson: String) {
        try {
            nativeOnSystemEvent(event, payloadJson)
        } catch (_: UnsatisfiedLinkError) {
            // Rust has not registered its natives yet (or the library is not loaded).
        } catch (_: Throwable) {
            // A native failure must never take the launcher down.
        }
    }

    /**
     * Implemented in Rust (`RegisterNatives` on `com/unidtk/launcher/UniDtkBridge`, name
     * `nativeOnSystemEvent`, signature `(Ljava/lang/String;Ljava/lang/String;)V`) and generated by
     * Kotlin as `public static final native`, so no `INSTANCE` lookup is involved.
     */
    @JvmStatic
    external fun nativeOnSystemEvent(event: String, payloadJson: String)

    // ---------------------------------------------------------------- receivers

    private val appsReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            appsRevision.incrementAndGet()
            notifySystemEvent("apps-changed", "{}")
        }
    }

    private val volumeReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            notifyVolumeChanged()
        }
    }

    /**
     * `Settings.System` churn as a rock-solid backup: every stream-volume write lands in
     * `Settings.System` before the audio service broadcasts it, and ColorOS on Android 16 both
     * drops `VOLUME_CHANGED_ACTION` for a third-party launcher and renames the mute broadcast, so
     * watching the settings table is the only signal the ROM cannot withhold.
     */
    private val volumeSettingsObserver = object : ContentObserver(Handler(Looper.getMainLooper())) {
        override fun onChange(selfChange: Boolean, uri: Uri?) {
            val name = uri?.lastPathSegment.orEmpty()
            if (name.contains("volume", ignoreCase = true)) {
                notifyVolumeChanged()
            }
        }
    }

    /** Emits `volume-changed` only when the reading really moved, so settings churn stays quiet. */
    private fun notifyVolumeChanged() {
        if (appContext == null) return
        val json = getVolumeJson()
        if (lastVolumeJson.getAndSet(json) == json) return
        notifySystemEvent("volume-changed", json)
    }

    private fun installSystemReceivers(context: Context) {
        if (systemReceiversInstalled) return
        systemReceiversInstalled = true
        val appsFilter = IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED)
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_CHANGED)
            addAction(Intent.ACTION_PACKAGE_REPLACED)
            addDataScheme("package")
        }
        registerReceiver(context, appsReceiver, appsFilter)
        val volumeFilter = IntentFilter().apply {
            addAction(ACTION_VOLUME_CHANGED)
            addAction(ACTION_STREAM_MUTE_CHANGED)
        }
        registerReceiver(context, volumeReceiver, volumeFilter)
        registerVolumeObserver(context)
    }

    private fun registerVolumeObserver(context: Context) {
        try {
            context.contentResolver.registerContentObserver(
                Settings.System.CONTENT_URI,
                true,
                volumeSettingsObserver,
            )
        } catch (error: Throwable) {
            Log.w(TAG, "settings observer not registered; volume updates fall back to polling", error)
        }
    }

    /**
     * Registers a receiver for system broadcasts.
     *
     * API 33+ makes the export flag mandatory, and `RECEIVER_NOT_EXPORTED` is the wrong one here:
     * `VOLUME_CHANGED_ACTION`, `STREAM_MUTE_CHANGED_ACTION` and the `PACKAGE_*` broadcasts are
     * sent by the platform, not by another app, so Android 13+ silently withholds them from a
     * not-exported receiver. `RECEIVER_EXPORTED` is the documented flag for a system broadcast.
     */
    private fun registerReceiver(context: Context, receiver: BroadcastReceiver, filter: IntentFilter) {
        try {
            if (Build.VERSION.SDK_INT >= 33) {
                context.registerReceiver(receiver, filter, Context.RECEIVER_EXPORTED)
            } else {
                @Suppress("DEPRECATION")
                context.registerReceiver(receiver, filter)
            }
        } catch (error: Throwable) {
            Log.w(TAG, "receiver ${receiver.javaClass.simpleName} not registered", error)
        }
    }

    private fun describe(error: Throwable): String {
        val message = error.message?.trim().orEmpty()
        return if (message.isEmpty()) error.javaClass.simpleName else message
    }
}
