//! In-process ADB device connection (#8): the client-side state machine over
//! any byte stream (TCP for Quest wireless on port 5555).
//!
//! Covers the classic handshake (CNXN → AUTH TOKEN → SIGNATURE →
//! RSAPUBLICKEY → CNXN), stream open/write/read/close (`shell:` services)
//! and the file-sync send (`SEND`/`DATA`/`DONE`) used to push an APK to
//! `/data/local/tmp` before `pm install`.
//!
//! Android 11+ wireless-debugging *pairing* (SPAKE2 over TLS) is out of
//! scope: Quest dev mode exposes the classic port 5555 directly.

use anyhow::{Result, anyhow, bail, ensure, Context as _};
use tracing::debug;

use super::super::auth::AdbKey;
use super::super::protocol::{
    ADB_MAX_PAYLOAD, ADB_VERSION, ADB_HEADER_SIZE, AdbMessage, AuthType, Command,
};

/// Largest `DATA` payload per sync request (matches adb's SYNC_DATA_MAX).
pub(crate) const SYNC_DATA_MAX: usize = 64 * 1024;

/// Client-side ADB connection over `S` (typically `tokio::net::TcpStream`).
pub(crate) struct AdbConnection<S> {
    stream: S,
    /// Peer's advertised max payload — outbound `WRTE`/`DATA` chunks respect it.
    pub(crate) max_payload: u32,
    next_local_id: u32,
    /// Bytes received but not yet parsed into a message.
    ///
    /// Every post-handshake read goes through this buffer. Without it, a read
    /// cancelled by a timeout between the header and the payload loses framing
    /// permanently: the payload is then parsed as a header and the stream never
    /// recovers. Keeping the partial message here makes cancellation safe.
    rx: Vec<u8>,
}

impl<S> AdbConnection<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    /// Performs the full handshake on an established stream:
    /// sends `CNXN`, answers `AUTH` challenges with the key's signature and
    /// (if the device does not know the key yet) the public-key blob, until
    /// the device completes with its own `CNXN`.
    ///
    /// The caller applies any timeout: a headset showing the authorization
    /// dialog can legitimately take many seconds.
    pub(crate) async fn connect(mut stream: S, key: &AdbKey) -> Result<Self> {
        AdbMessage::new(Command::CNXN, ADB_VERSION, ADB_MAX_PAYLOAD, Vec::new())
            .write_to(&mut stream)
            .await?;
        let mut public_key_sent = false;
        loop {
            let message = AdbMessage::read_from(&mut stream).await?;
            match message.command {
                Command::AUTH => match AuthType::from_u32(message.arg0) {
                    Some(AuthType::Token) => {
                        let response = if !public_key_sent {
                            AdbMessage::new(
                                Command::AUTH,
                                AuthType::Signature.as_u32(),
                                0,
                                key.sign_token(&message.data)?,
                            )
                        } else {
                            // Signature rejected again: the device does not
                            // know this key — send the blob so the headset
                            // can show its authorization dialog.
                            AdbMessage::new(
                                Command::AUTH,
                                AuthType::RsaPublicKey.as_u32(),
                                0,
                                key.public_key_blob(),
                            )
                        };
                        response.write_to(&mut stream).await?;
                        public_key_sent = true;
                    }
                    Some(AuthType::Signature) | Some(AuthType::RsaPublicKey) | None => {
                        bail!("Unexpected AUTH message type {}", message.arg0);
                    }
                },
                Command::CNXN => {
                    return Ok(Self {
                        max_payload: message.arg1.max(1024),
                        stream,
                        next_local_id: 1,
                        rx: Vec::new(),
                    });
                }
                other => bail!("Unexpected {other} during ADB handshake"),
            }
        }
    }

    pub(crate) async fn send_message(&mut self, message: &AdbMessage) -> Result<()> {
        ensure!(
            message.data.len() <= self.max_payload as usize,
            "ADB frame of {} bytes exceeds the peer's max payload {}",
            message.data.len(),
            self.max_payload
        );
        message.write_to(&mut self.stream).await
    }

    /// Tries to parse one message from the buffer without reading the socket.
    fn take_buffered(&mut self) -> Result<Option<AdbMessage>> {
        if self.rx.len() < ADB_HEADER_SIZE {
            return Ok(None);
        }
        let header: [u8; ADB_HEADER_SIZE] =
            self.rx[..ADB_HEADER_SIZE].try_into().expect("header slice");
        let (_, _, _, data_len) = AdbMessage::parse_header(&header)?;
        let total = ADB_HEADER_SIZE + data_len;
        if self.rx.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.rx.drain(..total).collect();
        let (command, arg0, arg1, _) = AdbMessage::parse_header(&header)?;
        let declared_checksum =
            u32::from_le_bytes(header[16..20].try_into().expect("checksum"));
        let data = frame[ADB_HEADER_SIZE..].to_vec();
        Ok(Some(AdbMessage::from_parts(
            command,
            arg0,
            arg1,
            data,
            declared_checksum,
        )?))
    }

    /// Cancellation-safe message read.
    pub(crate) async fn read_message(&mut self) -> Result<AdbMessage> {
        use tokio::io::AsyncReadExt as _;
        loop {
            if let Some(message) = self.take_buffered()? {
                return Ok(message);
            }
            let mut chunk = [0_u8; 16 * 1024];
            let read = self
                .stream
                .read(&mut chunk)
                .await
                .context("Failed to read from ADB stream")?;
            if read == 0 {
                bail!("ADB connection closed while awaiting a message");
            }
            self.rx.extend_from_slice(&chunk[..read]);
        }
    }

    /// Reads whatever is already queued, up to `budget`, without ever losing
    /// framing. Returns true if the peer closed the stream.
    pub(crate) async fn drain_available(&mut self, budget: std::time::Duration) -> Result<bool> {
        use tokio::io::AsyncReadExt as _;
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            while let Some(message) = self.take_buffered()? {
                if message.command == Command::CLSE {
                    return Ok(true);
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let mut chunk = [0_u8; 16 * 1024];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => bail!("ADB connection closed during drain"),
                Ok(Ok(read)) => self.rx.extend_from_slice(&chunk[..read]),
                Ok(Err(e)) => return Err(e).context("Failed to drain ADB stream"),
                // No bytes arrived; the buffer keeps every partial frame intact.
                Err(_) => return Ok(false),
            }
        }
    }

    /// Opens a stream for `service` (e.g. `shell:cmd`, `sync:`) and returns
    /// `(local_id, remote_id)`.
    pub(crate) async fn open_stream(&mut self, service: &str) -> Result<(u32, u32)> {
        let local_id = self.next_local_id;
        self.next_local_id += 1;
        self.send_message(&AdbMessage::new(
            Command::OPEN,
            local_id,
            0,
            service.as_bytes().to_vec(),
        ))
        .await?;
        // Read until THIS stream is acknowledged. A single bad interaction
        // (an earlier shell that ended without draining, a status probe that
        // timed out) leaves frames for other streams in the pipe; consuming
        // one message blindly then aborted every later command with
        // "OPEN acknowledged wrong stream", which is what killed installs.
        for _ in 0..32 {
            let reply = self.read_message().await?;
            match reply.command {
                Command::OKAY if reply.arg1 == local_id => {
                    return Ok((local_id, reply.arg0));
                }
                Command::CLSE if reply.arg1 == local_id => {
                    return Err(anyhow!("ADB refused `{service}`: stream closed"));
                }
                other => {
                    // Belongs to a stream we no longer care about.
                    debug!(
                        discarded = %other,
                        discarded_arg0 = reply.arg0,
                        discarded_arg1 = reply.arg1,
                        wanted = local_id,
                        "Discarding stale ADB frame while opening a stream"
                    );
                }
            }
        }
        Err(anyhow!(
            "ADB never acknowledged `{service}` on stream {local_id} (32 stale frames)"
        ))
    }

    /// Sends stream data in peer-sized `WRTE` frames, waiting for each OKAY.
    pub(crate) async fn write_stream(
        &mut self,
        local_id: u32,
        remote_id: u32,
        data: &[u8],
    ) -> Result<()> {
        for chunk in data.chunks(self.max_payload as usize) {
            self.send_message(&AdbMessage::new(
                Command::WRTE,
                local_id,
                remote_id,
                chunk.to_vec(),
            ))
            .await?;
            let ack = self.read_message().await?;
            ensure!(
                ack.command == Command::OKAY && ack.arg1 == local_id,
                "ADB stream {local_id} not acknowledged: got {:?} arg1={}",
                ack.command,
                ack.arg1
            );
        }
        Ok(())
    }

    /// Sends one `WRTE` frame WITHOUT waiting for its `OKAY`.
    ///
    /// The sync push uses this to pipeline writes. Waiting for an ack per
    /// 64 KiB frame turns a multi-gigabyte APK into ~130,000 round-trips,
    /// which on this transport takes tens of minutes instead of a few.
    pub(crate) async fn send_wrte(
        &mut self,
        local_id: u32,
        remote_id: u32,
        data: Vec<u8>,
    ) -> Result<()> {
        self.send_message(&AdbMessage::new(Command::WRTE, local_id, remote_id, data))
            .await
    }

    /// Drains pending acknowledgements so the device's write buffer cannot fill
    /// while a pipelined push is running. Returns true if the peer closed the
    /// stream.
    /// Reads one stream's data until the device closes it (`CLSE`).
    /// Acknowledges every `WRTE` as the protocol requires. Returns the
    /// concatenated payload (empty when the service produced no output).
    pub(crate) async fn read_stream_until_close(
        &mut self,
        local_id: u32,
        remote_id: u32,
    ) -> Result<Vec<u8>> {
        let mut collected = Vec::new();
        loop {
            let message = self.read_message().await?;
            match message.command {
                Command::WRTE => {
                    ensure!(
                        message.arg1 == local_id,
                        "ADB WRTE for wrong stream (arg1 {} != {local_id})",
                        message.arg1
                    );
                    collected.extend_from_slice(&message.data);
                    self.send_message(&AdbMessage::new(
                        Command::OKAY,
                        local_id,
                        remote_id,
                        Vec::new(),
                    ))
                    .await?;
                }
                Command::CLSE => return Ok(collected),
                Command::OKAY => {}
                other => bail!("Unexpected {other} on ADB stream {local_id}"),
            }
        }
    }

    /// Runs a `shell:` command and returns the combined output.
    pub(crate) async fn shell(&mut self, command: &str) -> Result<Vec<u8>> {
        let (local_id, remote_id) = self.open_stream(&format!("shell:{command}")).await?;
        self.read_stream_until_close(local_id, remote_id).await
    }
}

impl AdbMessage {
    /// Writes header + payload to the stream.
    pub(crate) async fn write_to<S>(&self, stream: &mut S) -> Result<()>
    where
        S: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt as _;
        let header = self.encode_header();
        stream
            .write_all(&header)
            .await
            .context("Failed to write ADB header")?;
        if !self.data.is_empty() {
            stream
                .write_all(&self.data)
                .await
                .context("Failed to write ADB payload")?;
        }
        stream
            .flush()
            .await
            .context("Failed to flush ADB stream")?;
        Ok(())
    }

    /// Reads one frame (header + payload) from the stream.
    pub(crate) async fn read_from<S>(stream: &mut S) -> Result<AdbMessage>
    where
        S: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt as _;
        let mut header = [0_u8; ADB_HEADER_SIZE];
        stream
            .read_exact(&mut header)
            .await
            .context("Failed to read ADB header (connection closed?)")?;
        let (command, arg0, arg1, data_len) = AdbMessage::parse_header(&header)?;
        let declared_checksum = u32::from_le_bytes(header[16..20].try_into().expect("checksum"));
        let mut data = vec![0_u8; data_len];
        if data_len > 0 {
            stream
                .read_exact(&mut data)
                .await
                .context("Failed to read ADB payload")?;
        }
        AdbMessage::from_parts(command, arg0, arg1, data, declared_checksum)
    }
}

/// Pushes `data` to `path` on the device via the `sync:` service (the way
/// `adb push` does).
///
/// `mode` is the octal file mode adb would use (e.g. `0o644`).
pub(crate) async fn sync_send<S>(
    connection: &mut AdbConnection<S>,
    path: &str,
    data: &[u8],
    mode: u32,
    mtime: u32,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut cursor = std::io::Cursor::new(data);
    sync_send_from(connection, path, &mut cursor, mode, mtime).await
}

/// Pushes a file's contents to `path` on the device, streaming it in
/// `SYNC_DATA_MAX` chunks without ever holding the whole file in memory
/// (Quest APKs reach gigabytes).
pub(crate) async fn sync_send_from<S, R>(
    connection: &mut AdbConnection<S>,
    path: &str,
    reader: &mut R,
    mode: u32,
    mtime: u32,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    sync_send_from_progress(connection, path, reader, mode, mtime, &mut |_| {}).await
}

/// Same as [`sync_send_from`] but reports cumulative bytes pushed, so a
/// multi-gigabyte APK shows movement instead of sitting at 0%.
pub(crate) async fn sync_send_from_progress<S, R, F>(
    connection: &mut AdbConnection<S>,
    path: &str,
    reader: &mut R,
    mode: u32,
    mtime: u32,
    on_bytes: &mut F,
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
    F: FnMut(u64) + ?Sized,
{
    use tokio::io::AsyncReadExt as _;

    // Sync ids go on the wire as the ASCII name in reading order ("SEND"),
    // i.e. big-endian relative to these constants.
    const ID_SEND: u32 = 0x5345_4e44; // 'SEND'
    const ID_DATA: u32 = 0x4441_5441; // 'DATA'
    const ID_DONE: u32 = 0x444f_4e45; // 'DONE'
    const ID_OKAY: u32 = 0x4f4b_4159; // 'OKAY'
    const ID_FAIL: u32 = 0x4641_494c; // 'FAIL'

    let (local_id, remote_id) = connection.open_stream("sync:").await?;

    let mut send_request = path.as_bytes().to_vec();
    send_request.extend_from_slice(format!(",{:04o}", mode).as_bytes());
    let mut request = Vec::with_capacity(8 + send_request.len());
    request.extend_from_slice(&ID_SEND.to_be_bytes());
    request.extend_from_slice(&(send_request.len() as u32).to_le_bytes());
    request.extend_from_slice(&send_request);
    connection
        .write_stream(local_id, remote_id, &request)
        .await?;

    let mut chunk = vec![0_u8; SYNC_DATA_MAX];
    let mut sent: u64 = 0;
    let mut frames_since_drain = 0_u32;
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .context("Failed to read file chunk for ADB push")?;
        if read == 0 {
            break;
        }
        let mut frame = Vec::with_capacity(8 + read);
        frame.extend_from_slice(&ID_DATA.to_be_bytes());
        frame.extend_from_slice(&(read as u32).to_le_bytes());
        frame.extend_from_slice(&chunk[..read]);
        // A device that stops consuming (full /data, busy adbd) must fail the
        // push with the byte count instead of blocking forever.
        match tokio::time::timeout(
            std::time::Duration::from_secs(120),
            connection.send_wrte(local_id, remote_id, frame),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => bail!(
                "Sync send of {path} stalled after {sent} bytes                  (the headset stopped accepting data)"
            ),
        }
        sent += read as u64;
        on_bytes(sent);
        frames_since_drain += 1;
        if frames_since_drain >= 32 {
            // Availability drain: reads what the device has already sent and
            // returns immediately when it has nothing queued. It must never
            // require a specific number of acks — adbd does not ack every DATA
            // frame — and it must never lose a partial frame, which the rx
            // buffer guarantees.
            if connection
                .drain_available(std::time::Duration::from_millis(1))
                .await?
            {
                bail!("Device closed the stream during sync send of {path}");
            }
            frames_since_drain = 0;
        }
    }

    if frames_since_drain > 0
        && connection
            .drain_available(std::time::Duration::from_millis(1))
            .await?
    {
        bail!("Device closed the stream during sync send of {path}");
    }
    tracing::info!(
        sent,
        "All bytes sent; sending DONE and waiting for the device verdict"
    );
    let mut done = Vec::with_capacity(8);
    done.extend_from_slice(&ID_DONE.to_be_bytes());
    done.extend_from_slice(&mtime.to_le_bytes());
    connection
        .write_stream(local_id, remote_id, &done)
        .await?;

    // The device answers with a WRTE carrying the sync status (bare 'OKAY'
    // on success, 'FAIL' + length + error string otherwise), then CLSE.
    let mut failure: Option<String> = None;
    // The device fsyncs the pushed file before answering, which on a large APK
    // is not instant, but it must not be unbounded — a silent hang is
    // indistinguishable from a slow disk and leaves the task stuck forever.
    const SYNC_VERDICT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
    let deadline = tokio::time::Instant::now();
    let _ = deadline;
    loop {
        let message = match tokio::time::timeout(
            SYNC_VERDICT_TIMEOUT,
            connection.read_message(),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                bail!(
                    "Device did not confirm the sync send of {path} within {}s                      (pushed {sent} bytes; the headset may be out of space or busy)",
                    SYNC_VERDICT_TIMEOUT.as_secs()
                );
            }
        };
        match message.command {
            Command::WRTE => {
                let payload = message.data.as_slice();
                if payload.len() >= 8 {
                    let id = u32::from_be_bytes(payload[0..4].try_into()?);
                    let len = u32::from_le_bytes(payload[4..8].try_into()?) as usize;
                    if id == ID_FAIL {
                        let body = payload
                            .get(8..8 + len)
                            .ok_or_else(|| anyhow!("Truncated sync FAIL reply"))?;
                        failure = Some(String::from_utf8_lossy(body).into_owned());
                    } else if id != ID_OKAY {
                        bail!("Unexpected sync reply id {id:#010x}");
                    }
                    // The verdict IS the end of the exchange. adbd does not
                    // close the stream afterwards — the HOST closes it — so
                    // waiting for CLSE here blocked forever after a complete
                    // transfer ("All bytes sent; waiting for the verdict").
                    connection
                        .send_message(&AdbMessage::new(
                            Command::OKAY,
                            local_id,
                            remote_id,
                            Vec::new(),
                        ))
                        .await?;
                    debug!(path, failed = failure.is_some(), "Sync verdict received");
                    break;
                }
                connection
                    .send_message(&AdbMessage::new(
                        Command::OKAY,
                        local_id,
                        remote_id,
                        Vec::new(),
                    ))
                    .await?;
            }
            Command::CLSE => break,
            Command::OKAY => {}
            other => bail!("Unexpected {other} during sync send"),
        }
    }

    // Close our side; the device waits for this to tear the service down.
    let _ = connection
        .send_message(&AdbMessage::new(
            Command::CLSE,
            local_id,
            remote_id,
            Vec::new(),
        ))
        .await;
    match failure {
        Some(error) => Err(anyhow!("Device rejected sync send of {path}: {error}")),
        None => Ok(()),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Scripted in-memory ADB peer for tests (stands in for the headset).

    use super::*;
    use tokio::io::DuplexStream;

    /// Sync protocol ids used by the scripted peer.
    const SYNC_DONE: u32 = 0x444f_4e45; // 'DONE'
    const SYNC_FAIL: u32 = 0x4641_494c; // 'FAIL'
    const SYNC_OKAY: u32 = 0x4f4b_4159; // 'OKAY'

    /// Behavior of the scripted peer.
    pub(crate) enum PeerScript {
        /// Accepts the first AUTH signature and completes the handshake.
        HandshakeAccept,
        /// Rejects the first signature (another token) so the client sends
        /// its public-key blob, then completes the handshake.
        HandshakeRejectThenAccept,
        /// After the handshake: answers the first OPEN like a `shell:` service.
        Shell { output: &'static str },
        /// After the handshake: acts as a `sync:` service — OKAY-acks every
        /// WRTE, and on the DONE frame replies with the sync status
        /// (OKAY or FAIL) and closes. Collected WRTE payloads are returned.
        Sync { ok: bool },
    }

    /// Runs the scripted peer. Returns the WRTE payloads it received from
    /// the client (for the sync content assertion).
    pub(crate) async fn run_peer(mut stream: DuplexStream, script: PeerScript) -> Vec<u8> {
        let mut handshake_done = false;
        let mut first_auth_seen = false;
        let mut collected: Vec<u8> = Vec::new();
        loop {
            let message = match AdbMessage::read_from(&mut stream).await {
                Ok(m) => m,
                Err(_) => return collected,
            };
            if !handshake_done {
                match message.command {
                    Command::CNXN => {
                        // A real device challenges the host right after the
                        // client's greeting: AUTH with a 20-byte token.
                        if AdbMessage::new(Command::AUTH, 1, 0, vec![9_u8; 20])
                            .write_to(&mut stream)
                            .await
                            .is_err()
                        {
                            return collected;
                        }
                    }
                    Command::AUTH => {
                        let accept = match script {
                            PeerScript::HandshakeAccept => true,
                            PeerScript::HandshakeRejectThenAccept => {
                                if first_auth_seen {
                                    true
                                } else {
                                    first_auth_seen = true;
                                    // Reject: hand out another token.
                                    if AdbMessage::new(Command::AUTH, 1, 0, vec![9_u8; 20])
                                        .write_to(&mut stream)
                                        .await
                                        .is_err()
                                    {
                                        return collected;
                                    }
                                    continue;
                                }
                            }
                            PeerScript::Shell { .. } | PeerScript::Sync { .. } => true,
                        };
                        if accept {
                            if AdbMessage::new(Command::CNXN, ADB_VERSION, 1 << 20, Vec::new())
                                .write_to(&mut stream)
                                .await
                                .is_err()
                            {
                                return collected;
                            }
                            handshake_done = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match message.command {
                Command::OPEN => {
                    let local = message.arg0;
                    if AdbMessage::new(Command::OKAY, 100, local, Vec::new())
                        .write_to(&mut stream)
                        .await
                        .is_err()
                    {
                        return collected;
                    }
                    if let PeerScript::Shell { output } = script {
                        if AdbMessage::new(Command::WRTE, 100, local, output.as_bytes().to_vec())
                            .write_to(&mut stream)
                            .await
                            .is_err()
                        {
                            return collected;
                        }
                        // A real `shell:` service closes the stream when the
                        // command exits; the client blocks until CLSE. Keep
                        // draining afterwards so the client's trailing OKAY
                        // acks do not hit a closed pipe.
                        let _ = AdbMessage::new(Command::CLSE, 100, local, Vec::new())
                            .write_to(&mut stream)
                            .await;
                        continue;
                    }
                }
                Command::WRTE => {
                    let local = message.arg0;
                    collected.extend_from_slice(&message.data);
                    if AdbMessage::new(Command::OKAY, 100, local, Vec::new())
                        .write_to(&mut stream)
                        .await
                        .is_err()
                    {
                        return collected;
                    }
                    if let PeerScript::Sync { ok } = script {
                        let frame_done = message.data.len() >= 4
                            && u32::from_be_bytes(message.data[0..4].try_into().unwrap())
                                == SYNC_DONE;
                        if frame_done {
                            let status = if ok {
                                SYNC_OKAY.to_be_bytes().to_vec()
                            } else {
                                let error = b"failed";
                                let mut frame = SYNC_FAIL.to_be_bytes().to_vec();
                                frame.extend_from_slice(&(error.len() as u32).to_le_bytes());
                                frame.extend_from_slice(error);
                                frame
                            };
                            if AdbMessage::new(Command::WRTE, 100, local, status)
                                .write_to(&mut stream)
                                .await
                                .is_err()
                            {
                                return collected;
                            }
                            if AdbMessage::new(Command::CLSE, 100, local, Vec::new())
                                .write_to(&mut stream)
                                .await
                                .is_err()
                            {
                                return collected;
                            }
                            // Drain the client's closing acks rather than
                            // dropping the stream under its feet.
                            continue;
                        }
                    }
                }
                Command::OKAY => {}
                Command::CLSE => return collected,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::duplex;

    use super::super::super::auth::AdbKey;
    use super::testing::{PeerScript, run_peer};
    use super::*;

    async fn shared_key() -> Arc<AdbKey> {
        // Handshake tests only sign tokens, so a 1024-bit key (much faster
        // to generate in pure Rust) suffices; android_pubkey's 2048-bit
        // requirement is asserted in the auth.rs tests. One key per test:
        // a shared cross-runtime OnceCell parked instead of initializing.
        Arc::new(AdbKey::generate_with_bits(1024).await.unwrap())
    }

    #[tokio::test]
    async fn handshake_uses_signature_when_key_is_authorized() {
        let key = shared_key().await;
        let (client_side, peer_side) = duplex(1 << 16);
        let peer = tokio::spawn(run_peer(peer_side, PeerScript::HandshakeAccept));

        let connection = AdbConnection::connect(client_side, &key).await.unwrap();
        assert_eq!(connection.max_payload, 1 << 20);
        // The scripted peer only returns once the stream hits EOF (or it is
        // told to close a stream), so drop the client end before joining it.
        drop(connection);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn handshake_sends_public_key_blob_when_signature_rejected() {
        let key = shared_key().await;
        let (client_side, peer_side) = duplex(1 << 16);
        let peer = tokio::spawn(run_peer(peer_side, PeerScript::HandshakeRejectThenAccept));

        AdbConnection::connect(client_side, &key).await.unwrap();
        peer.await.unwrap();
        // (The blob shape itself is asserted in auth.rs tests.)
    }

    #[tokio::test]
    async fn shell_round_trip() {
        let key = shared_key().await;
        let (client_side, peer_side) = duplex(1 << 16);
        let peer = tokio::spawn(run_peer(
            peer_side,
            PeerScript::Shell { output: "Success\n" },
        ));

        let mut connection = AdbConnection::connect(client_side, &key).await.unwrap();
        let output = connection.shell("echo Success").await.unwrap();
        assert_eq!(String::from_utf8_lossy(&output), "Success\n");
        // The peer keeps draining until EOF; close our end so it can finish.
        drop(connection);
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn sync_send_pushes_exact_bytes_in_chunks() {
        let key = shared_key().await;
        // > SYNC_DATA_MAX so the push spans multiple DATA frames.
        let apk: Vec<u8> = (0..(SYNC_DATA_MAX + 1234)).map(|i| (i % 251) as u8).collect();

        let (client_side, peer_side) = duplex(1 << 16);
        let peer = tokio::spawn(run_peer(peer_side, PeerScript::Sync { ok: true }));

        let mut connection = AdbConnection::connect(client_side, &key).await.unwrap();
        sync_send(
            &mut connection,
            "/data/local/tmp/yaas.apk",
            &apk,
            0o644,
            1712300000,
        )
        .await
        .unwrap();

        // The peer collected every WRTE payload: SEND request + DATA frames
        // + DONE. Verify the exact bytes, ids in ASCII order, lengths LE.
        drop(connection);
        let collected = peer.await.unwrap();
        let mut expected = Vec::new();
        let mut send_request = b"/data/local/tmp/yaas.apk".to_vec();
        send_request.extend_from_slice(b",0644");
        expected.extend_from_slice(&0x5345_4e44_u32.to_be_bytes()); // SEND
        expected.extend_from_slice(&(send_request.len() as u32).to_le_bytes());
        expected.extend_from_slice(&send_request);
        for chunk in apk.chunks(SYNC_DATA_MAX) {
            expected.extend_from_slice(&0x4441_5441_u32.to_be_bytes()); // DATA
            expected.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            expected.extend_from_slice(chunk);
        }
        expected.extend_from_slice(&0x444f_4e45_u32.to_be_bytes()); // DONE
        expected.extend_from_slice(&1712300000_u32.to_le_bytes());
        assert_eq!(collected, expected, "pushed sync payloads mismatch");
    }

    #[tokio::test]
    async fn sync_send_surfaces_device_failure() {
        let key = shared_key().await;
        let (client_side, peer_side) = duplex(1 << 16);
        let peer = tokio::spawn(run_peer(peer_side, PeerScript::Sync { ok: false }));

        let mut connection = AdbConnection::connect(client_side, &key).await.unwrap();
        let error = sync_send(&mut connection, "/data/local/tmp/x", b"hi", 0o644, 0)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed"), "got: {error}");
        drop(connection);
        peer.await.unwrap();
    }
}
