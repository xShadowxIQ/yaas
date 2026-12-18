use std::{
    collections::HashMap,
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use derive_more::Debug;
use futures::StreamExt as _;
use tempfile::TempDir;
use tokio::{
    fs,
    io::{AsyncWriteExt, DuplexStream},
    sync::{Mutex, mpsc::UnboundedSender},
    time as tokio_time,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};
use yarc::{
    app_list::{AppList, AppRelease},
    container::YarcReader,
    manifest::ReleaseManifest,
};

use super::{RepoAppList, RepoCapabilities, RepoDownloadResult};
use crate::{
    downloader::{AppDownloadProgress, TransferSpeedTracker, TransferStats, http_cache},
    models::{CloudApp, DownloadMode},
};

mod resume;

use resume::is_retryable_status;

const YAAS_KEY_HEADER: &str = "x-yaas-key";
const STREAM_PROGRESS_INTERVAL_MILLIS: u128 = 500;
const SPEED_SAMPLE_WINDOW: Duration = Duration::from_secs(4);
const SLOW_NETWORK_WARNING_THRESHOLD: Duration = Duration::from_secs(8);
/// Bound on waiting for response headers. Without it a server that accepts
/// the TCP connection but never answers parks the task at 0% forever.
const RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on waiting for the next body chunk. A stalled body (server or
/// middlebox stops sending) must surface as a transient error so the retry
/// loop can resume the transfer.
pub(crate) const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Marker error so retry classification can treat header timeouts as
/// transient without depending on reqwest internals (reqwest::Error has no
/// public constructor).
#[derive(Debug)]
pub(crate) struct HeadersTimeoutError;

impl std::fmt::Display for HeadersTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "timed out waiting for response headers")
    }
}

impl std::error::Error for HeadersTimeoutError {}
const LOCAL_DOWNLOAD_METADATA_PATHS: [&str; 2] = ["metadata.json", "release.json"];
const STAGED_DOWNLOAD_WORKERS: usize = 4;
/// Marker used in the error chain when the server ignored the Range header
/// (answered 200 instead of 206) so the staged path can fall back to a full
/// streamed download.
pub(crate) const RANGE_UNSUPPORTED_MARKER: &str = "RANGE_NOT_SUPPORTED: ";
const STAGED_MIN_PART_SIZE: u64 = 32 * 1024 * 1024;
const PARTIAL_DIR_NAME: &str = ".yaas_partial";

/// Directory holding staged-download containers that outlive the process so an
/// interrupted download can resume.
///
/// Namespaced per destination folder: the downloads parent is shared by every
/// app, and a plain `.yaas_partial/<blob>` there let one finished download
/// delete another app's in-progress partial. The destination folder name is
/// unique per app, so concurrent downloads — and parallel tests that happen to
/// share a parent directory — never see each other's files.
pub(crate) fn partial_dir_for(destination_parent: &Path, destination_name: &str) -> PathBuf {
    destination_parent
        .join(PARTIAL_DIR_NAME)
        .join(sanitize_filename::sanitize(destination_name))
}

const RETRY_INITIAL_DELAY: Duration = Duration::from_secs(2);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const STREAMED_MAX_ATTEMPTS: u32 = 8;

#[derive(Debug, Default)]
struct NewRepoRuntime {
    yarc_key: Option<[u8; 32]>,
    releases_by_full_name: HashMap<String, AppRelease>,
}

#[derive(Debug, Clone)]
pub(in crate::downloader) struct NewRepo {
    base_url: String,
    runtime: Arc<Mutex<NewRepoRuntime>>,
}

impl NewRepo {
    pub(super) fn new(base_url: String) -> Self {
        Self { base_url, runtime: Arc::new(Mutex::new(NewRepoRuntime::default())) }
    }

    fn list_url(&self) -> String {
        format!("{}/list", self.base_url)
    }

    fn manifest_url(&self, manifest_hash: &str) -> String {
        format!("{}/manifest/{manifest_hash}", self.base_url)
    }

    fn blob_url(&self, blob_hash: &str) -> String {
        format!("{}/blob/{blob_hash}", self.base_url)
    }

    async fn update_index(&self, releases: &[AppRelease], yarc_key: [u8; 32]) {
        let mut runtime = self.runtime.lock().await;
        runtime.yarc_key = Some(yarc_key);
        runtime.releases_by_full_name = releases
            .iter()
            .map(|release| (release.release_name.clone(), release.clone()))
            .collect();
    }

    async fn current_key(&self) -> Option<[u8; 32]> {
        self.runtime.lock().await.yarc_key
    }

    async fn release_for_download(&self, app_full_name: &str) -> Option<(AppRelease, [u8; 32])> {
        let runtime = self.runtime.lock().await;
        Some((runtime.releases_by_full_name.get(app_full_name)?.clone(), runtime.yarc_key?))
    }
}

impl NewRepo {
    fn id(&self) -> &'static str {
        "new-repo"
    }

    pub(super) fn capabilities() -> RepoCapabilities {
        RepoCapabilities {
            supports_remote_selection: false,
            supports_bandwidth_limit: false,
            supports_download_mode_selection: true,
            supports_donation_upload: false,
        }
    }

    pub(super) async fn list_remotes(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    #[instrument(
        level = "debug",
        name = "repo.load_app_list",
        skip(self, http_client, cancellation_token),
        fields(layout = %self.id())
    )]
    pub(super) async fn load_app_list(
        &self,
        cache_dir: &Path,
        http_client: &reqwest::Client,
        cancellation_token: CancellationToken,
    ) -> Result<RepoAppList> {
        ensure_not_cancelled(&cancellation_token)?;
        debug!(url = %self.list_url(), "Fetching app list decryption key");
        let yarc_key =
            match fetch_yarc_key(http_client, &self.list_url(), &cancellation_token).await {
                Ok(key) => key,
                Err(error) => {
                    if let Some(existing) = self.current_key().await {
                        warn!(
                            error = error.as_ref() as &dyn Error,
                            "Failed to refresh decryption key, reusing cached key"
                        );
                        existing
                    } else {
                        return Err(error);
                    }
                }
            };

        let list_path = cache_remote_file(
            http_client,
            &self.list_url(),
            cache_dir,
            "newrepo/list.yarc",
            &cancellation_token,
        )
        .await
        .context("Failed to cache app list")?;
        ensure_not_cancelled(&cancellation_token)?;
        debug!(path = %list_path.display(), "Reading cached app list");

        let list_bytes = fs::read(&list_path)
            .await
            .with_context(|| format!("Failed to read {}", list_path.display()))?;
        let (app_list, _) = AppList::from_yarc(list_bytes.as_slice(), yarc_key)
            .await
            .context("Failed to decode app list")?;

        let mut apps = Vec::with_capacity(app_list.releases.len());
        for release in &app_list.releases {
            match cloud_app_from_release(release) {
                Ok(app) => apps.push(app),
                Err(error) => {
                    warn!(
                        release_name = release.release_name,
                        error = error.as_ref() as &dyn Error,
                        "Skipping malformed release"
                    );
                }
            }
        }

        self.update_index(&app_list.releases, yarc_key).await;
        info!(app_count = apps.len(), "Loaded app list");
        Ok(RepoAppList { apps, donation_blacklist: Vec::new() })
    }

    /// Whether the partial directory for `destination_parent/destination_name`
    /// still holds a resumable staged download: a `<blob>.state` next to a
    /// non-empty `<blob>.part`.
    ///
    /// Used on startup to decide if an interrupted download should be
    /// re-enqueued. Staged partials are namespaced per destination folder:
    /// `.yaas_partial/<sanitized destination_name>/` (see `partial_dir_for`).
    pub(super) async fn has_pending_partial_download(
        &self,
        destination_parent: &Path,
        destination_name: &str,
    ) -> bool {
        let parent = partial_dir_for(destination_parent, destination_name);
        let mut entries = match fs::read_dir(&parent).await {
            Ok(entries) => entries,
            Err(_) => return false,
        };
        let mut blobs: Vec<String> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(&format!(".{}", resume::STATE_FILE_SUFFIX)) {
                blobs.push(stem.to_string());
            }
        }
        for blob in blobs {
            let part = parent.join(format!("{}.{}", blob, resume::PART_FILE_SUFFIX));
            if fs::metadata(&part).await.map(|meta| meta.len() > 0).unwrap_or(false) {
                return true;
            }
        }
        false
    }

    #[instrument(
        level = "debug",
        name = "repo.download_app",
        skip(self, http_client, progress_tx, cancellation_token),
        fields(layout = %self.id(), app_full_name = app_full_name)
    )]
    pub(super) async fn download_app(
        &self,
        app_full_name: &str,
        destination_dir: &Path,
        http_client: &reqwest::Client,
        download_mode: DownloadMode,
        progress_tx: UnboundedSender<AppDownloadProgress>,
        cancellation_token: CancellationToken,
    ) -> Result<RepoDownloadResult> {
        ensure_not_cancelled(&cancellation_token)?;
        info!(
            app_full_name,
            destination = %destination_dir.display(),
            "Starting app download"
        );
        let (release, yarc_key) =
            self.release_for_download(app_full_name).await.ok_or_else(|| {
                anyhow!(
                    "No release metadata found for `{app_full_name}`. Refresh the cloud app list \
                     and try again."
                )
            })?;
        debug!(
            release_name = %release.release_name,
            manifest_hash = %release.manifest_hash,
            "Resolved release metadata"
        );
        send_status(&progress_tx, "Fetching manifest...");
        debug!(
            manifest_hash = %release.manifest_hash,
            "Fetching manifest"
        );
        let manifest_url = self.manifest_url(&release.manifest_hash);
        let manifest_bytes = send_with_cancellation(
            http_client.get(&manifest_url),
            &manifest_url,
            &cancellation_token,
        )
        .await
        .context("Failed to fetch manifest")?
        .error_for_status()
        .context("Manifest request failed")?
        .bytes()
        .await
        .context("Failed to read manifest response")?;
        let (manifest, _) = ReleaseManifest::from_yarc(manifest_bytes.as_ref(), yarc_key)
            .await
            .context("Failed to decode manifest")?;

        ensure!(
            manifest.release_key == release.release_name,
            "Manifest release key mismatch for `{}`: expected `{}`, got `{}`",
            app_full_name,
            release.release_name,
            manifest.release_key
        );
        debug!(
            blob_id = %manifest.yarc_id,
            entry_count = manifest.entries.len(),
            yarc_size = manifest.yarc_size,
            plaintext_size = manifest.plaintext_size,
            "Decoded manifest"
        );

        if destination_dir.exists() {
            send_status(&progress_tx, "Checking existing files...");
            debug!(
                path = %destination_dir.display(),
                "Checking existing download against manifest"
            );
            match manifest
                .verify_directory_ignoring_paths(destination_dir, &LOCAL_DOWNLOAD_METADATA_PATHS)
                .await
            {
                Ok(true) => {
                    info!(
                        path = %destination_dir.display(),
                        "Skipping download because local files already match the latest manifest"
                    );
                    return Ok(RepoDownloadResult { skipped: true });
                }
                Ok(false) => {
                    debug!(
                        path = %destination_dir.display(),
                        "Existing download does not match the latest manifest, continuing with download"
                    );
                }
                Err(error) => {
                    warn!(
                        path = %destination_dir.display(),
                        error = &error as &dyn Error,
                        "Failed to verify existing download, continuing with download"
                    );
                }
            }
        }

        let destination_parent = destination_dir
            .parent()
            .ok_or_else(|| anyhow!("Download destination must have a parent directory"))?;
        fs::create_dir_all(destination_parent)
            .await
            .with_context(|| format!("Failed to create {}", destination_parent.display()))?;

        // Peak space is the staged `.part` container plus the extracted tree:
        // the `.part` is only removed after the verified extraction is swapped
        // into place. Fail before downloading rather than hitting ENOSPC
        // halfway through on shared storage.
        let required_space = manifest
            .yarc_size
            .checked_add(manifest.plaintext_size)
            .ok_or_else(|| anyhow!("Package size overflow while checking free space"))?;
        if let Some(available) = destination_parent_available_space(destination_parent).await {
            ensure!(
                available >= required_space,
                "Not enough free space in {}: {} available, {} required",
                destination_parent.display(),
                humansize::format_size(available, humansize::DECIMAL),
                humansize::format_size(required_space, humansize::DECIMAL),
            );
        }

        let temp_dir = create_temp_dir(destination_parent, app_full_name)?;
        let temp_dir_path = temp_dir.path();
        debug!(path = %temp_dir_path.display(), "Created temporary extraction directory");
        let destination_name = destination_dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("Download destination must have a file name"))?;
        let partial_dir = partial_dir_for(destination_parent, destination_name);
        let partial = resume::PartialDownload::new(&partial_dir, &manifest.yarc_id);
        let blob_url = self.blob_url(&manifest.yarc_id);

        let download_result: Result<()> = async {
            send_status(&progress_tx, "Starting package download...");

            match download_mode {
                DownloadMode::Staged => {
                    debug!(
                        blob_id = %manifest.yarc_id,
                        total_bytes = manifest.yarc_size,
                        partial = %partial.part_path().display(),
                        "Starting staged package download"
                    );
                    send_status(&progress_tx, "Downloading package...");
                    match resume::download_package_staged_resumable(
                        http_client,
                        &blob_url,
                        &partial,
                        manifest.yarc_size,
                        progress_tx.clone(),
                        cancellation_token.clone(),
                    )
                    .await
                    {
                        Ok(()) => {
                            ensure_not_cancelled(&cancellation_token)?;
                            send_status(&progress_tx, "Extracting package...");
                            debug!(
                                path = %partial.part_path().display(),
                                "Starting staged package extraction"
                            );
                            let package_file = fs::File::open(partial.part_path())
                                .await
                                .with_context(|| {
                                    format!("Failed to open {}", partial.part_path().display())
                                })?;
                            YarcReader::new(yarc_key)
                                .extract_to_directory(package_file, &temp_dir_path)
                                .await
                                .context("Failed to extract YARC package")?;
                        }
                        Err(error) => {
                            let chain = format!("{error:#}");
                            if !chain.contains(RANGE_UNSUPPORTED_MARKER) {
                                Err(error).context("Failed to download package")?;
                            }
                            // The server ignored the Range header (answered 200
                            // instead of 206), so the staged/range path can
                            // never work against it. Fall back to one full
                            // streamed download instead of failing the task.
                            warn!(
                                url = %blob_url,
                                "Server ignored the Range header; falling back to a full streamed download"
                            );
                            send_status(
                                &progress_tx,
                                "Server does not support range requests, downloading the full file...",
                            );
                            // The staged attempt left an unused .part behind.
                            let _ = partial.cleanup().await;
                            download_package_streamed_with_retry(
                                http_client,
                                &blob_url,
                                temp_dir_path,
                                yarc_key,
                                manifest.yarc_size,
                                progress_tx.clone(),
                                cancellation_token.clone(),
                            )
                            .await
                            .context("Failed to download package")?;
                        }
                    }
                }
                DownloadMode::Streamed => {
                    download_package_streamed_with_retry(
                        http_client,
                        &blob_url,
                        temp_dir_path,
                        yarc_key,
                        manifest.yarc_size,
                        progress_tx.clone(),
                        cancellation_token.clone(),
                    )
                    .await
                    .context("Failed to download package")?;
                }
            }

            ensure_not_cancelled(&cancellation_token)?;
            debug!("Restoring extracted file metadata from manifest");
            manifest
                .apply_metadata_to_directory(&temp_dir_path)
                .await
                .context("Failed to restore extracted YARC metadata")?;
            send_status(&progress_tx, "Verifying files...");
            debug!("Verifying extracted directory against manifest");
            ensure!(
                manifest
                    .verify_directory(&temp_dir_path)
                    .await
                    .context("Failed to verify extracted YARC package")?,
                "Downloaded package contents did not match the manifest"
            );

            send_status(&progress_tx, "Finalizing download...");
            debug!(
                from = %temp_dir_path.display(),
                to = %destination_dir.display(),
                "Replacing destination directory with verified extraction"
            );
            replace_directory(temp_dir_path, destination_dir).await
        }
        .await;

        // Only clean up on success: `PartialDownload::cleanup` deletes both the
        // `.part` and the resume state, so running it on a failed/cancelled
        // transfer would throw away the partial progress that the next
        // attempt resumes from (and that the free-space guard accounts for).
        if download_result.is_ok() {
            if let Err(error) = partial.cleanup().await {
                warn!(
                    path = %partial.dir().display(),
                    error = %error,
                    "Failed to clean up partial download"
                );
            }
        }
        if temp_dir_path.exists() {
            debug!(path = %temp_dir_path.display(), "Cleaning up temporary directory");
            if let Err(error) = cleanup_temp_dir(temp_dir_path).await {
                warn!(
                    path = %temp_dir_path.display(),
                    error = error.as_ref() as &dyn Error,
                    "Failed to clean up temporary directory"
                );
            } else {
                debug!(path = %temp_dir_path.display(), "Finished temporary cleanup");
            }
        }

        match &download_result {
            Ok(()) => info!(app_full_name, "Completed download"),
            Err(error) if cancellation_token.is_cancelled() => {
                info!(app_full_name, error = error.as_ref() as &dyn Error, "Download cancelled");
            }
            Err(error) => {
                warn!(app_full_name, error = error.as_ref() as &dyn Error, "Download failed");
            }
        }

        download_result.map(|()| RepoDownloadResult { skipped: false })
    }

    pub(super) async fn upload_donation_archive(
        &self,
        _archive_path: &Path,
        _stats_tx: Option<UnboundedSender<TransferStats>>,
        _cancellation_token: CancellationToken,
    ) -> Result<()> {
        bail!("App donations are not supported for the new-repo repository layout")
    }
}

fn cloud_app_from_release(release: &AppRelease) -> Result<CloudApp> {
    let version_code = release
        .version_code
        .trim()
        .parse::<u32>()
        .with_context(|| format!("Invalid version code: {}", release.version_code))?;
    let size = parse_size_mb_to_bytes(&release.megabytes)?;
    let last_updated = format_last_updated(release.last_modified_time)?;
    Ok(CloudApp::new(
        release.app_name.clone(),
        release.release_name.clone(),
        release.package_name.clone(),
        version_code,
        last_updated,
        size,
    ))
}

fn parse_size_mb_to_bytes(size_mb_str: &str) -> Result<u64> {
    let size_mb =
        size_mb_str.parse::<f64>().with_context(|| format!("Invalid size (MB): {size_mb_str}"))?;
    Ok((size_mb * 1000.0 * 1000.0) as u64)
}

fn format_last_updated(last_modified_time: u64) -> Result<String> {
    let timestamp = time::OffsetDateTime::from_unix_timestamp(last_modified_time as i64)
        .with_context(|| format!("Invalid release timestamp: {last_modified_time}"))?;
    Ok(format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        timestamp.year(),
        u8::from(timestamp.month()),
        timestamp.day(),
        timestamp.hour(),
        timestamp.minute()
    ))
}

async fn fetch_yarc_key(
    client: &reqwest::Client,
    url: &str,
    cancellation_token: &CancellationToken,
) -> Result<[u8; 32]> {
    ensure_not_cancelled(cancellation_token)?;
    let response = send_with_cancellation(client.head(url), url, cancellation_token)
        .await
        .with_context(|| format!("Failed to fetch YARC key from {url}"))?;
    let response = response
        .error_for_status()
        .with_context(|| format!("Failed to fetch YARC key from {url}"))?;
    let key_hex = response
        .headers()
        .get(YAAS_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| anyhow!("Worker response is missing `{YAAS_KEY_HEADER}` header"))?;
    parse_yarc_key_hex(key_hex)
}

fn parse_yarc_key_hex(value: &str) -> Result<[u8; 32]> {
    let normalized = value.trim();
    ensure!(normalized.len() == 64, "Invalid YARC key length: expected 64 hex characters");
    let key = const_hex::decode_to_array(normalized).context("Invalid YARC key")?;
    Ok(key)
}

async fn cache_remote_file(
    client: &reqwest::Client,
    url: &str,
    cache_dir: &Path,
    relative_path: &str,
    cancellation_token: &CancellationToken,
) -> Result<PathBuf> {
    let destination = cache_dir.join(relative_path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    debug!(
        url,
        destination = %destination.display(),
        "Updating cached NewRepo file"
    );
    tokio::select! {
        _ = cancellation_token.cancelled() => {
            info!(url, "Cancelled while waiting to update NewRepo cache");
            bail!("Operation cancelled")
        },
        result = http_cache::update_file_cached(client, url, &destination, cache_dir, None) => {
            result.with_context(|| format!("Failed to update cache for {url}"))?;
        }
    }
    Ok(destination)
}

async fn download_package_streamed(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    yarc_key: [u8; 32],
    expected_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let response = send_with_cancellation(client.get(url), url, &cancellation_token)
        .await
        .context("Failed to download package")?;
    let response = response.error_for_status().context("Package request failed")?;
    debug!(
        content_length = response.content_length(),
        expected_bytes, "Received package response headers"
    );

    let total_bytes = response.content_length().unwrap_or(expected_bytes);
    let (writer, reader) = tokio::io::duplex(256 * 1024);
    send_status(&progress_tx, "Downloading package...");
    let stream_task = tokio::spawn(stream_package_to_pipe(
        response,
        writer,
        progress_tx,
        total_bytes,
        cancellation_token,
    ));

    debug!("Starting streamed package extraction");
    let extract_result = YarcReader::new(yarc_key)
        .extract_to_directory(reader, destination)
        .await
        .context("Failed to extract YARC package");
    let stream_result = join_transfer_task(stream_task).await;

    match (extract_result, stream_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(_), Ok(())) => Ok(()),
    }
}

#[derive(Clone, Copy, Debug)]
struct StagedRange {
    index: usize,
    start: u64,
    end: u64,
}

fn staged_download_ranges(total_bytes: u64) -> Vec<StagedRange> {
    let max_parts = total_bytes.div_ceil(STAGED_MIN_PART_SIZE).max(1) as usize;
    let part_count = STAGED_DOWNLOAD_WORKERS.min(max_parts).max(1);
    let part_size = total_bytes.div_ceil(part_count as u64);

    (0..part_count)
        .map(|index| {
            let start = index as u64 * part_size;
            let end = (start + part_size).min(total_bytes) - 1;
            StagedRange { index, start, end }
        })
        .collect()
}

async fn download_package_streamed_with_retry(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    yarc_key: [u8; 32],
    expected_bytes: u64,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let mut delay = RETRY_INITIAL_DELAY;
    let mut attempt = 0_u32;
    loop {
        ensure_not_cancelled(&cancellation_token)?;
        // Streamed extraction writes into `destination`; a previous attempt
        // may have left partial output, so start every attempt clean.
        if destination.exists() {
            fs::remove_dir_all(destination)
                .await
                .with_context(|| format!("Failed to reset {}", destination.display()))?;
        }
        fs::create_dir_all(destination)
            .await
            .with_context(|| format!("Failed to create {}", destination.display()))?;

        attempt += 1;
        match download_package_streamed(
            client,
            url,
            destination,
            yarc_key,
            expected_bytes,
            progress_tx.clone(),
            cancellation_token.clone(),
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                if attempt >= STREAMED_MAX_ATTEMPTS || looks_permanent(&error) {
                    return Err(error);
                }
                warn!(
                    attempt,
                    error = %error,
                    "Streamed download interrupted, retrying"
                );
                send_status(&progress_tx, "Waiting for network (resuming download)");
                tokio::select! {
                    _ = cancellation_token.cancelled() => bail!("Operation cancelled"),
                    _ = tokio_time::sleep(delay) => {}
                }
                delay = (delay * 2).min(RETRY_MAX_DELAY);
            }
        }
    }
}

/// True when the error is worth retrying: network faults and transient HTTP
/// statuses, but not permanent ones such as 404 or a bad manifest.
fn looks_permanent(error: &anyhow::Error) -> bool {
    let mut current: Option<&dyn std::error::Error> = Some(error.as_ref());
    while let Some(item) = current {
        if let Some(reqwest_error) = item.downcast_ref::<reqwest::Error>() {
            if let Some(status) = reqwest_error.status() {
                return !is_retryable_status(status);
            }
        }
        current = item.source();
    }
    false
}

fn validate_content_range(
    headers: &reqwest::header::HeaderMap,
    range: StagedRange,
    total_bytes: u64,
) -> Result<()> {
    let Some(value) = headers.get(reqwest::header::CONTENT_RANGE) else {
        return Ok(());
    };
    let value = value.to_str().context("Content-Range header is not valid UTF-8")?;
    let expected = format!("bytes {}-{}/{}", range.start, range.end, total_bytes);
    ensure!(value == expected, "Content-Range mismatch: expected `{expected}`, got `{value}`");
    Ok(())
}

async fn stream_package_to_pipe(
    response: reqwest::Response,
    mut writer: DuplexStream,
    progress_tx: UnboundedSender<AppDownloadProgress>,
    total_bytes: u64,
    cancellation_token: CancellationToken,
) -> Result<()> {
    let mut downloaded_bytes = 0_u64;
    let started_at = Instant::now();
    let mut last_emit = 0_u128;
    let mut speed_tracker = TransferSpeedTracker::new(SPEED_SAMPLE_WINDOW);
    let mut stream = response.bytes_stream();
    let mut seen_first_chunk = false;

    loop {
        let next_chunk = stream.next();
        tokio::pin!(next_chunk);
        let slow_warning = tokio_time::sleep(SLOW_NETWORK_WARNING_THRESHOLD);
        tokio::pin!(slow_warning);
        let read_deadline = tokio_time::sleep(READ_IDLE_TIMEOUT);
        tokio::pin!(read_deadline);
        let mut warned_slow = false;
        let maybe_chunk = loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => {
                    info!(downloaded_bytes, total_bytes, "Cancelled while streaming YARC package");
                    bail!("Operation cancelled")
                },
                _ = &mut slow_warning, if !warned_slow => {
                    warned_slow = true;
                    warn!(
                        downloaded_bytes,
                        total_bytes,
                        waiting_for = if seen_first_chunk { "YARC chunk" } else { "first YARC byte" },
                        wait_ms = SLOW_NETWORK_WARNING_THRESHOLD.as_millis() as u64,
                        "YARC stream is slow"
                    );
                },
                _ = &mut read_deadline => {
                    // Stalled body: surface as an error so the streamed retry
                    // loop restarts the transfer instead of hanging forever.
                    bail!(
                        "Connection stalled: no data for {}s",
                        READ_IDLE_TIMEOUT.as_secs()
                    );
                },
                chunk = &mut next_chunk => break chunk,
            }
        };
        let Some(chunk) = maybe_chunk else {
            break;
        };
        let chunk = chunk.context("Failed to stream YARC chunk")?;
        if !seen_first_chunk {
            seen_first_chunk = true;
            debug!(first_chunk_bytes = chunk.len(), total_bytes, "Received first YARC bytes");
        }
        tokio::select! {
            _ = cancellation_token.cancelled() => {
                info!(downloaded_bytes, total_bytes, "Cancelled while piping YARC chunk");
                bail!("Operation cancelled")
            },
            result = writer.write_all(&chunk) => {
                result.context("Failed to pipe YARC chunk")?;
            }
        }
        downloaded_bytes += chunk.len() as u64;

        let elapsed_millis = started_at.elapsed().as_millis();
        if elapsed_millis.saturating_sub(last_emit) >= STREAM_PROGRESS_INTERVAL_MILLIS {
            let speed = speed_tracker.record(downloaded_bytes, elapsed_millis);
            let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
                bytes: downloaded_bytes,
                total_bytes: Some(total_bytes),
                speed,
            }));
            last_emit = elapsed_millis;
        }
    }

    let final_speed = speed_tracker.record(downloaded_bytes, started_at.elapsed().as_millis());
    let _ = progress_tx.send(AppDownloadProgress::Transfer(TransferStats {
        bytes: downloaded_bytes,
        total_bytes: Some(total_bytes),
        speed: final_speed,
    }));
    debug!(downloaded_bytes, total_bytes, "Finished streaming YARC package");
    writer.shutdown().await.context("Failed to finalize YARC package stream")?;
    Ok(())
}

pub(crate) async fn send_with_cancellation(
    request: reqwest::RequestBuilder,
    url: &str,
    cancellation_token: &CancellationToken,
) -> Result<reqwest::Response> {
    let response = request.send();
    tokio::pin!(response);
    let slow_warning = tokio_time::sleep(SLOW_NETWORK_WARNING_THRESHOLD);
    tokio::pin!(slow_warning);
    let headers_deadline = tokio_time::sleep(RESPONSE_HEADERS_TIMEOUT);
    tokio::pin!(headers_deadline);
    let mut warned_slow = false;

    loop {
        tokio::select! {
            _ = cancellation_token.cancelled() => {
                info!(url, "Cancelled while waiting for response headers");
                bail!("Operation cancelled")
            },
            _ = &mut slow_warning, if !warned_slow => {
                warned_slow = true;
                warn!(
                    url,
                    wait_ms = SLOW_NETWORK_WARNING_THRESHOLD.as_millis() as u64,
                    "Still waiting for response headers"
                );
            }
            _ = &mut headers_deadline => {
                // Header wait exceeded the deadline: fail as a transient error
                // so callers retry instead of hanging forever.
                warn!(url, timeout_s = RESPONSE_HEADERS_TIMEOUT.as_secs(), "Response headers timed out");
                break Err(anyhow::Error::new(HeadersTimeoutError));
            }
            result = &mut response => break Ok(result?),
        }
    }
}

fn send_status(progress_tx: &UnboundedSender<AppDownloadProgress>, status: impl Into<String>) {
    let _ = progress_tx.send(AppDownloadProgress::Status(status.into()));
}

async fn join_transfer_task(task: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    task.await.context("Transfer task failed to join")?
}

fn ensure_not_cancelled(cancellation_token: &CancellationToken) -> Result<()> {
    ensure!(!cancellation_token.is_cancelled(), "Operation cancelled");
    Ok(())
}

fn create_temp_dir(destination_parent: &Path, app_full_name: &str) -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix(&format!(".{}.newrepo-", sanitize_filename::sanitize(app_full_name)))
        .tempdir_in(destination_parent)
        .with_context(|| {
            format!("Failed to create temporary directory in {}", destination_parent.display())
        })
}

/// Best-effort free-space check for the download destination. Uses `df`
/// (POSIX output: 512-byte blocks) so it works on Android device paths and
/// host paths alike without pulling in a new crate dependency. Returns `None`
/// when the filesystem cannot be queried; the guard never blocks a download
/// on a platform where the check is unavailable.
async fn destination_parent_available_space(path: &Path) -> Option<u64> {
    // `std::process` (blocking) runs on the blocking pool; tokio's `process`
    // feature is not enabled in this crate.
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("df")
            .arg("-Pk")
            .arg(&path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8(output.stdout).ok()?;
        let line = stdout.lines().nth(1)?;
        let available_kib: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
        available_kib.checked_mul(1024)
    })
    .await
    .ok()
    .flatten()
}

/// Swaps `temp_dir` into `destination_dir`, preferring a single rename and
/// falling back to an entry-by-entry copy when rename is unavailable (FUSE /
/// shared storage can refuse directory renames with EBUSY/EPERM/EXDEV).
async fn rename_or_copy(temp_dir: &Path, destination_dir: &Path) -> Result<()> {
    if fs::rename(temp_dir, destination_dir).await.is_ok() {
        return Ok(());
    }
    if destination_dir.exists() {
        remove_existing_path(destination_dir).await?;
    }
    copy_directory_recursive(temp_dir, destination_dir)
        .await
        .with_context(|| {
            format!(
                "Failed to copy {} to {}",
                temp_dir.display(),
                destination_dir.display()
            )
        })?;
    fs::remove_dir_all(temp_dir).await.with_context(|| {
        format!("Failed to remove {} after copy", temp_dir.display())
    })?;
    Ok(())
}

async fn copy_directory_recursive(source_dir: &Path, destination_dir: &Path) -> Result<()> {
    fs::create_dir_all(destination_dir)
        .await
        .with_context(|| format!("Failed to create {}", destination_dir.display()))?;
    let mut dir = fs::read_dir(source_dir)
        .await
        .with_context(|| format!("Failed to read {}", source_dir.display()))?;
    while let Some(entry) = dir.next_entry().await? {
        let source_path = entry.path();
        let destination_path = destination_dir.join(entry.file_name());
        let file_type = entry.file_type().await?;
        if file_type.is_dir() {
            Box::pin(copy_directory_recursive(&source_path, &destination_path)).await?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&source_path).await?;
                let _ = fs::remove_file(&destination_path).await;
                tokio::fs::symlink(target, &destination_path).await.with_context(|| {
                    format!(
                        "Failed to create symlink {}",
                        destination_path.display()
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&source_path, &destination_path).await.with_context(|| {
                    format!(
                        "Failed to copy {} to {}",
                        source_path.display(),
                        destination_path.display()
                    )
                })?;
            }
        } else {
            fs::copy(&source_path, &destination_path)
                .await
                .with_context(|| {
                    format!(
                        "Failed to copy {} to {}",
                        source_path.display(),
                        destination_path.display()
                    )
                })?;
        }
    }
    Ok(())
}

async fn replace_directory(temp_dir: &Path, destination_dir: &Path) -> Result<()> {
    if destination_dir.exists() {
        // Move the old tree aside in one rename instead of deleting it in place
        // first. On Android shared storage, remove_dir_all can fail with
        // EBUSY/EPERM when an APK from the old tree is still open in the system
        // package installer; that aborted the swap *after* a successful
        // download+extract, so the task restarted the whole transfer.
        let parent = destination_dir.parent().unwrap_or_else(|| Path::new("."));
        let file_name = destination_dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download");
        let aside = parent.join(format!(".{file_name}.old-{}", std::process::id()));
        let _ = fs::remove_dir_all(&aside).await;
        match fs::rename(destination_dir, &aside).await {
            Ok(()) => {
                if let Err(error) = rename_or_copy(temp_dir, destination_dir).await {
                    let _ = fs::rename(&aside, destination_dir).await;
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to replace {} with {}",
                            destination_dir.display(),
                            temp_dir.display()
                        )
                    });
                }
                // Old handles (open APK installer) may delay deletion; the new
                // tree is already in place, so this is best-effort.
                if let Err(error) = fs::remove_dir_all(&aside).await {
                    warn!(
                        path = %aside.display(),
                        error = %error,
                        "Could not delete replaced download tree; it can be removed manually"
                    );
                }
                return Ok(());
            }
            Err(_) => {
                // Rename-aside unavailable (cross-filesystem): delete + rename.
                remove_existing_path(destination_dir).await?;
            }
        }
    }

    rename_or_copy(temp_dir, destination_dir).await.with_context(|| {
        format!(
            "Failed to replace {} with {}",
            destination_dir.display(),
            temp_dir.display()
        )
    })?;
    Ok(())
}

async fn cleanup_temp_dir(temp_dir: &Path) -> Result<()> {
    if temp_dir.exists() {
        fs::remove_dir_all(temp_dir)
            .await
            .with_context(|| format!("Failed to remove {}", temp_dir.display()))?;
    }
    Ok(())
}

async fn remove_existing_path(path: &Path) -> Result<()> {
    let metadata =
        fs::metadata(path).await.with_context(|| format!("Failed to read {}", path.display()))?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
            .await
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    } else {
        fs::remove_file(path)
            .await
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod pipeline_test;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release() -> AppRelease {
        AppRelease {
            app_name: "Sample App".to_string(),
            release_name: "Sample Release".to_string(),
            package_name: "mr.com.example.sample".to_string(),
            version_code: "123".to_string(),
            megabytes: "321.5".to_string(),
            apk_name: "sample.apk".to_string(),
            apk_size: 123_456,
            last_modified_time: 1_700_000_000,
            manifest_hash: "a".repeat(64),
        }
    }

    #[tokio::test]
    async fn failed_catalog_refresh_retains_key_and_release_index() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(
                ResponseTemplate::new(200).insert_header("x-yaas-key", const_hex::encode([8; 32])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("invalid catalog"))
            .mount(&server)
            .await;
        let repo = NewRepo::new(server.uri());
        let release = sample_release();
        repo.update_index(std::slice::from_ref(&release), [7; 32]).await;
        let dir = tempfile::tempdir().unwrap();
        assert!(
            repo.load_app_list(dir.path(), &reqwest::Client::new(), CancellationToken::new())
                .await
                .is_err()
        );
        assert_eq!(repo.current_key().await, Some([7; 32]));
        assert_eq!(
            repo.release_for_download(&release.release_name).await,
            Some((release, [7; 32]))
        );
    }

    #[test]
    fn maps_app_release_to_cloud_app() {
        let app = cloud_app_from_release(&sample_release()).expect("map release");
        assert_eq!(app.app_name, "Sample App");
        assert_eq!(app.full_name, "Sample Release");
        assert_eq!(app.package_name, "mr.com.example.sample");
        assert_eq!(app.true_package_name, "com.example.sample");
        assert_eq!(app.version_code, 123);
        assert_eq!(app.last_updated, "2023-11-14 22:13 UTC");
        assert_eq!(app.size, 321_500_000);
    }

    #[test]
    fn staged_ranges_use_single_part_below_min_size() {
        let ranges = staged_download_ranges(STAGED_MIN_PART_SIZE - 1);

        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, STAGED_MIN_PART_SIZE - 2);
    }

    #[test]
    fn staged_ranges_cap_part_count_to_workers() {
        let total_bytes = STAGED_MIN_PART_SIZE * 10;
        let ranges = staged_download_ranges(total_bytes);

        assert_eq!(ranges.len(), STAGED_DOWNLOAD_WORKERS);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges.last().expect("last range").end, total_bytes - 1);
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
    }
}
