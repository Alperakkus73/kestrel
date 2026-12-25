package dev.kestrel.browser

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.RectF
import android.util.AttributeSet
import android.view.Choreographer
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.View
import android.widget.OverScroller
import java.nio.ByteBuffer
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Zero-WebView hardware-accelerated surface view rendering the Kestrel Rust RGBA8888 framebuffer
 * with VSync-locked 60/120fps kinetic scrolling, tap hit-testing, and pinch-to-zoom.
 *
 * Coordinate space mirrors `kestrel_types::Viewport`:
 * - `logicalWidth` / `logicalHeight` are CSS logical pixels passed to Rust (`Viewport`).
 * - `effectiveDpr` is the device pixel ratio (`physical = round(logical * dpr)`).
 * - `onTap(x, y)` and `onScrollDelta(dx, dy)` emit CSS logical pixel coordinates.
 */
class BrowserCanvasView @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0,
) : View(context, attrs, defStyleAttr) {

    interface InteractionListener {
        fun onViewportReady(logicalWidth: Int, logicalHeight: Int, effectiveDpr: Float)
        fun onScrollDelta(deltaX: Float, deltaY: Float)
        fun onTap(x: Float, y: Float)
        fun onFpsUpdated(fps: Int)
    }

    var interactionListener: InteractionListener? = null

    private val frameLock = Any()
    private var frontBitmap: Bitmap? = null
    private var backBitmap: Bitmap? = null

    private var logicalWidth: Int = 0
    private var logicalHeight: Int = 0
    private var physicalWidth: Int = 0
    private var physicalHeight: Int = 0
    private var effectiveDpr: Float = resources.displayMetrics.density

    private val bitmapPaint = Paint(Paint.FILTER_BITMAP_FLAG or Paint.DITHER_FLAG)
    private val drawMatrix = Matrix()
    private val srcRect = RectF()
    private val dstRect = RectF()

    // Fallback placeholder paint (only rendered before first native frame or if .so not bundled)
    private val placeholderBgPaint = Paint().apply { color = Color.parseColor("#0F172A") }
    private val placeholderTitlePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#F8FAFC")
        textAlign = Paint.Align.CENTER
    }
    private val placeholderSubPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#94A3B8")
        textAlign = Paint.Align.CENTER
    }
    private val placeholderBadgePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#38BDF8")
        textAlign = Paint.Align.CENTER
    }

    // Pinch-to-zoom visual transform state
    private var zoomScale: Float = 1.0f
    private var zoomTranslateX: Float = 0f
    private var zoomTranslateY: Float = 0f
    private var isScaling: Boolean = false

    // Kinetic fling state driven by Choreographer VSync
    private val scroller = OverScroller(context)
    private var lastFlingX: Int = 0
    private var lastFlingY: Int = 0
    private var flingActive: Boolean = false

    // Rolling FPS tracker
    private var frameCountWindow: Int = 0
    private var fpsWindowStartNs: Long = 0L

    private val flingCallback = object : Choreographer.FrameCallback {
        override fun doFrame(frameTimeNanos: Long) {
            if (!flingActive) return
            if (scroller.computeScrollOffset()) {
                val curX = scroller.currX
                val curY = scroller.currY
                val dx = (curX - lastFlingX).toFloat()
                val dy = (curY - lastFlingY).toFloat()
                lastFlingX = curX
                lastFlingY = curY
                if (dx != 0f || dy != 0f) {
                    dispatchScrollPixels(dx, dy)
                }
                Choreographer.getInstance().postFrameCallback(this)
            } else {
                flingActive = false
            }
        }
    }

    private val scaleDetector = ScaleGestureDetector(
        context,
        object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScaleBegin(detector: ScaleGestureDetector): Boolean {
                isScaling = true
                stopFling()
                return true
            }

            override fun onScale(detector: ScaleGestureDetector): Boolean {
                val oldScale = zoomScale
                val newScale = (oldScale * detector.scaleFactor).coerceIn(MIN_ZOOM, MAX_ZOOM)
                val ratio = newScale / oldScale
                zoomTranslateX = detector.focusX - (detector.focusX - zoomTranslateX) * ratio
                zoomTranslateY = detector.focusY - (detector.focusY - zoomTranslateY) * ratio
                zoomScale = newScale
                clampZoomTranslation()
                invalidate()
                return true
            }

            override fun onScaleEnd(detector: ScaleGestureDetector) {
                isScaling = false
                if (zoomScale < 1.04f) {
                    resetZoom()
                }
            }
        },
    )

    private val gestureDetector = GestureDetector(
        context,
        object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent): Boolean {
                stopFling()
                return true
            }

            override fun onSingleTapConfirmed(e: MotionEvent): Boolean {
                if (width <= 0 || height <= 0 || logicalWidth <= 0 || logicalHeight <= 0) {
                    return false
                }
                val contentX = (e.x - zoomTranslateX) / zoomScale
                val contentY = (e.y - zoomTranslateY) / zoomScale
                val cssX = (contentX * logicalWidth.toFloat() / width.toFloat())
                    .coerceIn(0f, logicalWidth.toFloat())
                val cssY = (contentY * logicalHeight.toFloat() / height.toFloat())
                    .coerceIn(0f, logicalHeight.toFloat())
                interactionListener?.onTap(cssX, cssY)
                return true
            }

            override fun onDoubleTap(e: MotionEvent): Boolean {
                if (zoomScale > 1.05f) {
                    resetZoom()
                } else {
                    val target = 2.0f
                    zoomTranslateX = e.x - (e.x * target)
                    zoomTranslateY = e.y - (e.y * target)
                    zoomScale = target
                    clampZoomTranslation()
                    invalidate()
                }
                return true
            }

            override fun onScroll(
                e1: MotionEvent?,
                e2: MotionEvent,
                distanceX: Float,
                distanceY: Float,
            ): Boolean {
                if (isScaling) return true
                dispatchScrollPixels(distanceX, distanceY)
                return true
            }

            override fun onFling(
                e1: MotionEvent?,
                e2: MotionEvent,
                velocityX: Float,
                velocityY: Float,
            ): Boolean {
                if (isScaling) return false
                stopFling()
                lastFlingX = 0
                lastFlingY = 0
                scroller.fling(
                    0,
                    0,
                    (-velocityX).roundToInt(),
                    (-velocityY).roundToInt(),
                    -FLING_RANGE,
                    FLING_RANGE,
                    -FLING_RANGE,
                    FLING_RANGE,
                )
                flingActive = true
                Choreographer.getInstance().postFrameCallback(flingCallback)
                return true
            }
        },
    )

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        if (w <= 0 || h <= 0) return

        val rawDpr = resources.displayMetrics.density.coerceIn(0.75f, 4.0f)
        val logW = max(1, (w / rawDpr).roundToInt())
        val logH = max(1, (h / rawDpr).roundToInt())

        // Cap physical raster width at MAX_FRAMEBUFFER_WIDTH for ultra-low RAM on QHD+ screens
        val scaleDown = if (w > MAX_FRAMEBUFFER_WIDTH) {
            MAX_FRAMEBUFFER_WIDTH.toFloat() / w.toFloat()
        } else {
            1.0f
        }
        val dpr = (rawDpr * scaleDown).coerceIn(0.75f, 3.0f)

        logicalWidth = logW
        logicalHeight = logH
        effectiveDpr = dpr
        physicalWidth = max(1, (logW * dpr).roundToInt())
        physicalHeight = max(1, (logH * dpr).roundToInt())

        clampZoomTranslation()
        interactionListener?.onViewportReady(logW, logH, dpr)
    }

    /**
     * Copies a freshly rendered Rust RGBA8888 pixel buffer into the double-buffered back bitmap
     * and atomically swaps it to the screen. Safe to call from the engine background thread.
     */
    fun presentRgbaFrame(width: Int, height: Int, rgba: ByteArray): Boolean {
        val expectedBytes = width * height * 4
        if (width <= 0 || height <= 0 || rgba.size < expectedBytes) {
            return false
        }

        synchronized(frameLock) {
            var target = backBitmap
            if (target == null || target.isRecycled || target.width != width || target.height != height) {
                target?.recycle()
                target = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
                backBitmap = target
            }

            val buffer = ByteBuffer.wrap(rgba, 0, expectedBytes)
            target.copyPixelsFromBuffer(buffer)

            val previousFront = frontBitmap
            frontBitmap = target
            backBitmap = previousFront
        }

        recordFrameRate()
        postInvalidateOnAnimation()
        return true
    }

    fun resetZoom() {
        zoomScale = 1.0f
        zoomTranslateX = 0f
        zoomTranslateY = 0f
        invalidate()
    }

    fun getLogicalSize(): Pair<Int, Int> = logicalWidth to logicalHeight

    fun getPhysicalFramebufferSize(): Pair<Int, Int> = physicalWidth to physicalHeight

    fun getEffectiveDpr(): Float = effectiveDpr

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_DOWN) {
            parent?.requestDisallowInterceptTouchEvent(true)
        }
        val scaleHandled = scaleDetector.onTouchEvent(event)
        val gestureHandled = gestureDetector.onTouchEvent(event)
        return scaleHandled || gestureHandled || super.onTouchEvent(event)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val bmp: Bitmap?
        synchronized(frameLock) {
            bmp = frontBitmap
        }

        if (bmp != null && !bmp.isRecycled && width > 0 && height > 0) {
            srcRect.set(0f, 0f, bmp.width.toFloat(), bmp.height.toFloat())
            dstRect.set(0f, 0f, width.toFloat(), height.toFloat())
            drawMatrix.reset()
            drawMatrix.setRectToRect(srcRect, dstRect, Matrix.ScaleToFit.FILL)
            if (zoomScale > 1.001f) {
                drawMatrix.postScale(zoomScale, zoomScale)
                drawMatrix.postTranslate(zoomTranslateX, zoomTranslateY)
            }
            canvas.drawBitmap(bmp, drawMatrix, bitmapPaint)
        } else {
            drawBootPlaceholder(canvas)
        }
    }

    override fun onDetachedFromWindow() {
        stopFling()
        synchronized(frameLock) {
            frontBitmap?.recycle()
            frontBitmap = null
            backBitmap?.recycle()
            backBitmap = null
        }
        super.onDetachedFromWindow()
    }

    private fun dispatchScrollPixels(dxView: Float, dyView: Float) {
        var remainingDx = dxView
        var remainingDy = dyView

        if (zoomScale > 1.001f && width > 0 && height > 0) {
            val prevTx = zoomTranslateX
            val prevTy = zoomTranslateY
            zoomTranslateX -= dxView
            zoomTranslateY -= dyView
            clampZoomTranslation()
            val consumedX = prevTx - zoomTranslateX
            val consumedY = prevTy - zoomTranslateY
            remainingDx -= consumedX
            remainingDy -= consumedY
            if (consumedX != 0f || consumedY != 0f) {
                invalidate()
            }
        }

        if (width > 0 && height > 0 && logicalWidth > 0 && logicalHeight > 0) {
            val scaleX = logicalWidth.toFloat() / (width.toFloat() * zoomScale)
            val scaleY = logicalHeight.toFloat() / (height.toFloat() * zoomScale)
            val cssDx = remainingDx * scaleX
            val cssDy = remainingDy * scaleY
            if (cssDx != 0f || cssDy != 0f) {
                interactionListener?.onScrollDelta(cssDx, cssDy)
            }
        }
    }

    private fun clampZoomTranslation() {
        if (width <= 0 || height <= 0 || zoomScale <= 1.0f) {
            zoomTranslateX = 0f
            zoomTranslateY = 0f
            return
        }
        val minTx = width * (1f - zoomScale)
        val minTy = height * (1f - zoomScale)
        zoomTranslateX = min(0f, max(minTx, zoomTranslateX))
        zoomTranslateY = min(0f, max(minTy, zoomTranslateY))
    }

    private fun stopFling() {
        if (flingActive) {
            flingActive = false
            Choreographer.getInstance().removeFrameCallback(flingCallback)
        }
        if (!scroller.isFinished) {
            scroller.forceFinished(true)
        }
    }

    private fun recordFrameRate() {
        val now = System.nanoTime()
        if (fpsWindowStartNs == 0L) {
            fpsWindowStartNs = now
            frameCountWindow = 1
            return
        }
        frameCountWindow++
        val elapsedNs = now - fpsWindowStartNs
        if (elapsedNs >= 500_000_000L) {
            val fps = ((frameCountWindow * 1_000_000_000L) / elapsedNs).toInt().coerceIn(1, 240)
            fpsWindowStartNs = now
            frameCountWindow = 0
            post { interactionListener?.onFpsUpdated(fps) }
        }
    }

    private fun drawBootPlaceholder(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val d = resources.displayMetrics.density
        canvas.drawRect(0f, 0f, w, h, placeholderBgPaint)

        placeholderBadgePaint.textSize = 12f * d
        placeholderTitlePaint.textSize = 26f * d
        placeholderSubPaint.textSize = 13f * d

        val cx = w * 0.5f
        val cy = h * 0.44f
        canvas.drawText("PURE-RUST ZERO-WEBVIEW ENGINE", cx, cy - 34f * d, placeholderBadgePaint)
        canvas.drawText("Kestrel Browser", cx, cy, placeholderTitlePaint)
        val status = if (KestrelEngine.isNativeLoaded) {
            "Initializing Rust rendering pipeline..."
        } else {
            "libkestrel_android.so not loaded — run ./build_android.sh"
        }
        canvas.drawText(status, cx, cy + 28f * d, placeholderSubPaint)
    }

    companion object {
        private const val MAX_FRAMEBUFFER_WIDTH = 1080
        private const val MIN_ZOOM = 1.0f
        private const val MAX_ZOOM = 3.5f
        private const val FLING_RANGE = 100_000
    }
}
