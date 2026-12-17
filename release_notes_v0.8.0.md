## YAAS Android v0.8.0 — installable upgrades (stable signing key, real versionCode)

v0.7.0 could not be installed on top of v0.5.0. The APK itself was fine
(SHA-256 matched, `apksigner verify` and `zipalign -c` passed); the build
pipeline was the problem. Three defects, all fixed here.

### What was broken
1. **Every CI run signed with a different key.** Flutter's template signs
   release builds with the *debug* keystore, and a GitHub runner regenerates
   that keystore on every run. v0.5.0 was signed with `7a2568…`, v0.7.0 with
   `006240…`. Android refuses to replace an app with a differently signed
   one (`INSTALL_FAILED_UPDATE_INCOMPATIBLE`), so the new build could not go
   over the working one.
2. **Every release shipped `versionCode=1`.** Android only accepts an
   install whose `versionCode` is greater than the installed one. With the
   code frozen at 1, v0.7.0 was not "newer" than v0.5.0.
3. **The only artifact was a 112 MB universal APK.** Large downloads on a
   phone are slow and easy to corrupt in transit, and a corrupt download is
   exactly what Android reports as an invalid package.

### Fixed
- **Stable release signing key** stored in the repo secrets (never in the
  repo). `scripts/patch_android_signing.py` writes `android/key.properties`
  and points the `release` build type at a `release` signing config, so every
  future release is signed with the same key and installs over the previous
  one. CI asserts the signer's SHA-256 fingerprint and fails the build if it
  is not the expected key.
- **`versionCode` now increases per release** (`80` here, version name
  `0.8.0`). CI fails the build if the `versionCode` is not above 1.
- **Per-ABI APKs** are published alongside the universal one:
  `arm64-v8a` (~45 MB), `armeabi-v7a`, `x86_64`. Most phones want the
  arm64 build; the universal APK stays available as a fallback.

### Install note
Because v0.5.0 was signed with a throwaway debug key, **uninstall it once**
before installing v0.8.0 (Settings → Apps → YAAS → Uninstall, or
`adb uninstall io.github.skrimix.yaas.yaas`). After that, every future
release installs over the previous one normally.

### Verified
- CI: 6 new-repo pipeline tests + 2 Android path tests pass; the APK is
  built, and the release signer and `versionCode` are asserted.
