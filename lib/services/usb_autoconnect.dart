import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../src/bindings/bindings.dart';

/// Connects a wired USB-C headset automatically.
///
/// On desktop an adb server detects devices on its own. On Android there is no
/// server, so without this the app sat at `NoDevices` until the user opened the
/// install dialog and tapped "Use USB" — plugging the cable in did nothing.
///
/// This service listens for the USB attach/detach broadcasts relayed by the
/// Kotlin side, opens the loopback bridge over the headset's ADB interface, and
/// hands Rust a `usb:<port>` endpoint. Once connected the normal device tracker
/// picks the session up and the UI updates by itself.
class UsbAutoConnect extends ChangeNotifier {
  static const MethodChannel _channel = MethodChannel('yaas/usb');

  /// Endpoint of the live in-process session (`usb:<port>`), if any.
  ///
  /// Android has no adb server, so `DeviceState` (fed by DeviceChangedEvent)
  /// never reports a device. Widgets that gate on "is a device connected"
  /// must read this instead.
  String? _endpoint;
  String? get endpoint => _endpoint;

  bool get isConnected => _endpoint != null;
  bool _connecting = false;
  bool _started = false;
  Timer? _retry;

  Future<void> start() async {
    if (_started || !Platform.isAndroid) return;
    _started = true;

    _channel.setMethodCallHandler((call) async {
      switch (call.method) {
        case 'onUsbAttached':
          final args = call.arguments;
          final hasAdb = args is Map && args['hasAdb'] == true;
          if (hasAdb) {
            await _connect();
          } else {
            // Device appeared but exposes no ADB interface: it may still be
            // enumerating (headsets re-enumerate when debug mode is enabled).
            _scheduleRetry();
          }
        case 'onUsbDetached':
          _retry?.cancel();
          _retry = null;
          if (_endpoint != null) {
            _endpoint = null;
            notifyListeners();
          }
        default:
      }
      return null;
    });

    // A cable plugged in before the app started produces no attach broadcast.
    await _connect();
  }

  /// Retries a few times: a headset that was just switched into debug mode
  /// re-enumerates, and the ADB interface only appears after that.
  void _scheduleRetry() {
    _retry?.cancel();
    var attempts = 0;
    _retry = Timer.periodic(const Duration(seconds: 3), (timer) async {
      attempts++;
      if (attempts > 5) {
        timer.cancel();
        _retry = null;
        return;
      }
      final connected = await _connect();
      if (connected) {
        timer.cancel();
        _retry = null;
      }
    });
  }

  Future<bool> _connect() async {
    if (_connecting || _endpoint != null) return _endpoint != null;
    _connecting = true;
    try {
      final devices =
          await _channel.invokeListMethod<Map<dynamic, dynamic>>(
                'describeUsbDevices',
              ) ??
              const <Map<dynamic, dynamic>>[];
      final adb = devices.where((d) => d['hasAdb'] == true).toList();
      if (adb.isEmpty) return false;

      final port = await _channel.invokeMethod<int>('openUsbAdb', {
        'deviceName': adb.first['deviceName'],
      });
      if (port == null) return false;

      final endpoint = 'usb:$port';
      _endpoint = endpoint;
      notifyListeners();
      AdbRequest(
        command: AdbCommandConnectWireless(value: endpoint),
        commandKey: 'usb-autoconnect-$port',
      ).sendSignalToRust();
      return true;
    } on PlatformException {
      return false;
    } catch (_) {
      return false;
    } finally {
      _connecting = false;
    }
  }

  void dispose() {
    _retry?.cancel();
    _retry = null;
    _channel.setMethodCallHandler(null);
  }
}
