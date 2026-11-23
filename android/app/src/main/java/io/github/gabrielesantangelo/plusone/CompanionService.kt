package io.github.gabrielesantangelo.plusone

import android.Manifest
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.IBinder
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import io.github.gabrielesantangelo.plusone.link.ChannelLink
import io.github.gabrielesantangelo.plusone.link.Link
import io.github.gabrielesantangelo.plusone.link.LinkServer
import io.github.gabrielesantangelo.plusone.link.LinkStatus
import io.github.gabrielesantangelo.plusone.link.Debounce
import io.github.gabrielesantangelo.plusone.link.MdnsAnnouncer
import io.github.gabrielesantangelo.plusone.link.Rearm
import io.github.gabrielesantangelo.plusone.link.ThawDetector
import io.github.gabrielesantangelo.plusone.link.TcpListener
import java.io.File
import java.util.concurrent.atomic.AtomicInteger

/**
 * Always ready for the PC: the app's services on the paired PCs' links
 * (link.LinkServer: listeners, announcers, pairing): a PDF to sign (SignHandler),
 * the desktop (DisplayHandler), the speakers (SpeakersHandler), the camera
 * and the microphone (CaptureHandler), the app's update (UpdateHandler). A
 * foreground service (Android shows it as a quiet notification, which says
 * what the PC uses); it does nothing until a PC connects.
 */
class CompanionService : Service(), LinkServer.Host {
    private var server: LinkServer? = null
    /** The link's core (docs/LINK.md), beside the link of before while the
     * features move over: the PCs' plus-one-link connect to it. */
    var link: io.github.gabrielesantangelo.plusone.link.LinkCore? = null
        private set
    private var linkAnnouncer: MdnsAnnouncer? = null
    @Volatile private var networks: io.github.gabrielesantangelo.plusone.link.NetworkWatch? = null
    /** Where the app's own listener takes pairing (LinkServer's), for the advertisement of a tablet with pairing open. */
    @Volatile private var pairingPort = 0

    /** The tablet's address advertised over Bluetooth LE, for the PCs that have no session. */
    @Volatile var ble: io.github.gabrielesantangelo.plusone.link.BleAnnouncer? = null
        private set
    /** Both links' announcers: announced again as their tags change (announce()). */
    private val announcers = java.util.concurrent.CopyOnWriteArrayList<MdnsAnnouncer>()
    private var announced: Pair<Long, Boolean>? = null  // the tags' epoch, pairing open: as last announced
    /** Listening on Bluetooth: started again by the app (Bluetooth allowed since). */
    var bluetooth: BtListener? = null
        private set
    private val pairedChanged = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, _ ->
        link?.setPaired(io.github.gabrielesantangelo.plusone.link.Paired.all(this).keys)
        announce(force = true)
        ble?.refresh()
    }

    /** The announcements again when what they say changed: a quarter of an
     * hour turned (the tags), pairing opened or shut, a PC paired or
     * forgotten (force). Every ANNOUNCE_CHECK, and when told. */
    fun announce(force: Boolean = false) {
        val now = io.github.gabrielesantangelo.plusone.link.Tags.epoch() to Pairing.windowOpen()
        if (!force && now == announced) return
        announced = now
        for (announcer in announcers) announcer.refresh()
        ble?.refresh()  // the quarter of an hour turned, or Bluetooth allowed or on since
    }

    private fun announceCheck() {
        announce()
        // What failed (Android refused the mDNS registration, the advertisement did not start) is asked for
        // again here, not left until the next quarter of an hour.
        for (announcer in announcers) if (announcer.needsRetry) announcer.refresh()
        ble?.takeIf { it.failed }?.refresh()
        // This tick came much later than it should: the tablet slept, or the app was frozen. The networks'
        // callbacks may have been lost meanwhile: everything announced is looked at again.
        if (thaw.tick()) {
            Log.i(TAG, "the service was not running for a while: re-arming")
            rearm()
        }
        handler.postDelayed(::announceCheck, ANNOUNCE_CHECK)
    }

    // -- re-arming ----------------------------------------------------------------------
    /** Everything the PCs find the tablet by, again, as the world is now (a burst of calls is one run, a
     * moment after the last): what the tablet is on, where it listens, its announcements. From the
     * networks' changes (NetworkWatch), Bluetooth on, the app opened, a long sleep (ThawDetector), the
     * revival alarm. */
    fun rearm() {
        rearming.poke()
    }

    private val rearming = Debounce(REARM_DELAY, { task, ms -> handler.postDelayed(task, ms) },
        { task -> handler.removeCallbacks(task) }) { runRearm() }

    /** The user's button: the PC is looked for now, not a moment after the last change. */
    fun searchNow() {
        rearming.stop()
        handler.post { runRearm() }
    }

    private fun runRearm() {
        Rearm(listOf(
            // The sessions' paths looked at now: a dead one (the network before) is found in a moment, not
            // after the core's own timeouts, and the PC is reached for again.
            "search" to { io.github.gabrielesantangelo.plusone.link.LinkStatus.searchFor() },
            "kick" to { link?.kick() },
            // Not listening yet (it failed at the start: nothing could be reached): again.
            "listen" to { link?.let { listenLink(it) } },
            // The addresses on the networks it is on, read, and told to the PCs with a session.
            "addresses" to { networks?.refresh(force = true) },
            "mdns" to { for (announcer in announcers) announcer.refresh() },
            // The advertisement from scratch, for the PCs that have a session by the core's own word.
            "ble" to { ble?.restart(sessionsNow()) },
        )).run()
    }

    private val thaw = ThawDetector(ANNOUNCE_CHECK, SystemClock::elapsedRealtime)

    /** Bluetooth turned on: its advertisements are gone with it, and start again. */
    private val bluetoothChanged = object : android.content.BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.getIntExtra(android.bluetooth.BluetoothAdapter.EXTRA_STATE, -1) == android.bluetooth.BluetoothAdapter.STATE_ON) rearm()
        }
    }

    /** The PCs with a session now (fingerprints), by the core: null if it cannot say. */
    private fun sessionsNow(): Set<String>? = try {
        link?.devices()?.filter { !it.isNull("path") }?.map { it.getString("id") }?.toSet()
    } catch (e: Exception) { null }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
        Notifications.channels(this)
        // The tablet looks for its PC from the start, and says what it finds (the quiet notification, the main screen).
        io.github.gabrielesantangelo.plusone.link.LinkStatus.searchFor()
        io.github.gabrielesantangelo.plusone.link.LinkStatus.listenState(connectionChanged)
        try {
            startForeground(Notifications.SERVICE_ID, Notifications.ready(this),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } catch (e: Exception) {
            // Restarted from the background (START_STICKY) where Android does
            // not allow it: the next time the app opens starts it again.
            Log.w(TAG, "foreground service not allowed now: $e")
            Revival.schedule(this, Revival.SOON)  // not only "the next time the app opens"
            stopSelf()
            return
        }
        // PDFs of jobs this process no longer has (it was ended meanwhile).
        File(cacheDir, "jobs").listFiles()?.forEach { if (it.nameWithoutExtension !in Jobs.ids) it.delete() }
        Updates.clean(cacheDir)
        Jobs.listen(queueChanged)
        queueChanged()  // nor a notification for them
        // One for both links: the room it keeps for PDFs counts uploads on
        // either, and an update comes once whichever it comes on.
        val sign = SignHandler(this)
        val update = UpdateHandler(this)
        server = LinkServer(this,
            handlers = listOf(sign, DisplayHandler(this), SpeakersHandler(this),
                CaptureHandler(this), update),
            host = this,
            // How the PCs reach the app, and learn where: another way is one more here.
            listeners = listOf(TcpListener()),
            announcers = listOf(MdnsAnnouncer(this, pairing = Pairing::windowOpen).also { announcers += it },
                io.github.gabrielesantangelo.plusone.link.PairingPortAnnouncer { pairingPort = it; ble?.refresh() }))
            .also { it.start() }
        startLink(sign, update)
        registerReceiver(bluetoothChanged, android.content.IntentFilter(android.bluetooth.BluetoothAdapter.ACTION_STATE_CHANGED))
        Revival.schedule(this)
        handler.postDelayed(::idleCheck, IDLE_CHECK)
        handler.postDelayed(::announceCheck, ANNOUNCE_CHECK)
    }

    /** The link's core: listening, announced, the paired PCs trusted; "echo"
     * served (every message back: the link measured from the PC). */
    private fun startLink(sign: SignHandler, update: UpdateHandler) {
        val core = try {
            io.github.gabrielesantangelo.plusone.link.LinkCore(deviceName(this),
                io.github.gabrielesantangelo.plusone.link.Identity.certificate,
                io.github.gabrielesantangelo.plusone.link.Identity.privateKey)
        } catch (e: Throwable) {  // UnsatisfiedLinkError among them: the old link goes on alone
            Log.w(TAG, "link: not started: $e")
            return
        }
        link = core
        core.onEvent = { LinkStatus.event(it); ble?.event(it); io.github.gabrielesantangelo.plusone.link.Budgets.event(it) }
        LinkStatus.listen(pathChanged)
        core.setPaired(io.github.gabrielesantangelo.plusone.link.Paired.all(this).keys)
        PcOptions.adoptPaired(this, io.github.gabrielesantangelo.plusone.link.Paired.all(this).keys)
        // A cable plugged in before the service was up, or while it was not.
        (pendingCable ?: getSystemService(android.hardware.usb.UsbManager::class.java).accessoryList
            ?.firstOrNull { it.manufacturer == "Plus One" })?.let { pendingCable = null; openCable(it) }
        getSharedPreferences("paired", MODE_PRIVATE).registerOnSharedPreferenceChangeListener(pairedChanged)
        core.serve("echo") { channel ->
            channel.use {
                val buffer = ByteArray(256 shl 10)
                while (true) {
                    val length = channel.receive(buffer)
                    if (length <= 0) break
                    channel.send(buffer, 0, length)
                }
            }
        }
        // The features moved over so far: their handlers of the link of before.
        LinkFeatures(this, core, listOf(DisplayHandler(this), SpeakersHandler(this), CaptureHandler(this), sign, update, P2pHandler(this),
            ApHandler(this)))
        bluetooth = BtListener(this, core).also { it.start() }
        Thread({
            try {
                // Where the PCs may dial it, told over any session (a cable's too) and, for
                // those with no session, advertised over Bluetooth LE.
                val id = io.github.gabrielesantangelo.plusone.link.Identity.fingerprint(
                    io.github.gabrielesantangelo.plusone.link.Identity.certificate.encoded)
                val announcer = io.github.gabrielesantangelo.plusone.link.BleAnnouncer(this, id,
                    paired = { io.github.gabrielesantangelo.plusone.link.Paired.all(this).keys },
                    pairing = Pairing::windowOpen, name = { deviceName(this) }, pairingPort = { pairingPort })
                ble = announcer
                announcer.connected(sessionsNow().orEmpty())
                // The networks watched whether it listens or not (not yet: rearm() tries again).
                networks = io.github.gabrielesantangelo.plusone.link.NetworkWatch(this, core, { announcer.addresses(it) },
                    onChange = ::rearm).also { it.start() }
                listenLink(core)
            } catch (e: Exception) {
                Log.w(TAG, "link: cannot start: $e")
                handler.post { rearm() }
            }
        }, "link-start").start()
    }

    /** The core's port, once it listens (0 until then). */
    @Volatile private var linkPort = 0

    /** The core listening and announced, once: at the start, and again from rearm() if that failed (a
     * port taken by the process before, say, or an exception: nothing was announced, nothing reachable). */
    @Synchronized
    private fun listenLink(core: io.github.gabrielesantangelo.plusone.link.LinkCore) {
        if (linkPort != 0 || link !== core) return
        try {
            // The same port each time, if free: where the PC reached it
            // last still holds (no mDNS needed, as on eduroam).
            val port = try { core.listen(LINK_PORT) } catch (e: java.io.IOException) { core.listen() }
            val id = io.github.gabrielesantangelo.plusone.link.Identity.fingerprint(
                io.github.gabrielesantangelo.plusone.link.Identity.certificate.encoded)
            val announcer = linkAnnouncer ?: MdnsAnnouncer(this, io.github.gabrielesantangelo.plusone.link.LinkCore.SERVICE_TYPE,
                pairing = Pairing::windowOpen).also { linkAnnouncer = it; announcers += it }
            announcer.announce("tcp", port, id, deviceName(this), appVersion())
            linkPort = port
            ble?.listening(port)
            Log.i(TAG, "link: listening on $port")
        } catch (e: Exception) {
            Log.w(TAG, "link: cannot listen: $e")
        }
    }

    /** The accessory, opened once, to the link's core: it owns it until the
     * cable is out (sessions on it one after the other; Android's accessory
     * opens only once). */
    fun openCable(accessory: android.hardware.usb.UsbAccessory) {
        val core = link ?: return
        val usb = getSystemService(android.hardware.usb.UsbManager::class.java)
        if (!usb.hasPermission(accessory)) return  // the user said no to "open Plus One"
        Thread({
            val fd = try { usb.openAccessory(accessory)?.detachFd() } catch (e: Exception) { null }
            if (fd == null) {
                Log.i(TAG, "link: the cable's accessory did not open (it has its owner already)")
                return@Thread
            }
            try {
                core.accept(fd, "usb")
                Log.i(TAG, "link: the cable is the link's")
            } catch (e: Exception) {
                Log.w(TAG, "link: by cable: $e")
            }
        }, "link-cable").start()
    }

    private var commands = 0

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        lastUse = SystemClock.elapsedRealtime()  // the app was opened, or a job came
        // Started again while it ran (the app opened, the revival alarm, a job): the tablet may be somewhere
        // else than when it last announced itself.
        if (commands++ > 0) rearm()
        return if (Options.alwaysReady(this)) START_STICKY else START_NOT_STICKY
    }

    /** Swiped away from Recents: on some devices that ends the process, whose service Android may not bring
     * back by itself. */
    override fun onTaskRemoved(rootIntent: Intent?) {
        Revival.schedule(this, Revival.SOON)
        super.onTaskRemoved(rootIntent)
    }

    override fun onDestroy() {
        instance = null
        io.github.gabrielesantangelo.plusone.link.LinkStatus.unlistenState(connectionChanged)
        rearming.stop()
        runCatching { unregisterReceiver(bluetoothChanged) }
        // Not left held for a process that goes on (not always ready, stopped when idle).
        runCatching { wifiLock.release() }
        Jobs.unlisten(queueChanged)
        handler.removeCallbacksAndMessages(null)
        server?.stop()
        getSharedPreferences("paired", MODE_PRIVATE).unregisterOnSharedPreferenceChangeListener(pairedChanged)
        linkAnnouncer?.stop()
        networks?.stop()
        ble?.stop()
        bluetooth?.stop()
        link?.close()
        LinkStatus.unlisten(pathChanged)
        // Its PCs with it: the main screen says "Connected" by them.
        LinkStatus.clear()
        super.onDestroy()
    }

    // -- LinkServer.Host ----------------------------------------------------------
    override fun deviceName(): String = deviceName(this)

    override fun appVersion(): Long = Updates.versionCode(this)

    override fun askPairing(pc: String, code: String, from: String, fingerprint: String): Boolean? =
        Pairing.ask(this, pc, code, from, fingerprint)

    override fun pairingWindowUntil(): Long = Pairing.windowUntil

    override fun pairingWithdrawn(code: String) = Pairing.answer(code, false)

    override fun connected(delta: Int) {
        busy.addAndGet(delta)
        lastUse = SystemClock.elapsedRealtime()
    }

    /** The user forgot this PC: what it has open ends now. */
    fun disconnect(fingerprint: String) {
        server?.disconnect(fingerprint)
    }

    // Not always ready: stop once nothing has happened for a while.
    private val handler = android.os.Handler(android.os.Looper.getMainLooper())
    @Volatile private var lastUse = SystemClock.elapsedRealtime()
    private val busy = AtomicInteger()  // PCs connected

    private fun idleCheck() {
        // PDFs whose PC stopped looking for the tablet.
        for (job in Jobs.expire()) if (job.ownsFile) job.file.delete()
        // A PC using the link's core (a channel open) is as busy as a link of before.
        val linkInUse = try { link?.devices()?.any { it.optInt("channels") > 0 } == true } catch (e: Exception) { false }
        if (!Options.alwaysReady(this) && busy.get() == 0 && !linkInUse && Jobs.ids.isEmpty() &&
            SystemClock.elapsedRealtime() - lastUse > IDLE_STOP) {
            stopSelf()
            return
        }
        handler.postDelayed(::idleCheck, IDLE_CHECK)
    }

    /** The notification for what waits to be signed: it alerts when the
     * screen cannot open by itself, and only for the first PDF of a batch. */
    private val queueChanged: () -> Unit = {
        Notifications.waiting(this, Jobs.waiting(), alert = !Settings.canDrawOverlays(this))
    }

    // -- what the PCs use now ------------------------------------------------------
    /** A session a PC holds: what (camera, microphone, speakers), on which link. */
    class Session(val kind: String, val link: Link, val use: String = "")

    private val sessions = mutableMapOf<Any, Session>()  // by its owner (a capture, a playback)

    /** A session begins (the PC is told it may use it after: showSessions,
     * lowLatency); ended() whatever becomes of it. */
    fun began(owner: Any, session: Session) {
        synchronized(sessions) { sessions[owner] = session }
    }

    fun ended(owner: Any) {
        synchronized(sessions) { sessions.remove(owner) }
        showSessions()
        lowLatency()
    }

    /** The PC whose desktop is shown here (DisplayHandler), or null. */
    @Volatile var displaying: String? = null

    /** Whether the PC uses the tablet now: an update would end it. */
    fun busy(): Boolean = synchronized(sessions) { sessions.isNotEmpty() } || displaying != null ||
        Jobs.waiting().isNotEmpty()

    /** The user took the device back from the PC (MainActivity): its
     * sessions end, and the service lets go of it. */
    fun stopCaptures(kind: String) {
        val stopping = synchronized(sessions) { sessions.values.filter { it.kind == kind } }
        for (session in stopping) {
            CaptureHandler.stop(kind, session.link.fingerprint, session.use)  // not again for this use
            session.link.close()
        }
        if (kind != "speakers" && allowedTypes(kind)) {
            types = types and typeOf(kind).inv()
            showForeground()
        }
    }

    // -- the foreground service ------------------------------------------------------
    // Its types now: camera and microphone stay once they were taken in
    // front, so the PC's next use needs no CaptureActivity.
    @Volatile private var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
    private val elevation = Elevation {
        startActivity(Intent(this, CaptureActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_ANIMATION))
    }

    fun allowedTypes(kind: String) = types and typeOf(kind) != 0

    private fun typeOf(kind: String) = if (kind == "camera") ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        else ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE

    /** Camera and microphone are only for a foreground service started, or
     * started again, while the app is in front: for a moment a see-through
     * activity is (CaptureActivity, which may open over other apps). Once:
     * the types stay while the service runs and the user lets the PC have them. */
    fun foreground(kind: String): Boolean {
        // CaptureActivity can open only over other apps (or the app's own
        // screen), and not over the lock screen: else no use trying.
        val locked = getSystemService(android.app.KeyguardManager::class.java).isKeyguardLocked
        if (locked || !(Settings.canDrawOverlays(this) || Front.shown)) return false
        if (!elevation.await(ELEVATE_WAIT)) Log.w(TAG, "could not come to the front for the camera or microphone")
        return allowedTypes(kind)
    }

    /** While the app is in front (CaptureActivity, MainActivity): the service
     * takes the camera and the microphone the user lets the PC have. */
    fun elevate() {
        var wanted = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
        for ((kind, on) in listOf("camera" to Options.camera(this), "microphone" to Options.microphone(this))) {
            val permission = if (kind == "camera") Manifest.permission.CAMERA else Manifest.permission.RECORD_AUDIO
            if (on && checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED) wanted = wanted or typeOf(kind)
        }
        if (wanted != types) {
            val before = types
            types = wanted
            if (!showForeground()) types = before  // what the service really has
        }
        elevation.elevated()
    }

    /** The foreground service with its types, and its notification as the
     * sessions are now: whether Android took it. */
    private fun showForeground(): Boolean = try {
        startForeground(Notifications.SERVICE_ID, notification(), types)
        true
    } catch (e: Exception) {
        Log.w(TAG, "foreground service: $e")
        false
    }

    private fun notification(): android.app.Notification {
        val now = synchronized(sessions) { sessions.values.toList() }
        val kinds = now.map { it.kind }.toSet()
        val pcs = now.map { it.link.pc }.distinct().joinToString(", ")
        displaying?.let { return Notifications.displaying(this, it) }
        return if (kinds.isEmpty()) Notifications.ready(this, connectionText()) else Notifications.capturing(this, kinds, pcs)
    }

    /** What the quiet notification says of the PC: connected to which, by what; being looked for; or none. Null
     * while nothing is paired (it says what the app is for). */
    private fun connectionText(): String? {
        val status = io.github.gabrielesantangelo.plusone.link.LinkStatus
        val paired = io.github.gabrielesantangelo.plusone.link.Paired.all(this)
        if (paired.isEmpty()) return null
        return when (status.connection()) {
            io.github.gabrielesantangelo.plusone.link.Connection.CONNECTED -> {
                val pc = status.current() ?: return null
                getString(R.string.notification_connected,
                    io.github.gabrielesantangelo.plusone.link.LinkServer.readable(paired[pc.id] ?: pc.name),
                    getString(R.string.via, status.name(this, pc.path, inSentence = true)))
            }
            io.github.gabrielesantangelo.plusone.link.Connection.SEARCHING -> getString(R.string.notification_searching)
            io.github.gabrielesantangelo.plusone.link.Connection.DISCONNECTED -> getString(R.string.notification_disconnected)
        }
    }

    /** The notification follows the connection (it changes a few times a day: no more than that). */
    private val connectionChanged: () -> Unit = { showSessions() }

    /** What the notification says, when only that changed. */
    fun showSessions() =
        getSystemService(android.app.NotificationManager::class.java).notify(Notifications.SERVICE_ID, notification())

    // Wi-Fi without power saving while the PC uses the camera, the microphone or
    // the speakers, or its desktop is on screen, over Wi-Fi: saving, it holds
    // packets back and sends them in bunches every 100-300 ms. Not while they
    // go by cable or Bluetooth, where it would only cost power: as a session
    // moves (LinkStatus), the lock follows.
    private val wifiLock by lazy {
        getSystemService(android.net.wifi.WifiManager::class.java)
            .createWifiLock(android.net.wifi.WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "plusone:capture")
            .apply { setReferenceCounted(false) }
    }

    @Synchronized  // from the main thread (onVisible, a path's change) and the links': in order
    fun lowLatency() {
        // Each session's PC (null: over the link of before), the shown desktop's.
        val devices = synchronized(sessions) { sessions.values.map { (it.link as? ChannelLink)?.fingerprint } } +
            listOfNotNull(DisplaySession.current?.takeIf { displaying != null && it.visible }).map { it.device }
        try {
            if (devices.any { LinkStatus.overWifi(LinkStatus.path(it)) }) wifiLock.acquire() else wifiLock.release()
        } catch (e: Exception) {
            Log.w(TAG, "Wi-Fi lock: $e")
        }
    }

    private val pathChanged: (LinkStatus.Pc?, LinkStatus.Pc?) -> Unit = { _, _ -> lowLatency() }

    companion object {
        /** The link's core listens here, if it can. */
        const val LINK_PORT = 47101
        const val TAG = io.github.gabrielesantangelo.plusone.link.TAG
        const val ELEVATE_WAIT = 5_000L        // ms for CaptureActivity to bring the app in front
        const val IDLE_CHECK = 60_000L         // ms
        const val RESTART_GAP = 800L           // ms between the service's stop and its start, for the restart by hand
        const val REARM_DELAY = 2_000L         // ms after the last change of the networks (or the like) before announcing again
        const val ANNOUNCE_CHECK = 15_000L     // ms: a pairing window shut by its time is said this soon
        const val IDLE_STOP = 10 * 60_000L     // ms without a PC when not always ready

        fun deviceName(context: Context): String =
            Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL

        /** The running service, for the activities that talk to it. */
        @Volatile var instance: CompanionService? = null

        fun start(context: Context) {
            context.startForegroundService(Intent(context, CompanionService::class.java))
        }

        /** The user's button: the PC is looked for now (the service is started if it was not running). */
        fun searchNow(context: Context) {
            instance?.searchNow() ?: start(context)
        }

        /** The user's button: the service stops, and starts again a moment after (the core, the announcements, the
         * sessions: all new). The process is the same. */
        fun restart(context: Context) {
            val app = context.applicationContext
            app.stopService(Intent(app, CompanionService::class.java))
            Handler(Looper.getMainLooper()).postDelayed({ start(app) }, RESTART_GAP)
        }

        /** A PC's accessory, by cable (UsbActivity): to the link's core once
         * the service is up. */
        @Volatile private var pendingCable: android.hardware.usb.UsbAccessory? = null

        fun cable(context: Context, accessory: android.hardware.usb.UsbAccessory) {
            val service = instance
            if (service?.link != null) service.openCable(accessory) else {
                pendingCable = accessory
                start(context)
            }
        }
    }
}
