use crate::request_engine::semantic::EmbeddingChildStatus;
use crate::tools::workspace::commands::registry::CheckoutStatus;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const KEEP_REQUESTS: usize = 50;
const KEEP_ERRORS: usize = 20;

#[derive(Serialize, Clone)]
pub struct RequestRecord {
    pub tool: String,
    pub workspace_id: Option<String>,
    pub latency_ms: u128,
    pub outcome: &'static str,
    pub at: String,
}

#[derive(Serialize, Clone)]
pub struct ErrorRecord {
    pub tool: String,
    pub code: String,
    pub message: String,
    pub at: String,
}

pub struct StatusLog {
    started: Instant,
    inner: Mutex<Inner>,
    drained: tokio::sync::Notify,
}

#[derive(Clone)]
pub struct ActivityGuard {
    ticket: Arc<ActivityTicket>,
}

struct ActivityTicket {
    status: Arc<StatusLog>,
    completion: OnceLock<(RequestRecord, Option<ErrorRecord>)>,
}

struct Inner {
    requests: VecDeque<RequestRecord>,
    errors: VecDeque<ErrorRecord>,
    last_activity: Instant,
    in_flight: usize,
}

#[derive(Serialize)]
pub struct StatusDocument {
    pub version: &'static str,
    pub pid: u32,
    pub uptime_seconds: u64,
    pub in_flight: usize,
    pub rss_bytes: Option<u64>,
    pub loaded_runtime_count: usize,
    pub loaded_watcher_count: usize,
    pub embedding_child: EmbeddingChildStatus,
    pub checkouts: Vec<CheckoutStatus>,
    pub requests: Vec<RequestRecord>,
    pub errors: Vec<ErrorRecord>,
}

impl StatusLog {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            drained: tokio::sync::Notify::new(),
            inner: Mutex::new(Inner {
                requests: VecDeque::new(),
                errors: VecDeque::new(),
                last_activity: now,
                in_flight: 0,
            }),
        }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    pub fn begin(&self) {
        let mut inner = self.guard();
        inner.in_flight += 1;
        inner.last_activity = Instant::now();
    }

    pub fn activity(self: &Arc<Self>) -> ActivityGuard {
        self.begin();
        ActivityGuard {
            ticket: Arc::new(ActivityTicket {
                status: Arc::clone(self),
                completion: OnceLock::new(),
            }),
        }
    }

    pub fn end(&self, record: RequestRecord, error: Option<ErrorRecord>) {
        let mut inner = self.guard();
        inner.in_flight = inner.in_flight.saturating_sub(1);
        inner.last_activity = Instant::now();
        inner.requests.push_front(record);
        inner.requests.truncate(KEEP_REQUESTS);
        if let Some(error) = error {
            inner.errors.push_front(error);
            inner.errors.truncate(KEEP_ERRORS);
        }
        if inner.in_flight == 0 {
            self.drained.notify_one();
        }
    }

    fn cancel_activity(&self) {
        let mut inner = self.guard();
        inner.in_flight = inner.in_flight.saturating_sub(1);
        inner.last_activity = Instant::now();
        if inner.in_flight == 0 {
            self.drained.notify_one();
        }
    }

    pub async fn wait_for_idle(&self) {
        while self.idle_for().is_none() {
            self.drained.notified().await;
        }
    }

    pub fn idle_for(&self) -> Option<Duration> {
        let inner = self.guard();
        (inner.in_flight == 0).then(|| inner.last_activity.elapsed())
    }

    pub fn document(
        &self,
        checkouts: Vec<CheckoutStatus>,
        loaded_runtime_count: usize,
        loaded_watcher_count: usize,
        embedding_child: EmbeddingChildStatus,
    ) -> StatusDocument {
        let inner = self.guard();
        StatusDocument {
            version: env!("CARGO_PKG_VERSION"),
            pid: std::process::id(),
            uptime_seconds: self.started.elapsed().as_secs(),
            in_flight: inner.in_flight,
            rss_bytes: rss_bytes(),
            loaded_runtime_count,
            loaded_watcher_count,
            embedding_child,
            checkouts,
            requests: inner.requests.iter().cloned().collect(),
            errors: inner.errors.iter().cloned().collect(),
        }
    }
}

impl ActivityGuard {
    pub fn finish(&self, record: RequestRecord, error: Option<ErrorRecord>) {
        let _ = self.ticket.completion.set((record, error));
    }
}

impl Drop for ActivityTicket {
    fn drop(&mut self) {
        if let Some((record, error)) = self.completion.take() {
            self.status.end(record, error);
        } else {
            self.status.cancel_activity();
        }
    }
}

impl Default for StatusLog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
fn rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    statm
        .split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()
        .map(|p| p * 4096)
}

#[cfg(not(target_os = "linux"))]
fn rss_bytes() -> Option<u64> {
    None
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}
