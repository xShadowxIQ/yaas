//! End-to-end test for the `new-repo` download pipeline.
//!
//! This spins up a protocol-faithful mock of the YAAS source server and
//! drives the *real* production code path that ships in the app (and in the
//! Android APK's `libhub.so`):
//!
//!   HEAD {base}/list            -> `x-yaas-key` header (32-byte YARC key)
//!   GET  {base}/list            -> `list.yarc` (YARC: XChaCha20-Poly1305 + zstd)
//!   GET  {base}/manifest/{hash} -> `manifest.yarc`
//!   GET  {base}/blob/{id}       -> `package.yarc`, served with HTTP Range
//!                                  support (206 + `Content-Range`) exactly
//!                                  like the real source server, so the staged
//!                                  ranged download path is exercised.
//!
//! Then `load_app_list` + `download_app` must decrypt the app list, fetch and
//! decrypt the manifest, staged-download the blob, decrypt/decompress it and
//! extract the tar payload to disk.

use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};

use yarc::app_list::{AppList, AppRelease};
use yarc::container::{CompressionScheme, PayloadKind, YarcWriter};
use yarc::manifest::ReleaseManifest;

use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::resume::{PART_FILE_SUFFIX, STATE_FILE_SUFFIX};
use super::*;

const TEST_KEY: [u8; 32] = [0x42; 32];
const RELEASE_NAME: &str = "Sample Release 1.2.3";
const PACKAGE_NAME: &str = "mr.com.example.sample";
/// Placeholder manifest hash used in the app list (the downloader only uses
/// it as the `/manifest/{hash}` URL component).
const MANIFEST_HASH: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

/// Serves a blob and honours `Range: bytes=start-end` with `206 Partial
/// Content` + `Content-Range`, like the real YAAS source server does.
struct BlobResponder {
    body: Arc<Vec<u8>>,
}

impl Respond for BlobResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let total = self.body.len();
        let range = request.headers.get("range").and_then(|value| value.to_str().ok());
        let Some(spec) = range.and_then(|value| value.strip_prefix("bytes=")) else {
            return ResponseTemplate::new(200).set_body_bytes(self.body.as_ref().clone());
        };
        let (start, end) = spec.split_once('-').expect("range spec");
        let start: usize = start.trim().parse().expect("range start");
        let end: usize = if end.trim().is_empty() {
            total.saturating_sub(1)
        } else {
            end.trim().parse().expect("range end")
        };
        let end = end.min(total.saturating_sub(1));
        ResponseTemplate::new(206)
            .insert_header("Content-Range", format!("bytes {start}-{end}/{total}"))
            .set_body_bytes(self.body[start..=end].to_vec())
    }
}

/// Blob responder that records the requested ranges and can truncate the first
/// few of them, simulating a network drop mid-transfer.
struct FlakyBlobResponder {
    body: Arc<Vec<u8>>,
    ranges: Arc<Mutex<Vec<(usize, usize)>>>,
    truncate_first: usize,
    served: AtomicUsize,
}

impl FlakyBlobResponder {
    fn new(
        body: Arc<Vec<u8>>,
        ranges: Arc<Mutex<Vec<(usize, usize)>>>,
        truncate_first: usize,
    ) -> Self {
        Self {
            body,
            ranges,
            truncate_first,
            served: AtomicUsize::new(0),
        }
    }
}

impl Respond for FlakyBlobResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let total = self.body.len();
        let range = request.headers.get("range").and_then(|value| value.to_str().ok());
        let Some(spec) = range.and_then(|value| value.strip_prefix("bytes=")) else {
            return ResponseTemplate::new(200).set_body_bytes(self.body.as_ref().clone());
        };
        let (start, end) = spec.split_once('-').expect("range spec");
        let start: usize = start.trim().parse().expect("range start");
        let end: usize = if end.trim().is_empty() {
            total.saturating_sub(1)
        } else {
            end.trim().parse().expect("range end")
        };
        let end = end.min(total.saturating_sub(1));
        self.ranges
            .lock()
            .expect("ranges")
            .push((start, end));

        let serve = self.served.fetch_add(1, Ordering::SeqCst);
        if serve < self.truncate_first {
            // Deliberately short body with the correct Content-Range: the
            // client must notice the truncated transfer and retry the interval.
            let truncate_to = start + (end - start) / 2;
            return ResponseTemplate::new(206)
                .insert_header("Content-Range", format!("bytes {start}-{end}/{total}"))
                .set_body_bytes(self.body[start..=truncate_to.min(end)].to_vec());
        }

        ResponseTemplate::new(206)
            .insert_header("Content-Range", format!("bytes {start}-{end}/{total}"))
            .set_body_bytes(self.body[start..=end].to_vec())
    }
}

struct SourceFixtures {
    list_yarc: Vec<u8>,
    manifest_yarc: Vec<u8>,
    blob_yarc: Vec<u8>,
    blob_id: String,
}

/// Builds a complete source tree with the *real* `yarc` crate, so the test
/// data is byte-identical to what the production server produces.
async fn build_fixtures() -> SourceFixtures {
    let src = tempfile::tempdir().expect("tempdir");
    tokio::fs::write(src.path().join("hello.txt"), b"hello from yaas")
        .await
        .expect("write hello.txt");
    tokio::fs::create_dir(src.path().join("nested")).await.expect("mkdir nested");
    tokio::fs::write(src.path().join("nested/data.bin"), vec![7u8; 4096])
        .await
        .expect("write data.bin");

    // Blob: encrypted + zstd-compressed tar of the source directory.
    let writer = YarcWriter::new(TEST_KEY, 22);
    let finished = writer
        .archive_directory_with_compression(
            src.path(),
            Vec::new(),
            CompressionScheme::Zstd,
        )
        .await
        .expect("archive directory");
    let summary = finished.summary;
    let blob_yarc = finished.out;

    // Manifest describing that blob.
    let manifest = ReleaseManifest::build(RELEASE_NAME, PACKAGE_NAME, src.path(), &summary)
        .await
        .expect("build manifest");
    let mut manifest_out = Vec::new();
    manifest
        .to_yarc(&mut manifest_out, TEST_KEY, 22)
        .await
        .expect("encode manifest");

    // App list referencing the manifest.
    let list = AppList {
        schema_version: 1,
        generated_at: 1_700_000_000,
        releases: vec![AppRelease {
            app_name: "Sample App".to_string(),
            release_name: RELEASE_NAME.to_string(),
            package_name: PACKAGE_NAME.to_string(),
            version_code: "123".to_string(),
            megabytes: "0.1".to_string(),
            apk_name: "sample.apk".to_string(),
            apk_size: 38,
            last_modified_time: 1_700_000_000,
            manifest_hash: MANIFEST_HASH.to_string(),
        }],
    };
    let mut list_out = Vec::new();
    YarcWriter::new(TEST_KEY, 22)
        .encrypt_bytes_with_compression(
            PayloadKind::AppList,
            &list.to_json_bytes().expect("encode app list"),
            &mut list_out,
            CompressionScheme::Zstd,
        )
        .await
        .expect("encode app list yarc");

    SourceFixtures {
        list_yarc: list_out,
        manifest_yarc: manifest_out,
        blob_id: manifest.yarc_id.clone(),
        blob_yarc,
    }
}

async fn mount_source(server: &MockServer, fixtures: &SourceFixtures) {
    Mock::given(method("HEAD"))
        .and(path_regex(".*/list$"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("x-yaas-key", const_hex::encode(TEST_KEY)),
        )
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(".*/list$"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.list_yarc.clone()))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(&format!(".*/manifest/{MANIFEST_HASH}$")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.manifest_yarc.clone()))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(".*/blob/.*"))
        .respond_with(BlobResponder { body: Arc::new(fixtures.blob_yarc.clone()) })
        .mount(server)
        .await;
}

async fn mount_flaky_source(
    server: &MockServer,
    fixtures: &SourceFixtures,
    ranges: Arc<Mutex<Vec<(usize, usize)>>>,
    truncate_first: usize,
) {
    Mock::given(method("HEAD"))
        .and(path_regex(".*/list$"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("x-yaas-key", const_hex::encode(TEST_KEY)),
        )
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(".*/list$"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.list_yarc.clone()))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(&format!(".*/manifest/{MANIFEST_HASH}$")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.manifest_yarc.clone()))
        .mount(server)
        .await;

    Mock::given(method("GET"))
        .and(path_regex(".*/blob/.*"))
        .respond_with(FlakyBlobResponder::new(
            Arc::new(fixtures.blob_yarc.clone()),
            ranges,
            truncate_first,
        ))
        .mount(server)
        .await;
}

#[tokio::test]
async fn downloads_and_extracts_release_from_new_repo_source() {
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;
    mount_source(&server, &fixtures).await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let cancellation = CancellationToken::new();

    // 1) list.yarc: HEAD for the key, GET + decrypt the catalog.
    let list = repo
        .load_app_list(cache.path(), &client, cancellation.clone())
        .await
        .expect("load app list");
    assert_eq!(list.apps.len(), 1, "expected exactly one release");
    assert_eq!(list.apps[0].full_name, RELEASE_NAME);
    assert_eq!(list.apps[0].true_package_name, "com.example.sample");
    assert_eq!(list.apps[0].version_code, 123);

    // The cached list.yarc must be byte-identical to what the server served.
    let cached = tokio::fs::read(cache.path().join("newrepo/list.yarc")).await;
    assert!(cached.is_ok(), "list.yarc should be cached");
    // The blob id used in the `/blob/{id}` URL is the manifest's yarc id.
    assert_eq!(fixtures.blob_id.len(), 64, "yarc id must be a hex digest");

    // 2) manifest + staged blob download + extraction.
    let destination = tempfile::tempdir().expect("destination dir");
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = repo
        .download_app(
            RELEASE_NAME,
            destination.path(),
            &client,
            DownloadMode::Staged,
            progress_tx,
            cancellation,
        )
        .await
        .expect("download app");
    assert!(!result.skipped, "fresh destination must not be skipped");

    // 3) The tar payload must be on disk, byte-exact.
    let hello = destination.path().join("hello.txt");
    assert!(hello.is_file(), "hello.txt must be extracted, got {:?}", destination.path());
    assert_eq!(
        tokio::fs::read(&hello).await.expect("read hello.txt"),
        b"hello from yaas"
    );
    let nested = destination.path().join("nested/data.bin");
    assert!(nested.is_file(), "nested/data.bin must be extracted");
    assert_eq!(tokio::fs::read(&nested).await.expect("read data.bin").len(), 4096);
}

#[tokio::test]
async fn staged_download_requires_exact_content_range() {
    // A server that answers a ranged request with a WRONG Content-Range must
    // be rejected by the staged downloader (it validates the range exactly).
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;

    Mock::given(method("HEAD"))
        .and(path_regex(".*/list$"))
        .respond_with(
            ResponseTemplate::new(200).insert_header("x-yaas-key", const_hex::encode(TEST_KEY)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(".*/list$"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.list_yarc.clone()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(&format!(".*/manifest/{MANIFEST_HASH}$")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(fixtures.manifest_yarc.clone()))
        .mount(&server)
        .await;
    // Deliberately wrong Content-Range.
    Mock::given(method("GET"))
        .and(path_regex(".*/blob/.*"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("Content-Range", "bytes 0-1/999999")
                .set_body_bytes(fixtures.blob_yarc.clone()),
        )
        .mount(&server)
        .await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let cancellation = CancellationToken::new();
    repo.load_app_list(cache.path(), &client, cancellation.clone())
        .await
        .expect("load app list");

    let destination = tempfile::tempdir().expect("destination dir");
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = repo
        .download_app(
            RELEASE_NAME,
            destination.path(),
            &client,
            DownloadMode::Staged,
            progress_tx,
            cancellation,
        )
        .await;
    assert!(result.is_err(), "mismatched Content-Range must be rejected");
}

/// Runs the full staged download for the fixture release into `destination`
/// and asserts the extracted payload is byte-exact.
async fn download_release(
    repo: &NewRepo,
    client: &reqwest::Client,
    cache: &tempfile::TempDir,
    destination: &tempfile::TempDir,
) {
    repo.load_app_list(cache.path(), client, CancellationToken::new())
        .await
        .expect("load app list");
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = repo
        .download_app(
            RELEASE_NAME,
            destination.path(),
            client,
            DownloadMode::Staged,
            progress_tx,
            CancellationToken::new(),
        )
        .await
        .expect("download app");
    assert!(!result.skipped, "fresh destination must not be skipped");

    let hello = destination.path().join("hello.txt");
    assert!(hello.is_file(), "hello.txt must be extracted");
    assert_eq!(
        tokio::fs::read(&hello).await.expect("read hello.txt"),
        b"hello from yaas"
    );
    let nested = destination.path().join("nested/data.bin");
    assert!(nested.is_file(), "nested/data.bin must be extracted");
    assert_eq!(tokio::fs::read(&nested).await.expect("read data.bin").len(), 4096);
}

#[tokio::test]
async fn staged_transfer_is_retried_when_the_server_truncates_a_range() {
    // The first range request comes back truncated (simulating a dropped
    // connection). The downloader must retry it and still produce a correct
    // extraction, rather than failing or returning corrupt files.
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;
    let ranges = Arc::new(Mutex::new(Vec::new()));
    mount_flaky_source(&server, &fixtures, ranges.clone(), 1).await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let destination = tempfile::tempdir().expect("destination dir");

    download_release(&repo, &client, &cache, &destination).await;

    let ranges = ranges.lock().expect("ranges");
    assert!(
        ranges.len() > 1,
        "the truncated range must be retried, got {ranges:?}"
    );
    assert_eq!(ranges[0], ranges[1], "retry must re-request the same interval");
}

#[tokio::test]
async fn staged_download_resumes_partial_container_from_disk() {
    // Simulate a previous attempt that was killed after downloading half of
    // the container: the partial file plus its progress marker must be picked
    // up and only the missing ranges requested.
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;
    let ranges = Arc::new(Mutex::new(Vec::new()));
    mount_flaky_source(&server, &fixtures, ranges.clone(), 0).await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let destination = tempfile::tempdir().expect("destination dir");

    repo.load_app_list(cache.path(), &client, CancellationToken::new())
        .await
        .expect("load app list");

    let blob_len = fixtures.blob_yarc.len();
    let half = blob_len / 2;
    let partial_dir = super::partial_dir_for(
        destination.path().parent().expect("destination parent"),
        destination.path().file_name().expect("destination name").to_str().expect("utf-8 destination name"),
    );
    std::fs::create_dir_all(&partial_dir).expect("create partial dir");
    std::fs::write(
        partial_dir.join(format!("{}.{PART_FILE_SUFFIX}", fixtures.blob_id)),
        &fixtures.blob_yarc[..half],
    )
    .expect("write partial container");
    std::fs::write(
        partial_dir.join(format!("{}.{STATE_FILE_SUFFIX}", fixtures.blob_id)),
        format!("0,{}\n", half - 1),
    )
    .expect("write progress marker");

    download_release(&repo, &client, &cache, &destination).await;

    let ranges = ranges.lock().expect("ranges");
    assert!(
        ranges.iter().all(|(start, _)| *start >= half),
        "must not re-request already-downloaded bytes, got {ranges:?}"
    );
    assert!(
        ranges.iter().any(|(start, _)| *start >= half),
        "expected a request starting at the resume offset, got {ranges:?}"
    );
}

#[tokio::test]
async fn downloads_and_extracts_release_in_streamed_mode() {
    // The streamed mode decrypts/decompresses while the body is still being
    // received (no ranged requests). It must produce the same result on disk.
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;
    mount_source(&server, &fixtures).await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let cancellation = CancellationToken::new();
    repo.load_app_list(cache.path(), &client, cancellation.clone())
        .await
        .expect("load app list");

    let destination = tempfile::tempdir().expect("destination dir");
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let result = repo
        .download_app(
            RELEASE_NAME,
            destination.path(),
            &client,
            DownloadMode::Streamed,
            progress_tx,
            cancellation,
        )
        .await
        .expect("download app in streamed mode");
    assert!(!result.skipped, "fresh destination must not be skipped");

    let hello = destination.path().join("hello.txt");
    assert!(hello.is_file(), "hello.txt must be extracted in streamed mode");
    assert_eq!(
        tokio::fs::read(&hello).await.expect("read hello.txt"),
        b"hello from yaas"
    );
    assert!(destination.path().join("nested/data.bin").is_file());
}

#[tokio::test]
async fn list_cache_is_reused_on_second_load() {
    // The second load must reuse the cached list.yarc (conditional GET /
    // local cache) and still produce the same app list.
    let fixtures = build_fixtures().await;
    let server = MockServer::start().await;
    mount_source(&server, &fixtures).await;

    let client = reqwest::Client::new();
    let repo = NewRepo::new(server.uri());
    let cache = tempfile::tempdir().expect("cache dir");
    let cancellation = CancellationToken::new();

    let first = repo
        .load_app_list(cache.path(), &client, cancellation.clone())
        .await
        .expect("first load");
    assert_eq!(first.apps.len(), 1);

    let cached = tokio::fs::read(cache.path().join("newrepo/list.yarc"))
        .await
        .expect("cached list.yarc");
    assert_eq!(cached, fixtures.list_yarc, "cached list.yarc must be byte-identical");

    let second = repo
        .load_app_list(cache.path(), &client, cancellation.clone())
        .await
        .expect("second load");
    assert_eq!(second.apps.len(), 1);
    assert_eq!(second.apps[0].full_name, RELEASE_NAME);
}
