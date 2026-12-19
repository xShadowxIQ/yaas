use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, debug, info, instrument, warn};

use super::{AdbStepConfig, InstallStepConfig, ProgressUpdate, TaskManager};
use crate::{
    adb::{
        PackageName,
        device::{ReinstallPolicy, SideloadProgress},
    },
    models::signals::task::TaskStatus,
    task::acquire_permit_or_cancel,
};

/// How a local install path should be dispatched to the existing task kinds.
///
/// The Manage-tab "Install to headset" action resolves a downloaded entry /
/// folder to one of these before sending the existing `TaskRequest`
/// (`Task::InstallApk` or `Task::InstallLocalApp`); no new task kind is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalInstallPlan {
    /// Directory sideload: one `*.apk` (or an `install.txt` script) plus an
    /// optional OBB directory named `<package_name>` → `Task::InstallLocalApp`.
    SideloadDirectory,
    /// Bare APK file, no OBB → `Task::InstallApk`.
    Apk,
    /// Path is neither an installable directory nor an APK file.
    Invalid,
}

/// Classifies `path` the same way Dart `SideloadUtils.isDirectoryValid` /
/// `isValidApkFile` does, without touching the device.
pub(crate) fn plan_local_install(path: &Path) -> LocalInstallPlan {
    if path.is_dir() {
        if path.join("install.txt").is_file() || has_apk_entry(path) {
            LocalInstallPlan::SideloadDirectory
        } else {
            LocalInstallPlan::Invalid
        }
    } else if path
        .extension()
        .is_some_and(|ext| ext.to_ascii_lowercase() == "apk")
        && path.is_file()
    {
        LocalInstallPlan::Apk
    } else {
        LocalInstallPlan::Invalid
    }
}

/// Total bytes an in-process install will push for `path`: the APK plus every
/// OBB payload (recursively — packs nest them under `Android/obb/<pkg>/`).
///
/// The progress bar divides by this, so excluding OBBs would push the reported
/// percentage past 100% during the OBB phase.
pub(crate) fn apk_bytes_in(path: &Path) -> u64 {
    if path.is_file() {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            if child.is_dir() {
                stack.push(child);
                continue;
            }
            let interesting = child.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("apk") || ext.eq_ignore_ascii_case("obb")
            });
            if interesting {
                total += std::fs::metadata(&child).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn has_apk_entry(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry.path().is_file()
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("apk"))
            })
        })
        .unwrap_or(false)
}

impl TaskManager {
    #[instrument(level = "debug", skip(self, update_progress, token, spawn_install))]
    pub(super) async fn run_install_step<'a>(
        &self,
        cfg: InstallStepConfig<'a>,
        update_progress: &impl Fn(ProgressUpdate),
        token: CancellationToken,
        spawn_install: impl FnOnce(
            mpsc::UnboundedSender<SideloadProgress>,
            CancellationToken,
        ) -> tokio::task::JoinHandle<anyhow::Result<()>>,
    ) -> Result<()> {
        update_progress(ProgressUpdate {
            status: crate::models::signals::task::TaskStatus::Waiting,
            step_number: cfg.step_number,
            step_progress: None,
            message: "Waiting to start installation...".into(),
        });

        let _permit = acquire_permit_or_cancel!(self.adb_semaphore, token, "ADB");
        debug!(
            adb_permits_remaining = self.adb_semaphore.available_permits(),
            "Acquired ADB semaphore for installation"
        );

        update_progress(ProgressUpdate {
            status: crate::models::signals::task::TaskStatus::Running,
            step_number: cfg.step_number,
            step_progress: None,
            message: "Installing APK...".into(),
        });

        let (tx, mut rx) = mpsc::unbounded_channel::<SideloadProgress>();
        let mut install_task = spawn_install(tx, token.clone());

        debug!("Starting {} monitoring", cfg.log_context);
        let mut install_result = None;
        let mut last_log_time = std::time::Instant::now();
        let mut cancel_requested = false;

        while install_result.is_none() {
            tokio::select! {
                result = &mut install_task => {
                    install_result = Some(result.context("Install task failed")?);
                    info!("{} task completed", cfg.log_context);
                }
                _ = token.cancelled(), if !cancel_requested => {
                    warn!("Cancellation requested for install step, requesting task abort");
                    cancel_requested = true;
                    install_task.abort();
                }
                Some(progress) = rx.recv() => {
                    let step_progress_num = progress.progress.unwrap_or(0.0);

                    // Log progress every 5 seconds
                    let now = std::time::Instant::now();
                    if now.duration_since(last_log_time) > Duration::from_secs(5) {
                        debug!(
                            install_progress = step_progress_num,
                            status = %progress.status,
                            context = cfg.log_context,
                            "Installation progress"
                        );
                        last_log_time = now;
                    }

                    update_progress(ProgressUpdate {
                        status: crate::models::signals::task::TaskStatus::Running,
                        step_number: cfg.step_number,
                        step_progress: progress.progress,
                        message: progress.status,
                    });
                }
            }
        }

        install_result.expect("install_result should be Some after loop exit")?;

        info!(
            adb_permits = self.adb_semaphore.available_permits() + 1,
            context = cfg.log_context,
            "Installation completed, releasing ADB semaphore"
        );

        Ok(())
    }

    #[instrument(level = "debug", skip(self, update_progress, token, fut))]
    pub(super) async fn run_adb_one_step<'a, F, Fut, T>(
        &self,
        cfg: AdbStepConfig<'a>,
        update_progress: &impl Fn(ProgressUpdate),
        token: CancellationToken,
        fut: F,
    ) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        update_progress(ProgressUpdate {
            status: crate::models::signals::task::TaskStatus::Waiting,
            step_number: cfg.step_number,
            step_progress: None,
            message: cfg.waiting_msg.into(),
        });

        let _permit = acquire_permit_or_cancel!(self.adb_semaphore, token, "ADB");
        debug!(
            adb_permits_remaining = self.adb_semaphore.available_permits(),
            "Acquired ADB semaphore for {}", cfg.log_context
        );

        update_progress(ProgressUpdate {
            status: crate::models::signals::task::TaskStatus::Running,
            step_number: cfg.step_number,
            step_progress: None,
            message: cfg.running_msg,
        });

        debug!("Starting {} operation", cfg.log_context);
        let result = fut().await?;
        debug!("{} operation completed", cfg.log_context);

        info!(
            adb_permits = self.adb_semaphore.available_permits() + 1,
            "{} completed, releasing ADB semaphore", cfg.log_context
        );

        Ok(result)
    }

    #[instrument(skip(self, update_progress, token))]
    pub(super) async fn handle_install_apk(
        &self,
        apk_path: String,
        update_progress: &(impl Fn(ProgressUpdate) + Sync),
        token: CancellationToken,
    ) -> Result<()> {
        debug!(
            apk_path = %apk_path,
            adb_permits_available = self.adb_semaphore.available_permits(),
            "Starting APK install task"
        );

        let adb_service = self.adb_service.clone();

        // Android has no adb server, so `current_device()` is always None
        // there: every install task resolved a device that cannot exist and
        // failed before touching the headset. Route over the held in-process
        // session instead.
        if crate::adb::service::AdbService::is_in_process_only() {
            let path = Path::new(&apk_path);
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(0.0),
                message: "Pushing to the headset...".into(),
            });
            let total = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let mut reported = 0_u64;
            adb_service
                .install_path_in_process_progress(path, &mut |sent| {
                    // Report every 8 MiB: a multi-gigabyte APK over USB needs
                    // visible movement, but per-chunk updates would flood the
                    // signal channel.
                    if total > 0 && sent.saturating_sub(reported) >= 8 * 1024 * 1024 {
                        reported = sent;
                        let pct = (sent as f32 / total as f32).clamp(0.0, 1.0);
                        update_progress(ProgressUpdate {
                            status: TaskStatus::Running,
                            step_number: 1,
                            step_progress: Some(pct),
                            message: format!(
                                "Pushing {:.0}% of {} MiB",
                                pct * 100.0,
                                total / (1024 * 1024)
                            ),
                        });
                    }
                })
                .await
                .with_context(|| format!("In-process install of {}", path.display()))?;
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(1.0),
                message: "Installed on the headset".into(),
            });
            return Ok(());
        }

        let device = adb_service.current_device().await?;

        let settings = self.settings.read().await;
        let backups_location = settings.backups_location();
        let reinstall_policy = ReinstallPolicy {
            auto_reinstall_on_conflict: settings.auto_reinstall_on_conflict,
            clear_data: false,
        };
        drop(settings);

        self.run_install_step(
            InstallStepConfig { step_number: 1, log_context: "apk_install" },
            update_progress,
            token,
            move |tx, _token| {
                let backups_location = backups_location.clone();
                tokio::spawn(
                    async move {
                        adb_service
                            .install_apk(
                                &device,
                                Path::new(&apk_path),
                                backups_location,
                                tx,
                                reinstall_policy,
                            )
                            .await
                    }
                    .instrument(Span::current()),
                )
            },
        )
        .await
        .map(|_| ())
        .context("APK installation failed")
    }

    #[instrument(skip(self, update_progress, token))]
    pub(super) async fn handle_install_local_app(
        &self,
        app_path: String,
        update_progress: &(impl Fn(ProgressUpdate) + Sync),
        token: CancellationToken,
    ) -> Result<()> {
        debug!(
            app_path = %app_path,
            adb_permits_available = self.adb_semaphore.available_permits(),
            "Starting local app install task"
        );

        let adb_service = self.adb_service.clone();

        // Same Android constraint as handle_install_apk: no adb server means
        // no `current_device()`. Install the sideload directory (APK + OBB)
        // over the held in-process session.
        if crate::adb::service::AdbService::is_in_process_only() {
            let path = Path::new(&app_path);
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(0.0),
                message: "Pushing to the headset...".into(),
            });
            let total = crate::task::install::apk_bytes_in(path);
            let mut reported = 0_u64;
            adb_service
                .install_path_in_process_progress(path, &mut |sent| {
                    if total > 0 && sent.saturating_sub(reported) >= 8 * 1024 * 1024 {
                        reported = sent;
                        let pct = (sent as f32 / total as f32).clamp(0.0, 1.0);
                        update_progress(ProgressUpdate {
                            status: TaskStatus::Running,
                            step_number: 1,
                            step_progress: Some(pct),
                            message: format!(
                                "Pushing {:.0}% of {} MiB",
                                pct * 100.0,
                                total / (1024 * 1024)
                            ),
                        });
                    }
                })
                .await
                .with_context(|| format!("In-process sideload install of {}", path.display()))?;
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(1.0),
                message: "Installed on the headset".into(),
            });
            return Ok(());
        }

        let device = adb_service.current_device().await?;

        let settings = self.settings.read().await;
        let backups_location = settings.backups_location();
        let reinstall_policy = ReinstallPolicy {
            auto_reinstall_on_conflict: settings.auto_reinstall_on_conflict,
            clear_data: false,
        };
        drop(settings);

        let app_path_cloned = app_path.clone();
        self.run_install_step(
            InstallStepConfig { step_number: 1, log_context: "sideload_local" },
            update_progress,
            token,
            move |tx, token| {
                let app_path = app_path_cloned.clone();
                let backups_location = backups_location.clone();
                tokio::spawn(
                    async move {
                        adb_service
                            .sideload_app(
                                &device,
                                Path::new(&app_path),
                                backups_location,
                                tx,
                                token,
                                reinstall_policy,
                            )
                            .await
                    }
                    .instrument(Span::current()),
                )
            },
        )
        .await
        .map(|_| ())
        .context("Local app installation failed")
    }

    #[instrument(skip(self, update_progress, token))]
    pub(super) async fn handle_uninstall(
        &self,
        package: PackageName,
        update_progress: &impl Fn(ProgressUpdate),
        token: CancellationToken,
    ) -> Result<()> {
        debug!(
            package_name = %package,
            adb_permits_available = self.adb_semaphore.available_permits(),
            "Starting uninstall task"
        );

        let adb_service = self.adb_service.clone();

        if crate::adb::service::AdbService::is_in_process_only() {
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(0.0),
                message: "Uninstalling from the headset...".into(),
            });
            adb_service
                .uninstall_in_process(package.as_str())
                .await
                .with_context(|| format!("In-process uninstall of {}", package.as_str()))?;
            update_progress(ProgressUpdate {
                status: TaskStatus::Running,
                step_number: 1,
                step_progress: Some(1.0),
                message: "Uninstalled".into(),
            });
            return Ok(());
        }

        let device = adb_service.current_device().await?;

        self.run_adb_one_step(
            AdbStepConfig {
                step_number: 1,
                waiting_msg: "Waiting to start uninstallation...",
                running_msg: "Uninstalling app...".to_string(),
                log_context: "uninstall",
            },
            update_progress,
            token.clone(),
            move || {
                let package_name = package.clone();
                async move {
                    adb_service.uninstall_package(&device, &package_name, false, token).await
                }
            },
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{LocalInstallPlan, plan_local_install};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yaas-install-plan-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn apk_file_plans_as_apk_install() {
        let dir = temp_dir("apk");
        let apk = dir.join("game.apk");
        std::fs::write(&apk, b"apk").unwrap();
        assert_eq!(plan_local_install(&apk), LocalInstallPlan::Apk);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sideload_directory_with_apk_or_install_script() {
        let dir = temp_dir("sideload-apk");
        std::fs::write(dir.join("game.apk"), b"apk").unwrap();
        assert_eq!(plan_local_install(&dir), LocalInstallPlan::SideloadDirectory);

        let script_dir = temp_dir("sideload-script");
        std::fs::write(script_dir.join("install.txt"), b"pm install game.apk").unwrap();
        assert_eq!(plan_local_install(&script_dir), LocalInstallPlan::SideloadDirectory);

        let empty_dir = temp_dir("sideload-empty");
        assert_eq!(plan_local_install(&empty_dir), LocalInstallPlan::Invalid);
    }

    #[test]
    fn non_apk_file_or_missing_path_is_invalid() {
        let dir = temp_dir("invalid");
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"nope").unwrap();
        assert_eq!(plan_local_install(&txt), LocalInstallPlan::Invalid);
        assert_eq!(plan_local_install(&dir.join("missing.apk")), LocalInstallPlan::Invalid);
        let _ = std::fs::remove_dir_all(dir);
    }
}
