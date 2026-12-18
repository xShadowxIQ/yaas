//! Resumable package downloads (download-manager style).
//!
//! The YARC container is written to a persistent partial file next to the
//! destination instead of a throw-away temp file. Every HTTP range request is
//! retried with exponential backoff, so when the network drops the download
//! keeps waiting and continues from the last committed byte as soon as the
//! connection returns. Because the partial file survives process restarts, a
//! new download attempt also resumes an interrupted download from disk.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::{
    fs,
    io::{AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::{Mutex, mpsc::UnboundedSender},
    time as tokio_time,
};
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::downloader::{AppDownloadProgress, TransferSpeedTracker, TransferStats};

use super::{
    send_with_cancellation, StagedRange, staged_download_ranges, validate_content_range,
    READ_IDLE_TIMEOUT,
};

const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(2);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
/// Cap on transient-failure retries. Unbounded retries made any persistent
/// failure (dead host, blocked CDN) look like a download stuck at 0%. The
/// per-attempt timeouts (10s connect / 30s headers / 30s read-idle) mean a dead
/// connection errors into this loop instead of hanging, so a high cap is safe:
/// it gives roughly half an hour of network loss before the task fails.
const STAGED_MAX_ATTEMPTS: u32 = 40;
pub(crate) const STATE_FILE_SUFFIX: &str = "state";
pub(crate) const PART_FILE_SUFFIX: &str = "part";
const PROGRESS_INTERVAL_MILLIS: u128 = 500;
const SPEED_SAMPLE_WINDOW: Duration = Duration::from_secs(4);

/// Persistent partial download of a single YARC container.
#[derive(Debug, Clone)]
pub(crate) struct PartialDownload {
    dir: PathBuf,
    blob_id: String,
}

impl PartialDownload {
    pub(crate) fn new(dir: &Path, blob_id: &str) -> Self {
        Self {
            dir: dir.to_path_buf(),
            blob_id: blob_id.to_string(),
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn part_path(&self) -> PathBuf {
        self.dir.join(format!("{}.{PART_FILE_SUFFIX}", self.blob_id))
    }

    pub(crate) fn state_path(&self) -> PathBuf {
        self.dir.join(format!("{}.{STATE_FILE_SUFFIX}", self.blob_id))
    }

    /// Removes the partial container and its progress marker.
    pub(crate) async fn cleanup(&self) -> Result<()> {
        for path in [self.part_path(), self.state_path()] {
            match fs::remove_file(&path).await {
                Ok(()) => debug!(path = %path.display(), "Removed partial download state"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => warn!(
                    path = %path.display(),
                    error = %error,
                    "Failed to remove partial download state"
                ),
            }
        }
        let _ = fs::remove_dir(&self.dir).await;
        Ok(())
    }
}

/// Bytes already written to the partial container.
#[derive(Debug, Clone, Default)]
struct PartialState {
    completed: Vec<(u64, u64)>,
}

impl PartialState {
    async fn load(path: &Path, total_bytes: u64) -> Self {
        let mut state = Self {
            completed: Vec::new(),
        };
        let Ok(contents) = fs::read_to_string(path).await else {
            return state;
        };
        for line in contents.lines() {
            let Ok((start, end)) = parse_interval(line) else {
                continue;
            };
            if end < start || end >= total_bytes {
                continue;
            }
            state.completed.push((start, end));
        }
        state.complete_range();
        state
    }

    async fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut body = String::new();
        for (start, end) in &self.completed {
            body.push_str(&format!("{start},{end}\n"));
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, body).await?;
        fs::rename(&tmp, path).await
    }

    fn complete_range(&mut self) {
        self.completed.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.completed.len());
        for &(start, end) in &self.completed {
            match merged.last_mut() {
                Some((_, last_end)) if *last_end + 1 >= start => {
                    *last_end = (*last_end).max(end);
                }
                _ => merged.push((start, end)),
            }
        }
        self.completed = merged;
    }

    fn missing_within(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut missing = Vec::new();
        let mut cursor = start;
        for (completed_start, completed_end) in &self.completed {
            if completed_end < &start || completed_start > &end {
                continue;
            }
            let completed_start = completed_start.max(&start);
            let completed_end = completed_end.min(&end);
            if completed_start > &cursor {
                missing.push((cursor, completed_start - 1));
            }
            cursor = cursor.max(completed_end + 1);
        }
        if cursor <= end {
            missing.push((cursor, end));
        }
        missing
    }

    fn downloaded(&self) -> u64 {
        self.completed
            .iter()
            .map(|(start, end)| end - start + 1)
            .sum()
    }
}

fn parse_interval(line: &str) -> std::io::Result<(u64, u64)> {
    let (start, end) = line
        .trim()
        .split_once(',')
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad interval"))?;
    let start = start
        .trim()
        .parse::<u64>()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad start"))?;
    let end = end
        .trim()
        .parse::<u64>()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad end"))?;
    Ok((start, end))
}

struct PartialTracker {
    state: Arc<Mutex<PartialState>>,
    state_path: PathBuf,
}

impl PartialTracker {
    async fn missing_within(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        // The lock is only held for this short read; workers never hold it
        // across a network request.
        let state = self.state.lock().await;
        state.missing_within(start, end)
    }

    async fn mark_complete(&self, start: u64, end: u64, downloaded_bytes: &AtomicU64) -> Result<()> {
        let updated = {
            let mut state = self.state.lock().await;
            state.completed.push((start, end));
            state.complete_range();
            state.clone()
        };
        if let Err(error) = updated.save(&self.state_path).await {
            // Losing the marker only costs re-downloading those ranges; the
            // partial container itself stays valid.
            warn!(
                path = %self.state_path.display(),
                error = %error,
                "Failed to persist download progress"
            );
        }
        downloaded_bytes.fetch_add(end - start + 1, Ordering::Relaxed);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_intervals(
    client: reqwest::Client,
    url: &str,
    file: &mut fs::File,
    range: StagedRange,
    total_bytes: u64,
    tracker: &PartialTracker,
    downloaded_bytes: Arc<AtomicU64>,
    progress_tx: &UnboundedSender<AppDownloadProgress>,
    cancellation_token: &CancellationToken,
) -> Result<()> {
    loop {
        let Some((start, end)) = tracker
            .missing_within(range.start, range.end)
            .await
            .first()
            .copied() else {
            return Ok(());
        };

        ensure_not_cancelled(cancellation_token)?;
        let mut offset = start;
        let mut delay = super::RETRY_INITIAL_DELAY;
        let mut attempts = 0_u32;
        // A black-holed initial connection/CDN must fail loudly instead of
        // retrying at 0% for ~30 min. Scoped to this range worker's initial
        // no-byte phase; once bytes flow, the normal resumable retries apply.
        const INITIAL_CONNECT_BUDGET: Duration = Duration::from_secs(60);
        let connect_started = std::time::Instant::now();
        let mut last_error = String::new();
        loop {
            match download_interval(
                &client,
                url,
                file,
                offset,
                end,
                total_bytes,
                progress_tx,
                cancellation_token,
            )
            .await
            {
                Ok(written) => {
                    offset += written;
                    if offset > end {
                        tracker.mark_complete(start, end, &downloaded_bytes).await?;
                        break;
                    }
                }
                Err(DownloadError::Permanent(error)) => return Err(error),
                Err(DownloadError::Transient(error)) => {
                    if cancellation_token.is_cancelled() {
                        bail!("Operation cancelled");
                    }
                    last_error = format!("{error:#}");
                    attempts += 1;
                    if attempts >= STAGED_MAX_ATTEMPTS {
                        error!(
                            range_index = range.index,
                            start,
                            end,
                            offset,
                            attempts,
                            error = %error,
                            "Download failed after repeated transient errors"
                        );
                        return Err(error).with_context(|| {
                            format!(
                                "Downloading range {start}-{end} failed after {attempts} attempts"
                            )
                        });
                    }
                    // Black-holed initial connect: no bytes for this range's
                    // first interval after the budget -> fail loudly with the
                    // host + last error instead of retrying silently at 0%.
                    if offset == start
                        && start == range.start
                        && connect_started.elapsed() > INITIAL_CONNECT_BUDGET
                    {
                        let msg = format!(
                            "Initial connect failed: no bytes after {}s (last error: {last_error})",
                            INITIAL_CONNECT_BUDGET.as_secs()
                        );
                        send_status(progress_tx, msg.clone());
                        bail!("Initial connect to {url} failed: {msg}");
                    }
                    warn!(
                        range_index = range.index,
                        start,
                        end,
                        offset,
                        attempts,
                        error = %error,
                        "Transient download error, retrying"
                    );
                    send_status(
                        progress_tx,
                        format!(
                            "Waiting for network (resuming download, attempt {attempts}/{STAGED_MAX_ATTEMPTS}, last error: {last_error})"
                        ),
                    );
                    tokio::select! {
                        _ = cancellation_token.cancelled() => bail!("Operation cancelled"),
                        _ = tokio_time::sleep(delay) => {}
                    }
                    delay = (delay * 2).min(RETRY_MAX_DELAY);
                }
            }
        }
    }
}

/// A range transfer that must not be retried: permanent HTTP/Content-Range
/// errors and local I/O failures. Everything else (truncated body, transport
/// reset) is transient and retried with backoff.
#[derive(Debug)]
enum DownloadError {
    Transient(anyhow::Error),
    Permanent(anyhow::Error),
}

impl DownloadError {
    fn transient(error: impl Into<anyhow::Error>) -> Self {
        Self::Transient(error.into())
    }

    fn permanent(error: impl Into<anyhow::Error>) -> Self {
        Self::Permanent(error.into())
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_interval(
    client: &reqwest::Client,
    url: &str,
    file: &mut fs::File,
    start: u64,
    end: u64,
    total_bytes: u64,
    progress_tx: &UnboundedSender<AppDownloadProgress>,
    cancellation_token: &CancellationToken,
) -> Result<u64, DownloadError> {
    let range = format!("bytes={start}-{end}");
    // request_with_retry only gives up on errors that are not worth retrying,
    // so anything it returns is permanent.
    let response = request_with_retry(
        client,
        url,
        Some(range.as_str()),
        progress_tx,
        cancellation_token,
    )
    .await
    .map_err(DownloadError::permanent)?;

    let status = response.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(DownloadError::permanent(anyhow!(
            "Package range {start}-{end} returned HTTP {status}, expected 206 Partial Content"
        )));
    }
    validate_content_range(
        response.headers(),
        StagedRange {
            index: 0,
            start,
            end,
        },
        total_bytes,
    )
    .map_err(DownloadError::permanent)?;

    file.seek(SeekFrom::Start(start))
        .await
        .map_err(|error| DownloadError::permanent(error))?;
    let mut written = 0_u64;
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::select! {
            _ = cancellation_token.cancelled() => {
                return Err(DownloadError::transient(anyhow!("Operation cancelled")))
            }
            chunk = tokio_time::timeout(READ_IDLE_TIMEOUT, stream.next()) => match chunk {
                Ok(chunk) => chunk.transpose().map_err(DownloadError::transient)?,
                Err(_) => {
                    return Err(DownloadError::transient(anyhow!(
                        "Connection stalled: no data for {}s",
                        READ_IDLE_TIMEOUT.as_secs()
                    )))
                }
            },
        };
        let Some(chunk) = chunk else {
            break;
        };
        written += chunk.len() as u64;
        file.write_all(&chunk)
            .await
            .map_err(|error| DownloadError::permanent(error))?;
    }
    // A short body means the connection dropped mid-transfer: retry the range
    // from the last committed offset instead of failing the download.
    if written != end - start + 1 {
        return Err(DownloadError::transient(anyhow!(
            "Package range {start}-{end} length mismatch: expected {}, got {}",
            end - start + 1,
            written
        )));
    }
    Ok(written)
}

/// Sends a request, retrying transient failures (network drops, timeouts,
/// 5xx, 429) with exponential backoff until the task is cancelled or the
/// server answers with a usable status.
async fn request_with_retry(
    client: &reqwest::Client,
    url: &str,
    range: Option<&str>,
    progress_tx: &UnboundedSender<AppDownloadProgress>,
    cancellation_token: &CancellationToken,
) -> Result<reqwest::Response> {
    let mut delay = RETRY_INITIAL_DELAY;
    let mut attempt = 0_u32;
    loop {
        ensure_not_cancelled(cancellation_token)?;
        let mut request = client.get(url);
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }
        let mut last_error = String::new();
        match send_with_cancellation(request, url, cancellation_token).await {
            Ok(response) => {
                let status = response.status();
                if status == reqwest::StatusCode::PARTIAL_CONTENT
                    || (range.is_none() && status.is_success())
                {
                    return Ok(response);
                }
                if !is_retryable_status(status) {
                    return Err(anyhow!("Request to {url} failed with HTTP {status}"));
                }
                last_error = format!("HTTP {status}");
                warn!(url, attempt, status = %status, "Transient HTTP status, retrying");
            }
            Err(error) => {
                last_error = format!("{error:#}");
                let retryable = error
                    .downcast_ref::<reqwest::Error>()
                    .map(is_transient_request_error)
                    .unwrap_or(false)
                    || error.is::<super::HeadersTimeoutError>();
                if !retryable {
                    return Err(error).with_context(|| format!("Request to {url} failed"));
                }
                warn!(url, attempt, error = %error, "Transient network error, retrying");
            }
        }
        attempt += 1;
        if attempt >= STAGED_MAX_ATTEMPTS {
            return Err(anyhow!(
                "Request to {url} failed after {attempt} attempts (last error: {last_error})"
            ));
        }
        let waiting = if range.is_some() {
            "resuming download"
        } else {
            "waiting for network"
        };
        send_status(
            progress_tx,
            format!(
                "Waiting for network ({waiting}, attempt {attempt}/{STAGED_MAX_ATTEMPTS}, last error: {last_error})"
            ),
        );
        tokio::select! {
            _ = cancellation_token.cancelled() => bail!("Operation cancelled"),
            _ = tokio_time::sleep(delay) => {}
        }
        delay = (delay * 2).min(RETRY_MAX_DELAY);
    }
}

fn send_status(progress_tx: &UnboundedSender<AppDownloadProgress>, status: impl Into<String>) {
    let _ = progress_tx.send(AppDownloadProgress::Status(status.into()));
}

fn ensure_not_cancelled(cancellation_token: &CancellationToken) -> Result<()> {
    ensure!(
        !cancellation_token.is_cancelled(),
        "Operation cancelled"
    );
    Ok(())
}

pub(crate) fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

fn is_transient_request_error(error: &reqwest::Error) -> bool {
    if error.is_timeout() || error.is_connect() || error.is_request() || error.is_body() {
        return true;
    }
    if let Some(status) = error.status() {
        return is_retryable_status(status);
    }
    false
}

/// Downloads a YARC container with resume support. Progress is reported as
/// transfer stats; the partial container lives at `partial.part_path()`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_package_staged_resumable(
    client: &reqwest::Client,
    url: &str,
    partial: &PartialDownload,
    total_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    ensure!(total_bytes > 0, "Package size must be greater than zero");
    fs::create_dir_all(partial.dir())
        .await
        .with_context(|| format!("Failed to create {}", partial.dir().display()))?;

    let mut state = PartialState::load(&partial.state_path(), total_bytes).await;
    let part_path = partial.part_path();

    // A progress marker must never outlive the container it describes: if the
    // partial file is missing or shorter than the highest completed range,
    // start over instead of resuming into a hole.
    let part_len = fs::metadata(&part_path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0);
    let highest_completed = state
        .completed
        .last()
        .map(|(_, end)| end + 1)
        .unwrap_or(0);
    if part_len < highest_completed {
        warn!(
            partial = %part_path.display(),
            part_len,
            highest_completed,
            "Partial container is shorter than the recorded progress, restarting the download"
        );
        let _ = fs::remove_file(&part_path).await;
        let _ = fs::remove_file(&partial.state_path()).await;
        state = PartialState::default();
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&part_path)
        .await
        .with_context(|| format!("Failed to open {}", part_path.display()))?;
    // On Android the staged `.part` lives on FUSE-backed shared storage where
    // `set_len` allocates rather than sparsifying, doubling the peak space of
    // the download (full container plus extracted tree). The free-space guard
    // in `newrepo.rs` covers the requirement instead, so skip the prealloc
    // there. On other platforms it stays as a sparse reservation.
    #[cfg(not(target_os = "android"))]
    file.set_len(total_bytes)
        .await
        .with_context(|| format!("Failed to preallocate {}", part_path.display()))?;
    drop(file);

    let ranges = staged_download_ranges(total_bytes);
    let already_downloaded = state.downloaded();
    info!(
        url,
        total_bytes,
        already_downloaded,
        partial = %part_path.display(),
        "Starting staged package download"
    );

    let downloaded_bytes = Arc::new(AtomicU64::new(already_downloaded));
    let tracker = Arc::new(PartialTracker {
        state: Arc::new(Mutex::new(state)),
        state_path: partial.state_path(),
    });

    let progress_token = CancellationToken::new();
    let progress_task = tokio::spawn(staged_progress_loop(
        downloaded_bytes.clone(),
        total_bytes,
        progress_tx.clone(),
        progress_token.clone(),
    ));

    let transfer_token = cancellation_token.child_token();
    let mut tasks = Vec::with_capacity(ranges.len());
    let client = client.clone();
    for range in ranges {
        let missing = tracker.missing_within(range.start, range.end).await;
        if missing.is_empty() {
            continue;
        }
        let tracker = tracker.clone();
        let task_client = client.clone();
        let url = url.to_string();
        let part_path = part_path.clone();
        let downloaded_bytes = downloaded_bytes.clone();
        let progress_tx = progress_tx.clone();
        let token = transfer_token.clone();
        tasks.push(tokio::spawn(async move {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(&part_path)
                .await
                .with_context(|| format!("Failed to open {}", part_path.display()))?;
            download_intervals(
                task_client,
                &url,
                &mut file,
                range,
                total_bytes,
                &tracker,
                downloaded_bytes,
                &progress_tx,
                &token,
            )
            .await
        }));
    }

    let mut result = Ok(());
    for task in tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) if result.is_ok() => {
                result = Err(error);
                transfer_token.cancel();
                progress_token.cancel();
            }
            Ok(Err(_)) => {}
            Err(join_error) => {
                if result.is_ok() {
                    result = Err(anyhow::anyhow!("Download task failed to join: {join_error}"));
                    transfer_token.cancel();
                    progress_token.cancel();
                }
            }
        }
    }

    progress_token.cancel();
    let _ = progress_task.await;
    result?;

    let actual_len = fs::metadata(&part_path)
        .await
        .with_context(|| format!("Failed to read {}", part_path.display()))?
        .len();
    ensure!(
        actual_len == total_bytes,
        "Downloaded package size mismatch: expected {total_bytes}, got {actual_len}"
    );
    Ok(())
}

async fn staged_progress_loop(
    downloaded_bytes: Arc<AtomicU64>,
    total_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let started_at = std::time::Instant::now();
    let mut speed_tracker = TransferSpeedTracker::new(SPEED_SAMPLE_WINDOW);
    loop {
        tokio::select! {
            _ = cancellation_token.cancelled() => break,
            _ = tokio_time::sleep(std::time::Duration::from_millis(PROGRESS_INTERVAL_MILLIS as u64)) => {
                let bytes = downloaded_bytes.load(Ordering::Relaxed);
                let speed = speed_tracker.record(bytes, started_at.elapsed().as_millis());
                let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
                    bytes,
                    total_bytes: Some(total_bytes),
                    speed,
                }));
                if bytes >= total_bytes {
                    break;
                }
            }
        }
    }

    let bytes = downloaded_bytes.load(Ordering::Relaxed);
    let speed = speed_tracker.record(bytes, started_at.elapsed().as_millis());
    let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
        bytes,
        total_bytes: Some(total_bytes),
        speed,
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_within_splits_gaps() {
        let state = PartialState {
            completed: vec![(0, 99), (250, 399)],
        };
        assert_eq!(
            state.missing_within(0, 999),
            vec![(100, 249), (400, 999)]
        );
    }

    #[test]
    fn complete_range_merges_touching_intervals() {
        let mut state = PartialState {
            completed: vec![(0, 99), (100, 199), (300, 350)],
        };
        state.complete_range();
        assert_eq!(state.completed, vec![(0, 199), (300, 350)]);
        assert_eq!(state.downloaded(), 251);
    }

    #[test]
    fn missing_within_handles_full_coverage() {
        let state = PartialState {
            completed: vec![(0, 999)],
        };
        assert!(state.missing_within(0, 999).is_empty());
    }

    #[test]
    fn missing_within_handles_empty_progress() {
        let state = PartialState::default();
        assert_eq!(state.missing_within(0, 10), vec![(0, 10)]);
    }

    #[test]
    fn parse_interval_reads_lines() {
        assert_eq!(parse_interval(" 12,345 ").unwrap(), (12, 345));
        assert!(parse_interval("nope").is_err());
    }
}
