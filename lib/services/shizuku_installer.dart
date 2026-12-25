import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

/// Standalone Quest local install path.
///
/// YAAS running *on* a Quest (with shizuku4quest paired and granted) has no
/// phone acting as an ADB host. Shizuku's shell process can run `pm install -r`
/// and write `/sdcard/Android/obb/<pkg>/`, which Horizon OS v67+ blocks for
/// ordinary apps. All ADB-over-USB/wireless install logic stays untouched for
/// the phone-as-host case.
class ShizukuInstaller {
  static const MethodChannel _channel = MethodChannel('yaas/shizuku');

  /// Whether this device is a standalone Quest with Shizuku paired + granted.
  static final ValueNotifier<bool> readyNotifier = ValueNotifier<bool>(false);

  static Future<void> refreshReady() async {
    final value = await isStandaloneQuestReady();
    if (readyNotifier.value != value) readyNotifier.value = value;
  }

  static bool _handlerRegistered = false;

  /// Shizuku status plus standalone-Quest detection from the Android side.
  static Future<Map<String, dynamic>> status() async {
    final result = await _channel.invokeMapMethod<String, dynamic>('status');
    return result ?? const <String, dynamic>{};
  }

  static Future<bool> requestPermission() async {
    try {
      final result = await _channel.invokeMethod<bool>('requestPermission');
      return result == true;
    } on PlatformException catch (e) {
      debugPrint('Shizuku permission request failed: ${e.code} ${e.message}');
      return false;
    }
  }

  /// True only when YAAS itself is running on a Quest with Shizuku ready.
  /// A phone connected to a Quest over USB reports `isQuest: false`, so it
  /// keeps the existing in-process ADB install pipeline.
  static Future<bool> isStandaloneQuestReady() async {
    if (!Platform.isAndroid) return false;
    try {
      final s = await status();
      return s['isQuest'] == true &&
          s['available'] == true &&
          s['permissionGranted'] == true;
    } catch (_) {
      return false;
    }
  }

  /// Collects the APK and every OBB under `path`, at any depth.
  ///
  /// Matches the Rust `collect_obbs` walk: Quest packs nest OBBs under
  /// `Android/obb/<package>/`, which a top-level scan silently misses.
  static ({String apk, List<String> obbs}) _collectFiles(String path) {
    final apk = <String>[];
    final obbs = <String>[];
    if (File(path).existsSync()) {
      if (path.toLowerCase().endsWith('.apk')) apk.add(path);
      return (apk: apk.isEmpty ? '' : apk.first, obbs: obbs);
    }
    final dir = Directory(path);
    if (!dir.existsSync()) return (apk: '', obbs: obbs);
    final stack = <Directory>[dir];
    while (stack.isNotEmpty) {
      final current = stack.removeLast();
      try {
        for (final entity in current.listSync(recursive: false)) {
          if (entity is Directory) {
            stack.add(entity);
          } else if (entity is File) {
            final lower = entity.path.toLowerCase();
            if (lower.endsWith('.apk')) {
              apk.add(entity.path);
            } else if (lower.endsWith('.obb')) {
              obbs.add(entity.path);
            }
          }
        }
      } catch (e) {
        debugPrint('Shizuku scan skipped ${current.path}: $e');
      }
    }
    apk.sort();
    obbs.sort();
    return (apk: apk.isEmpty ? '' : apk.first, obbs: obbs);
  }

  /// Attempts an on-device Shizuku install.
  ///
  /// Returns `true` if handled (including failure, which is reported via the
  /// progress channel and returned in the error message), `false` if this is
  /// not a standalone Quest with Shizuku so the caller should use the ADB task.
  static Future<bool> tryInstall(
    String path, {
    String? packageName,
  }) async {
    if (!Platform.isAndroid) return false;
    Map<String, dynamic> s;
    try {
      s = await status();
    } catch (_) {
      return false;
    }
    if (s['isQuest'] != true || s['available'] != true) return false;

    if (!_handlerRegistered) {
      _handlerRegistered = true;
      _channel.setMethodCallHandler((call) async {
        if (call.method == 'progress') {
          debugPrint('Shizuku install ${call.arguments}');
        }
        return null;
      });
    }

    if (s['permissionGranted'] != true) {
      final granted = await requestPermission();
      await refreshReady();
      if (!granted) {
        debugPrint('Shizuku permission denied; cannot install on-device');
        // Still handled: don't silently fall back to pushing from a headset to
        // itself over loopback ADB.
        return true;
      }
    }

    final files = _collectFiles(path);
    if (files.apk.isEmpty) {
      debugPrint('Shizuku install: no .apk found in $path');
      return true;
    }

    try {
      await _channel.invokeMethod<bool>('installSideload', {
        'apkPath': files.apk,
        'obbPaths': files.obbs,
        'packageName': packageName,
      });
      return true;
    } on PlatformException catch (e) {
      debugPrint('Shizuku install failed: ${e.code} ${e.message}');
      return true;
    }
  }
}
