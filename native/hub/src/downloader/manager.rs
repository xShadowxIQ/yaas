use std::sync::Arc;

use anyhow::{Result, anyhow};
use tokio::sync::{RwLock, broadcast};
use tracing::{debug, instrument};

use crate::downloader::DownloaderSession;

/// `(full_name, true_package_name)` pairs for downloads that were interrupted by
/// process death and can be resumed from their staged partial.
pub(crate) type ResumeCandidates = Vec<(String, String)>;

pub(crate) struct DownloaderManager {
    current: RwLock<Option<Arc<DownloaderSession>>>,
    /// Emits the interrupted-download list after a launch-time catalog load so
    /// `TaskManager` can re-enqueue them as regular download tasks (which is
    /// what drives Dart `TaskState` and the foreground service).
    resume_tx: broadcast::Sender<ResumeCandidates>,
}

impl DownloaderManager {
    pub(crate) fn new() -> Arc<Self> {
        let (resume_tx, _) = broadcast::channel(8);
        Arc::new(Self { current: RwLock::new(None), resume_tx })
    }

    pub(crate) fn subscribe_resume_candidates(&self) -> broadcast::Receiver<ResumeCandidates> {
        self.resume_tx.subscribe()
    }

    /// Sender handed to a new `DownloaderSession` so its catalog load can
    /// announce interrupted downloads.
    pub(crate) fn resume_candidate_sender(&self) -> broadcast::Sender<ResumeCandidates> {
        self.resume_tx.clone()
    }

    pub(crate) async fn get(&self) -> Option<Arc<DownloaderSession>> {
        self.current.read().await.as_ref().cloned()
    }

    pub(crate) async fn require(&self) -> Result<Arc<DownloaderSession>> {
        self.get().await.ok_or_else(|| {
            anyhow!("Downloader is not configured. Install configuration file to initialize.")
        })
    }

    #[instrument(level = "debug", skip(self, session))]
    pub(crate) async fn set(&self, session: Option<Arc<DownloaderSession>>) {
        match &session {
            Some(_) => debug!("Setting downloader session"),
            None => debug!("Removing downloader session"),
        }
        let mut guard = self.current.write().await;
        let old = std::mem::replace(&mut *guard, session);
        drop(guard);

        if let Some(session) = old {
            session.stop().await;
        }
    }
}
