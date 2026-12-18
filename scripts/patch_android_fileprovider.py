#!/usr/bin/env python3
"""Add FileProvider support to the generated Flutter Android app.

The android/ directory is produced by `flutter create` at build time, so the
provider declaration, the path resource and the androidx.core dependency have
to be injected here instead of being committed to the repository.

Usage: patch_android_fileprovider.py <android-dir>
"""

import os
import sys

PROVIDER_XML = '''    <provider
        android:name="androidx.core.content.FileProvider"
        android:authorities="${applicationId}.fileprovider"
        android:exported="false"
        android:grantUriPermissions="true">
        <meta-data
            android:name="android.support.FILE_PROVIDER_PATHS"
            android:resource="@xml/file_paths" />
    </provider>
'''

FILE_PATHS_XML = '''<?xml version="1.0" encoding="utf-8"?>
<paths xmlns:android="http://schemas.android.com/apk/res/android">
    <files-path name="internal_files" path="." />
    <cache-path name="internal_cache" path="." />
    <external-path name="external" path="." />
    <external-files-path name="external_files" path="." />
    <external-cache-path name="external_cache" path="." />
</paths>
'''

CORE_DEP = 'implementation("androidx.core:core-ktx:1.13.1")'


def patch_manifest(manifest_path: str) -> bool:
    with open(manifest_path, encoding="utf-8") as handle:
        text = handle.read()
    if "androidx.core.content.FileProvider" in text:
        return False
    if "</application>" not in text:
        raise SystemExit("no </application> found in " + manifest_path)
    text = text.replace("</application>", PROVIDER_XML + "</application>", 1)
    with open(manifest_path, "w", encoding="utf-8") as handle:
        handle.write(text)
    return True


def write_file_paths(xml_path: str) -> bool:
    if os.path.exists(xml_path):
        return False
    os.makedirs(os.path.dirname(xml_path), exist_ok=True)
    with open(xml_path, "w", encoding="utf-8") as handle:
        handle.write(FILE_PATHS_XML)
    return True


def patch_gradle(android_dir: str) -> bool:
    for name in ("build.gradle.kts", "build.gradle"):
        gradle_path = os.path.join(android_dir, "app", name)
        if not os.path.exists(gradle_path):
            continue
        with open(gradle_path, encoding="utf-8") as handle:
            text = handle.read()
        if "androidx.core" in text:
            return False
        if "dependencies {" not in text:
            return False
        text = text.replace("dependencies {", "dependencies {\n    " + CORE_DEP, 1)
        with open(gradle_path, "w", encoding="utf-8") as handle:
            handle.write(text)
        return True
    return False


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch_android_fileprovider.py <android-dir>", file=sys.stderr)
        return 2
    android_dir = sys.argv[1]
    manifest = os.path.join(android_dir, "app", "src", "main", "AndroidManifest.xml")
    xml_path = os.path.join(android_dir, "app", "src", "main", "res", "xml", "file_paths.xml")
    if not os.path.exists(manifest):
        print("manifest not found:", manifest, file=sys.stderr)
        return 1
    print("manifest provider injected:", patch_manifest(manifest))
    print("res/xml/file_paths.xml written:", write_file_paths(xml_path))
    print("androidx.core dependency added:", patch_gradle(android_dir))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
