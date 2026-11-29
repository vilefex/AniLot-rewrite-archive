package org.aateam.anilot

import android.app.Activity
import android.graphics.PixelFormat
import android.media.ImageReader
import android.net.Uri
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.VideoSize
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import java.io.File
import java.nio.ByteBuffer

/**
 * Мост между Rust (src/player/android.rs) и Media3/ExoPlayer.
 * ExoPlayer живёт в главном потоке; Rust читает кэшированное состояние из любого потока.
 * Видео рисуется в Surface от ImageReader (RGBA_8888); кадры копируются в direct ByteBuffer,
 * который Rust забирает через JNI и показывает внутри окна Slint.
 */
class PlayerBridge(private val activity: Activity) {
    private val main = Handler(Looper.getMainLooper())
    private val imageThread = HandlerThread("anilot-frames").apply { start() }
    private val imageHandler = Handler(imageThread.looper)

    private var player: ExoPlayer? = null
    private var reader: ImageReader? = null

    @Volatile private var pos = 0L
    @Volatile private var dur = 0L
    @Volatile private var paused = true
    @Volatile private var buffering = false
    @Volatile private var ended = false
    @Volatile private var err: String? = null

    private val maxW = 1280
    private val maxH = 720
    private val buffers = arrayOf(ByteBuffer.allocateDirect(maxW * maxH * 4), ByteBuffer.allocateDirect(maxW * maxH * 4))
    private val lock = Any()
    private var readIndex = 0
    private var latestIndex = -1
    private var hasNew = false
    private var frameW = 0
    private var frameH = 0
    private var latestW = 0
    private var latestH = 0

    private val ticker = object : Runnable {
        override fun run() {
            player?.let {
                pos = it.currentPosition
                dur = if (it.duration > 0) it.duration else 0
                paused = !it.playWhenReady
            }
            main.postDelayed(this, 50)
        }
    }

    init {
        main.post {
            val p = ExoPlayer.Builder(activity).build()
            p.addListener(object : Player.Listener {
                override fun onPlaybackStateChanged(state: Int) {
                    buffering = state == Player.STATE_BUFFERING
                    ended = state == Player.STATE_ENDED
                }

                override fun onPlayerError(error: PlaybackException) {
                    err = "Ошибка воспроизведения: ${error.errorCodeName}"
                }

                override fun onVideoSizeChanged(size: VideoSize) {
                    if (size.width > 0 && size.height > 0) attachReader(size.width, size.height)
                }
            })
            player = p
            attachReader(maxW, maxH)
            main.post(ticker)
        }
    }

    private fun fit(w: Int, h: Int): Pair<Int, Int> {
        val scale = minOf(maxW.toDouble() / w, maxH.toDouble() / h, 1.0)
        return Pair(((w * scale).toInt() and 1.inv()).coerceAtLeast(2), ((h * scale).toInt() and 1.inv()).coerceAtLeast(2))
    }

    private fun attachReader(videoW: Int, videoH: Int) {
        val (w, h) = fit(videoW, videoH)
        reader?.close()
        val r = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 3)
        r.setOnImageAvailableListener({ rd ->
            val image = rd.acquireLatestImage() ?: return@setOnImageAvailableListener
            try {
                val plane = image.planes[0]
                val rowStride = plane.rowStride
                val src = plane.buffer
                val target: Int
                synchronized(lock) { target = 1 - readIndex }
                val dst = buffers[target]
                dst.clear()
                val row = ByteArray(w * 4)
                for (y in 0 until h) {
                    src.position(y * rowStride)
                    src.get(row, 0, w * 4)
                    dst.put(row)
                }
                dst.rewind()
                synchronized(lock) {
                    latestIndex = target
                    latestW = w
                    latestH = h
                    hasNew = true
                }
            } finally {
                image.close()
            }
        }, imageHandler)
        reader = r
        player?.setVideoSurface(r.surface)
    }

    fun load(url: String, headers: String, startMs: Long) {
        main.post {
            val p = player ?: return@post
            err = null
            ended = false
            val props = HashMap<String, String>()
            var ua = "AniLot"
            for (line in headers.split("\n")) {
                val i = line.indexOf(": ")
                if (i <= 0) continue
                val k = line.substring(0, i)
                val v = line.substring(i + 2)
                if (k.equals("User-Agent", true)) ua = v else props[k] = v
            }
            val http = DefaultHttpDataSource.Factory()
                .setUserAgent(ua)
                .setAllowCrossProtocolRedirects(true)
                .setDefaultRequestProperties(props)
            p.setMediaSource(
                DefaultMediaSourceFactory(http).createMediaSource(
                    MediaItem.fromUri(if (url.startsWith("/")) Uri.fromFile(File(url)) else Uri.parse(url))
                ),
                if (startMs > 0) startMs else 0L
            )
            p.prepare()
            p.playWhenReady = true
        }
    }

    fun play() { main.post { player?.playWhenReady = true } }
    fun pause() { main.post { player?.playWhenReady = false } }
    fun seek(ms: Long) { main.post { player?.seekTo(ms) } }
    fun setRate(rate: Float) { main.post { player?.playbackParameters = PlaybackParameters(rate) } }
    fun setVolume(v: Float) { main.post { player?.volume = v } }
    fun stop() { main.post { player?.stop(); player?.clearMediaItems() } }

    fun positionMs(): Long = pos
    fun durationMs(): Long = dur
    fun isPaused(): Boolean = paused
    fun isBuffering(): Boolean = buffering
    fun isEnded(): Boolean = ended
    fun error(): String? = err

    /** true, если появился новый кадр; после этого Rust читает frameBuffer()/frameWidth()/frameHeight(). */
    fun pollFrame(): Boolean = synchronized(lock) {
        if (!hasNew) return false
        hasNew = false
        readIndex = latestIndex
        frameW = latestW
        frameH = latestH
        true
    }

    fun frameWidth(): Int = frameW
    fun frameHeight(): Int = frameH
    fun frameBuffer(): ByteBuffer = buffers[readIndex]

    fun release() {
        main.post {
            main.removeCallbacks(ticker)
            player?.release()
            player = null
            reader?.close()
            imageThread.quitSafely()
        }
    }
}
