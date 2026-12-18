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
// MainActivity with multicast lock + MethodChannels
// ============================================================
class MainActivity : FlutterActivity() {{
    companion object {{
        private const val DOWNLOADS_CHANNEL = "yaas/downloads"
        private const val STORAGE_CHANNEL = "yaas/storage"
        private const val PICK_DIRECTORY_REQUEST = 4242
        private const val TAG = "YaasMainActivity"
        private const val FILE_PROVIDER_AUTHORITY = "io.github.skrimix.yaas.yaas.fileprovider"
    }}

    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null
    private var downloadsChannel: MethodChannel? = null
    private var storageChannel: MethodChannel? = null
    private var pendingPickDirectoryResult: MethodChannel.Result? = null
    private var grantedTreeUri: Uri? = null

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
        super.onDestroy()
    }
}"""
    source = source.replace(on_destroy, replacement, 1)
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
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(source)
    print(source)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
