//! File Watcher & Incremental Indexing System
//!
//! This module provides real-time file monitoring and incremental updates
//! to the SQLite database and Tantivy search index.
//!
//! # Architecture
//!
//! The watcher uses a 2-phase processing model:
//! 1. **File System Events** -> Notify-rs detects changes and queues them
//! 2. **Background Processing** -> Async task processes queue every second
//!
//! This separation prevents blocking on file I/O or database operations.

pub(crate) mod dispatch;
pub mod events;
pub mod filtering; // Public for tests
pub mod handlers; // Public for tests
pub mod observability; // INFO-level event observability helpers
pub(crate) mod queue;
mod runtime;
pub mod types;

pub(crate) use dispatch::dispatch_file_event;

use anyhow::{Context, Result};
use ignore::gitignore::Gitignore;
use notify::Watcher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex as TokioMutex, mpsc};
use tracing::{debug, error, info, warn};

use crate::workspace::mutation_gate::Registry as MutationGateRegistry;
use julie_core::indexing_state::SharedIndexingRuntime;
use julie_index::checkout_store::CheckoutStore;

const FALLBACK_RESCAN_INTERVAL: Duration = Duration::from_secs(30);
#[cfg(test)]
const TEST_FALLBACK_RESCAN_INTERVAL: Duration = Duration::from_secs(1);

pub use types::{FileChangeEvent, FileChangeType, IndexingStats};

/// Shared embedding provider that can be updated after construction.
/// The workspace and watcher hold clones of the same Arc, so when
/// `initialize_embedding_provider()` writes a new provider, the watcher's
/// background tasks see it on their next read-lock.
pub(crate) type SharedEmbeddingProvider =
    Arc<std::sync::RwLock<Option<Arc<dyn julie_pipeline::embeddings::EmbeddingProvider>>>>;

pub(crate) async fn run_guarded_task_step<F>(task_name: &'static str, step: F) -> bool
where
    F: Future<Output = ()> + Send + 'static,
{
    match tokio::spawn(step).await {
        Ok(()) => true,
        Err(err) => {
            if err.is_panic() {
                error!(task = task_name, error = %err, "Watcher background step panicked");
            } else {
                warn!(task = task_name, error = %err, "Watcher background step stopped");
            }
            false
        }
    }
}

/// Manages incremental indexing with real-time file watching
pub struct IncrementalIndexer {
    watcher: Option<notify::RecommendedWatcher>,
    store: Arc<CheckoutStore>,

    /// Embedding provider for incremental semantic updates.
    /// Shared with the workspace via Arc<RwLock<...>> so lazy initialization
    /// (which happens on first search) propagates to the watcher.
    embedding_provider: SharedEmbeddingProvider,

    /// Language configs for embedding text generation (extra kinds per language).
    lang_configs: Arc<julie_index::search::language_config::LanguageConfigs>,

    // Processing queues
    pub index_queue: Arc<TokioMutex<VecDeque<FileChangeEvent>>>,

    // Event deduplication: Track recently processed files to avoid duplicate processing
    // Key: file path, Value: last processed timestamp
    last_processed: Arc<TokioMutex<HashMap<PathBuf, SystemTime>>>,

    // File filters
    supported_extensions: HashSet<String>,
    gitignore: Gitignore,

    // Configuration
    workspace_root: PathBuf,

    /// Stable identifier for this workspace, used as the mutation-gate key.
    /// Computed once at construction from `workspace_root` via `generate_workspace_id`.
    workspace_id: String,

    /// Shared flag checked by spawned tasks — when set to true, tasks exit their loops.
    cancel_flag: Arc<AtomicBool>,

    /// Set to true when the event queue overflows (>1000 events).
    /// The queue processor and external callers check this to trigger a full rescan.
    pub needs_rescan: Arc<AtomicBool>,
    reconciliation_fallback: Arc<AtomicBool>,

    /// Relative paths of files whose SQLite update succeeded but Tantivy update
    /// failed. Retried at the start of each queue-processor tick (Fix B-b).
    tantivy_dirty: Arc<StdMutex<std::collections::HashSet<String>>>,

    /// Shared indexing runtime snapshot for health and dashboard reporting.
    indexing_runtime: SharedIndexingRuntime,
    mutation_gate_registry: Arc<MutationGateRegistry>,
    #[cfg(test)]
    rescan_read_failures: Arc<StdMutex<HashSet<String>>>,
    #[cfg(test)]
    fail_native_watch_for_test: bool,
    #[cfg(test)]
    skip_native_registration_for_test: bool,
    #[cfg(test)]
    fallback_rescan_interval_for_test: Option<std::time::Duration>,
    #[cfg(test)]
    event_sender_for_test: Option<mpsc::UnboundedSender<notify::Result<notify::Event>>>,
    #[cfg(test)]
    event_task_gate_for_test: Option<Arc<EventTaskGateForTest>>,
    rescan_failed_at: Arc<StdMutex<Option<std::time::Instant>>>,

    /// Join handles for the event detector and queue processor tasks.
    /// Stored so stop() can join them for a clean, non-aborting shutdown (Fix D).
    event_task: Option<tokio::task::JoinHandle<()>>,
    queue_task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
struct EventTaskGateForTest {
    entered: tokio::sync::Notify,
    resume: Arc<tokio::sync::Semaphore>,
}

impl IncrementalIndexer {
    /// Create a new incremental indexer for the given workspace
    pub fn new(
        workspace_root: PathBuf,
        store: Arc<CheckoutStore>,
        embedding_provider: SharedEmbeddingProvider,
        indexing_runtime: SharedIndexingRuntime,
    ) -> Result<Self> {
        Self::new_with_mutation_gate_registry(
            workspace_root,
            store,
            embedding_provider,
            indexing_runtime,
            Arc::clone(MutationGateRegistry::global()),
        )
    }

    pub fn new_with_mutation_gate_registry(
        workspace_root: PathBuf,
        store: Arc<CheckoutStore>,
        embedding_provider: SharedEmbeddingProvider,
        indexing_runtime: SharedIndexingRuntime,
        mutation_gate_registry: Arc<MutationGateRegistry>,
    ) -> Result<Self> {
        let supported_extensions = filtering::build_supported_extensions();
        let gitignore = filtering::build_gitignore_matcher(&workspace_root)?;
        let lang_configs =
            Arc::new(julie_index::search::language_config::LanguageConfigs::load_embedded());

        // Derive a stable workspace_id for use as the mutation-gate key.
        // Falls back to the raw path string so construction never fails.
        let workspace_id = workspace_root
            .to_str()
            .and_then(|p| crate::workspace::registry::generate_workspace_id(p).ok())
            .unwrap_or_else(|| workspace_root.to_string_lossy().into_owned());

        Ok(Self {
            watcher: None,
            store,
            embedding_provider,
            lang_configs,
            index_queue: Arc::new(TokioMutex::new(VecDeque::new())),
            last_processed: Arc::new(TokioMutex::new(HashMap::new())),
            supported_extensions,
            gitignore,
            workspace_id,
            workspace_root,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            needs_rescan: Arc::new(AtomicBool::new(false)),
            reconciliation_fallback: Arc::new(AtomicBool::new(false)),
            tantivy_dirty: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            indexing_runtime,
            mutation_gate_registry,
            #[cfg(test)]
            rescan_read_failures: Arc::new(StdMutex::new(HashSet::new())),
            #[cfg(test)]
            fail_native_watch_for_test: false,
            #[cfg(test)]
            skip_native_registration_for_test: false,
            #[cfg(test)]
            fallback_rescan_interval_for_test: None,
            #[cfg(test)]
            event_sender_for_test: None,
            #[cfg(test)]
            event_task_gate_for_test: None,
            rescan_failed_at: Arc::new(StdMutex::new(None)),
            event_task: None,
            queue_task: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn fail_next_file_read_for_test(&self, path: &str) {
        self.rescan_read_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(path.to_string());
    }

    #[cfg(test)]
    pub(crate) fn fail_native_watch_with_limit_for_test(&mut self, fallback_interval: Duration) {
        self.fail_native_watch_for_test = true;
        self.fallback_rescan_interval_for_test = Some(fallback_interval);
    }

    #[cfg(test)]
    pub(crate) fn skip_native_registration_for_test(&mut self, fallback_interval: Duration) {
        self.skip_native_registration_for_test = true;
        self.fallback_rescan_interval_for_test = Some(fallback_interval);
    }

    #[cfg(test)]
    pub(crate) fn pause_event_task_for_test(&mut self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(EventTaskGateForTest {
            entered: tokio::sync::Notify::new(),
            resume: Arc::new(tokio::sync::Semaphore::new(0)),
        });
        let resume = Arc::clone(&gate.resume);
        self.event_task_gate_for_test = Some(gate);
        resume
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_paused_event_for_test(&self) {
        let gate = self
            .event_task_gate_for_test
            .as_ref()
            .expect("event task test gate");
        gate.entered.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn send_event_for_test(&self, event: notify::Event) {
        self.event_sender_for_test
            .as_ref()
            .expect("event task test sender")
            .send(Ok(event))
            .unwrap();
    }

    #[cfg(test)]
    pub(crate) fn report_watch_limit_error_for_test(&self) {
        self.event_sender_for_test
            .as_ref()
            .expect("native event sender")
            .send(Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)))
            .unwrap();
    }

    #[cfg(test)]
    pub(crate) async fn process_pending_changes_with_retry_age_for_test(
        &self,
        retry_age: std::time::Duration,
    ) {
        runtime::QueueRuntime::from_indexer(self)
            .run_cycle_with_retry_age(retry_age)
            .await;
    }

    /// Update the shared embedding provider after lazy initialization.
    pub fn update_embedding_provider(
        &self,
        provider: Option<Arc<dyn julie_pipeline::embeddings::EmbeddingProvider>>,
    ) {
        let mut guard = self
            .embedding_provider
            .write()
            .unwrap_or_else(|p| p.into_inner());
        *guard = provider;
    }

    // Exposed for tests only — gated by cfg(test) or the "test-support" feature so
    // it is compiled into library builds only when the top-crate enables the feature
    // in its dev-dependencies (Cargo.toml: julie-runtime = { features = ["test-support"] }).
    #[cfg(any(test, feature = "test-support"))]
    pub fn mark_tantivy_dirty_for_test(&self, rel_path: &str) {
        self.tantivy_dirty
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(rel_path.to_string());
    }

    /// Start watching the workspace for file changes.
    pub async fn start_watching(&mut self) -> Result<()> {
        info!(
            "Starting file watcher for workspace: {}",
            self.workspace_root.display()
        );

        let (tx, mut rx) = mpsc::unbounded_channel::<notify::Result<notify::Event>>();

        #[cfg(test)]
        let event_sender_for_test = tx.clone();

        let mut watcher = notify::recommended_watcher(move |res| {
            if let Err(e) = tx.send(res) {
                error!("Failed to send file event: {}", e);
            }
        })?;

        #[cfg(test)]
        let watch_result = if std::mem::take(&mut self.fail_native_watch_for_test) {
            Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch))
        } else if std::mem::take(&mut self.skip_native_registration_for_test) {
            Ok(())
        } else {
            watcher.watch(&self.workspace_root, notify::RecursiveMode::Recursive)
        };
        #[cfg(not(test))]
        let watch_result = watcher.watch(&self.workspace_root, notify::RecursiveMode::Recursive);
        let fallback_interval = {
            #[cfg(test)]
            {
                self.fallback_rescan_interval_for_test
                    .unwrap_or(TEST_FALLBACK_RESCAN_INTERVAL)
            }
            #[cfg(not(test))]
            {
                FALLBACK_RESCAN_INTERVAL
            }
        };
        let native_watcher_started = match watch_result {
            Ok(()) => {
                self.watcher = Some(watcher);
                #[cfg(test)]
                {
                    self.event_sender_for_test = Some(event_sender_for_test);
                }
                true
            }
            Err(error) if is_watch_limit_error(&error) => {
                drop(watcher);
                self.reconciliation_fallback.store(true, Ordering::Release);
                self.needs_rescan.store(true, Ordering::Release);
                warn!(
                    error = %error,
                    interval_secs = fallback_interval.as_secs(),
                    "Native file watcher reached the OS watch limit; periodic workspace reconciliation enabled"
                );
                false
            }
            Err(error) => {
                return Err(error).context("Failed to start watching workspace");
            }
        };

        if native_watcher_started {
            let supported_extensions = self.supported_extensions.clone();
            let gitignore = Arc::new(TokioMutex::new(self.gitignore.clone()));
            let workspace_root_for_events = self.workspace_root.clone();
            let index_queue = self.index_queue.clone();
            let needs_rescan_for_events = self.needs_rescan.clone();
            let reconciliation_fallback_for_events = Arc::clone(&self.reconciliation_fallback);
            let fallback_interval_for_events = fallback_interval;
            #[cfg(test)]
            let event_task_gate_for_test = self.event_task_gate_for_test.clone();

            let event_handle = tokio::spawn(async move {
                info!("File system event detector started");
                while let Some(event_result) = rx.recv().await {
                    let supported_extensions = supported_extensions.clone();
                    let gitignore = Arc::clone(&gitignore);
                    let workspace_root_for_events = workspace_root_for_events.clone();
                    let index_queue = index_queue.clone();
                    let needs_rescan_for_events = needs_rescan_for_events.clone();
                    let reconciliation_fallback_for_events =
                        Arc::clone(&reconciliation_fallback_for_events);
                    #[cfg(test)]
                    let event_task_gate_for_test = event_task_gate_for_test.clone();

                    let _ = run_guarded_task_step("event-detector", async move {
                        #[cfg(test)]
                        if let Some(gate) = event_task_gate_for_test {
                            gate.entered.notify_one();
                            gate.resume.acquire().await.unwrap().forget();
                        }

                        match event_result {
                            Ok(event) => {
                                debug!("File system event detected: {:?}", event);
                                let mut gitignore = gitignore.lock().await;
                                if let Err(e) = events::process_file_system_event(
                                    &supported_extensions,
                                    &mut gitignore,
                                    &workspace_root_for_events,
                                    index_queue,
                                    event,
                                    &needs_rescan_for_events,
                                )
                                .await
                                {
                                    error!("Error processing file system event: {}", e);
                                }
                            }
                            Err(error) if is_watch_limit_error(&error) => {
                                needs_rescan_for_events.store(true, Ordering::Release);
                                if !reconciliation_fallback_for_events
                                    .swap(true, Ordering::AcqRel)
                                {
                                    warn!(
                                        error = %error,
                                        interval_secs = fallback_interval_for_events.as_secs(),
                                        "Native file watcher reached the OS watch limit; periodic workspace reconciliation enabled"
                                    );
                                }
                            }
                            Err(error) => {
                                warn!("File watcher error: {}", error);
                            }
                        }
                    })
                    .await;
                }
            });
            self.event_task = Some(event_handle);
        }

        let cancel_flag_queue = self.cancel_flag.clone();
        let reconciliation_fallback_queue = Arc::clone(&self.reconciliation_fallback);
        let needs_rescan_queue = Arc::clone(&self.needs_rescan);
        let fallback_interval_for_queue = fallback_interval;
        let queue_runtime = runtime::QueueRuntime::new(
            Arc::clone(&self.store),
            Arc::clone(&self.embedding_provider),
            Arc::clone(&self.lang_configs),
            Arc::clone(&self.index_queue),
            Arc::clone(&self.last_processed),
            self.supported_extensions.clone(),
            self.workspace_root.clone(),
            self.workspace_id.clone(),
            Arc::clone(&self.cancel_flag),
            Arc::clone(&self.needs_rescan),
            Arc::clone(&self.tantivy_dirty),
            Arc::clone(&self.indexing_runtime),
            Arc::clone(&self.mutation_gate_registry),
        );

        let queue_handle = tokio::spawn(async move {
            use tokio::time::{Duration, interval};
            let mut tick = interval(Duration::from_secs(1));
            let mut next_fallback_rescan =
                tokio::time::Instant::now() + fallback_interval_for_queue;

            info!("Background queue processor started");
            loop {
                tick.tick().await;

                if cancel_flag_queue.load(Ordering::Acquire) {
                    queue_runtime.drain_for_shutdown().await;
                    info!("Queue processor cancelled, exiting");
                    break;
                }

                if reconciliation_fallback_queue.load(Ordering::Acquire)
                    && tokio::time::Instant::now() >= next_fallback_rescan
                {
                    needs_rescan_queue.store(true, Ordering::Release);
                    next_fallback_rescan =
                        tokio::time::Instant::now() + fallback_interval_for_queue;
                }

                let queue_runtime = queue_runtime.clone();
                let _ = run_guarded_task_step("queue-processor", async move {
                    queue_runtime.run_cycle().await;
                })
                .await;
            }
        });
        if let Some(prev) = self.queue_task.take() {
            prev.abort();
        }
        self.queue_task = Some(queue_handle);

        info!(
            native_watcher = native_watcher_started,
            "Workspace change processor started"
        );
        Ok(())
    }

    /// Process any pending file changes from the queue
    pub async fn process_pending_changes(&self) -> Result<()> {
        runtime::QueueRuntime::from_indexer(self)
            .process_pending_changes()
            .await
    }

    /// Stop the file watcher and signal spawned tasks to exit.
    ///
    /// Fix D: Uses cancel flag + join instead of abort(). abort() cuts the task
    /// at the next await point — if that happens after the SQLite commit but before
    /// the Tantivy commit, state is inconsistent. With this approach:
    ///   - Event task: exits when rx yields None (watcher dropped closes the channel).
    ///   - Queue task: checks cancel_flag at the top of each tick; exits within 1s.
    /// Neither task is interrupted mid-event.
    pub async fn stop(&mut self) -> Result<()> {
        // Drop the watcher first — this closes the notify channel sender (tx),
        // causing the event task's rx.recv().await to return None and exit cleanly.
        if let Some(watcher) = self.watcher.take() {
            drop(watcher);
        }
        #[cfg(test)]
        drop(self.event_sender_for_test.take());

        // Join event task (exits quickly once rx yields None).
        if let Some(handle) = self.event_task.take() {
            let _ = handle.await;
        }

        self.cancel_flag.store(true, Ordering::Release);
        // Join queue task (checks cancel_flag at each tick; exits within ~1s).
        if let Some(handle) = self.queue_task.take() {
            let _ = handle.await;
        }

        info!("File watcher stopped");
        Ok(())
    }

    /// True while the native watcher or reconciliation fallback and queue task are alive.
    pub fn is_running(&self) -> bool {
        let queue_running = self
            .queue_task
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        let native_watcher_running = self.watcher.is_some()
            && self
                .event_task
                .as_ref()
                .is_some_and(|task| !task.is_finished());
        !self.cancel_flag.load(Ordering::Acquire)
            && queue_running
            && (native_watcher_running || self.reconciliation_fallback.load(Ordering::Acquire))
    }

    /// Time of the newest file event the queue processor handled. The dedup map
    /// forgets entries older than its two-second window, so this is `None` once
    /// the watcher has been idle longer than that.
    pub async fn last_file_event_at(&self) -> Option<SystemTime> {
        self.last_processed.lock().await.values().max().copied()
    }
}

fn is_watch_limit_error(error: &notify::Error) -> bool {
    matches!(&error.kind, notify::ErrorKind::MaxFilesWatch)
}
