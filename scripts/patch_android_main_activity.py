#!/usr/bin/env python3
"""Rewrite the generated Flutter MainActivity.kt for Android.

The Rust core discovers Meta Quest devices over mDNS (_adb._tcp). Android
drops multicast packets unless the app holds a WifiManager.MulticastLock, so
without this no device is ever discovered on Android.

The lock is reference-counted and released when the process dies, so
acquiring it once in onCreate covers the whole app lifetime.

Usage: patch_android_main_activity.py <path/to/MainActivity.kt>
"""
import re
import sys

KOTLIN_TEMPLATE = '''package {pkg}

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Bundle
import io.flutter.embedding.android.FlutterActivity

class MainActivity : FlutterActivity() {{
    override fun onCreate(savedInstanceState: Bundle?) {{
        super.onCreate(savedInstanceState)
        // Keep mDNS device discovery alive: Android drops multicast traffic
        // unless the app holds a multicast lock.
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        val multicastLock = wifi.createMulticastLock("yaas-mdns")
        multicastLock.setReferenceCounted(true)
        multicastLock.acquire()
    }}
}}
'''


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch_android_main_activity.py <MainActivity.kt>", file=sys.stderr)
        return 2
    path = sys.argv[1]
    with open(path, encoding="utf-8") as handle:
        text = handle.read()

    if "MulticastLock" in text:
        print("already patched:", path)
        return 0

    match = re.search(r"^package\s+([\w.]+)", text, re.M)
    if not match:
        print("could not find package declaration in", path, file=sys.stderr)
        return 1

    source = KOTLIN_TEMPLATE.format(pkg=match.group(1))
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(source)
    print(source)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
