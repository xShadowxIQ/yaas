use rinf::{DartSignal, RustSignal, SignalPiece};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, SignalPiece)]
pub(crate) enum AdbCommand {
    LaunchApp(String),
    ForceStopApp(String),
    UninstallPackage {
        package_name: String,
        skip_backup: bool,
    },
    RefreshDevice,
    Reboot(RebootMode),
    /// Set proximity sensor state.
    /// - `enabled`: true to enable sensor, false to disable
    /// - `duration_ms`: optional duration in milliseconds for how long to disable (only used when enabled=false)
    SetProximitySensor {
        enabled: bool,
        duration_ms: Option<u64>,
    },
    SetGuardianPaused(bool),
    GetBatteryDump,
    /// Windows-only: Start Meta Quest Casting tool against the current device
    StartCasting,
    /// Connect to a specific device by its serial
    ConnectTo(String),
    /// Enable ADB over Wi‑Fi on the current device and connect to it
    EnableWirelessAdb,
    /// Connect to a wireless ADB endpoint (`ip` or `ip:port`, e.g. a Quest
    /// headset on port 5555) through the adb server and switch to it
    ConnectWireless(String),
    /// Install an APK on a wireless endpoint with the in-process ADB
    /// transport (no adb server binary; used on Android phones)
    InstallWirelessApk { endpoint: String, apk_path: String },
    /// Disable ADB over Wi-Fi by switching the daemon to USB mode.
    DisableWirelessAdb,
    /// Connect or reset USB storage functions.
    SetStorageConnection(bool),
    RefreshPackages,
}

#[derive(Serialize, Deserialize, DartSignal)]
pub(crate) struct AdbRequest {
    pub command: AdbCommand,
    /// Arbitrary identifier to correlate completion events with UI elements
    pub command_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, SignalPiece)]
pub(crate) enum AdbCommandKind {
    LaunchApp,
    ForceStopApp,
    UninstallPackage,
    Reboot,
    ProximitySensorSet,
    GuardianPausedSet,
    StartCasting,
    ConnectTo,
    WirelessAdbEnable,
    WirelessAdbDisable,
    ConnectWireless,
    InstallWirelessApk,
    StorageConnectionSet,
    RefreshDevice,
    RefreshPackages,
}

#[derive(Debug, Clone, Serialize, Deserialize, SignalPiece)]
pub(crate) enum RebootMode {
    Normal,
    Bootloader,
    Recovery,
    Fastboot,
    PowerOff,
}

#[derive(Serialize, Deserialize, RustSignal)]
pub(crate) struct AdbCommandCompletedEvent {
    pub command_type: AdbCommandKind,
    pub command_key: String,
    pub success: bool,
}
