import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:provider/provider.dart';
import 'package:rinf/rinf.dart';

import '../../providers/device_state.dart';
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

    // In-process session (#8): install straight over the held connection.
    if (!context.read<DeviceState>().isConnected &&
        _inProcessConnected &&
        _lastEndpoint != null) {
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
    SideloadUtils.installApp(path, isDirectory);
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
