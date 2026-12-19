#!/usr/bin/env python3
"""Give the generated Android project a STABLE release signing config.

Why this exists
---------------
Flutter's template signs release builds with the *debug* keystore, and on a
CI runner that keystore is regenerated on every run. Two consequences:

1. Every published APK has a different signer -> installing a new release
   over an older one fails with INSTALL_FAILED_UPDATE_INCOMPATIBLE
   ("signatures do not match"), so the user has to uninstall first.
2. With `versionCode` frozen at 1, Android also sees the new build as
   "not newer", which surfaces as a confusing install error.

This script writes `android/key.properties` (path + passwords from the
environment) and patches `android/app/build.gradle.kts` so the release build
type uses that keystore. The keystore itself is passed in as a secret, never
committed.

Usage (from the repo root, after `flutter create --platforms=android`):
    python3 scripts/patch_android_signing.py android
"""

import os
import re
import sys
from pathlib import Path

SIGNING_BLOCK = '''
    signingConfigs {
        create("release") {
            keyAlias = keystoreProperties["keyAlias"] as String
            keyPassword = keystoreProperties["keyPassword"] as String
            storeFile = file(keystoreProperties["storeFile"] as String)
            storePassword = keystoreProperties["storePassword"] as String
            // Sign with every scheme the platform supports. AGP drops v1 for
            // minSdk >= 24, but several OEM installers and file managers still
            // reject a v2-only APK ("package appears to be invalid"), so emit
            // v1 as well. v3 covers API 28+ key rotation metadata.
            enableV1Signing = true
            enableV2Signing = true
            enableV3Signing = true
        }
    }
'''

IMPORTS = "import java.io.FileInputStream\nimport java.util.Properties\n"


def fail(message: str) -> None:
    print("ERROR:", message, file=sys.stderr)
    raise SystemExit(1)


def write_key_properties(android_dir: Path) -> None:
    store_file = os.environ.get("KEYSTORE_FILE")
    store_pass = os.environ.get("KEYSTORE_PASSWORD")
    key_alias = os.environ.get("KEY_ALIAS")
    key_pass = os.environ.get("KEY_PASSWORD")
    missing = [
        name
        for name, value in (
            ("KEYSTORE_FILE", store_file),
            ("KEYSTORE_PASSWORD", store_pass),
            ("KEY_ALIAS", key_alias),
            ("KEY_PASSWORD", key_pass),
        )
        if not value
    ]
    if missing:
        fail("missing environment variables: " + ", ".join(missing))

    props = Path(android_dir) / "key.properties"
    props.write_text(
        "storePassword={}\nkeyPassword={}\nkeyAlias={}\nstoreFile={}\n".format(
            store_pass, key_pass, key_alias, store_file
        ),
        encoding="utf-8",
    )
    # The keystore must not be world readable in CI.
    os.chmod(props, 0o600)
    print("wrote", props)


def patch_build_gradle(gradle_path: Path) -> None:
    if not gradle_path.exists():
        fail("{} not found (run `flutter create --platforms=android` first)".format(gradle_path))
    text = gradle_path.read_text(encoding="utf-8")

    if "keystoreProperties" not in text:
        # 1) imports
        if "import java.util.Properties" not in text:
            lines = text.splitlines(keepends=True)
            insert_at = 0
            for index, line in enumerate(lines):
                if line.startswith("import "):
                    insert_at = index + 1
            lines.insert(insert_at, IMPORTS)
            text = "".join(lines)

        # 2) load the properties inside the android {} block
        marker = "android {\n"
        if marker not in text:
            fail("could not find the `android {` block in " + str(gradle_path))
        loader = (
            marker
            + "    val keystoreProperties = Properties()\n"
            + "    val keystorePropertiesFile = rootProject.file(\"key.properties\")\n"
            + "    if (keystorePropertiesFile.exists()) {\n"
            + "        keystoreProperties.load(FileInputStream(keystorePropertiesFile))\n"
            + "    }\n"
        )
        text = text.replace(marker, loader, 1)

        # 3) the signingConfigs block
        if "signingConfigs {" not in text:
            marker2 = "    buildTypes {\n"
            if marker2 not in text:
                fail("could not find the `buildTypes {` block in " + str(gradle_path))
            text = text.replace(marker2, SIGNING_BLOCK + "\n" + marker2, 1)

        # 4) release build type uses it
        text, count = re.subn(
            r'(release\s*\{[^}]*?)signingConfig\s*=\s*signingConfigs\.getByName\("debug"\)',
            r'\1signingConfig = signingConfigs.getByName("release")',
            text,
            count=1,
            flags=re.S,
        )
        if count == 0:
            # Template variants differ; patch the release block directly.
            text, count = re.subn(
                r"(release\s*\{\n)(\s*)//\s*signingConfig[^\n]*\n",
                r'\1\2signingConfig = signingConfigs.getByName("release")\n',
                text,
                count=1,
            )
        if count == 0:
            fail("could not point the release build type at the release signing config")

    gradle_path.write_text(text, encoding="utf-8")
    print("patched", gradle_path)


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: patch_android_signing.py <android-dir>", file=sys.stderr)
        return 2
    android_dir = Path(sys.argv[1]).resolve()
    if not android_dir.is_dir():
        fail("{} is not a directory".format(android_dir))
    write_key_properties(android_dir)
    patch_build_gradle(android_dir / "app" / "build.gradle.kts")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
