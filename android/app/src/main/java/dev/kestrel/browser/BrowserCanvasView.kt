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
import java.nio.ByteOrder
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Pure-Rust Ultra-Lite rendering surface backed by a SINGLE reusable Direct `ByteBuffer`
 * and SINGLE reusable `Bitmap` at capped DPR (`<= 1.5f`).
 *
 * MEMORY INVARIANTS:
 * - Zero `Bitmap` or `ByteBuffer` allocations at startup, idle, or while in Start / Full-Web mode.
 * - Buffers are allocated lazily ONLY when `renderWithDirectBuffer(...)` executes in Lite mode.
 * - Calling `releaseBuffers()` immediately recycles the `Bitmap` and drops the `DirectByteBuffer`
 *   so switching back to Start Page or Full-Web Mode reclaims 100% of Lite framebuffer memory.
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

    private val bufferLock = Any()
    private val bitmapLock = Any()

    private var directBuffer: ByteBuffer? = null
    private var directBufferWidth: Int = 0
    private var directBufferHeight: Int = 0
    private var renderBitmap: Bitmap? = null

    @Volatile
    private var logicalWidth: Int = 0

    @Volatile
    private var logicalHeight: Int = 0

    @Volatile
    private var physicalWidth: Int = 0

    @Volatile
    private var physicalHeight: Int = 0

    @Volatile
    private var effectiveDpr: Float = min(resources.displayMetrics.density, MAX_LITE_DPR)

    @Volatile
    private var estimatedScrollY: Float = 0f

    private val bitmapPaint = Paint(Paint.FILTER_BITMAP_FLAG or Paint.DITHER_FLAG)
    private val drawMatrix = Matrix()
    private val srcRect = RectF()
    private val dstRect = RectF()

    private val placeholderBgPaint = Paint().apply { color = Color.parseColor("#0B1120") }
    private val placeholderTitlePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#F8FAFC")
        textAlign = Paint.Align.CENTER
    }
    private val placeholderSubPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#94A3B8")
        textAlign = Paint.Align.CENTER
    }
    private val placeholderBadgePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.parseColor("#FBBF24")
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

        // Strictly cap Lite DPR <= 1.5f and physical width <= MAX_LITE_FRAMEBUFFER_WIDTH
        var dpr = min(rawDpr, MAX_LITE_DPR)
        val estPhysW = (logW * dpr).roundToInt()
        if (estPhysW > MAX_LITE_FRAMEBUFFER_WIDTH) {
            dpr = (MAX_LITE_FRAMEBUFFER_WIDTH.toFloat() / logW.toFloat()).coerceIn(0.75f, MAX_LITE_DPR)
        }

        logicalWidth = logW
        logicalHeight = logH
        effectiveDpr = dpr
        physicalWidth = max(1, (logW * dpr).roundToInt())
        physicalHeight = max(1, (logH * dpr).roundToInt())

        clampZoomTranslation()
        interactionListener?.onViewportReady(logW, logH, dpr)
    }

    /**
     * Zero-copy render pipeline: allocates/reuses a SINGLE DirectByteBuffer at capped DPR <= 1.5f,
     * lets Rust write RGBA8888 pixels directly into native memory, and copies into a SINGLE
     * reusable ARGB_8888 Bitmap without holding the UI draw lock during Rust rasterization.
     */
    fun renderWithDirectBuffer(
        renderAction: (directBuffer: ByteBuffer, width: Int, height: Int) -> LiteRenderResult,
    ): LiteRenderResult {
        val targetW = physicalWidth
        val targetH = physicalHeight
        if (targetW <= 0 || targetH <= 0) {
            return LiteRenderResult(ok = false)
        }

        synchronized(bufferLock) {
            val requiredBytes = targetW * targetH * 4
            var buf = directBuffer
            if (buf == null || directBufferWidth != targetW || directBufferHeight != targetH || buf.capacity() < requiredBytes) {
                buf = ByteBuffer.allocateDirect(requiredBytes).order(ByteOrder.nativeOrder())
                directBuffer = buf
                directBufferWidth = targetW
                directBufferHeight = targetH
            }
            buf.clear()

            val result = renderAction(buf, targetW, targetH)
            if (!result.ok) {
                return result
            }

            val frameW = if (result.width > 0) result.width else targetW
            val frameH = if (result.height > 0) result.height else targetH
            val frameBytes = frameW * frameH * 4
            if (frameW <= 0 || frameH <= 0 || frameBytes > buf.capacity()) {
                return result.copy(ok = false)
            }

            buf.position(0)
            buf.limit(frameBytes)

            synchronized(bitmapLock) {
                var bmp = renderBitmap
                if (bmp == null || bmp.isRecycled || bmp.width != frameW || bmp.height != frameH) {
                    bmp?.recycle()
                    bmp = Bitmap.createBitmap(frameW, frameH, Bitmap.Config.ARGB_8888)
                    renderBitmap = bmp
                }
                bmp.copyPixelsFromBuffer(buf)
            }

            recordFrameRate()
            postInvalidateOnAnimation()
            return result
        }
    }

    /**
     * Immediately frees the DirectByteBuffer and recycles the single Bitmap.
     * Called whenever switching to Start Page, switching to Full-Web Mode, or on `onTrimMemory`.
     */
    fun releaseBuffers() {
        stopFling()
        synchronized(bufferLock) {
            directBuffer = null
            directBufferWidth = 0
            directBufferHeight = 0
            synchronized(bitmapLock) {
                renderBitmap?.recycle()
                renderBitmap = null
            }
        }
        estimatedScrollY = 0f
        postInvalidate()
    }

    fun resetScrollTracking() {
        estimatedScrollY = 0f
    }

    fun resetZoom() {
        zoomScale = 1.0f
        zoomTranslateX = 0f
        zoomTranslateY = 0f
        invalidate()
    }

    fun isAtScrollTop(): Boolean = estimatedScrollY <= 2f && zoomScale <= 1.01f

    fun getLogicalSize(): Pair<Int, Int> = logicalWidth to logicalHeight

    fun getPhysicalFramebufferSize(): Pair<Int, Int> = physicalWidth to physicalHeight

    fun getEffectiveDpr(): Float = effectiveDpr

    override fun canScrollVertically(direction: Int): Boolean {
        return if (direction < 0) {
            !isAtScrollTop()
        } else {
            true
        }
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_DOWN && !isAtScrollTop()) {
            parent?.requestDisallowInterceptTouchEvent(true)
        }
        val scaleHandled = scaleDetector.onTouchEvent(event)
        val gestureHandled = gestureDetector.onTouchEvent(event)
        return scaleHandled || gestureHandled || super.onTouchEvent(event)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        synchronized(bitmapLock) {
            val bmp = renderBitmap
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
                drawLitePlaceholder(canvas)
            }
        }
    }

    override fun onDetachedFromWindow() {
        releaseBuffers()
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
                estimatedScrollY = (estimatedScrollY + cssDy).coerceAtLeast(0f)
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

    private fun drawLitePlaceholder(canvas: Canvas) {
        val w = width.toFloat()
        val h = height.toFloat()
        val d = resources.displayMetrics.density
        canvas.drawRect(0f, 0f, w, h, placeholderBgPaint)

        placeholderBadgePaint.textSize = 11f * d
        placeholderTitlePaint.textSize = 22f * d
        placeholderSubPaint.textSize = 13f * d

        val cx = w * 0.5f
        val cy = h * 0.45f
        canvas.drawText("KESTREL LITE · PURE RUST", cx, cy - 30f * d, placeholderBadgePaint)
        canvas.drawText("Zero-WebView Reader", cx, cy, placeholderTitlePaint)
        val status = if (KestrelEngine.isNativeLoaded) {
            "Rendering in Rust (DirectByteBuffer, DPR <= 1.5x)..."
        } else {
            "libkestrel_android.so not loaded — switch to Web+Shield"
        }
        canvas.drawText(status, cx, cy + 26f * d, placeholderSubPaint)
    }

    companion object {
        const val MAX_LITE_DPR = 1.5f
        private const val MAX_LITE_FRAMEBUFFER_WIDTH = 720
        private const val MIN_ZOOM = 1.0f
        private const val MAX_ZOOM = 3.5f
        private const val FLING_RANGE = 100_000
    }
}
