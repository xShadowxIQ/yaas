## YAAS Android v0.7.0 — resumable downloads, background-safe, shared-storage fix

Downloads now behave like a download manager, and downloads keep running when
the app goes to the background.

### Resumable downloads (the big one)
- Staged downloads write the package to a persistent
  `<downloads>/.yaas_partial/<blob>.part` with a `.state` marker of the byte
  ranges already received, instead of a throw-away temp file.
- If the connection drops mid-download the downloader keeps retrying with
  exponential backoff (2s → 30s) and shows
  `Waiting for network (resuming download)` in the notification; when the
  connection returns it continues from the last committed byte — no restart.
- The partial survives the app being killed/closed, so the next attempt
  resumes from disk. A marker that outlives a truncated container is discarded
  rather than resumed into a hole.
- Streamed mode has no random access, so it retries the whole transfer (up to
  8 attempts) instead.
- Permanent errors (non-206, wrong Content-Range, disk errors) fail fast;
  truncated bodies and transport errors are retried.

### Fixes
- **Shared-storage crash**: tar extraction aborted with
  `Permission denied (os error 13)` when setting file modes on
  `/storage/emulated/0` (e.g. downloading to Download/ADM). Permission bits
  are now skipped on Android (they're meaningless there) and mtime restore is
  best-effort; verification compares paths and sizes on Android instead of
  timestamps.
- **No download notification on Android 13+**: the app now requests
  `POST_NOTIFICATIONS` at runtime; the manifest already declared it.
- Partial downloads are namespaced per destination folder so one download can
  never delete another app's (or another test's) in-progress container.

### Verified
- Rust pipeline tests (real `yarc` core vs protocol-faithful mock, including
  HTTP Range): a truncating server is retried and still extracts correctly,
  and a pre-seeded partial container resumes by requesting only the missing
  ranges. Both run in CI.
- On-device install/download verification is left to the tester.

### Install
`yaas-android-v0.7.0.apk` (universal, arm64-v8a/armeabi-v7a/x86_64,
minSdk 24). Signed with the CI debug key.
