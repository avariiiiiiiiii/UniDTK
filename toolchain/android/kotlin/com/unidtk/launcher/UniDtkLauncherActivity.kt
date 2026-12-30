package com.unidtk.launcher

import android.content.Intent
import android.graphics.PixelFormat
import android.media.AudioManager
import android.os.Build
import android.os.Bundle
import android.view.WindowManager
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import dev.rune.RuneActivity

/**
 * The UniDTK home application: one edge-to-edge Rune desk, always resumable, never finishable.
 *
 * [dev.rune.RuneActivity] is `open` with `protected runeView`, `protected open onUnhandledBack`,
 * `protected open nativeLibraryName` and `protected open createSplashView`, so subclassing it is the
 * intended extension point - no wrapper activity and no direct [dev.rune.RuneView] plumbing is
 * needed. `RuneActivity` already owns the surface, the IME, insets, dark mode, text scale and locale
 * forwarding; this class only adds launcher semantics.
 *
 * Order matters in [onCreate]: [UniDtkBridge.init] runs *before* `super.onCreate`, because that call
 * constructs `RuneView`, whose constructor is the `System.loadLibrary("unidtk_android")` that runs
 * the Rust startup. The Rust side therefore already sees the real `filesDir`, `cacheDir`,
 * `nativeLibraryDir` and external storage before it touches a single path.
 */
class UniDtkLauncherActivity : RuneActivity() {

    private var homeBackCallback: OnBackInvokedCallback? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        UniDtkBridge.init(applicationContext, this)
        super.onCreate(savedInstanceState)
        volumeControlStream = AudioManager.STREAM_MUSIC
        prepareLauncherWindow()
        registerHomeBackCallback()
    }

    /**
     * A home screen paints over the live wallpaper, so the window must never draw its own
     * background and the surface must carry per-pixel alpha from the first frame. Rust can still
     * flip [dev.rune.RuneView.setSurfaceTranslucent] later; this only fixes the initial format.
     */
    @Suppress("DEPRECATION")
    private fun prepareLauncherWindow() {
        val window = window
        window.setBackgroundDrawableResource(android.R.color.transparent)
        window.addFlags(WindowManager.LayoutParams.FLAG_SHOW_WALLPAPER)
        if (Build.VERSION.SDK_INT < 35) {
            // Android 15+ enforces edge to edge and deprecated the contrast flags; older releases
            // would otherwise paint a scrim behind the transparent status and navigation bars.
            window.isStatusBarContrastEnforced = false
            window.isNavigationBarContrastEnforced = false
        }
        runeView.holder.setFormat(PixelFormat.TRANSLUCENT)
    }

    /**
     * Registers the launcher's own Back callback on Android 13+.
     *
     * `targetSdk = 36` means `enableOnBackInvokedCallback` is on by default, so `onBackPressed`
     * stops being called and an activity without a callback would be finished by the system. Rune
     * registers its own callback at the same priority whenever an overlay or page stack wants Back;
     * being registered earlier, this one simply becomes reachable again the moment Rune releases
     * its callback - and then swallows Back at the root desk.
     */
    private fun registerHomeBackCallback() {
        if (Build.VERSION.SDK_INT < 33) return
        if (homeBackCallback != null) return
        val callback = OnBackInvokedCallback {
            // Rune consumes Back first; at the root desk a home application must never finish
            // itself nor move its task back, so the unconsumed press is dropped.
            runeView.handleBack()
        }
        homeBackCallback = callback
        try {
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                callback,
            )
        } catch (_: Throwable) {
            homeBackCallback = null
        }
    }

    private fun unregisterHomeBackCallback() {
        val callback = homeBackCallback ?: return
        homeBackCallback = null
        if (Build.VERSION.SDK_INT < 33) return
        try {
            onBackInvokedDispatcher.unregisterOnBackInvokedCallback(callback)
        } catch (_: Throwable) {
            // The window dispatcher is already gone.
        }
    }

    /**
     * The window is attached after `onCreate`, so a registration refused there is retried once the
     * dispatcher exists. [registerHomeBackCallback] stays idempotent, so the normal path adds
     * nothing here.
     */
    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        registerHomeBackCallback()
    }

    /**
     * Back that Rune did not consume, on every API level (the `onBackPressed` fallback and the
     * 33+ [OnBackInvokedCallback] path both end here). Deliberately empty: a home application
     * swallows Back instead of finishing or backgrounding the desk.
     */
    protected override fun onUnhandledBack() {
        // Intentionally empty.
    }

    /**
     * Home pressed again while this launcher is already the home application, or the launcher icon
     * tapped from Recents: Rust returns to the root desk instead of letting Android rebuild it.
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        UniDtkBridge.onHomePressed()
    }

    override fun onResume() {
        super.onResume()
        UniDtkBridge.attachHost(this)
    }

    override fun onDestroy() {
        unregisterHomeBackCallback()
        UniDtkBridge.detachHost()
        super.onDestroy()
    }

    @Suppress("DEPRECATION", "OVERRIDE_DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        when (requestCode) {
            UniDtkBridge.REQUEST_VPN_CONSENT -> {
                UniDtkBridge.onVpnConsentResult(resultCode)
                return
            }

            UniDtkBridge.REQUEST_WALLPAPER_PICK -> {
                UniDtkBridge.handleWallpaperPickResult(resultCode, data)
                return
            }

            else -> super.onActivityResult(requestCode, resultCode, data)
        }
    }
}
