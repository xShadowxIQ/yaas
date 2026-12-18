# APPLIED -- #10 Manage-tab / Downloads-screen install of a downloaded release

Parent-applied (salvaged from the rate-limited wt2-10 lane, then fixed by hand).

## STATUS
APPLIED (pending merge after LANE #8 lands -- both touch manage_apps_screen.dart)

## FIXES MADE TO THE SALVAGED PATCH
1. `final List<DownloadEntry> _downloads` was reassigned inside setState -> removed `final`
   (compile error: "final field cannot be assigned").
2. `entry.versionCode ?? ''` mixed `int?` with `String` -> `entry.versionCode?.toString() ?? ''`
   (compile error: String is not assignable to int).
3. Added `import 'dart:async';`, stored the `DownloadsChanged.rustSignalStream`
   subscription in `_downloadsSub` and cancelled it in `dispose()` (the salvaged
   patch leaked a stream subscription on every screen disposal).
4. Downloads-screen tile: kept the short folder NAME in the subtitle and used the
   full release path only for the install action (the salvage displayed a raw
   absolute path in the subtitle).

## FILES
- lib/widgets/screens/manage_apps_screen.dart  (pending-downloads cards + Install button)
- lib/widgets/screens/downloads_screen.dart    (install the release FOLDER incl. OBB instead of the lone apk)

## BEHAVIOUR
- Manage tab lists download entries whose package is not installed and offers
  Install -> SideloadUtils.installApp(entry.path, true) -> TaskInstallLocalApp
  (installs the release directory so the OBB next to the apk is pushed too).
- Downloads screen "Install a downloaded game directly" now installs the release
  FOLDER (the matched DownloadEntry) instead of the standalone apk, so OBB files
  are included.

## API FACTS VERIFIED AGAINST THE RUST SOURCE (native/hub/src/models/signals/downloads_local.rs)
- DownloadEntry { path, name, timestamp, total_size: u64, package_name: Option<String>, version_code: Option<u32> }
- GetDownloadsRequest (DartSignal) / GetDownloadsResponse { entries, error } (RustSignal) / DownloadsChanged (RustSignal)
- SideloadUtils.installApp(String path, bool isDirectory) -> TaskInstallLocalApp | TaskInstallApk
- l10n keys detailsPackageName / detailsVersion exist in BOTH app_localizations_en.dart and app_localizations_ru.dart

## DEFERRED
- Dart compile gate happens in CI (`rinf gen` regenerates lib/src/bindings/, which
  is not committed, so no local dart analyze is possible on this host).
- Merge order: LANE #8 (Quest Manage-tab wiring) must land first; this branch is
  rebased/resolved on top of it.
