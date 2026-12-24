#!/usr/bin/env python3
"""Rewrite the generated Flutter MainActivity.kt for Android.

Adds:
- WifiManager.MulticastLock for mDNS device discovery
- Foreground service (DownloadForegroundService) for ongoing downloads
- MethodChannel "yaas/downloads" for: start/update/stop notifications
- MethodChannel "yaas/storage" for: pickDirectory (SAF folder picker)
"""

import re
import sys

KOTLIN_TEMPLATE = '''package {pkg}

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.database.Cursor
import android.hardware.usb.UsbConstants
import android.hardware.usb.UsbDevice
import android.hardware.usb.UsbDeviceConnection
import android.hardware.usb.UsbEndpoint
import android.hardware.usb.UsbInterface
import android.hardware.usb.UsbManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.IBinder
import android.os.PowerManager
import android.provider.DocumentsContract
import android.util.Log
import androidx.annotation.NonNull
import androidx.annotation.Nullable
import androidx.core.app.NotificationCompat
import androidx.core.content.FileProvider
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import {pkg}.R

// ============================================================
// DownloadForegroundService: keeps the process alive while
// a download is in progress, and shows a progress notification.
// ============================================================
class DownloadForegroundService : Service() {{
    companion object {{
        private const val CHANNEL_ID = "yaas_downloads"
        private const val NOTIFICATION_ID = 1
        private const val TAG = "YaasDownloadService"
    }}

    private var wakeLock: PowerManager.WakeLock? = null

    override fun onCreate() {{
        super.onCreate()
        createNotificationChannel()
    }}

    private fun createNotificationChannel() {{
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {{
            val channel = NotificationChannel(
                CHANNEL_ID,
                "YAAS Downloads",
                NotificationManager.IMPORTANCE_LOW
            ).apply {{
                description = "Shows progress of YAAS downloads"
                enableLights(false)
                enableVibration(false)
                setShowBadge(false)
            }}
            val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            manager.createNotificationChannel(channel)
        }}
    }}

    private fun buildNotification(progress: Int, title: String, text: String): Notification {{
        val intent = Intent(this, MainActivity::class.java).apply {{
            action = Intent.ACTION_MAIN
            addCategory(Intent.CATEGORY_LAUNCHER)
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_RESET_TASK_IF_NEEDED
        }}
        val pendingIntent = PendingIntent.getActivity(
            this, 0, intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle(title)
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentIntent(pendingIntent)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, progress, progress < 0)
            .build()
    }}

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {{
        val action = intent?.action
        val progress = intent?.getIntExtra("progress", -1) ?: -1
        val title = intent?.getStringExtra("title") ?: "Downloading..."
        val text = intent?.getStringExtra("text") ?: ""

        when (action) {{
            "START" -> {{
                acquireWakeLock()
                val notification = buildNotification(progress, title, text)
                goForeground(notification)
            }}
            "UPDATE" -> {{
                // The service may be (re)started by an UPDATE when the previous
                // instance was killed; always (re)enter the foreground state so
                // Android does not stop the service for a background start.
                acquireWakeLock()
                val notification = buildNotification(progress, title, text)
                goForeground(notification)
                val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
                manager.notify(NOTIFICATION_ID, notification)
            }}
            "STOP" -> {{
                val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
                manager.cancel(NOTIFICATION_ID)
                releaseWakeLock()
                stopForeground(true)
                stopSelf()
            }}
        }}
        return START_NOT_STICKY
    }}

    private fun goForeground(notification: Notification) {{
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {{
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        }} else {{
            startForeground(NOTIFICATION_ID, notification)
        }}
    }}

    private fun acquireWakeLock() {{
        if (wakeLock == null) {{
            val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "YaasDownloadWakeLock")
            wakeLock?.acquire()
        }}
    }}

    private fun releaseWakeLock() {{
        wakeLock?.release()
        wakeLock = null
    }}

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onDestroy() {{
        releaseWakeLock()
        super.onDestroy()
    }}
}}

// ============================================================
// UsbAdbBridge: exposes a wired headset's ADB bulk endpoints as a
// loopback TCP socket, so the Rust in-process ADB client can drive it
// with no adb binary, no adb server and no AOA handshake.
//
// The phone is the USB host here: we claim the device's ADB interface
// (class 0xFF / subclass 0x42 / protocol 0x01) and pump its bulk IN/OUT
// endpoints in both directions. Framing, AUTH and sync all stay in Rust.
// ============================================================
class UsbAdbBridge(
    private val connection: UsbDeviceConnection,
    private val epIn: UsbEndpoint,
    private val epOut: UsbEndpoint,
    private val onClosed: () -> Unit,
) {{
    companion object {{
        private const val TAG = "YaasUsbAdb"
        private const val READ_TIMEOUT_MS = 200
        private const val PUMP_BUF = 16 * 1024
    }}

    @Volatile private var running = true
    /// True while the bridge still owns the USB interface and its listener.
    val isAlive: Boolean get() = running
    /// The loopback port the Rust side dials, or null once closed.
    var port: Int? = null
        private set
    private var serverSocket: ServerSocket? = null
    private var clientSocket: Socket? = null
    private var acceptThread: Thread? = null
    private var pumpThread: Thread? = null

    /// Starts a single-connection loopback listener. Returns the TCP port the
    /// Rust side should connect to (`usb:<port>` endpoint form).
    fun start(): Int {{
        val server = ServerSocket(0, 1, InetAddress.getByName("127.0.0.1"))
        serverSocket = server
        acceptThread = Thread({{
            try {{
                val socket = server.accept()
                socket.tcpNoDelay = true
                clientSocket = socket
                val input = socket.getInputStream()
                val output = socket.getOutputStream()

                // Device -> socket (bulk IN).
                pumpThread = Thread({{
                    val buf = ByteArray(PUMP_BUF)
                    while (running) {{
                        var n = connection.bulkTransfer(epIn, buf, buf.size, READ_TIMEOUT_MS)
                        if (n < 0) {{
                            if (n == -1) continue
                            // A failed transfer is not fatal unless the
                            // device is gone; keep retrying like the desktop
                            // transport does.
                            continue
                        }}
                        if (n == 0) continue
                        try {{
                            output.write(buf, 0, n)
                            output.flush()
                        }} catch (e: Exception) {{
                            Log.w(TAG, "socket write failed: ${{e.message}}")
                            break
                        }}
                    }}
                    close()
                }}, "yaas-usb-in").apply {{ isDaemon = true; start() }}

                // Socket -> device (bulk OUT).
                // Write in chunks of at most maxPacket so bulkTransfer does not
                // reject an oversized buffer on low-speed endpoints.
                // Batch up to 16 KiB per bulkTransfer. Writing exactly one
                // maxPacketSize per call (the previous behaviour) meant every
                // transfer ended on a packet boundary, which leaves a bulk OUT
                // read waiting for a terminating short packet; the adb daemon
                // then stalls or drops the stream.
                val chunk = 16 * 1024
                val outBuf = ByteArray(chunk)
                while (running) {{
                    val n = try {{
                        input.read(outBuf, 0, outBuf.size)
                    }} catch (e: Exception) {{
                        Log.w(TAG, "socket read failed: ${{e.message}}")
                        -1
                    }}
                    if (n <= 0) break
                    var offset = 0
                    while (offset < n && running) {{
                        val len = minOf(chunk, n - offset)
                        val written = connection.bulkTransfer(epOut, outBuf, offset, len, 2000)
                        if (written <= 0) {{
                            Log.w(TAG, "bulk OUT short write ($written)")
                            break
                        }}
                        offset += written
                    }}
                }}
                close()
            }} catch (e: Exception) {{
                Log.w(TAG, "bridge accept loop ended: ${{e.message}}")
            }} finally {{
                onClosed()
            }}
        }}, "yaas-usb-accept").apply {{ isDaemon = true; start() }}
        port = server.localPort
        return server.localPort
    }}

    fun close() {{
        if (!running) return
        running = false
        port = null
        try {{ serverSocket?.close() }} catch (_: Exception) {{}}
        try {{ clientSocket?.close() }} catch (_: Exception) {{}}
        try {{ acceptThread?.interrupt() }} catch (_: Exception) {{}}
        try {{ pumpThread?.interrupt() }} catch (_: Exception) {{}}
        try {{ connection.close() }} catch (_: Exception) {{}}
        serverSocket = null
        clientSocket = null
    }}
}}

// ============================================================
// MainActivity with multicast lock + MethodChannels
// ============================================================
class MainActivity : FlutterActivity() {{
    companion object {{
        private const val DOWNLOADS_CHANNEL = "yaas/downloads"
        private const val STORAGE_CHANNEL = "yaas/storage"
        private const val USB_CHANNEL = "yaas/usb"
        private const val USB_PERMISSION_ACTION = "io.github.skrimix.yaas.yaas.USB_PERMISSION"
        private const val PICK_DIRECTORY_REQUEST = 4242
        private const val TAG = "YaasMainActivity"
        private const val FILE_PROVIDER_AUTHORITY = "io.github.skrimix.yaas.yaas.fileprovider"
    }}

    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null
    private var downloadsChannel: MethodChannel? = null
    private var storageChannel: MethodChannel? = null
    private var usbChannel: MethodChannel? = null
    private var pendingPickDirectoryResult: MethodChannel.Result? = null
    private var grantedTreeUri: Uri? = null
    private var usbBridge: UsbAdbBridge? = null
    private var pendingUsbResult: MethodChannel.Result? = null
    private var usbPermissionReceiver: android.content.BroadcastReceiver? = null
    private var usbAttachReceiver: android.content.BroadcastReceiver? = null

    /// Asks the system for permission to talk to `device`; the result lands
    /// in the ACTION_USB_PERMISSION broadcast registered in onCreate.
    private fun requestUsbPermission(
        usbManager: UsbManager,
        device: UsbDevice,
        result: MethodChannel.Result,
    ) {{
        pendingUsbResult = result
        val flags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {{
            PendingIntent.FLAG_MUTABLE
        }} else {{
            0
        }}
        val intent = Intent(USB_PERMISSION_ACTION).setPackage(packageName)
        val pi = PendingIntent.getBroadcast(this, 0, intent, flags)
        usbManager.requestPermission(device, pi)
    }}

    /// Registers the USB permission broadcast receiver once, in onCreate.
    private fun registerUsbPermissionReceiver() {{
        if (usbPermissionReceiver != null) return
        val receiver = object : android.content.BroadcastReceiver() {{
            override fun onReceive(ctx: Context?, intent: Intent?) {{
                if (intent?.action != USB_PERMISSION_ACTION) return
                val device: UsbDevice? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {{
                    intent.getParcelableExtra(UsbManager.EXTRA_DEVICE, UsbDevice::class.java)
                }} else {{
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(UsbManager.EXTRA_DEVICE)
                }}
                val granted = intent.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)
                val pending = pendingUsbResult
                pendingUsbResult = null
                if (!granted) {{
                    pending?.error("permission_denied", "User denied USB access", null)
                    return
                }}
                if (pending != null) {{
                    openUsbAdb(device, pending)
                }}
            }}
        }}
        usbPermissionReceiver = receiver
        val filter = android.content.IntentFilter(USB_PERMISSION_ACTION)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {{
            registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        }} else {{
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(receiver, filter)
        }}
    }}

    /// Notifies Dart when a USB device is plugged in or removed, so the app
    /// can connect without the user opening a dialog and tapping a button.
    private fun registerUsbAttachReceiver() {{
        if (usbAttachReceiver != null) return
        val receiver = object : android.content.BroadcastReceiver() {{
            override fun onReceive(ctx: Context?, intent: Intent?) {{
                when (intent?.action) {{
                    UsbManager.ACTION_USB_DEVICE_ATTACHED -> {{
                        val device: UsbDevice? =
                            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {{
                                intent.getParcelableExtra(UsbManager.EXTRA_DEVICE, UsbDevice::class.java)
                            }} else {{
                                @Suppress("DEPRECATION")
                                intent.getParcelableExtra(UsbManager.EXTRA_DEVICE)
                            }}
                        val hasAdb = device?.let {{ findAdbInterface(it) != null }} ?: false
                        Log.i(TAG, "USB attached: ${{device?.deviceName}} adb=$hasAdb")
                        usbChannel?.invokeMethod(
                            "onUsbAttached",
                            mapOf(
                                "deviceName" to device?.deviceName,
                                "hasAdb" to hasAdb,
                            ),
                        )
                    }}
                    UsbManager.ACTION_USB_DEVICE_DETACHED -> {{
                        Log.i(TAG, "USB detached")
                        usbBridge?.close()
                        usbBridge = null
                        usbChannel?.invokeMethod("onUsbDetached", null)
                    }}
                }}
            }}
        }}
        usbAttachReceiver = receiver
        val filter = android.content.IntentFilter().apply {{
            addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED)
            addAction(UsbManager.ACTION_USB_DEVICE_DETACHED)
        }}
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {{
            registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED)
        }} else {{
            @Suppress("UnspecifiedRegisterReceiverFlag")
            registerReceiver(receiver, filter)
        }}
    }}

    /// Collects the bulk IN/OUT pair of one interface, or null if it has none.
    private fun bulkPairOf(intf: UsbInterface): Pair<UsbEndpoint, UsbEndpoint>? {{
        var epIn: UsbEndpoint? = null
        var epOut: UsbEndpoint? = null
        for (e in 0 until intf.endpointCount) {{
            val ep = intf.getEndpoint(e)
            if (ep.type != UsbConstants.USB_ENDPOINT_XFER_BULK) continue
            if (ep.direction == UsbConstants.USB_DIR_IN) epIn = ep else epOut = ep
        }}
        val i = epIn
        val o = epOut
        return if (i != null && o != null) Pair(i, o) else null
    }}

    /// Finds the ADB interface on a USB device.
    ///
    /// The canonical ADB descriptor is class 0xFF (vendor), subclass 0x42,
    /// protocol 0x01. Some devices (and some host stacks) expose the same
    /// endpoints under a different vendor-specific triple, so fall back to
    /// "vendor-specific interface that carries a bulk IN/OUT pair" before
    /// giving up — an exact-only match silently ignores real hardware.
    private fun findAdbInterface(device: UsbDevice): Triple<Int, UsbEndpoint, UsbEndpoint>? {{
        // Pass 1: the canonical ADB triple.
        for (i in 0 until device.interfaceCount) {{
            val intf = device.getInterface(i)
            if (intf.interfaceClass == UsbConstants.USB_CLASS_VENDOR_SPEC &&
                intf.interfaceSubclass == 0x42 &&
                intf.interfaceProtocol == 0x01
            ) {{
                val pair = bulkPairOf(intf) ?: continue
                return Triple(i, pair.first, pair.second)
            }}
        }}
        // Pass 2: any vendor-specific interface with a bulk IN/OUT pair.
        for (i in 0 until device.interfaceCount) {{
            val intf = device.getInterface(i)
            if (intf.interfaceClass != UsbConstants.USB_CLASS_VENDOR_SPEC) continue
            val pair = bulkPairOf(intf) ?: continue
            Log.i(TAG, "ADB interface matched on fallback: " +
                "subclass=0x${{intf.interfaceSubclass.toString(16)}} " +
                "protocol=0x${{intf.interfaceProtocol.toString(16)}}")
            return Triple(i, pair.first, pair.second)
        }}
        return null
    }}

    /// Human-readable dump of every attached USB device and its interfaces.
    /// Returned to Dart so a "no headset" result explains WHY: device absent,
    /// device present without a usable interface, or interface but no grant.
    private fun describeUsbDevices(): List<Map<String, Any?>> {{
        val usbManager = applicationContext.getSystemService(Context.USB_SERVICE) as UsbManager
        return usbManager.deviceList.values.map {{ d ->
            val interfaces = (0 until d.interfaceCount).map {{ i ->
                val intf = d.getInterface(i)
                val pair = bulkPairOf(intf)
                mapOf(
                    "index" to i,
                    "class" to intf.interfaceClass,
                    "subclass" to intf.interfaceSubclass,
                    "protocol" to intf.interfaceProtocol,
                    "bulkInOut" to (pair != null),
                )
            }}
            mapOf(
                "deviceName" to d.deviceName,
                "vendorId" to d.vendorId,
                "productId" to d.productId,
                "interfaceCount" to d.interfaceCount,
                "hasPermission" to usbManager.hasPermission(d),
                "hasAdb" to (findAdbInterface(d) != null),
                "interfaces" to interfaces,
            )
        }}
    }}

    /// Opens the wired headset and starts the USB<->TCP bridge.
    /// Returns the loopback port to hand to Rust as a `usb:<port>` endpoint.
    private fun openUsbAdb(device: UsbDevice?, result: MethodChannel.Result) {{
        val usbManager = applicationContext.getSystemService(Context.USB_SERVICE) as UsbManager
        val target = device
            ?: usbManager.deviceList.values.firstOrNull {{ findAdbInterface(it) != null }}
        if (target == null) {{
            result.error("no_device", "No USB device with an ADB interface is attached", null)
            return
        }}
        if (!usbManager.hasPermission(target)) {{
            // The system shows a "Allow YAAS to access this USB device?"
            // dialog; the broadcast below carries the answer.
            requestUsbPermission(usbManager, target, result)
            return
        }}
        val found = findAdbInterface(target)
        if (found == null) {{
            result.error("no_adb_interface", "Device ${{target.deviceName}} has no ADB interface", null)
            return
        }}
        val (index, epIn, epOut) = found
        val connection = usbManager.openDevice(target)
        if (connection == null || !connection.claimInterface(target.getInterface(index), true)) {{
            connection?.close()
            result.error("open_failed", "Could not open/claim the ADB interface", null)
            return
        }}
        // Reuse an already-running bridge. Re-opening used to close the socket
        // the held Rust session was still using, so the next sync:/shell call
        // died with "stream closed".
        usbBridge?.let {{ existing ->
            if (existing.isAlive) {{
                Log.i("YaasUsbAdb", "Reusing live bridge on port ${{existing.port}}")
                connection.close()
                result.success(existing.port)
                return
            }}
            existing.close()
        }}
        val bridge = UsbAdbBridge(connection, epIn, epOut) {{
            Log.i("YaasUsbAdb", "bridge closed")
        }}
        usbBridge = bridge
        val port = bridge.start()
        Log.i("YaasUsbAdb", "bridge listening on usb:$port for ${{target.deviceName}}")
        result.success(port)
    }}

    override fun onCreate(savedInstanceState: Bundle?) {{
        super.onCreate(savedInstanceState)

        // Keep mDNS device discovery alive: Android drops multicast traffic
        // unless the app holds a multicast lock.
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as android.net.wifi.WifiManager
        multicastLock = wifi.createMulticastLock("yaas-mdns")
        multicastLock?.setReferenceCounted(true)
        multicastLock?.acquire()

        // Restore the SAF tree the user granted earlier so openPath can
        // build document uris for folders inside it after a restart.
        grantedTreeUri = getSharedPreferences("yaas_storage", MODE_PRIVATE)
            .getString("granted_tree_uri", null)
            ?.let {{ Uri.parse(it) }}

        // Wired USB-C headset (#13): the permission dialog's answer arrives
        // as a broadcast, so the receiver must exist before any request.
        registerUsbPermissionReceiver()
        // Auto-detect: a plugged-in headset must appear without the user
        // hunting through a dialog first.
        registerUsbAttachReceiver()
    }}

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {{
        super.configureFlutterEngine(flutterEngine)

        // yaas/downloads channel - foreground service for downloads
        downloadsChannel = MethodChannel(flutterEngine.dartExecutor.binaryMessenger, DOWNLOADS_CHANNEL)
        downloadsChannel?.setMethodCallHandler {{ call, result ->
            when (call.method) {{
                "startDownloadNotification" -> {{
                    val progress = call.argument<Int>("progress") ?: -1
                    val title = call.argument<String>("title") ?: "Downloading..."
                    val text = call.argument<String>("text") ?: ""
                    val intent = Intent(this@MainActivity, DownloadForegroundService::class.java).apply {{
                        action = "START"
                        putExtra("progress", progress)
                        putExtra("title", title)
                        putExtra("text", text)
                    }}
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {{
                        startForegroundService(intent)
                    }} else {{
                        startService(intent)
                    }}
                    result.success(true)
                }}
                "updateDownloadNotification" -> {{
                    val progress = call.argument<Int>("progress") ?: -1
                    val title = call.argument<String>("title") ?: "Downloading..."
                    val text = call.argument<String>("text") ?: ""
                    val intent = Intent(this@MainActivity, DownloadForegroundService::class.java).apply {{
                        action = "UPDATE"
                        putExtra("progress", progress)
                        putExtra("title", title)
                        putExtra("text", text)
                    }}
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {{
                        startForegroundService(intent)
                    }} else {{
                        startService(intent)
                    }}
                    result.success(true)
                }}
                "stopDownloadNotification" -> {{
                    val intent = Intent(this@MainActivity, DownloadForegroundService::class.java).apply {{
                        action = "STOP"
                    }}
                    startService(intent)
                    result.success(true)
                }}
                "isNotificationSupported" -> {{
                    result.success(Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
                }}
                else -> result.notImplemented()
            }}
        }}

        // yaas/storage channel - SAF folder picker
        storageChannel = MethodChannel(flutterEngine.dartExecutor.binaryMessenger, STORAGE_CHANNEL)
        storageChannel?.setMethodCallHandler {{ call, result ->
            when (call.method) {{
                "pickDirectory" -> {{
                    pendingPickDirectoryResult = result
                    val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {{
                        flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
                        // Optionally pre-select a directory
                        putExtra(DocumentsContract.EXTRA_INITIAL_URI, getInitialPickUri())
                    }}
                    startActivityForResult(intent, PICK_DIRECTORY_REQUEST)
                }}
                "getAppSpecificExternalDir" -> {{
                    // Returns the app-specific external storage path (no permissions needed)
                    val path = getExternalFilesDir(null)?.absolutePath
                    result.success(path)
                }}
                "openPath" -> {{
                    val path = call.argument<String>("path")
                    if (path.isNullOrEmpty()) {{
                        result.error("invalid_path", "Missing path argument", null)
                    }} else {{
                        openPath(path, result)
                    }}
                }}
                else -> result.notImplemented()
            }}
        }}

        // yaas/usb channel - wired USB-C headset ADB bridge (#13)
        usbChannel = MethodChannel(flutterEngine.dartExecutor.binaryMessenger, USB_CHANNEL)
        usbChannel?.setMethodCallHandler {{ call, result ->
            when (call.method) {{
                "listUsbDevices" -> {{
                    val usbManager = applicationContext.getSystemService(Context.USB_SERVICE) as UsbManager
                    val devices = usbManager.deviceList.values.map {{ d ->
                        mapOf(
                            "deviceName" to d.deviceName,
                            "vendorId" to d.vendorId,
                            "productId" to d.productId,
                            "hasAdb" to (findAdbInterface(d) != null),
                            "hasPermission" to usbManager.hasPermission(d),
                        )
                    }}
                    result.success(devices)
                }}
                "openUsbAdb" -> {{
                    val name = call.argument<String>("deviceName")
                    val usbManager = applicationContext.getSystemService(Context.USB_SERVICE) as UsbManager
                    val device = usbManager.deviceList.values.firstOrNull {{ it.deviceName == name }}
                    openUsbAdb(device, result)
                }}
                "describeUsbDevices" -> {{
                    result.success(describeUsbDevices())
                }}
                "closeUsbAdb" -> {{
                    usbBridge?.close()
                    usbBridge = null
                    result.success(true)
                }}
                else -> result.notImplemented()
            }}
        }}
    }}

    private fun getInitialPickUri(): Uri? {{
        // Start at the public Downloads folder
        val downloadsDir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        return Uri.fromFile(downloadsDir)
    }}

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {{
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == PICK_DIRECTORY_REQUEST && pendingPickDirectoryResult != null) {{
            if (resultCode == Activity.RESULT_OK && data != null) {{
                val treeUri = data.data
                if (treeUri != null) {{
                    // Remember the granted tree so openPath can build SAF
                    // document uris for folders inside it (also across
                    // restarts: the persistable grant outlives the process).
                    grantedTreeUri = treeUri
                    getSharedPreferences("yaas_storage", MODE_PRIVATE)
                        .edit()
                        .putString("granted_tree_uri", treeUri.toString())
                        .apply()
                    // Persist the URI permission
                    contentResolver.takePersistableUriPermission(
                        treeUri,
                        Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    )

                    // Try to extract a real filesystem path from the tree URI
                    val path = getPathFromTreeUri(treeUri)
                    if (path != null) {{
                        pendingPickDirectoryResult!!.success(path)
                    }} else {{
                        // Return the URI string as fallback - Dart can use it via SAF
                        pendingPickDirectoryResult!!.success(treeUri.toString())
                    }}
                }} else {{
                    pendingPickDirectoryResult!!.error("no_uri", "No directory selected", null)
                }}
            }} else {{
                pendingPickDirectoryResult!!.error("cancelled", "Directory picker cancelled", null)
            }}
            pendingPickDirectoryResult = null
        }}
    }}

    /// Attempts to extract a real filesystem path from a SAF tree URI.
    /// Works for primary external storage (e.g., /storage/emulated/0/Download/...).
    private fun getPathFromTreeUri(treeUri: Uri): String? {{
        val docId = DocumentsContract.getTreeDocumentId(treeUri)
        if (docId.startsWith("primary:")) {{
            val relativePath = docId.substringAfter("primary:")
            val externalStorage = Environment.getExternalStorageDirectory().absolutePath
            return "$externalStorage/$relativePath"
        }}
        // For secondary storage volumes, we'd need MANAGE_EXTERNAL_STORAGE
        // which is a special permission. For now return null to fall back to URI.
        return null
    }}

    /// Opens a file or directory for the user.
    /// Files are exposed through FileProvider (read grant attached to the
    /// intent); directories are exposed through a SAF document uri derived
    /// from the tree the user granted in the folder picker.
    private fun openPath(path: String, result: MethodChannel.Result) {{
        try {{
            val file = File(path)
            if (!file.exists()) {{
                result.error("not_found", "Path does not exist: $path", null)
                return
            }}
            val intent = if (file.isDirectory) {{
                buildDirectoryIntent(file)
            }} else {{
                val uri = FileProvider.getUriForFile(this, FILE_PROVIDER_AUTHORITY, file)
                Intent(Intent.ACTION_VIEW, uri).apply {{
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }}
            }}
            if (intent == null) {{
                result.error("no_tree", "No granted SAF tree covers $path", null)
                return
            }}
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            startActivity(intent)
            result.success(true)
        }} catch (e: Exception) {{
            result.error("openPath_failed", e.message, null)
        }}
    }}

    /// Builds an ACTION_VIEW intent for a directory inside the granted tree.
    /// Returns null when no granted tree covers the path (the caller then
    /// falls back to copying the path on the Dart side).
    private fun buildDirectoryIntent(file: File): Intent? {{
        val treeUri = grantedTreeUri
        if (treeUri == null) return null
        val treeRoot = getPathFromTreeUri(treeUri) ?: return null
        val root = if (treeRoot.endsWith("/")) treeRoot else "$treeRoot/"
        if (!file.absolutePath.startsWith(root)) return null
        val relative = file.absolutePath.removePrefix(root)
        val treeDocId = DocumentsContract.getTreeDocumentId(treeUri)
        val docId = if (relative.isEmpty()) treeDocId else "$treeDocId/$relative"
        val uri = DocumentsContract.buildDocumentUriUsingTree(treeUri, docId)
        return Intent(Intent.ACTION_VIEW, uri).apply {{
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }}
    }}

    override fun onDestroy() {{
        multicastLock?.release()
        super.onDestroy()
    }}
}}
'''

def add_runtime_notification_permission(source: str) -> str:
    """Ask for POST_NOTIFICATIONS at runtime on Android 13+; the manifest only
    declares it, and without the grant the download notification is hidden."""
    marker = "    private var pendingPickDirectoryResult: MethodChannel.Result? = null\n"
    assert marker in source, "pendingPickDirectoryResult field not found"
    source = source.replace(
        marker,
        marker
        + "    private var pendingPermissionResult: MethodChannel.Result? = null\n",
        1,
    )

    supported = '''                "isNotificationSupported" -> {
                    result.success(Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
                }'''
    assert supported in source, "isNotificationSupported case not found"
    addition = '''                "isNotificationSupported" -> {
                    result.success(Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
                }
                "ensureNotificationPermission" -> {
                    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                        result.success(true)
                        return@setMethodCallHandler
                    }
                    if (
                        checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
                        == android.content.pm.PackageManager.PERMISSION_GRANTED
                    ) {
                        result.success(true)
                    } else {
                        pendingPermissionResult = result
                        requestPermissions(
                            arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),
                            4243,
                        )
                    }
                }'''
    source = source.replace(supported, addition, 1)

    on_destroy = """    override fun onDestroy() {
        multicastLock?.release()
        super.onDestroy()
    }
}"""
    assert on_destroy in source, "onDestroy block not found"
    replacement = """    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        if (requestCode == 4243) {
            pendingPermissionResult?.let { result ->
                pendingPermissionResult = null
                if (grantResults.firstOrNull() == android.content.pm.PackageManager.PERMISSION_GRANTED) {
                    result.success(true)
                } else {
                    result.success(false)
                }
            }
            return
        }
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    }

    override fun onDestroy() {
        multicastLock?.release()
        usbBridge?.close()
        usbBridge = null
        usbPermissionReceiver?.let { runCatching { unregisterReceiver(it) } }
        usbPermissionReceiver = null
        usbAttachReceiver?.let { runCatching { unregisterReceiver(it) } }
        usbAttachReceiver = null
        super.onDestroy()
    }
}"""
    source = source.replace(on_destroy, replacement, 1)
    return source

def add_shizuku_installer(source: str) -> str:
    """Inject the standalone-Quest Shizuku installer into MainActivity.kt."""
    import pathlib

    kt = (
        pathlib.Path(__file__).resolve().parent
        / "android_shizuku_installer.kt.txt"
    ).read_text(encoding="utf-8")

    import_anchor = "import io.flutter.plugin.common.MethodChannel\n"
    assert import_anchor in source, "MethodChannel import not found"
    source = source.replace(
        import_anchor,
        import_anchor + "import rikka.shizuku.Shizuku\n",
        1,
    )

    main_anchor = "// ============================================================\n// MainActivity with multicast lock + MethodChannels\n"
    assert main_anchor in source, "MainActivity anchor not found"
    source = source.replace(main_anchor, kt + "\n" + main_anchor, 1)

    cfg_anchor = "        // yaas/downloads channel - foreground service for downloads\n"
    assert cfg_anchor in source, "configureFlutterEngine anchor not found"
    source = source.replace(
        cfg_anchor,
        "        YaasShizukuInstaller.attach(this, flutterEngine)\n\n" + cfg_anchor,
        1,
    )

    destroy_anchor = "    override fun onDestroy() {\n        multicastLock?.release()\n        usbBridge?.close()\n"
    assert destroy_anchor in source, "onDestroy anchor not found"
    source = source.replace(
        destroy_anchor,
        "    override fun onDestroy() {\n        YaasShizukuInstaller.detach()\n"
        "        multicastLock?.release()\n        usbBridge?.close()\n",
        1,
    )
    return source


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch_android_main_activity.py <MainActivity.kt>", file=sys.stderr)
        return 2
    path = sys.argv[1]
    with open(path, encoding="utf-8") as handle:
        text = handle.read()

    if "DownloadForegroundService" in text:
        print("already patched:", path)
        return 0

    match = re.search(r"^package\s+([\w.]+)", text, re.M)
    if not match:
        print("could not find package declaration in", path, file=sys.stderr)
        return 1

    source = KOTLIN_TEMPLATE.format(pkg=match.group(1))
    source = add_runtime_notification_permission(source)
    source = add_shizuku_installer(source)
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(source)
    print(source)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
