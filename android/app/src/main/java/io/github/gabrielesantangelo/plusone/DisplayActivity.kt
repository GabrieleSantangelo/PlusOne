package io.github.gabrielesantangelo.plusone

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.GestureDetector
import android.view.Gravity
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView

/** The PC's desktop, on the whole screen: the session in progress
 * (DisplaySession.current) decodes into this activity's surface while it
 * is shown. One activity: a new session takes it over (onNewIntent), as its
 * surface stays the same. */
class DisplayActivity : Activity(), SurfaceHolder.Callback {
    private var surface: Surface? = null
    private var session: DisplaySession? = null  // the one decoding into the surface
    // The one this activity shows, kept when the surface goes (before
    // onStop()): what onStop() and onDestroy() may pause or end. Never a
    // newer session's, which a closing activity must leave alone.
    private var mine: DisplaySession? = null
    private lateinit var pathOverlay: PathOverlay
    private lateinit var letterbox: Letterbox
    private var displayAspect = 1.6f  // this screen's, the proportions of a second screen
    // Of a mirror (the PC's own screen): the switch between moving and zooming, and touching.
    private lateinit var modeBar: LinearLayout
    private lateinit var zoomChip: TextView
    private lateinit var touchChip: TextView
    /** The path or transport of the desktop's PC changed: shown over it. */
    private val pathChanged: (io.github.gabrielesantangelo.plusone.link.LinkStatus.Pc?,
                              io.github.gabrielesantangelo.plusone.link.LinkStatus.Pc?) -> Unit = { before, now ->
        val device = mine?.device
        val pc = now ?: before
        if (device != null && pc?.id == device) pathOverlay.changed(before, now)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        instance = this
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        protect(this)
        window.attributes = window.attributes.apply {
            layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
        }
        val view = SurfaceView(this)
        view.setSecure(true)
        view.holder.addCallback(this)
        // The PC's monitor has the screen's proportions, held in landscape;
        // Android 16 lets a large screen's app turn to portrait all the same
        // (and split the screen): then it is letterboxed, not squeezed.
        val mode = display.mode
        val aspect = maxOf(mode.physicalWidth, mode.physicalHeight).toFloat() /
            minOf(mode.physicalWidth, mode.physicalHeight)
        pathOverlay = PathOverlay(this) { mine }
        displayAspect = aspect
        letterbox = Letterbox(this, view, aspect)
        setContentView(FrameLayout(this).apply {
            addView(letterbox)
            addView(pathOverlay, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))
            addView(modeBar(), FrameLayout.LayoutParams(FrameLayout.LayoutParams.WRAP_CONTENT,
                FrameLayout.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM or Gravity.END).apply { setMargins(0, 0, dp(16), dp(16)) })
        })
        configureMirror()
        DisplayInput(view) { session }
        window.insetsController?.apply {
            hide(WindowInsets.Type.systemBars())
            systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
        if (DisplaySession.current == null) finish()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        bind()
        configureMirror()
        showPath()  // another desktop: what it comes by
    }

    override fun onStart() {
        super.onStart()
        Front.started()  // the app is in front: the PC's camera or a new desktop may come up
        mine = DisplaySession.current
        mine?.show(true)
        configureMirror()
        showPath()
        io.github.gabrielesantangelo.plusone.link.LinkStatus.listen(pathChanged)
    }

    /** What the desktop comes by, for a few seconds (PathOverlay): the link's
     * core says (its sessions' paths and transports). The link of before
     * sends it as plain UDP over the network: "UDP · Wi-Fi", which tells it
     * from the link's (an older Plus One on the PC, say). */
    private fun showPath() {
        val device = mine?.device
        if (device != null) {
            val pc = io.github.gabrielesantangelo.plusone.link.LinkStatus.current(device)
            pathOverlay.show(pc?.path, pc?.transport)
        } else {
            pathOverlay.show("lan", "udp")
        }
    }

    override fun onStop() {
        super.onStop()
        io.github.gabrielesantangelo.plusone.link.LinkStatus.unlisten(pathChanged)
        pathOverlay.stop()  // nothing animated or timed while not shown; onStart() shows what is now
        Front.stopped()
        // Another app, the screen off: the PC rests.
        mine?.takeIf { it === DisplaySession.current }?.show(false)
    }

    override fun onDestroy() {
        // Back, or swiped away from Recents: the desktop is no longer wanted
        // here. (Not when it went because the session ended: then mine is
        // over, and DisplaySession.current is another's or nobody's.)
        if (isFinishing) mine?.takeIf { it === DisplaySession.current }?.end()
        if (instance === this) instance = null
        super.onDestroy()
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        surface = holder.surface
        bind()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        session?.detach()
        session = null
        surface = null
    }

    /** The session in progress into the surface, if both are there. */
    private fun bind() {
        val current = DisplaySession.current ?: return finish()
        mine = current
        if (current === session) return
        session?.detach()
        session = null
        val surface = surface ?: return  // surfaceCreated() binds it
        current.attach(surface)
        session = current
        current.show(true)
    }

    private fun dp(value: Int) = Math.round(value * resources.displayMetrics.density)

    /** A mirror's two modes, small over the picture: move and zoom (pinch, drag, double tap), or touch (what is
     * touched goes to the PC, if it lets it); and back to the whole picture. Only for a mirror. */
    private fun modeBar(): LinearLayout {
        fun chip(text: Int, onClick: () -> Unit) = TextView(this).apply {
            setText(text)
            setTextColor(Color.WHITE)
            textSize = 14f
            setPadding(dp(14), dp(8), dp(14), dp(8))
            background = android.graphics.drawable.GradientDrawable().apply { cornerRadius = dp(18).toFloat() }
            setOnClickListener { onClick() }
        }
        zoomChip = chip(R.string.mirror_mode_zoom) { setTouching(false) }
        touchChip = chip(R.string.mirror_mode_touch) { setTouching(true) }
        val fit = chip(R.string.mirror_fit) { letterbox.fit() }
        modeBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(dp(4), dp(4), dp(4), dp(4))
            background = android.graphics.drawable.GradientDrawable().apply {
                setColor(0xB3000000.toInt())
                cornerRadius = dp(24).toFloat()
            }
            addView(zoomChip)
            addView(touchChip)
            addView(fit)
            visibility = View.GONE
        }
        return modeBar
    }

    /** The session now shown: a mirror takes its own proportions and the switch, a second screen this screen's. */
    private fun configureMirror() {
        val current = DisplaySession.current
        val mirror = current?.mirror == true
        letterbox.aspect = displayAspect
        letterbox.begin(current?.takeIf { mirror })
        modeBar.visibility = if (mirror) View.VISIBLE else View.GONE
        touchChip.visibility = if (current?.control == true) View.VISIBLE else View.GONE
        setTouching(false)  // each mirror begins by moving and zooming: a touch would reach the PC
    }

    private fun setTouching(on: Boolean) {
        val current = DisplaySession.current
        val mirror = current?.mirror == true
        val touching = on && current?.control == true
        current?.touching = touching
        letterbox.zoomMode = mirror && !touching
        for ((chip, selected) in listOf(zoomChip to !touching, touchChip to touching)) {
            (chip.background as? android.graphics.drawable.GradientDrawable)?.setColor(
                if (selected) 0x40FFFFFF else Color.TRANSPARENT)
        }
    }

    /** child at aspect (width / height), as large as fits, centred on black. A mirror's picture can be zoomed
     * into and moved (zoomMode: the touches are this view's; else the child's, which sends them to the PC).
     *
     * What the user wants to see (the view: its centre, and how many times the monitor's width it is zoomed in) is
     * not what the pictures show (the stream: the part of the monitor the PC cut and sent, the same). The view
     * moves with the fingers at once, drawn from the pictures that are there; a moment after it settles the PC is
     * asked for that part, and when its first picture is the one being shown (DisplaySession.onRoi) the stream
     * is that part and the picture is sharp, at the same place on the screen. */
    private class Letterbox(context: Context, private val child: View, aspect: Float) : FrameLayout(context) {
        var aspect = aspect
            set(value) {
                if (field != value) { field = value; requestLayout() }
            }
        var zoomMode = false
        private var session: DisplaySession? = null
        // Centres as fractions of the monitor's width and height; zoom: times the monitor's width.
        private var vu = 0.5f
        private var vv = 0.5f
        private var zoom = 1f
        private var su = 0.5f
        private var sv = 0.5f
        private var sz = 1f
        /** How much taller than the pictures the monitor is, in the proportions of the two (the pictures' height
         * of a part is this much more than its width, as fractions of the monitor). */
        private var shape = 1f
        private val handler = Handler(Looper.getMainLooper())
        private var asks = 0
        private val ask = object : Runnable {
            override fun run() {
                val s = session ?: return
                s.sendRoi(vu - 0.5f / zoom, vv - 0.5f * shape / zoom, 1f / zoom)
                // The PC's answer is the stream taking this part: again if it does not (a lost packet).
                if (!settled() && ++asks < ASKS) handler.postDelayed(this, ASK_AGAIN)
            }
        }
        private val scaler = ScaleGestureDetector(context, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: ScaleGestureDetector): Boolean {
                zoomTo(zoom * detector.scaleFactor, detector.focusX, detector.focusY)
                return true
            }
        })
        private val taps = GestureDetector(context, object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent) = true
            override fun onDoubleTap(e: MotionEvent): Boolean {
                if (zoom > 1.05f) fit() else zoomTo(DOUBLE_TAP_ZOOM, e.x, e.y)
                return true
            }
            override fun onScroll(e1: MotionEvent?, e2: MotionEvent, dx: Float, dy: Float): Boolean {
                if (!scaler.isInProgress && child.width > 0) {
                    vu -= dx / (zoom * child.width)
                    vv -= dy * shape / (zoom * child.height)
                    moved()
                }
                return true
            }
        })

        init {
            setBackgroundColor(Color.BLACK)
            addView(child)
        }

        override fun onInterceptTouchEvent(e: MotionEvent) = zoomMode

        override fun onTouchEvent(e: MotionEvent): Boolean {
            if (!zoomMode) return false
            scaler.onTouchEvent(e)
            taps.onTouchEvent(e)
            return true
        }

        /** A session begins (a mirror of the monitor of this proportions, or a second screen: null). */
        fun begin(mirror: DisplaySession?) {
            handler.removeCallbacks(ask)
            session?.onRoi = null
            session = mirror
            vu = 0.5f; vv = 0.5f; zoom = 1f
            su = 0.5f; sv = 0.5f; sz = 1f  // what the PC begins with: the whole monitor, centred in the pictures
            shape = if (mirror?.monitorAspect != null && aspect > 0) mirror.monitorAspect / aspect else 1f
            mirror?.onRoi = { x, y, w, _ -> streamTo(x + w / 2, y + w * shape / 2, 1f / w) }
            apply()
        }

        /** The whole monitor again. */
        fun fit() {
            zoom = 1f; vu = 0.5f; vv = 0.5f
            moved(at = 0L)
        }

        /** The pictures are now of the part whose centre is (u, v), zoomed this much. */
        private fun streamTo(u: Float, v: Float, z: Float) {
            su = u; sv = v; sz = z
            apply()
        }

        private fun settled() = Math.abs(su - vu) < 0.004f && Math.abs(sv - vv) < 0.004f && Math.abs(sz - zoom) < 0.01f * zoom

        /** The picture at this zoom, the point (fx, fy) of this view staying where it is. */
        private fun zoomTo(wanted: Float, fx: Float, fy: Float) {
            if (child.width == 0) return
            val z = wanted.coerceIn(1f, MAX_ZOOM)
            val cx = width / 2f
            val cy = height / 2f
            val uf = vu + (fx - cx) / (zoom * child.width)
            val vf = vv + (fy - cy) * shape / (zoom * child.height)
            vu = uf - (fx - cx) / (z * child.width)
            vv = vf - (fy - cy) * shape / (z * child.height)
            zoom = z
            moved()
        }

        /** The view changed: kept within the monitor, drawn now, the PC asked once it settles. */
        private fun moved(at: Long = ASK_AFTER) {
            val hx = 0.5f / zoom
            val hy = 0.5f * shape / zoom
            vu = if (hx >= 0.5f) 0.5f else vu.coerceIn(hx, 1f - hx)
            vv = if (hy >= 0.5f) 0.5f else vv.coerceIn(hy, 1f - hy)
            apply()
            if (session != null) {
                asks = 0
                handler.removeCallbacks(ask)
                handler.postDelayed(ask, at)
            }
        }

        /** The pictures drawn so that the view's part of the monitor is what is on the screen: scaled by what
         * the view zooms more than the stream, moved so that the view's centre is the screen's. */
        private fun apply() {
            val s = zoom / sz
            child.pivotX = child.width / 2f
            child.pivotY = child.height / 2f
            child.scaleX = s
            child.scaleY = s
            child.translationX = -s * (vu - su) * sz * child.width
            child.translationY = -s * (vv - sv) * sz / shape * child.height
        }

        override fun onDetachedFromWindow() {
            handler.removeCallbacks(ask)
            super.onDetachedFromWindow()
        }

        companion object {
            const val MAX_ZOOM = 6f
            const val DOUBLE_TAP_ZOOM = 2.5f
            const val ASK_AFTER = 120L   // ms after the view settles
            const val ASK_AGAIN = 700L   // ms: the PC did not answer
            const val ASKS = 5
        }

        override fun onMeasure(widthSpec: Int, heightSpec: Int) {
            val width = MeasureSpec.getSize(widthSpec)
            val height = MeasureSpec.getSize(heightSpec)
            val wide = width >= height * aspect
            val w = if (wide) Math.round(height * aspect) else width
            val h = if (wide) height else Math.round(width / aspect)
            child.measure(MeasureSpec.makeMeasureSpec(w, MeasureSpec.EXACTLY),
                MeasureSpec.makeMeasureSpec(h, MeasureSpec.EXACTLY))
            setMeasuredDimension(width, height)
        }

        override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
            val x = (width - child.measuredWidth) / 2
            val y = (height - child.measuredHeight) / 2
            child.layout(x, y, x + child.measuredWidth, y + child.measuredHeight)
            apply()
        }
    }

    companion object {
        // On the main thread only.
        private var instance: DisplayActivity? = null

        /** On the main thread: a session ended. The activity goes, unless a
         * newer session is there to take it over (its startActivity() comes
         * as onNewIntent()). */
        fun ended(session: DisplaySession) {
            val activity = instance ?: return
            if (DisplaySession.current?.takeIf { it !== session } == null) activity.finish()
        }
    }
}
