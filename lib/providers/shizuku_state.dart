import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:rinf/rinf.dart';

import '../src/bindings/bindings.dart';
import '../services/shizuku_installer.dart';
import '../utils/sideload_utils.dart';

/// Exposes whether YAAS is running on a standalone Quest with shizuku4quest
/// ready (paired, running, and authorized for this app).
///
/// A standalone Quest has no ADB server/device, so `DeviceState.isConnected`
/// is always false there. Install UI gates must accept either an ADB device or
/// `ShizukuState.ready`, otherwise the Shizuku install path is unreachable.
class ShizukuState extends ChangeNotifier {
  ShizukuState() {
    ShizukuInstaller.readyNotifier.addListener(_onReadyChanged);
    _taskSub = TaskProgress.rustSignalStream.listen(_onTaskProgress);
  }

  late final StreamSubscription<RustSignalPack<TaskProgress>> _taskSub;
  final Map<String, String> _pendingInstalls = {};

  bool get ready => ShizukuInstaller.readyNotifier.value;

  void _onReadyChanged() => notifyListeners();

  Future<void> refresh() => ShizukuInstaller.refreshReady();

  /// Downloads an app and then installs it via Shizuku on a standalone Quest.
  ///
  /// Rust's `TaskDownloadInstall` calls `adb_service.current_device()` after
  /// the download, which always fails on a standalone Quest. Use a plain
  /// `TaskDownload` here and install the completed folder on the Dart side.
  void startDownloadInstall({
    required String fullName,
    required String truePackageName,
  }) {
    _pendingInstalls[fullName] = truePackageName;
    TaskRequest(
      task: TaskDownload(field0: fullName, field1: truePackageName),
    ).sendSignalToRust();
  }

  void _onTaskProgress(RustSignalPack<TaskProgress> event) {
    final p = event.message;
    if (p.taskKind != TaskKind.download ||
        p.status != TaskStatus.completed ||
        p.taskName == null) {
      return;
    }
    final packageName = _pendingInstalls.remove(p.taskName!);
    if (packageName != null) {
      _installDownloaded(p.taskName!, packageName);
    }
  }

  Future<void> _installDownloaded(
    String fullName,
    String packageName,
  ) async {
    final leaf = packageName.toLowerCase().split('.').last;
    GetDownloadsResponse.rustSignalStream.take(1).listen((event) {
      final entries = event.message.entries;
      DownloadEntry? match;
      for (final e in entries) {
        final pkg = e.packageName?.toLowerCase() ?? '';
        final name = e.name.toLowerCase();
        if (pkg == packageName.toLowerCase() ||
            name.contains(fullName.toLowerCase()) ||
            name.contains(leaf)) {
          match = e;
          break;
        }
      }
      if (match != null) {
        SideloadUtils.installApp(match!.path, true,
            packageName: packageName);
      }
    });
    GetDownloadsRequest().sendSignalToRust();
  }

  @override
  void dispose() {
    ShizukuInstaller.readyNotifier.removeListener(_onReadyChanged);
    _taskSub.cancel();
    super.dispose();
  }
}
