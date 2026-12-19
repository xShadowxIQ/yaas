//! ADB transport seams for Quest wireless sideload (LANE-08 / LANE-08b).
//!
//! Phase 1 uses the existing adb-server host commands (`host:connect:<addr>`).
//! This module contains only the helpers that are blind-buildable and unit
//! testable here:
//!
//! * [`adb_target`] — formats an `ip:port` endpoint the way the adb server
//!   expects for `host:connect:<addr>`.
//! * [`connect_wireless`] — sends `host:connect:<addr>` (plus `host:disconnect:<addr>`
//!   when tearing down) through any [`AdbTransport`].
//! * [`host_connect_command`] — builds the adb-server host-command string
//!   (parity with `forensic_adb::Host::connect_device`).
//!
//! NOT in this slice (see LANE-08-applied.md DEFERRED): an in-process ADB device
//! transport (AUTH/pairing, `+k`/`a`/`s`/`x` framing against the device's
//! port 5555) and USB-C/AOA host access. Those need SPAKE2 pairing and
//! device-side verification that cannot be done blind.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::{Context, Result, bail, ensure};

/// Default ADB-over-Wi‑Fi port on Android (`WIRELESS_ADB_PORT` in
/// `device/mod.rs`).
pub(crate) const WIRELESS_ADB_PORT: u16 = 5555;

/// Formats an ADB target as `ip:port` (IPv6 targets are bracketed).
pub(crate) fn adb_target(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(_) => format!("{}:{}", addr.ip(), addr.port()),
        SocketAddr::V6(_) => format!("[{}]:{}", addr.ip(), addr.port()),
    }
}

/// Resolves a user-supplied wireless ADB endpoint (`ip`, `ip:port`, `host:port`,
/// or `[v6]:port`). A bare `ip` implies the default Quest port 5555.
///
/// Resolution is done synchronously so the seam stays testable without a
/// Tokio runtime; literal addresses never touch DNS.
pub(crate) fn parse_adb_endpoint(input: &str) -> Result<SocketAddr> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Empty ADB endpoint");
    }

    // Wired USB-C headset (#13): the Kotlin USB host bridge exposes the
    // device's ADB bulk endpoints on a loopback TCP socket, so a `usb:<port>`
    // target is just that port on 127.0.0.1. Same in-process transport, same
    // AUTH handshake — only the byte path differs.
    if let Some(port) = trimmed.strip_prefix("usb:") {
        let port: u16 = port
            .trim()
            .parse()
            .with_context(|| format!("Invalid USB bridge port in '{trimmed}'"))?;
        ensure!(port != 0, "USB bridge port may not be 0");
        return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }

    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok(addr);
    }

    let bracket_v6 = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("]:"))
        .and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?)));
    if let Some((host, port)) = bracket_v6 {
        let ip: IpAddr = host.parse()?;
        return Ok(SocketAddr::new(ip, port));
    }

    match trimmed.rsplit_once(':') {
        Some((host, port)) => {
            let ip: IpAddr = host.trim_matches(['[', ']']).parse()?;
            Ok(SocketAddr::new(ip, port.parse()?))
        }
        None => {
            let ip: IpAddr = trimmed.parse()?;
            Ok(SocketAddr::new(ip, WIRELESS_ADB_PORT))
        }
    }
}

/// ADB server host command equivalent to `adb connect <addr>`.
pub(crate) fn host_connect_command(addr: &str) -> String {
    format!("host:connect:{addr}")
}

/// ADB server host command equivalent to `adb disconnect <addr>`.
pub(crate) fn host_disconnect_command(addr: &str) -> String {
    format!("host:disconnect:{addr}")
}

/// Narrow seam for the transport used to reach the adb server (or, later, a
/// device-side ADB endpoint).
///
/// Phase 1 is implemented by [`AdbServerTransport`], which speaks the existing
/// adb-server protocol via `forensic_adb::Host`. The trait intentionally only
/// exposes `host:` commands that both the adb server and a future in-process
/// transport can answer; device-level operations (install/push/shell) stay on
/// `AdbDevice` for now.
pub(crate) trait AdbTransport: Sync {
    /// Sends a raw host command to the adb server and returns its textual
    /// response.
    fn host_command(&self, command: &str) -> impl std::future::Future<Output = Result<String>> + Send;

    /// Connects the transport to `addr` (adb server `connect:` semantics).
    fn connect(&self, addr: SocketAddr) -> impl std::future::Future<Output = Result<String>> + Send {
        async move { self.host_command(&host_connect_command(&adb_target(addr))).await }
    }

    /// Disconnects the transport from `addr` (adb server `disconnect:` semantics).
    fn disconnect(&self, addr: SocketAddr) -> impl std::future::Future<Output = Result<String>> + Send {
        async move { self.host_command(&host_disconnect_command(&adb_target(addr))).await }
    }
}

/// Connects to a Quest wireless ADB endpoint through the supplied transport.
///
/// This is the reusable host-side half of the wireless connect:
/// `host:connect:ip:port` → device appears in `adb_host.devices()` and the
/// existing `connect_device` / install tasks proceed unchanged.
pub(crate) async fn connect_wireless<T: AdbTransport>(
    transport: &T,
    addr: SocketAddr,
) -> Result<String> {
    transport.connect(addr).await
}

/// Disconnects a wireless ADB endpoint through the supplied transport.
pub(crate) async fn disconnect_wireless<T: AdbTransport>(
    transport: &T,
    addr: SocketAddr,
) -> Result<String> {
    transport.disconnect(addr).await
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddrV4},
        sync::Mutex,
    };

    use super::*;

    #[test]
    fn parses_usb_bridge_endpoint_as_loopback() {
        // The Kotlin USB host bridge listens on 127.0.0.1:<ephemeral>, so a
        // wired headset is addressed exactly like a wireless one after
        // resolution — same handshake, different byte path.
        let addr = parse_adb_endpoint("usb:41234").expect("usb endpoint");
        assert_eq!(addr, SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41234));
    }

    #[test]
    fn rejects_usb_endpoint_without_a_port() {
        assert!(parse_adb_endpoint("usb:").is_err());
        assert!(parse_adb_endpoint("usb:0").is_err());
        assert!(parse_adb_endpoint("usb:notaport").is_err());
    }

    #[test]
    fn formats_ipv4_target() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), WIRELESS_ADB_PORT);
        assert_eq!(adb_target(addr), "192.168.1.50:5555");
    }

    #[test]
    fn formats_ipv6_target() {
        let addr = SocketAddr::new(IpAddr::V6("fe80::1".parse().unwrap()), WIRELESS_ADB_PORT);
        assert_eq!(adb_target(addr), "[fe80::1]:5555");
    }

    #[test]
    fn parses_bare_ip_with_default_port() {
        let addr = parse_adb_endpoint("192.168.1.50").unwrap();
        assert_eq!(addr, SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 50), 5555)));
    }

    #[test]
    fn parses_ip_port_and_bracketed_v6() {
        assert_eq!(
            parse_adb_endpoint("10.0.0.7:5555").unwrap(),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 7), 5555))
        );
        assert_eq!(
            parse_adb_endpoint("[fe80::1]:5556").unwrap(),
            SocketAddr::new(IpAddr::V6("fe80::1".parse().unwrap()), 5556)
        );
    }

    #[test]
    fn rejects_empty_or_malformed_endpoint() {
        assert!(parse_adb_endpoint("").is_err());
        assert!(parse_adb_endpoint("not-an-ip").is_err());
        assert!(parse_adb_endpoint("192.168.1.50:notaport").is_err());
    }

    #[test]
    fn builds_host_commands() {
        assert_eq!(host_connect_command("192.168.1.50:5555"), "host:connect:192.168.1.50:5555");
        assert_eq!(
            host_disconnect_command("192.168.1.50:5555"),
            "host:disconnect:192.168.1.50:5555"
        );
    }

    #[derive(Default)]
    struct RecordingTransport {
        commands: Mutex<Vec<String>>,
    }

    impl AdbTransport for RecordingTransport {
        async fn host_command(&self, command: &str) -> Result<String> {
            self.commands.lock().unwrap().push(command.to_owned());
            Ok(format!("connected to {command}"))
        }
    }

    #[tokio::test]
    async fn connect_wireless_sends_host_connect_command() {
        let transport = RecordingTransport::default();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 5555);

        let response = connect_wireless(&transport, addr).await.unwrap();
        assert_eq!(response, "connected to host:connect:192.168.1.50:5555");
        assert_eq!(
            transport.commands.lock().unwrap().as_slice(),
            &["host:connect:192.168.1.50:5555".to_string()]
        );
    }

    #[tokio::test]
    async fn disconnect_wireless_sends_host_disconnect_command() {
        let transport = RecordingTransport::default();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 5555);

        disconnect_wireless(&transport, addr).await.unwrap();
        assert_eq!(
            transport.commands.lock().unwrap().as_slice(),
            &["host:disconnect:192.168.1.50:5555".to_string()]
        );
    }

}
