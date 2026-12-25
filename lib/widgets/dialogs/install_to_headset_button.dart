import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:provider/provider.dart';
import 'package:rinf/rinf.dart';

import '../../providers/device_state.dart';
import '../../providers/shizuku_state.dart';
import '../../services/usb_autoconnect.dart';
import '../../src/bindings/bindings.dart';
import '../../src/l10n/app_localizations.dart';
import '../../utils/sideload_utils.dart';

/// "Install to headset" trailing button for a Manage-tab app row.
///
/// Self-contained widget so it can sit in the app-list `trailing: Row` without
/// owning any state on `_ManageAppsScreenState` (lane 10 adds a pending-downloads
/// card list to the same screen).
///
/// Reuses the existing sideload signal: `SideloadUtils.installApp(path, isDir)`
/// sends `TaskInstallApk` (single APK) or `TaskInstallLocalApp` (sideload dir
/// with optional OBB / install.txt). No new task kind is required.
class InstallToHeadsetButton extends StatefulWidget {
  final String packageName;
  final IconData icon;
  final String? tooltip;

  const InstallToHeadsetButton({
    super.key,
    required this.packageName,
    this.icon = Icons.install_mobile,
    this.tooltip,
  });

  @override
  State<InstallToHeadsetButton> createState() => _InstallToHeadsetButtonState();
}

class _InstallToHeadsetButtonState extends State<InstallToHeadsetButton> {
  StreamSubscription<RustSignalPack<GetDownloadsResponse>>? _sub;
  StreamSubscription<RustSignalPack<AdbCommandCompletedEvent>>? _adbSub;
  List<DownloadEntry>? _entries;
  bool _requested = false;
  bool _busy = false;
  String? _connectKey;
  String? _pendingEndpoint;
  String? _lastEndpoint;

  /// Sentinel returned by the connect dialog when the user picks "Use USB"
  /// instead of typing an address.
  static const String _usbSentinel = '__yaas_usb__';
  bool _inProcessConnected = false;
  String? _installKey;

  @override
  void initState() {
    super.initState();
    _sub = GetDownloadsResponse.rustSignalStream.listen((event) {
      if (!mounted) return;
      final entries = event.message.entries;
      setState(() => _entries = entries);
    });
    _adbSub = AdbCommandCompletedEvent.rustSignalStream.listen((event) {
      final signal = event.message;
      if (signal.commandKey == _connectKey &&
          signal.commandType == AdbCommandKind.connectWireless) {
        if (!mounted) return;
        setState(() {
          _connectKey = null;
          _busy = false;
          if (signal.success) {
            // The in-process transport (#8) does not go through the adb
            // server, so the device monitor will never report this device;
            // track the session locally and install over it.
            _lastEndpoint = _pendingEndpoint;
            _inProcessConnected = signal.success;
          }
        });
      }
      if (signal.commandKey == _installKey &&
          signal.commandType == AdbCommandKind.installWirelessApk) {
        if (!mounted) return;
        setState(() {
          _installKey = null;
          _busy = false;
        });
      }
    });
  }

  @override
  void dispose() {
    _sub?.cancel();
    _adbSub?.cancel();
    super.dispose();
  }

  void _requestEntries() {
    if (_requested) return;
    _requested = true;
    GetDownloadsRequest().sendSignalToRust();
  }

  List<DownloadEntry> _matchingEntries() {
    final packageLower = widget.packageName.toLowerCase();
    final leaf = packageLower.split('.').last;
    return [
      for (final e in _entries ?? const <DownloadEntry>[])
        if (e.path.isNotEmpty &&
            (e.packageName?.toLowerCase() == packageLower ||
                e.name.toLowerCase().contains(packageLower) ||
                e.name.toLowerCase().contains(leaf)))
          e,
    ];
  }

  /// Resolves the best sideload path (sideload directory or bare APK) for the
  /// installed package among the downloads catalog entries.
  String? _resolveSideloadPath() {
    for (final entry in _matchingEntries()) {
      if (SideloadUtils.isDirectoryValid(entry.path)) return entry.path;
      final apk = _firstApkInDir(entry.path);
      if (apk != null) return apk;
    }
    return null;
  }

  static String? _firstApkInDir(String dirPath) {
    final dir = Directory(dirPath);
    if (!dir.existsSync()) return null;
    try {
      for (final entity in dir.listSync(recursive: false)) {
        if (entity is File && entity.path.toLowerCase().endsWith('.apk')) {
          return entity.path;
        }
      }
    } catch (_) {
      // ignore unreadable folders
    }
    return null;
  }

  Future<void> _onPressed() async {
    if (_busy) return;
    final l10n = AppLocalizations.of(context);

    // Standalone Quest with shizuku4quest: there is no ADB device/server at
    // all, so install on-device via Shizuku (APK + OBB) instead of prompting
    // to connect an ADB endpoint.
    if (Platform.isAndroid && context.read<ShizukuState>().ready) {
      await _installViaShizuku(l10n);
      return;
    }

    // In-process session (#8/#13): install straight over the held connection.
    //
    // On Android this is the ONLY working path: there is no adb server, so
    // DeviceState never reports a device and the prompt-and-connect branch
    // below would ask for an IP address that does not exist.
    if (Platform.isAndroid) {
      final autoConnect = context.read<UsbAutoConnect>();
      final endpoint = _lastEndpoint ?? autoConnect.endpoint;
      if (endpoint != null) {
        _lastEndpoint = endpoint;
        await _installOverInProcess(l10n);
        return;
      }
    }

    if (_inProcessConnected && _lastEndpoint != null) {
      await _installOverInProcess(l10n);
      return;
    }

    // A device must be selected before an install task can resolve
    // `current_device()`.
    final deviceState = context.read<DeviceState>();
    if (!deviceState.isConnected) {
      await _promptAndConnect();
      return;
    }

    _requestEntries();
    if (_entries == null) {
      // Wait for the catalog response; fall through to the no-path dialog if
      // nothing arrives.
      await Future<void>.delayed(const Duration(milliseconds: 400));
      if (!mounted) return;
    }
    final path = _resolveSideloadPath();
    if (!mounted) return;
    if (path == null) {
      _showNoSideloadPath(l10n, widget.packageName);
      return;
    }
    final isDirectory = SideloadUtils.isDirectoryValid(path);
    final size = SideloadUtils.calculateSize(path, isDirectory);
    final proceed = await SideloadUtils.confirmIfLowSpace(context, size);
    if (!proceed || !mounted) return;
    SideloadUtils.installApp(path, isDirectory,
        packageName: widget.packageName);
  }

  /// Installs the resolved APK + OBBs via the on-device Shizuku UserService.
  Future<void> _installViaShizuku(AppLocalizations l10n) async {
    _requestEntries();
    if (_entries == null) {
      await Future<void>.delayed(const Duration(milliseconds: 400));
      if (!mounted) return;
    }
    final path = _resolveSideloadPath();
    if (!mounted) return;
    if (path == null) {
      _showNoSideloadPath(l10n, widget.packageName);
      return;
    }
    final isDirectory = SideloadUtils.isDirectoryValid(path);
    final size = SideloadUtils.calculateSize(path, isDirectory);
    final proceed = await SideloadUtils.confirmIfLowSpace(context, size);
    if (!proceed || !mounted) return;
    SideloadUtils.installApp(path, isDirectory,
        packageName: widget.packageName);
  }

  /// Opens the wired USB-C bridge and connects over it.
  ///
  /// The Kotlin side claims the headset's ADB interface and pumps its bulk
  /// endpoints to a loopback socket; Rust then dials that port exactly like a
  /// wireless endpoint. No IP, no adb server, no adb binary.
  Future<void> _connectOverUsb() async {
    final channel = const MethodChannel('yaas/usb');
    final key = 'install-to-headset-usb-${DateTime.now().microsecondsSinceEpoch}';
    setState(() {
      _connectKey = key;
      _busy = true;
    });
    try {
      final devices = await channel.invokeListMethod<Map<dynamic, dynamic>>(
        'describeUsbDevices',
      );
      final all = (devices ?? const <Map<dynamic, dynamic>>[]);
      final adb = all.where((d) => d['hasAdb'] == true).toList(growable: false);
      if (adb.isEmpty) {
        if (!mounted) return;
        setState(() => _busy = false);
        _showDialog('No headset found on USB', _describeUsbFailure(all));
        return;
      }
      final port = await channel.invokeMethod<int>('openUsbAdb', {
        'deviceName': adb.first['deviceName'],
      });
      if (port == null) {
        throw StateError('USB bridge did not return a port');
      }
      final endpoint = 'usb:$port';
      if (!mounted) return;
      setState(() {
        _lastEndpoint = endpoint;
        _pendingEndpoint = endpoint;
        _inProcessConnected = true;
        _busy = false;
      });
      AdbRequest(
        command: AdbCommandConnectWireless(value: endpoint),
        commandKey: key,
      ).sendSignalToRust();
    } on PlatformException catch (e) {
      if (!mounted) return;
      setState(() => _busy = false);
      _showDialog('USB connection failed', e.message ?? e.code);
    } catch (e) {
      if (!mounted) return;
      setState(() => _busy = false);
      _showDialog('USB connection failed', '$e');
    }
  }

  /// Turns the USB inventory into an explanation the user can act on.
  ///
  /// "Detected by other sideloaders but not here" is almost always one of:
  /// the device has a usable interface but no permission grant yet, the
  /// device exposes no vendor-specific bulk pair (so it is not in ADB mode),
  /// or Android has not enumerated it at all.
  String _describeUsbFailure(List<Map<dynamic, dynamic>> devices) {
    if (devices.isEmpty) {
      return 'Android reports no USB devices at all.\n\n'
          'This is the system not seeing the headset, not the app: use a '
          'data-capable cable (some USB-C cables are charge-only), plug '
          'directly into the phone without a hub or adapter, and check that '
          'USB debugging is enabled inside the headset.';
    }
    final buffer = StringBuffer();
    buffer.writeln(
      'Android sees ${devices.length} USB device(s) but none exposes an ADB '
      'interface:',
    );
    for (final d in devices) {
      final vid = (d['vendorId'] as int?)?.toRadixString(16).padLeft(4, '0');
      final pid = (d['productId'] as int?)?.toRadixString(16).padLeft(4, '0');
      buffer.writeln(
        '\n• ${d['deviceName']}  vid:0x$vid pid:0x$pid  '
        'interfaces:${d['interfaceCount']}  '
        'granted:${d['hasPermission']}',
      );
      final interfaces = d['interfaces'];
      if (interfaces is List) {
        for (final raw in interfaces) {
          if (raw is! Map) continue;
          final cls = (raw['class'] as int?)?.toRadixString(16).padLeft(2, '0');
          final sub =
              (raw['subclass'] as int?)?.toRadixString(16).padLeft(2, '0');
          final proto =
              (raw['protocol'] as int?)?.toRadixString(16).padLeft(2, '0');
          buffer.writeln(
            '     iface ${raw['index']}: class:0x$cls sub:0x$sub '
            'proto:0x$proto bulk:${raw['bulkInOut']}',
          );
        }
      }
    }
    buffer.writeln(
      '\nAn ADB interface is class 0xff / subclass 0x42 / protocol 0x01 with '
      'a bulk IN+OUT pair. If yours shows different values, the headset is '
      'not in debug mode — enable Developer Mode and USB debugging inside '
      'the headset, then reconnect the cable.',
    );
    return buffer.toString();
  }

  void _showDialog(String title, String body) {
    if (!mounted) return;
    showDialog<void>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(title),
        content: Text(body),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(context).pop(),
            child: Text(AppLocalizations.of(context).commonClose),
          ),
        ],
      ),
    );
  }

  Future<void> _promptAndConnect() async {
    final l10n = AppLocalizations.of(context);
    final deviceState = context.read<DeviceState>();
    final controller = TextEditingController();
    final endpoint = await showDialog<String>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(l10n.connectHeadsetTitle),
        content: TextField(
          controller: controller,
          autofocus: true,
          keyboardType: TextInputType.url,
          decoration: InputDecoration(hintText: l10n.connectHeadsetHint),
          onSubmitted: (value) => Navigator.of(context).pop(value),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(context).pop(),
            child: Text(l10n.commonCancel),
          ),
          // Wired: the headset is reachable over the USB-C cable with no IP
          // at all. The Kotlin side claims the device's ADB interface and
          // exposes it on a loopback port; Rust treats it as `usb:<port>`.
          if (Platform.isAndroid)
            TextButton.icon(
              onPressed: () => Navigator.of(context).pop(_usbSentinel),
              icon: const Icon(Icons.usb),
              label: const Text('Use USB'),
            ),
          FilledButton(
            onPressed: () => Navigator.of(context).pop(controller.text),
            child: Text(l10n.connectHeadsetAction),
          ),
        ],
      ),
    );
    controller.dispose();
    if (!mounted) return;
    final target = endpoint?.trim() ?? '';
    if (target.isEmpty) return;
    if (target == _usbSentinel) {
      await _connectOverUsb();
      return;
    }
    final key = 'install-to-headset-connect-${DateTime.now().microsecondsSinceEpoch}';
    setState(() {
      _connectKey = key;
      _pendingEndpoint = target;
      _busy = true;
    });
    AdbRequest(
      command: AdbCommandConnectWireless(value: target),
      commandKey: key,
    ).sendSignalToRust();
    if (!deviceState.isConnected) {
      // The device list signal flips `isConnected` asynchronously; the user
      // can press again once the headset appears.
      setState(() => _busy = false);
    }
  }

  /// Installs the resolved APK over the in-process ADB session (#8).
  Future<void> _installOverInProcess(AppLocalizations l10n) async {
    final endpoint = _lastEndpoint!;
    _requestEntries();
    if (_entries == null) {
      await Future<void>.delayed(const Duration(milliseconds: 400));
      if (!mounted) return;
    }
    String? path = _resolveSideloadPath();
    if (!mounted) return;
    if (path == null) {
      _showNoSideloadPath(l10n, widget.packageName);
      return;
    }
    // Only single APKs are supported in-process for now; sideload folders
    // with OBB layouts still need the desktop adb-server flow.
    if (SideloadUtils.isDirectoryValid(path)) {
      final apk = _firstApkInDir(path);
      if (apk == null) {
        _showNoSideloadPath(l10n, widget.packageName);
        return;
      }
      path = apk;
    }
    final size = SideloadUtils.calculateSize(path, false);
    final proceed = await SideloadUtils.confirmIfLowSpace(context, size);
    if (!proceed || !mounted) return;
    final key =
        'install-to-headset-apk-${DateTime.now().microsecondsSinceEpoch}';
    setState(() {
      _installKey = key;
      _busy = true;
    });
    AdbRequest(
      command: AdbCommandInstallWirelessApk(
        endpoint: endpoint,
        apkPath: path,
      ),
      commandKey: key,
    ).sendSignalToRust();
  }

  void _showNoSideloadPath(AppLocalizations l10n, String packageName) {
    showDialog(
      context: context,
      builder: (context) => AlertDialog(
        title: Text(l10n.installToHeadset),
        content: Text('${l10n.installToHeadsetNoPathHint} ($packageName)'),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(context).pop(),
            child: Text(l10n.commonClose),
          ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context);
    return IconButton(
      icon: _busy
          ? const SizedBox(
              width: 20,
              height: 20,
              child: CircularProgressIndicator(strokeWidth: 2),
            )
          : Icon(widget.icon),
      tooltip: widget.tooltip ?? l10n.installToHeadset,
      onPressed: _busy ? null : _onPressed,
    );
  }
}
