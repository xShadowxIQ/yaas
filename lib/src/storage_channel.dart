import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

/// Android Storage Access Framework directory picker (channel `yaas/storage`).
///
/// Returns a real filesystem path when the native side can resolve the picked
/// tree URI, or a raw `content://` URI string otherwise. Callers must treat
/// `content://` values as unsupported because Rust's `std::fs` cannot read
/// them.
class StorageChannel {
  static const MethodChannel _channel = MethodChannel('yaas/storage');

  /// Whether [path] is an absolute, existing filesystem directory.
  static bool isUsableFilesystemDirectory(String path) {
    if (path.isEmpty) return false;
    if (path.startsWith('content://')) return false;
    if (!path.startsWith('/')) return false;
    return Directory(path).existsSync();
  }

  /// Whether [path] is a SAF content URI that cannot be used by `std::fs`.
  static bool isContentUri(String path) => path.startsWith('content://');

  /// Opens the system folder picker and returns the chosen path or `null`.
  static Future<String?> pickDirectory() async {
    try {
      final result = await _channel.invokeMethod<String>('pickDirectory');
      if (result != null && result.isNotEmpty) {
        return result;
      }
    } on PlatformException catch (e) {
      debugPrint('[StorageChannel] Directory picker error: $e');
    } on MissingPluginException catch (e) {
      debugPrint('[StorageChannel] Directory picker unavailable: $e');
    }
    return null;
  }
}
