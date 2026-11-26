package com.controid.stream

import android.animation.Animator
import android.animation.AnimatorListenerAdapter
import android.animation.ValueAnimator
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.Point
import android.hardware.input.InputManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.view.animation.DecelerateInterpolator
import kotlin.math.roundToInt

/**
 * Displays a non-interactive hardware-accelerated pointer overlay across the screen when remote
 * pointer events arrive from the PC viewer. Respects Android 12+ obscuring-opacity touch safety.
 */
class PointerOverlayController(context: Context) {

    private val appContext = context.applicationContext
    private val windowManager =
        appContext.getSystemService(Context.WINDOW_SERVICE) as WindowManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val stateLock = Any()
    private val screenSizePoint = Point()

    private var pendingXNorm: Float = 0.5f
    private var pendingYNorm: Float = 0.5f
    private var pendingButtons: Int = 0
    private var pendingRipple: Boolean = false
    private var updateScheduled: Boolean = false

    // Accessed strictly on Main Looper.
    private var pointerView: PointerView? = null
    private var layoutParams: WindowManager.LayoutParams? = null
    private var attached: Boolean = false

    private val applyUpdateRunnable = Runnable {
        val xNorm: Float
        val yNorm: Float
        val buttons: Int
        val triggerRipple: Boolean
        synchronized(stateLock) {
            updateScheduled = false
            xNorm = pendingXNorm
            yNorm = pendingYNorm
            buttons = pendingButtons
            triggerRipple = pendingRipple
            pendingRipple = false
        }
        applyOverlayUpdateOnMain(xNorm, yNorm, buttons, triggerRipple)
    }

    private val autoHideRunnable = Runnable {
        detachOverlayOnMain()
    }

    private val hideRunnable = Runnable {
        detachOverlayOnMain()
    }

    fun isOverlayGranted(): Boolean = Settings.canDrawOverlays(appContext)

    fun onPointerEvent(action: Int, buttons: Int, xNorm: Float, yNorm: Float) {
        if (!isOverlayGranted()) return
        synchronized(stateLock) {
            pendingXNorm = xNorm
            pendingYNorm = yNorm
            pendingButtons = buttons
            if (action == ACTION_BUTTON_DOWN) {
                pendingRipple = true
            }
            if (!updateScheduled) {
                updateScheduled = true
                mainHandler.post(applyUpdateRunnable)
            }
        }
    }

    fun hide() {
        synchronized(stateLock) {
            updateScheduled = false
            pendingRipple = false
        }
        mainHandler.removeCallbacks(applyUpdateRunnable)
        mainHandler.removeCallbacks(autoHideRunnable)
        if (Looper.myLooper() == Looper.getMainLooper()) {
            detachOverlayOnMain()
        } else {
            mainHandler.post(hideRunnable)
        }
    }

    private fun applyOverlayUpdateOnMain(
        xNorm: Float,
        yNorm: Float,
        buttons: Int,
        triggerRipple: Boolean
    ) {
        if (!isOverlayGranted()) {
            detachOverlayOnMain()
            return
        }

        val view = pointerView ?: PointerView(appContext).also { pointerView = it }
        val params = layoutParams ?: createLayoutParams(view.viewSizePx).also { layoutParams = it }
        params.alpha = computeSafeAlpha()

        queryPhysicalScreenSize(screenSizePoint)
        val nx = if (xNorm.isFinite()) xNorm.coerceIn(0f, 1f) else 0f
        val ny = if (yNorm.isFinite()) yNorm.coerceIn(0f, 1f) else 0f
        val screenX = nx * screenSizePoint.x.toFloat()
        val screenY = ny * screenSizePoint.y.toFloat()
        params.x = (screenX - view.tipOffsetPx).roundToInt()
        params.y = (screenY - view.tipOffsetPx).roundToInt()

        view.setPressedState(buttons != 0)
        if (triggerRipple) {
            view.triggerRipple()
        }

        if (!attached) {
            attached = runCatching {
                windowManager.addView(view, params)
                true
            }.getOrDefault(false)
        } else {
            val updated = runCatching {
                windowManager.updateViewLayout(view, params)
                true
            }.getOrDefault(false)
            if (!updated) {
                attached = false
            }
        }

        mainHandler.removeCallbacks(autoHideRunnable)
        mainHandler.postDelayed(autoHideRunnable, AUTO_HIDE_DELAY_MS)
    }

    private fun detachOverlayOnMain() {
        mainHandler.removeCallbacks(autoHideRunnable)
        val view = pointerView ?: run {
            attached = false
            return
        }
        view.cancelEffects()
        if (attached || view.isAttachedToWindow) {
            runCatching { windowManager.removeViewImmediate(view) }
        }
        attached = false
    }

    private fun createLayoutParams(sizePx: Int): WindowManager.LayoutParams {
        return WindowManager.LayoutParams(
            sizePx,
            sizePx,
            WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
            WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
                WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS,
            PixelFormat.TRANSLUCENT
        ).apply {
            gravity = Gravity.TOP or Gravity.START
            alpha = computeSafeAlpha()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
        }
    }

    private fun computeSafeAlpha(): Float {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val maxOpacity = appContext.getSystemService(InputManager::class.java)
                ?.maximumObscuringOpacityForTouch ?: 0.80f
            minOf(0.76f, (maxOpacity - 0.04f).coerceAtLeast(0.5f))
        } else {
            0.95f
        }
    }

    @Suppress("DEPRECATION")
    private fun queryPhysicalScreenSize(out: Point) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = windowManager.currentWindowMetrics.bounds
            if (bounds.width() > 0 && bounds.height() > 0) {
                out.set(bounds.width(), bounds.height())
                return
            }
        } else {
            val display = windowManager.defaultDisplay
            if (display != null) {
                display.getRealSize(out)
                if (out.x > 0 && out.y > 0) {
                    return
                }
            }
        }
        val dm = appContext.resources.displayMetrics
        out.set(dm.widthPixels.coerceAtLeast(1), dm.heightPixels.coerceAtLeast(1))
    }

    private class PointerView(context: Context) : View(context) {
        private val density = context.resources.displayMetrics.density
        val viewSizePx: Int = (OVERLAY_SIZE_DP * density).roundToInt().coerceAtLeast(48)
        val tipOffsetPx: Float = TIP_OFFSET_DP * density

        private var isPressedDown: Boolean = false
        private var rippleActive: Boolean = false
        private var rippleProgress: Float = 0f
        private var rippleAnimator: ValueAnimator? = null

        private val arrowPath = Path().apply {
            moveTo(tipOffsetPx, tipOffsetPx)
            lineTo(tipOffsetPx, tipOffsetPx + 20f * density)
            lineTo(tipOffsetPx + 4.8f * density, tipOffsetPx + 15.6f * density)
            lineTo(tipOffsetPx + 8.2f * density, tipOffsetPx + 22.8f * density)
            lineTo(tipOffsetPx + 10.8f * density, tipOffsetPx + 21.5f * density)
            lineTo(tipOffsetPx + 7.4f * density, tipOffsetPx + 14.4f * density)
            lineTo(tipOffsetPx + 13.8f * density, tipOffsetPx + 14.2f * density)
            close()
        }

        private val outlinePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            color = Color.WHITE
            strokeWidth = 2.6f * density
            strokeJoin = Paint.Join.ROUND
            strokeCap = Paint.Cap.ROUND
        }

        private val fillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.FILL
            color = Color.rgb(18, 22, 30)
        }

        private val pressedHaloPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.FILL
            color = Color.argb(105, 56, 189, 248)
        }

        private val pressedHaloRingPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            color = Color.argb(215, 255, 255, 255)
            strokeWidth = 1.4f * density
        }

        private val ripplePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            style = Paint.Style.STROKE
            color = Color.rgb(56, 189, 248)
            strokeWidth = 2.0f * density
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            setMeasuredDimension(viewSizePx, viewSizePx)
        }

        fun setPressedState(pressed: Boolean) {
            if (isPressedDown != pressed) {
                isPressedDown = pressed
                invalidate()
            }
        }

        fun triggerRipple() {
            rippleAnimator?.cancel()
            rippleActive = true
            rippleProgress = 0f
            rippleAnimator = ValueAnimator.ofFloat(0f, 1f).apply {
                duration = RIPPLE_DURATION_MS
                interpolator = DecelerateInterpolator()
                addUpdateListener { anim ->
                    rippleProgress = anim.animatedValue as Float
                    invalidate()
                }
                addListener(object : AnimatorListenerAdapter() {
                    override fun onAnimationEnd(animation: Animator) {
                        rippleActive = false
                        invalidate()
                    }

                    override fun onAnimationCancel(animation: Animator) {
                        rippleActive = false
                        invalidate()
                    }
                })
                start()
            }
            invalidate()
        }

        fun cancelEffects() {
            rippleAnimator?.cancel()
            rippleAnimator = null
            rippleActive = false
            isPressedDown = false
        }

        override fun onDetachedFromWindow() {
            cancelEffects()
            super.onDetachedFromWindow()
        }

        override fun onDraw(canvas: Canvas) {
            super.onDraw(canvas)
            if (isPressedDown) {
                val haloRadius = 6.5f * density
                canvas.drawCircle(tipOffsetPx, tipOffsetPx, haloRadius, pressedHaloPaint)
                canvas.drawCircle(tipOffsetPx, tipOffsetPx, haloRadius, pressedHaloRingPaint)
            }
            if (rippleActive) {
                val radius = (3.0f + 7.5f * rippleProgress) * density
                ripplePaint.alpha = ((1f - rippleProgress) * 235f).roundToInt().coerceIn(0, 255)
                canvas.drawCircle(tipOffsetPx, tipOffsetPx, radius, ripplePaint)
            }
            canvas.drawPath(arrowPath, outlinePaint)
            canvas.drawPath(arrowPath, fillPaint)
        }
    }

    companion object {
        private const val ACTION_BUTTON_DOWN = 1
        private const val OVERLAY_SIZE_DP = 48f
        private const val TIP_OFFSET_DP = 12f
        private const val AUTO_HIDE_DELAY_MS = 3_500L
        private const val RIPPLE_DURATION_MS = 260L
    }
}
