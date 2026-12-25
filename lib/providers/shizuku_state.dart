import 'package:flutter/foundation.dart';

import '../services/shizuku_installer.dart';

/// Exposes whether YAAS is running on a standalone Quest with shizuku4quest
/// ready (paired, running, and authorized for this app).
///
/// A standalone Quest has no ADB server/device, so `DeviceState.isConnected`
/// is always false there. Install UI gates must accept either an ADB device or
/// `ShizukuState.ready`, otherwise the Shizuku install path is unreachable.
class ShizukuState extends ChangeNotifier {
  ShizukuState() {
    ShizukuInstaller.readyNotifier.addListener(_onReadyChanged);
  }

  bool get ready => ShizukuInstaller.readyNotifier.value;

  void _onReadyChanged() => notifyListeners();

  Future<void> refresh() => ShizukuInstaller.refreshReady();

  @override
  void dispose() {
    ShizukuInstaller.readyNotifier.removeListener(_onReadyChanged);
    super.dispose();
  }
}
