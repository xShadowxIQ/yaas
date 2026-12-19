//! ADB wire protocol core (#8): frame encoding/decoding for the classic ADB
//! protocol spoken on a device's TCP port 5555 (Quest dev mode).
//!
//! This is the byte-level half of the in-process transport: 24-byte
//! little-endian headers, payload framing, checksum and magic validation.
//! The handshake/stream state machine lives in [`super::device`]; the RSA
//! AUTH signing lives in [`super::auth`].
//!
//! Reference: ADB protocol doc (`system/core/adb/protocol.txt`) and
//! `adb.cpp` in AOSP. SPAKE2/TLS pairing (Android 11+ wireless-debugging
//! pairing ports) is NOT implemented here — Quest dev mode uses the classic
//! port 5555 + AUTH flow, which is what this module supports.

use std::fmt;

use anyhow::{Result, bail};

/// Header size in bytes: cmd, arg0, arg1, data_len, data_checksum, magic.
pub(crate) const ADB_HEADER_SIZE: usize = 24;

/// Upper bound on a single frame payload we are willing to read. The peer's
/// advertised max payload (its CNXN) is the real limit; this is only a
/// defensive bound against a hostile/garbage peer.
pub(crate) const MAX_ADB_PAYLOAD: usize = 16 * 1024 * 1024;

/// Default max payload we advertise in our CNXN (matches modern adb).
pub(crate) const ADB_MAX_PAYLOAD: u32 = 1024 * 1024;

/// Protocol version we advertise (A_VERSION in modern adb).
pub(crate) const ADB_VERSION: u32 = 0x0100_0001;

/// Frame commands (`A_CNXN` et al. in adb).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Command(pub(crate) u32);

impl Command {
    /// Connection setup (`A_CNXN`).
    pub(crate) const CNXN: Command = Command(0x434e_584e);
    /// Authentication challenge/response (`A_AUTH`).
    pub(crate) const AUTH: Command = Command(0x4155_5448);
    /// Open a stream (`A_OPEN`).
    pub(crate) const OPEN: Command = Command(0x4f50_454e);
    /// Acknowledge a stream/frame (`A_OKAY`).
    pub(crate) const OKAY: Command = Command(0x4f4b_4159);
    /// Close a stream (`A_CLSE`).
    pub(crate) const CLSE: Command = Command(0x434c_5345);
    /// Stream data (`A_WRTE`).
    pub(crate) const WRTE: Command = Command(0x5752_5445);

    pub(crate) fn from_u32(raw: u32) -> Command {
        Command(raw)
    }

    pub(crate) fn magic(self) -> u32 {
        self.0 ^ 0xffff_ffff
    }

    /// Wire encoding of the command word: the ASCII name in reading order
    /// (`"CNXN"` = bytes `43 4e 58 4e`), i.e. big-endian relative to the
    /// constant (adb.h's `A_CNXN` = 0x434e584e). The header's numeric fields
    /// are little-endian; the command and magic words are this ASCII order.
    pub(crate) fn wire_bytes(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.wire_bytes();
        match std::str::from_utf8(&bytes) {
            Ok(name) if name.bytes().all(|b| b.is_ascii_uppercase()) => f.write_str(name),
            _ => write!(f, "{:#010x}", self.0),
        }
    }
}

/// AUTH message types (`A_auth` enum in adb).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthType {
    /// Device → host: 20-byte token to sign.
    Token,
    /// Host → device: RSA-SHA1 signature over the token.
    Signature,
    /// Host → device: adb-format RSA public key (device shows an allow dialog).
    RsaPublicKey,
}

impl AuthType {
    pub(crate) fn from_u32(raw: u32) -> Option<AuthType> {
        match raw {
            1 => Some(AuthType::Token),
            2 => Some(AuthType::Signature),
            3 => Some(AuthType::RsaPublicKey),
            _ => None,
        }
    }

    pub(crate) fn as_u32(self) -> u32 {
        match self {
            AuthType::Token => 1,
            AuthType::Signature => 2,
            AuthType::RsaPublicKey => 3,
        }
    }
}

/// One ADB protocol message: header fields plus payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdbMessage {
    pub(crate) command: Command,
    pub(crate) arg0: u32,
    pub(crate) arg1: u32,
    pub(crate) data: Vec<u8>,
}

impl AdbMessage {
    pub(crate) fn new(command: Command, arg0: u32, arg1: u32, data: Vec<u8>) -> Self {
        Self { command, arg0, arg1, data }
    }

    /// Encodes the 24-byte header for this message. Command and magic go on
    /// the wire as the ASCII name in reading order ("CNXN"); the numeric
    /// fields are little-endian.
    pub(crate) fn encode_header(&self) -> [u8; ADB_HEADER_SIZE] {
        let mut header = [0_u8; ADB_HEADER_SIZE];
        header[0..4].copy_from_slice(&self.command.wire_bytes());
        header[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        header[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        header[12..16].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        header[16..20].copy_from_slice(&checksum(&self.data).to_le_bytes());
        header[20..24].copy_from_slice(&Command::from_u32(self.command.magic()).wire_bytes());
        header
    }

    /// Parses a header. Returns `(command, arg0, arg1, data_len)`; the caller
    /// reads `data_len` payload bytes and passes them to [`Self::from_parts`].
    pub(crate) fn parse_header(header: &[u8; ADB_HEADER_SIZE]) -> Result<(Command, u32, u32, usize)> {
        let raw = u32::from_be_bytes(header[0..4].try_into()?);
        let command = Command::from_u32(raw);
        if u32::from_be_bytes(header[20..24].try_into()?) != command.magic() {
            bail!(
                "ADB header magic mismatch for command {command}: expected {:#010x}",
                command.magic()
            );
        }
        let arg0 = u32::from_le_bytes(header[4..8].try_into()?);
        let arg1 = u32::from_le_bytes(header[8..12].try_into()?);
        let data_len = u32::from_le_bytes(header[12..16].try_into()?) as usize;
        if data_len > MAX_ADB_PAYLOAD {
            bail!("ADB frame payload too large: {data_len} bytes");
        }
        Ok((command, arg0, arg1, data_len))
    }

    /// Validates the checksum of received payload bytes (lenient: some
    /// implementations send 0 for empty/control frames).
    pub(crate) fn from_parts(
        command: Command,
        arg0: u32,
        arg1: u32,
        data: Vec<u8>,
        declared_checksum: u32,
    ) -> Result<Self> {
        if !data.is_empty() && declared_checksum != 0 {
            let actual = checksum(&data);
            if actual != declared_checksum {
                bail!(
                    "ADB frame checksum mismatch for {command}: declared {declared_checksum:#010x}, computed {actual:#010x}"
                );
            }
        }
        Ok(Self { command, arg0, arg1, data })
    }
}

/// Adler-32 checksum as used in the ADB header (`s->data_check`).
///
/// Golden vectors: `adler32("abc") = 0x024d0127`, `adler32("") = 1`.
pub(crate) fn checksum(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adler32_matches_known_vectors() {
        assert_eq!(checksum(b""), 1);
        assert_eq!(checksum(b"abc"), 0x024d_0127);
        assert_eq!(checksum(b"Wiki"), 0x03da_0195);
    }

    #[test]
    fn command_names_and_magic() {
        assert_eq!(Command::CNXN.to_string(), "CNXN");
        assert_eq!(Command::AUTH.to_string(), "AUTH");
        assert_eq!(Command::OPEN.to_string(), "OPEN");
        assert_eq!(Command::OKAY.to_string(), "OKAY");
        assert_eq!(Command::CLSE.to_string(), "CLSE");
        assert_eq!(Command::WRTE.to_string(), "WRTE");
        // magic = command ^ 0xffffffff
        assert_eq!(Command::CNXN.magic(), !0x434e_584e);
        assert_eq!(Command(0x1234_5678).to_string(), "0x12345678");
    }

    #[test]
    fn header_round_trips() {
        let message = AdbMessage::new(Command::WRTE, 7, 9, b"hello".to_vec());
        let header = message.encode_header();
        let (command, arg0, arg1, data_len) = AdbMessage::parse_header(&header).unwrap();
        assert_eq!(command, Command::WRTE);
        assert_eq!(arg0, 7);
        assert_eq!(arg1, 9);
        assert_eq!(data_len, 5);

        let parsed = AdbMessage::from_parts(command, arg0, arg1, b"hello".to_vec(), checksum(b"hello"))
            .unwrap();
        assert_eq!(parsed, message);
    }

    #[test]
    fn empty_cnxn_frame_encodes_to_exact_bytes() {
        // CNXN arg0=version arg1=max_payload, no data.
        let message = AdbMessage::new(Command::CNXN, ADB_VERSION, ADB_MAX_PAYLOAD, Vec::new());
        let header = message.encode_header();
        assert_eq!(&header[0..4], b"CNXN");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), ADB_VERSION);
        assert_eq!(u32::from_le_bytes(header[8..12].try_into().unwrap()), ADB_MAX_PAYLOAD);
        assert_eq!(u32::from_le_bytes(header[12..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(header[16..20].try_into().unwrap()), 1); // adler32("")
        // magic = "CNXN" ^ 0xffffffff, same ASCII byte order.
        assert_eq!(&header[20..24], b"\xbc\xb1\xa7\xb1");
    }

    #[test]
    fn rejects_corrupt_magic() {
        let mut header = AdbMessage::new(Command::OPEN, 1, 0, Vec::new()).encode_header();
        header[20] ^= 0xff;
        assert!(AdbMessage::parse_header(&header).is_err());
    }

    #[test]
    fn rejects_oversized_payload() {
        let mut header = AdbMessage::new(Command::WRTE, 1, 2, Vec::new()).encode_header();
        header[12..16].copy_from_slice(&((MAX_ADB_PAYLOAD as u32) + 1).to_le_bytes());
        assert!(AdbMessage::parse_header(&header).is_err());
    }

    #[test]
    fn rejects_checksum_mismatch_but_allows_zero() {
        let parsed = AdbMessage::from_parts(Command::WRTE, 1, 2, b"data".to_vec(), 0xdead_beef);
        assert!(parsed.is_err());
        // 0 is tolerated for control frames from lenient peers.
        let parsed = AdbMessage::from_parts(Command::OKAY, 1, 2, Vec::new(), 0);
        assert!(parsed.is_ok());
    }

    #[test]
    fn auth_types_round_trip() {
        assert_eq!(AuthType::from_u32(1), Some(AuthType::Token));
        assert_eq!(AuthType::from_u32(2), Some(AuthType::Signature));
        assert_eq!(AuthType::from_u32(3), Some(AuthType::RsaPublicKey));
        assert_eq!(AuthType::from_u32(4), None);
        for (raw, kind) in [(1u32, AuthType::Token), (2, AuthType::Signature), (3, AuthType::RsaPublicKey)] {
            assert_eq!(kind.as_u32(), raw);
        }
    }
}
