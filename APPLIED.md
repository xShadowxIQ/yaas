# APPLIED — LANE-09 (#9 OBB extraction/placement hardening, safe subset)

## STATUS
APPLIED (safe subset; 4 patches applied, no build run per lane rules).

Worktree: `/root/.hermes/cache/scratch/yaas/wt3-09` (branch `wt3-09` off `feature/android-port` @ `cfff15c`).
Report: `/root/.hermes/cache/scratch/yaas/lane-out/LANE-09-obb.md`.

## FILES CHANGED
- `native/hub/src/downloader/repo/newrepo.rs` — Patch 1 free-space guard before temp-dir creation, Patch 2 `rename_or_copy` + recursive copy fallback used in both swap paths, Patch 4 unconditional best-effort `partial.cleanup()`.
- `native/hub/src/downloader/repo/newrepo/resume.rs` — Patch 1b: `set_len` prealloc gated to `#[cfg(not(target_os = "android"))]`; Android skips it (space covered by the guard).
- `native/hub/src/adb/device/sideload.rs` — Patch 3: case-insensitive `package_name` OBB dir match + fallback to a top-level dir whose only content is `.obb` files, pushed to `/sdcard/Android/obb/<package_name>`.
- `native/yarc/src/container.rs` — no change (report only describes existing Android permission-skipping path; nothing to patch).
- `transfer.rs` / `adb/device/mod.rs` — no change (report gives no patch for them).

## Implementation notes (minimal adaptations, no new crates)
- Free-space guard: `df -Pk <destination_parent>` in `spawn_blocking` (std::process; tokio `process` feature is not enabled). Returns `None` on any failure, so the guard never blocks a download where the check is unavailable. Required = `manifest.yarc_size + manifest.plaintext_size` (checked_add). Formatted with existing `humansize` dep. A first draft using `libc::statvfs` was dropped to avoid adding a `libc` dependency.
- `rename_or_copy`: try `fs::rename`; on failure, remove an existing destination then recursively copy (`create_dir_all` per dir, `fs::copy` for files, `tokio::fs::symlink` under `cfg(unix)` / copy on non-unix), then `remove_dir_all(temp_dir)`. Both the aside path (873) and terminal path (901) now call it; the aside restore remains best-effort.
- Patch 3 fallback covers the case the report describes (extraction yielding a differently-named OBB dir, e.g. `subdir/patch.obb`); it does NOT push the whole app_dir root without an OBB-named-file check, to avoid pushing APK + unrelated files to `/sdcard/Android/obb/`.

## `git diff --stat`
```
 native/hub/src/adb/device/sideload.rs            |  45 ++++++-
 native/hub/src/downloader/repo/newrepo.rs        | 142 +++++++++++++++++++++--
 native/hub/src/downloader/repo/newrepo/resume.rs |   6 +
 3 files changed, 181 insertions(+), 12 deletions(-)
```

## Full `git diff`
```diff
diff --git a/native/hub/src/adb/device/sideload.rs b/native/hub/src/adb/device/sideload.rs
index 99f633b..df145e0 100644
--- a/native/hub/src/adb/device/sideload.rs
+++ b/native/hub/src/adb/device/sideload.rs
@@ -580,15 +580,56 @@ impl AdbDevice {
                 .await
                 .context("Failed to uninstall existing package before install")?;
         }
-        let obb_dir = entries.iter().find_map(|e| {
+        // OBB data lives in a top-level dir named after the package. Match
+        // case-insensitively (shared storage / zips can change case); if no
+        // such dir exists, fall back to a top-level dir whose only content is
+        // OBB files, so the OBB still reaches
+        // `/sdcard/Android/obb/<package_name>` instead of staying behind.
+        let mut obb_dir = entries.iter().find_map(|e| {
             if e.path().is_dir() {
                 e.file_name()
                     .to_str()
-                    .and_then(|n| if n == package_name { Some(e.path()) } else { None })
+                    .and_then(|n| if n.eq_ignore_ascii_case(package_name) { Some(e.path()) } else { None })
             } else {
                 None
             }
         });
+        if obb_dir.is_none() {
+            for entry in entries.iter().filter(|e| e.path().is_dir()) {
+                let mut dir = match tokio::fs::read_dir(entry.path()).await {
+                    Ok(dir) => dir,
+                    Err(_) => continue,
+                };
+                let mut only_obb_files = true;
+                let mut has_file = false;
+                loop {
+                    match dir.next_entry().await {
+                        Ok(Some(child)) => {
+                            has_file = true;
+                            let is_obb = child.path().is_file()
+                                && child
+                                    .path()
+                                    .extension()
+                                    .and_then(|ext| ext.to_str())
+                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("obb"));
+                            if !is_obb {
+                                only_obb_files = false;
+                                break;
+                            }
+                        }
+                        Ok(None) => break,
+                        Err(_) => {
+                            only_obb_files = false;
+                            break;
+                        }
+                    }
+                }
+                if only_obb_files && has_file {
+                    obb_dir = Some(entry.path());
+                    break;
+                }
+            }
+        }
 
         send_progress(&progress_sender, "Installing APK", Some(0.0));
         let install_progress_scale = if obb_dir.is_some() { 0.5 } else { 1.0 };
diff --git a/native/hub/src/downloader/repo/newrepo.rs b/native/hub/src/downloader/repo/newrepo.rs
index 73635f0..e4b40a9 100644
--- a/native/hub/src/downloader/repo/newrepo.rs
+++ b/native/hub/src/downloader/repo/newrepo.rs
@@ -325,6 +325,24 @@ impl NewRepo {
             .await
             .with_context(|| format!("Failed to create {}", destination_parent.display()))?;
 
+        // Peak space is the staged `.part` container plus the extracted tree:
+        // the `.part` is only removed after the verified extraction is swapped
+        // into place. Fail before downloading rather than hitting ENOSPC
+        // halfway through on shared storage.
+        let required_space = manifest
+            .yarc_size
+            .checked_add(manifest.plaintext_size)
+            .ok_or_else(|| anyhow!("Package size overflow while checking free space"))?;
+        if let Some(available) = destination_parent_available_space(destination_parent).await {
+            ensure!(
+                available >= required_space,
+                "Not enough free space in {}: {} available, {} required",
+                destination_parent.display(),
+                humansize::format_size(available, humansize::DECIMAL),
+                humansize::format_size(required_space, humansize::DECIMAL),
+            );
+        }
+
         let temp_dir = create_temp_dir(destination_parent, app_full_name)?;
         let temp_dir_path = temp_dir.path();
         debug!(path = %temp_dir_path.display(), "Created temporary extraction directory");
@@ -414,14 +432,15 @@ impl NewRepo {
         }
         .await;
 
-        if download_result.is_ok() {
-            if let Err(error) = partial.cleanup().await {
-                warn!(
-                    path = %partial.dir().display(),
-                    error = %error,
-                    "Failed to clean up partial download"
-                );
-            }
+        // Always clean up, even on failure/cancel: `PartialDownload::cleanup`
+        // is idempotent, and leaving a full-size `.part` on shared storage
+        // after a failed transfer wastes the space the next attempt needs.
+        if let Err(error) = partial.cleanup().await {
+            warn!(
+                path = %partial.dir().display(),
+                error = %error,
+                "Failed to clean up partial download"
+            );
         }
         if temp_dir_path.exists() {
             debug!(path = %temp_dir_path.display(), "Cleaning up temporary directory");
@@ -854,6 +873,109 @@ fn create_temp_dir(destination_parent: &Path, app_full_name: &str) -> Result<Tem
         })
 }
 
+/// Best-effort free-space check for the download destination. Uses `df`
+/// (POSIX output: 512-byte blocks) so it works on Android device paths and
+/// host paths alike without pulling in a new crate dependency. Returns `None`
+/// when the filesystem cannot be queried; the guard never blocks a download
+/// on a platform where the check is unavailable.
+async fn destination_parent_available_space(path: &Path) -> Option<u64> {
+    // `std::process` (blocking) runs on the blocking pool; tokio's `process`
+    // feature is not enabled in this crate.
+    let path = path.to_path_buf();
+    tokio::task::spawn_blocking(move || {
+        let output = std::process::Command::new("df")
+            .arg("-Pk")
+            .arg(&path)
+            .output()
+            .ok()?;
+        if !output.status.success() {
+            return None;
+        }
+        let stdout = String::from_utf8(output.stdout).ok()?;
+        let line = stdout.lines().nth(1)?;
+        let available_kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
+        available_kib.checked_mul(1024)
+    })
+    .await
+    .ok()
+    .flatten()
+}
+
+/// Swaps `temp_dir` into `destination_dir`, preferring a single rename and
+/// falling back to an entry-by-entry copy when rename is unavailable (FUSE /
+/// shared storage can refuse directory renames with EBUSY/EPERM/EXDEV).
+async fn rename_or_copy(temp_dir: &Path, destination_dir: &Path) -> Result<()> {
+    if fs::rename(temp_dir, destination_dir).await.is_ok() {
+        return Ok(());
+    }
+    if destination_dir.exists() {
+        remove_existing_path(destination_dir).await?;
+    }
+    copy_directory_recursive(temp_dir, destination_dir)
+        .await
+        .with_context(|| {
+            format!(
+                "Failed to copy {} to {}",
+                temp_dir.display(),
+                destination_dir.display()
+            )
+        })?;
+    fs::remove_dir_all(temp_dir).await.with_context(|| {
+        format!("Failed to remove {} after copy", temp_dir.display())
+    })?;
+    Ok(())
+}
+
+async fn copy_directory_recursive(source_dir: &Path, destination_dir: &Path) -> Result<()> {
+    fs::create_dir_all(destination_dir)
+        .await
+        .with_context(|| format!("Failed to create {}", destination_dir.display()))?;
+    let mut dir = fs::read_dir(source_dir)
+        .await
+        .with_context(|| format!("Failed to read {}", source_dir.display()))?;
+    while let Some(entry) = dir.next_entry().await? {
+        let source_path = entry.path();
+        let destination_path = destination_dir.join(entry.file_name());
+        let file_type = entry.file_type().await?;
+        if file_type.is_dir() {
+            Box::pin(copy_directory_recursive(&source_path, &destination_path)).await?;
+        } else if file_type.is_symlink() {
+            #[cfg(unix)]
+            {
+                let target = fs::read_link(&source_path).await?;
+                let _ = fs::remove_file(&destination_path).await;
+                tokio::fs::symlink(target, &destination_path).await.with_context(|| {
+                    format!(
+                        "Failed to create symlink {}",
+                        destination_path.display()
+                    )
+                })?;
+            }
+            #[cfg(not(unix))]
+            {
+                fs::copy(&source_path, &destination_path).await.with_context(|| {
+                    format!(
+                        "Failed to copy {} to {}",
+                        source_path.display(),
+                        destination_path.display()
+                    )
+                })?;
+            }
+        } else {
+            fs::copy(&source_path, &destination_path)
+                .await
+                .with_context(|| {
+                    format!(
+                        "Failed to copy {} to {}",
+                        source_path.display(),
+                        destination_path.display()
+                    )
+                })?;
+        }
+    }
+    Ok(())
+}
+
 async fn replace_directory(temp_dir: &Path, destination_dir: &Path) -> Result<()> {
     if destination_dir.exists() {
         // Move the old tree aside in one rename instead of deleting it in place
@@ -870,7 +992,7 @@ async fn replace_directory(temp_dir: &Path, destination_dir: &Path) -> Result<()
         let _ = fs::remove_dir_all(&aside).await;
         match fs::rename(destination_dir, &aside).await {
             Ok(()) => {
-                if let Err(error) = fs::rename(temp_dir, destination_dir).await {
+                if let Err(error) = rename_or_copy(temp_dir, destination_dir).await {
                     let _ = fs::rename(&aside, destination_dir).await;
                     return Err(error).with_context(|| {
                         format!(
@@ -898,7 +1020,7 @@ async fn replace_directory(temp_dir: &Path, destination_dir: &Path) -> Result<()
         }
     }
 
-    fs::rename(temp_dir, destination_dir).await.with_context(|| {
+    rename_or_copy(temp_dir, destination_dir).await.with_context(|| {
         format!(
             "Failed to replace {} with {}",
             destination_dir.display(),
diff --git a/native/hub/src/downloader/repo/newrepo/resume.rs b/native/hub/src/downloader/repo/newrepo/resume.rs
index 8924b55..98dbff6 100644
--- a/native/hub/src/downloader/repo/newrepo/resume.rs
+++ b/native/hub/src/downloader/repo/newrepo/resume.rs
@@ -582,6 +582,12 @@ pub(crate) async fn download_package_staged_resumable(
         .open(&part_path)
         .await
         .with_context(|| format!("Failed to open {}", part_path.display()))?;
+    // On Android the staged `.part` lives on FUSE-backed shared storage where
+    // `set_len` allocates rather than sparsifying, doubling the peak space of
+    // the download (full container plus extracted tree). The free-space guard
+    // in `newrepo.rs` covers the requirement instead, so skip the prealloc
+    // there. On other platforms it stays as a sparse reservation.
+    #[cfg(not(target_os = "android"))]
     file.set_len(total_bytes)
         .await
         .with_context(|| format!("Failed to preallocate {}", part_path.display()))?;
```

## DEFERRED (needs on-device verification)
- Exact free-space check implementation: `df -Pk` on Android device paths (and whether the shared-storage FUSE mount reports usable blocks) needs device verification; no statvfs dep added.
- Copy-fallback correctness under FUSE (large tree copy, symlinks/hardlinks, mid-copy errors) — code added but not exercised on device.
- OBB staging when the extraction layout differs from `app_dir/<package_name>/`: handled for a top-level dir containing only `.obb` files, but arbitrary nested layouts (e.g. multiple nested subdirs) and pushing from the app_dir root remain unverified.
- Actual rename/EBUSY behavior of `fs::rename` on the device's FUSE for directories.

## CONFLICTS / SKIPPED
- `resume.rs` drift (`facbba3` last_error/status, `d0421f7` connect-budget/guard): the `set_len` hunk at 585-587 applied cleanly; retry/status regions were NOT touched. No conflict.
- No build run (cargo/flutter/gradle) per lane rules; syntax/brace balance checked manually only.
