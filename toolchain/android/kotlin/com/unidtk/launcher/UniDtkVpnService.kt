package com.unidtk.launcher

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.util.Log
import org.json.JSONObject

/**
 * The launcher's `VpnService`: it owns the Android side of the tunnel (consent, TUN device,
 * foreground lifetime) and lets Rust own the network engine.
 *
 * The boundary is deliberately thin: Kotlin builds the TUN interface with
 * `Builder.setSession/setMtu/addAddress/addRoute/addDnsServer/addDisallowedApplication`, then hands
 * the raw descriptor to Rust through [nativeStartVpnCore]. Rust `dlopen`s
 * `libunidtk_vpn_core.so` itself, keeps its lifecycle, and calls back into [protectSocket] for every
 * socket that must bypass the tunnel - so there is exactly one JNI bridge, not two, and Kotlin never
 * links against the Go engine.
 *
 * The service keeps running as a lightweight foreground service while connected, because Android
 * 16 tears down unfenced background work even when a TUN device is up. If the platform refuses the
 * foreground promotion (a device that ignores the declared service type), the established tunnel
 * still keeps this bound service alive, so the failure is logged and the tunnel keeps working.
 */
class UniDtkVpnService : VpnService() {

    private var tunInterface: ParcelFileDescriptor? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private var foregroundStarted: Boolean = false
    private var coreStarted: Boolean = false

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val action = intent?.action
        val config = intent?.getStringExtra(EXTRA_CONFIG).orEmpty()
        when (action) {
            ACTION_STOP -> stopTunnel("stop-request")
            ACTION_START -> startTunnel(config)
            else -> Unit
        }
        return START_STICKY
    }

    override fun onRevoke() {
        stopTunnel("revoked")
        super.onRevoke()
    }

    override fun onDestroy() {
        if (coreStarted) {
            coreStarted = false
            try {
                nativeStopVpnCore()
            } catch (_: UnsatisfiedLinkError) {
                // Library torn down first; the tunnel descriptor is closed below anyway.
            } catch (_: Throwable) {
                // Never let teardown throw.
            }
        }
        closeTun()
        running = false
        if (activeInstance === this) {
            activeInstance = null
        }
        super.onDestroy()
    }

    /**
     * Called from Rust for every socket that must leave the device outside the tunnel
     * (`GetMethodID(cls, "protectSocket", "(I)Z")` on the object passed to [nativeStartVpnCore]).
     */
    fun protectSocket(fd: Int): Boolean {
        return try {
            protect(fd)
        } catch (_: Throwable) {
            false
        }
    }

    private fun startTunnel(configJson: String) {
        if (coreStarted) {
            stopTunnel("restart")
        }
        val tun = try {
            buildTun()
        } catch (error: Throwable) {
            Log.w(TAG, "TUN setup failed", error)
            publishState(false, "tun-failed")
            stopSelf()
            return
        }
        if (tun == null) {
            // `establish()` returns null when the VPN consent is missing or was revoked.
            publishState(false, "consent-missing")
            stopSelf()
            return
        }
        tunInterface = tun
        startForegroundSafely()
        val started = try {
            ensureNativeLibrary() && nativeStartVpnCore(configJson, tun.fd, this) == 0
        } catch (_: UnsatisfiedLinkError) {
            false
        } catch (_: Throwable) {
            false
        }
        if (started) {
            coreStarted = true
            publishState(true, "connected")
        } else {
            closeTun()
            stopForegroundSafely()
            publishState(false, "core-failed")
            stopSelf()
        }
    }

    private fun stopTunnel(reason: String) {
        val wasConnected = coreStarted
        if (coreStarted) {
            coreStarted = false
            try {
                ensureNativeLibrary()
                nativeStopVpnCore()
            } catch (_: UnsatisfiedLinkError) {
                // No engine to stop.
            } catch (_: Throwable) {
                // Never let teardown throw.
            }
        }
        closeTun()
        stopForegroundSafely()
        if (wasConnected) {
            publishState(false, reason)
        } else {
            running = false
        }
        stopSelf()
    }

    private fun buildTun(): ParcelFileDescriptor? {
        val builder = Builder()
            .setSession("UniDTK VPN")
            .setMtu(MTU)
            .addAddress(TUN_ADDRESS, TUN_PREFIX)
            .addRoute("0.0.0.0", 0)
            .addDnsServer(TUN_DNS)
            .setBlocking(false)
        try {
            builder.addDisallowedApplication(packageName)
        } catch (_: PackageManager.NameNotFoundException) {
            // Cannot happen for our own package; keep the route table valid regardless.
        } catch (_: Throwable) {
            // Ignore a platform that refuses the exclusion.
        }
        return builder.establish()
    }

    private fun closeTun() {
        val tun = tunInterface ?: return
        tunInterface = null
        try {
            tun.close()
        } catch (_: Throwable) {
            // Already closed.
        }
    }

    private fun publishState(active: Boolean, reason: String) {
        running = active
        try {
            UniDtkBridge.notifySystemEvent(
                "vpn-state",
                JSONObject().put("running", active).put("reason", reason).toString(),
            )
        } catch (_: Throwable) {
            // Events are best effort.
        }
    }

    private fun createNotificationChannel() {
        try {
            val manager = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
                ?: return
            val channel = NotificationChannel(
                CHANNEL_ID,
                "UniDTK VPN",
                NotificationManager.IMPORTANCE_LOW,
            )
            channel.description = "Keeps the UniDTK VPN tunnel connected."
            channel.setShowBadge(false)
            manager.createNotificationChannel(channel)
        } catch (_: Throwable) {
            // Without a channel the foreground notification is skipped, not fatal.
        }
    }

    private fun buildNotification(): Notification {
        val contentIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, UniDtkLauncherActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setContentTitle("UniDTK VPN")
            .setContentText("Tunnel connected")
            .setOngoing(true)
            .setShowWhen(false)
            .setContentIntent(contentIntent)
            .build()
    }

    private fun startForegroundSafely() {
        if (foregroundStarted) return
        try {
            startForeground(NOTIFICATION_ID, buildNotification())
            foregroundStarted = true
        } catch (error: Throwable) {
            Log.w(TAG, "foreground promotion refused; the TUN keeps the service alive", error)
        }
    }

    private fun stopForegroundSafely() {
        if (!foregroundStarted) return
        foregroundStarted = false
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Throwable) {
            // Service already detaching.
        }
    }

    /**
     * Implemented in Rust: takes ownership of `libunidtk_vpn_core.so`, starts the engine against
     * the already-established `tunFd`, and returns `0` on success. `serviceObj` is this service, so
     * Rust can call [protectSocket] for every bypass socket.
     */
    private external fun nativeStartVpnCore(configJson: String, tunFd: Int, serviceObj: Any): Int

    /** Implemented in Rust: stops the engine and releases `libunidtk_vpn_core.so`. */
    private external fun nativeStopVpnCore()

    companion object {
        const val ACTION_START: String = "com.unidtk.launcher.vpn.START"
        const val ACTION_STOP: String = "com.unidtk.launcher.vpn.STOP"
        const val EXTRA_CONFIG: String = "com.unidtk.launcher.vpn.CONFIG"

        private const val TAG = "UniDtkVpnService"
        private const val CHANNEL_ID = "unidtk-vpn"
        private const val NOTIFICATION_ID = 0x5649
        private const val LIB_NAME = "unidtk_android"
        private const val MTU = 1280
        private const val TUN_ADDRESS = "172.19.0.1"
        private const val TUN_PREFIX = 30
        private const val TUN_DNS = "172.19.0.2"

        @Volatile
        private var running: Boolean = false

        @Volatile
        private var nativeLibraryLoaded: Boolean = false

        /** The live service, so start/stop never depend on a background service start. */
        @Volatile
        private var activeInstance: UniDtkVpnService? = null

        /** True while a TUN device is established and the Rust engine owns it. */
        @JvmStatic
        fun isRunning(): Boolean = running

        @JvmStatic
        fun start(context: Context, configJson: String) {
            val live = activeInstance
            if (live != null) {
                // Already alive: reconfigure on its own main thread instead of asking Android to
                // start a background service, which Android 8+ may refuse.
                live.mainHandler.post { live.startTunnel(configJson) }
                return
            }
            val intent = Intent(context, UniDtkVpnService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_CONFIG, configJson)
            if (Build.VERSION.SDK_INT >= 26) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        @JvmStatic
        fun stop(context: Context) {
            val live = activeInstance
            if (live != null) {
                live.mainHandler.post { live.stopTunnel("stop-request") }
                return
            }
            val intent = Intent(context, UniDtkVpnService::class.java).setAction(ACTION_STOP)
            try {
                context.startService(intent)
            } catch (_: IllegalStateException) {
                // Background service starts are forbidden on Android 8+: drop the cached state so
                // the next status query reflects reality instead of a phantom tunnel.
                running = false
            } catch (_: Throwable) {
                running = false
            }
        }

        private fun ensureNativeLibrary(): Boolean {
            if (nativeLibraryLoaded) return true
            return try {
                System.loadLibrary(LIB_NAME)
                nativeLibraryLoaded = true
                true
            } catch (_: UnsatisfiedLinkError) {
                false
            } catch (_: Throwable) {
                false
            }
        }
    }
}
