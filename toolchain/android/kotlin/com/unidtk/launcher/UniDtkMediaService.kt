package com.unidtk.launcher

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.graphics.drawable.Icon
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import org.json.JSONObject

/**
 * Media notification and hardware transport keys for the launcher's player, built only from the
 * framework `MediaSession` (no AndroidX media compat, no third-party session library).
 *
 * The service holds the session and the `mediaPlayback` foreground notification; every transport
 * action (notification buttons, lock-screen controls, headset play/pause/next/previous) is turned
 * into one `media-control` event for Rust, which owns the actual playback engine. The player's real
 * state is pushed back in through [update], so the notification always matches what is audible.
 */
class UniDtkMediaService : Service() {

    private var session: MediaSession? = null
    private var foregroundStarted: Boolean = false
    private var playing: Boolean = false
    private var title: String = ""
    private var artist: String = ""
    private var durationMs: Long = 0L
    private var positionMs: Long = 0L

    private val controlCallback = object : MediaSession.Callback() {
        override fun onPlay() {
            dispatchControl(CONTROL_PLAY)
        }

        override fun onPause() {
            dispatchControl(CONTROL_PAUSE)
        }

        override fun onSkipToNext() {
            dispatchControl(CONTROL_NEXT)
        }

        override fun onSkipToPrevious() {
            dispatchControl(CONTROL_PREVIOUS)
        }

        override fun onStop() {
            dispatchControl(CONTROL_STOP)
        }

        override fun onSeekTo(pos: Long) {
            dispatchControl("$CONTROL_SEEK$pos")
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        val mediaSession = MediaSession(this, SESSION_TAG)
        mediaSession.setCallback(controlCallback, Handler(Looper.getMainLooper()))
        mediaSession.isActive = true
        session = mediaSession
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // A startForegroundService() start must be fenced within seconds, even for a paused update.
        startForegroundSafely()
        val request = intent
        when (request?.action) {
            ACTION_UPDATE -> {
                title = request.getStringExtra(EXTRA_TITLE).orEmpty()
                artist = request.getStringExtra(EXTRA_ARTIST).orEmpty()
                playing = request.getBooleanExtra(EXTRA_PLAYING, false)
                durationMs = request.getLongExtra(EXTRA_DURATION, 0L)
                positionMs = request.getLongExtra(EXTRA_POSITION, 0L)
                applyState()
            }

            ACTION_CONTROL -> dispatchControl(request.getStringExtra(EXTRA_CONTROL).orEmpty())
            ACTION_STOP -> {
                shutdown()
                return START_NOT_STICKY
            }

            else -> applyState()
        }
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onDestroy() {
        session?.let { mediaSession ->
            session = null
            try {
                mediaSession.isActive = false
                mediaSession.release()
            } catch (_: Throwable) {
                // Already released.
            }
        }
        super.onDestroy()
    }

    private fun applyState() {
        session?.let { mediaSession ->
            try {
                val playbackState = PlaybackState.Builder()
                    .setActions(ACTIONS)
                    .setState(
                        if (playing) PlaybackState.STATE_PLAYING else PlaybackState.STATE_PAUSED,
                        positionMs,
                        1.0f,
                    )
                    .build()
                mediaSession.setPlaybackState(playbackState)
                val metadata = MediaMetadata.Builder()
                    .putString(MediaMetadata.METADATA_KEY_TITLE, title)
                    .putString(MediaMetadata.METADATA_KEY_ARTIST, artist)
                    .putLong(MediaMetadata.METADATA_KEY_DURATION, durationMs)
                    .build()
                mediaSession.setMetadata(metadata)
            } catch (_: Throwable) {
                Log.w(TAG, "media session state update failed")
            }
        }
        showNotification()
    }

    /**
     * While playing, the notification stays a `mediaPlayback` foreground notification; while paused
     * it stays visible but detached, so Android 16 may reclaim the process and the next play resumes
     * the session from scratch.
     */
    private fun showNotification() {
        try {
            val manager = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
            manager?.notify(NOTIFICATION_ID, buildNotification())
        } catch (_: Throwable) {
            Log.w(TAG, "media notification post failed")
        }
        if (!playing) {
            detachForeground()
        }
    }

    private fun buildNotification(): Notification {
        val builder = Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(title.ifEmpty { "UniDTK" })
            .setContentText(artist)
            .setOngoing(playing)
            .setShowWhen(false)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
            .setContentIntent(contentIntent())
            .addAction(
                action(android.R.drawable.ic_media_previous, "Previous", CONTROL_PREVIOUS),
            )
            .addAction(
                if (playing) {
                    action(android.R.drawable.ic_media_pause, "Pause", CONTROL_PAUSE)
                } else {
                    action(android.R.drawable.ic_media_play, "Play", CONTROL_PLAY)
                },
            )
            .addAction(action(android.R.drawable.ic_media_next, "Next", CONTROL_NEXT))
        val style = Notification.MediaStyle().setShowActionsInCompactView(0, 1, 2)
        session?.let { mediaSession ->
            try {
                style.setMediaSession(mediaSession.sessionToken)
            } catch (_: Throwable) {
                // Session already released: keep the notification without session binding.
            }
        }
        builder.setStyle(style)
        return builder.build()
    }

    private fun contentIntent(): PendingIntent {
        val intent = Intent(this, UniDtkLauncherActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        return PendingIntent.getActivity(
            this,
            0,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    private fun action(iconRes: Int, label: String, control: String): Notification.Action {
        val intent = Intent(this, UniDtkMediaService::class.java)
            .setAction(ACTION_CONTROL)
            .putExtra(EXTRA_CONTROL, control)
        val pendingIntent = PendingIntent.getService(
            this,
            controlRequestCode(control),
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Action.Builder(
            Icon.createWithResource(this, iconRes),
            label,
            pendingIntent,
        ).build()
    }

    private fun controlRequestCode(control: String): Int {
        return when (control) {
            CONTROL_PLAY -> 1
            CONTROL_PAUSE -> 2
            CONTROL_NEXT -> 3
            CONTROL_PREVIOUS -> 4
            CONTROL_STOP -> 5
            else -> 6
        }
    }

    private fun dispatchControl(control: String) {
        if (control.isEmpty()) return
        try {
            UniDtkBridge.notifySystemEvent(
                "media-control",
                JSONObject().put("control", control).toString(),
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
                "UniDTK Media",
                NotificationManager.IMPORTANCE_LOW,
            )
            channel.description = "Playback controls for the UniDTK media session."
            channel.setShowBadge(false)
            manager.createNotificationChannel(channel)
        } catch (_: Throwable) {
            // Without a channel the notification is skipped, not fatal.
        }
    }

    private fun startForegroundSafely() {
        if (foregroundStarted) return
        try {
            startForeground(NOTIFICATION_ID, buildNotification())
            foregroundStarted = true
        } catch (error: Throwable) {
            Log.w(TAG, "media foreground promotion refused", error)
        }
    }

    private fun detachForeground() {
        if (!foregroundStarted) return
        foregroundStarted = false
        try {
            stopForeground(STOP_FOREGROUND_DETACH)
        } catch (_: Throwable) {
            // Already detached.
        }
    }

    private fun shutdown() {
        session?.let { mediaSession ->
            session = null
            try {
                mediaSession.isActive = false
                mediaSession.release()
            } catch (_: Throwable) {
                // Already released.
            }
        }
        if (foregroundStarted) {
            foregroundStarted = false
            try {
                stopForeground(STOP_FOREGROUND_REMOVE)
            } catch (_: Throwable) {
                // Already removed.
            }
        }
        stopSelf()
    }

    companion object {
        const val ACTION_UPDATE: String = "com.unidtk.launcher.media.UPDATE"
        const val ACTION_CONTROL: String = "com.unidtk.launcher.media.CONTROL"
        const val ACTION_STOP: String = "com.unidtk.launcher.media.STOP"
        const val EXTRA_TITLE: String = "com.unidtk.launcher.media.TITLE"
        const val EXTRA_ARTIST: String = "com.unidtk.launcher.media.ARTIST"
        const val EXTRA_PLAYING: String = "com.unidtk.launcher.media.PLAYING"
        const val EXTRA_DURATION: String = "com.unidtk.launcher.media.DURATION"
        const val EXTRA_POSITION: String = "com.unidtk.launcher.media.POSITION"
        const val EXTRA_CONTROL: String = "com.unidtk.launcher.media.CONTROL_NAME"

        private const val TAG = "UniDtkMediaService"
        private const val SESSION_TAG = "UniDTK"
        private const val CHANNEL_ID = "unidtk-media"
        private const val NOTIFICATION_ID = 0x564A

        private const val CONTROL_PLAY = "play"
        private const val CONTROL_PAUSE = "pause"
        private const val CONTROL_NEXT = "next"
        private const val CONTROL_PREVIOUS = "previous"
        private const val CONTROL_STOP = "stop"
        private const val CONTROL_SEEK = "seek:"

        private val ACTIONS: Long = (
            PlaybackState.ACTION_PLAY or
                PlaybackState.ACTION_PAUSE or
                PlaybackState.ACTION_PLAY_PAUSE or
                PlaybackState.ACTION_SKIP_TO_NEXT or
                PlaybackState.ACTION_SKIP_TO_PREVIOUS or
                PlaybackState.ACTION_STOP or
                PlaybackState.ACTION_SEEK_TO
            )

        /** Mirrors the player state into the session and the notification. */
        @JvmStatic
        fun update(
            context: Context,
            title: String,
            artist: String,
            playing: Boolean,
            durationMs: Long,
            positionMs: Long,
        ) {
            val intent = Intent(context, UniDtkMediaService::class.java)
                .setAction(ACTION_UPDATE)
                .putExtra(EXTRA_TITLE, title)
                .putExtra(EXTRA_ARTIST, artist)
                .putExtra(EXTRA_PLAYING, playing)
                .putExtra(EXTRA_DURATION, durationMs)
                .putExtra(EXTRA_POSITION, positionMs)
            startService(context, intent)
        }

        /** Tears the session and the notification down. */
        @JvmStatic
        fun stop(context: Context) {
            startService(
                context,
                Intent(context, UniDtkMediaService::class.java).setAction(ACTION_STOP),
            )
        }

        private fun startService(context: Context, intent: Intent) {
            if (Build.VERSION.SDK_INT >= 26) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }
    }
}
