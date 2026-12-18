# YAAS Android v0.9.0

## Find and install downloaded games
- The Downloads screen now scans the whole download tree and shows an
  **"APK files found"** card with every installer it locates — name, folder and a
  one-tap **Install** (sideload) button. This solves the "the game downloaded as
  a YAAS file and I can't find it" problem: on Android 13 the system Files app
  cannot browse `Android/data/<package>`, so the app lists the installable games
  for you.
- The folder button on Android refreshes that list and copies the path, instead
  of silently doing nothing.

## Downloads that finished but restarted instead of extracting
- The final folder swap (extracted temp dir → download folder) deleted the old
  folder in place first. On Android shared storage that delete can fail with
  EBUSY/EPERM when an APK from the old download is still open in the system
  package installer — the error landed *after* a successful download+extract and
  the task restarted the whole transfer. The swap now renames the old tree aside
  atomically, moves the new one into place, and cleans the old tree best-effort.

## Wi-Fi cuts and resume
- Transient network retries are much more patient (up to ~30 minutes of outage)
  while the status shows "Waiting for network (resuming download)"; a dead
  connection still errors into the retry loop via the connect/header/idle
  timeouts instead of hanging at 0%.

## Phone layout
- Available Apps and Downloads cards no longer crush text to one character per
  line or clip the Install button on narrow screens. Compact icon actions,
  wrapping metadata/chips, and long-press menu for Details / Download-to-computer.
  Desktop/wide layout is unchanged.

## Notes
- The in-app updater still targets the desktop release feed; on Android use the
  release page to update (the app will open the fork's releases). Retargeting the
  updater and a system file-manager intent are the next items.
- Installs over v0.8.x with the same release key; versionCode base 90
  (arm64 2090).
