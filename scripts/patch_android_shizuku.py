#!/usr/bin/env python3
"""Add Shizuku API + provider to the generated Flutter Android app.

Shizuku4Quest keeps the stock `moe.shizuku.privileged.api` app id, so the
official Rikka Shizuku API works on a standalone Quest 3 / 3S. The provider
is what delivers the Shizuku binder to YAAS at app startup; without it
`Shizuku.pingBinder()` is always 0.

Usage: patch_android_shizuku.py <android-dir>
"""

import os
import sys

SHIZUKU_VERSION = "13.1.5"
DEPS = (
    f'implementation("dev.rikka.shizuku:api:{SHIZUKU_VERSION}")\n'
    f'    implementation("dev.rikka.shizuku:provider:{SHIZUKU_VERSION}")'
)

PROVIDER_XML = '''    <provider
        android:name="rikka.shizuku.ShizukuProvider"
        android:authorities="${applicationId}.shizuku"
        android:multiprocess="false"
        android:enabled="true"
        android:exported="true"
        android:permission="android.permission.INTERACT_ACROSS_USERS_FULL" />
'''


SERVICE_XML = (
    '    <service android:name=".YaasShizukuService" '
    'android:exported="false" />\n'
)

CALLBACK_AIDL = '''oneway interface IYaasShizukuCallback {
    void onLine(String line);
}
'''

SERVICE_AIDL = '''interface IYaasShizukuService {
    int runShell(String script, IYaasShizukuCallback cb);
}
'''

# AGP 8.12 does not create the AIDL compile task unless the feature is enabled.
GRADLE_AIDL_FEATURE = '''
android {
    buildFeatures {
        aidl = true
    }
}
'''


def patch_manifest(manifest_path: str) -> bool:
    with open(manifest_path, encoding="utf-8") as handle:
        text = handle.read()
    if "rikka.shizuku.ShizukuProvider" in text:
        return False
    if "</application>" not in text:
        raise SystemExit("no </application> found in " + manifest_path)
    text = text.replace("</application>", PROVIDER_XML + "</application>", 1)
    if 'android:name=".YaasShizukuService"' not in text:
        text = text.replace("</application>", SERVICE_XML + "</application>", 1)
    with open(manifest_path, "w", encoding="utf-8") as handle:
        handle.write(text)
    return True


def write_aidl(android_dir: str) -> bool:
    """AIDL contracts for the Shizuku user service and its progress callback."""
    import re

    gradle_path = os.path.join(android_dir, "app", "build.gradle.kts")
    text = open(gradle_path, encoding="utf-8").read()
    match = re.search(r'namespace\s*=\s*"([^"]+)"', text)
    if match is None:
        print("namespace not found in", gradle_path, file=sys.stderr)
        return False
    pkg = match.group(1)
    aidl_dir = os.path.join(
        android_dir, "app", "src", "main", "aidl", *pkg.split(".")
    )
    os.makedirs(aidl_dir, exist_ok=True)
    for name, body in (
        ("IYaasShizukuCallback.aidl", CALLBACK_AIDL),
        ("IYaasShizukuService.aidl", SERVICE_AIDL),
    ):
        path = os.path.join(aidl_dir, name)
        if not os.path.exists(path):
            body_text = body
            if name == "IYaasShizukuService.aidl":
                # AIDL requires an explicit import even for same-package types.
                body_text = body.replace(
                    "interface IYaasShizukuService",
                    "import " + pkg + ".IYaasShizukuCallback;\n\ninterface IYaasShizukuService",
                )
            with open(path, "w", encoding="utf-8") as handle:
                handle.write("package " + pkg + ";\n\n" + body_text)
    print("AIDL written for", pkg)
    return True


def patch_gradle(android_dir: str) -> bool:
    import re

    for name in ("build.gradle.kts", "build.gradle"):
        gradle_path = os.path.join(android_dir, "app", name)
        if not os.path.exists(gradle_path):
            continue
        with open(gradle_path, encoding="utf-8") as handle:
            text = handle.read()
        if "dev.rikka.shizuku" in text:
            return False
        match = re.search(r"dependencies\s*\{", text)
        if match is None:
            # Flutter 3.47's app/build.gradle.kts template has no dependencies
            # block; appending a top-level one is valid Kotlin DSL.
            text = text.rstrip() + "\n\ndependencies {\n    " + DEPS + "\n}\n"
        else:
            at = match.end()
            text = text[:at] + "\n    " + DEPS + text[at:]
        with open(gradle_path, "w", encoding="utf-8") as handle:
            handle.write(text.rstrip() + GRADLE_AIDL_FEATURE)
        return True
    return False


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch_android_shizuku.py <android-dir>", file=sys.stderr)
        return 2
    android_dir = sys.argv[1]
    manifest = os.path.join(android_dir, "app", "src", "main", "AndroidManifest.xml")
    if not os.path.exists(manifest):
        print("manifest not found:", manifest, file=sys.stderr)
        return 1
    print("manifest provider injected:", patch_manifest(manifest))
    print("Shizuku dependencies added:", patch_gradle(android_dir))
    print("Shizuku AIDL written:", write_aidl(android_dir))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
