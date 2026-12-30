//! Checkpoint output and optional durable node archive for `pm-host`.
//!
//! Legacy output is enabled by `PROOFMESH_CHECKPOINT_LOG`. On Unix, `PROOFMESH_ARCHIVE_DIR`
//! independently enables normalized archive output.
//! Captures `request_id` from active `pm_req` tracing spans, enriches `pm_checkpoint`
//! events emitted anywhere in `pm-router` / `pm-service` / `pm-data` / `pm-host`,
//! tags slow stages (`PROOFMESH_CHECKPOINT_SLOW_MS`), and writes single-line JSONL
//! records to `PROOFMESH_CHECKPOINT_LOG_PATH` (or stderr when unset).

mod layer;
#[cfg(test)]
mod tests;

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{atomic::AtomicU64, mpsc};
use std::sync::{Arc, Mutex};

use crate::config::observability::ObservabilityConfig;
use pm_domain::checkpoint::{redact_checkpoint_text, CHECKPOINT_TARGET};
use serde_json::Value;
use tracing_subscriber::filter::{filter_fn, FilterFn};

#[derive(Debug, Clone)]
pub struct CheckpointSinkConfig {
    pub enabled: bool,
    pub path: Option<PathBuf>,
    pub archive_dir: Option<PathBuf>,
    pub archive_budget: Option<u64>,
    pub slow_ms: f64,
}

impl CheckpointSinkConfig {
    pub(crate) fn from_observability(obs: &ObservabilityConfig) -> Self {
        Self {
            enabled: obs.checkpoint_enabled,
            path: obs.checkpoint_path.clone(),
            archive_dir: obs.archive_dir.clone(),
            archive_budget: obs.archive_budget_bytes,
            slow_ms: obs.checkpoint_slow_ms,
        }
    }

    #[cfg(test)]
    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let obs = ObservabilityConfig::from_lookup(lookup).expect("valid observability config");
        Self::from_observability(&obs)
    }
}

enum SinkWriter {
    Stderr,
    File(File),
}

impl SinkWriter {
    fn write_line(&mut self, line: &str) {
        match self {
            Self::Stderr => {
                let mut err = io::stderr().lock();
                let _ = err.write_all(line.as_bytes());
                let _ = err.write_all(b"\n");
            }
            Self::File(file) => {
                let _ = file.write_all(line.as_bytes());
                let _ = file.write_all(b"\n");
                let _ = file.flush();
            }
        }
    }
}

#[cfg(unix)]
const ARCHIVE_QUEUE_CAPACITY: usize = 1024;

#[cfg(unix)]
struct ArchiveChannel {
    tx: Mutex<Option<mpsc::SyncSender<String>>>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    dropped: AtomicU64,
}

#[cfg(unix)]
impl Drop for ArchiveChannel {
    fn drop(&mut self) {
        self.drain();
    }
}
#[cfg(unix)]
impl ArchiveChannel {
    fn drain(&self) {
        if let Ok(mut tx) = self.tx.lock() {
            tx.take();
        }
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
    }
}

/// `tracing_subscriber::Layer` emitting enriched `pm.checkpoint.v1` JSONL lines.
pub struct CheckpointLayer {
    enabled: Arc<AtomicBool>,
    slow_ms: f64,
    writer: Option<Mutex<SinkWriter>>,
    #[cfg(unix)]
    archive: Option<Arc<Mutex<pm_host::archive::Archive>>>,
    #[cfg(unix)]
    archive_channel: Option<Arc<ArchiveChannel>>,
}

impl CheckpointLayer {
    pub fn from_config(config: &CheckpointSinkConfig) -> io::Result<Self> {
        let writer = if config.enabled {
            match &config.path {
                Some(path) => {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            std::fs::create_dir_all(parent)?;
                        }
                    }
                    let mut opts = OpenOptions::new();
                    opts.create(true).append(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    SinkWriter::File(opts.open(path)?)
                }
                None => SinkWriter::Stderr,
            }
        } else {
            SinkWriter::Stderr
        };
        #[cfg(unix)]
        let (archive, archive_channel) = if let Some(dir) = &config.archive_dir {
            let budget = config
                .archive_budget
                .unwrap_or(pm_host::archive::DEFAULT_BUDGET);
            let archive = Arc::new(Mutex::new(pm_host::archive::Archive::open(dir, budget)?));
            let (tx, rx) = mpsc::sync_channel::<String>(ARCHIVE_QUEUE_CAPACITY);
            let sink = Arc::clone(&archive);
            let handle = std::thread::Builder::new()
                .name("pm-archive-writer".into())
                .spawn(move || {
                    while let Ok(line) = rx.recv() {
                        let result = sink
                            .lock()
                            .map_err(|_| io::Error::other("archive mutex poisoned"))
                            .and_then(|mut guard| guard.append(line.as_bytes()));
                        if let Err(err) = result {
                            eprintln!("pm_archive append_unconfirmed {err}");
                        }
                    }
                })?;
            (
                Some(archive),
                Some(Arc::new(ArchiveChannel {
                    tx: Mutex::new(Some(tx)),
                    worker: Mutex::new(Some(handle)),
                    dropped: AtomicU64::new(0),
                })),
            )
        } else {
            (None, None)
        };
        #[cfg(not(unix))]
        if config.archive_dir.is_some() || config.archive_budget.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "archive requires a Unix filesystem",
            ));
        }
        Ok(Self {
            enabled: Arc::new(AtomicBool::new(
                config.enabled || config.archive_dir.is_some(),
            )),
            slow_ms: config.slow_ms,
            writer: config.enabled.then(|| Mutex::new(writer)),
            #[cfg(unix)]
            archive,
            #[cfg(unix)]
            archive_channel,
        })
    }

    #[cfg(unix)]
    pub fn start_maintenance(
        &self,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let archive = self.archive.as_ref().map(Arc::downgrade)?;
        let channel = self.archive_channel.clone()?;
        Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(std::time::Duration::from_secs(60));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticks.tick() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        let Some(handle) = archive.upgrade() else {
                            break;
                        };
                        let outcome = tokio::task::spawn_blocking(move || {
                            handle
                                .lock()
                                .map_err(|_| io::Error::other("archive mutex poisoned"))?
                                .maintain()
                        })
                        .await;
                        if !matches!(outcome, Ok(Ok(()))) {
                            eprintln!("pm_archive maintenance_failed {outcome:?}");
                        }
                    }
                }
            }
            let _ = tokio::task::spawn_blocking(move || channel.drain()).await;
        }))
    }

    /// Returns a per-layer filter so `CheckpointLayer` only inspects spans and
    /// `pm_checkpoint` events without globally suppressing sibling layers such
    /// as `tracing_subscriber::fmt::layer()`.
    pub fn layer_filter(
        enabled: bool,
    ) -> FilterFn<impl Fn(&tracing::Metadata<'_>) -> bool + Clone> {
        filter_fn(move |metadata| {
            enabled && (metadata.is_span() || metadata.target() == CHECKPOINT_TARGET)
        })
    }

    fn enrich_line(&self, raw_json: &str, span_request_id: Option<&str>) -> String {
        let Ok(mut val) = serde_json::from_str::<Value>(raw_json) else {
            return redact_checkpoint_text(raw_json);
        };
        if let Some(obj) = val.as_object_mut() {
            if obj.get("request_id").is_none_or(Value::is_null) {
                if let Some(rid) = span_request_id {
                    obj.insert("request_id".to_string(), Value::String(rid.to_string()));
                }
            }
            let elapsed = obj.get("elapsed_ms").and_then(Value::as_f64).unwrap_or(0.0);
            if elapsed >= self.slow_ms {
                obj.insert("slow".to_string(), Value::Bool(true));
                let flags = obj
                    .entry("anomaly_flags".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = flags.as_array_mut() {
                    if !arr.iter().any(|v| v.as_str() == Some("slow_stage")) {
                        arr.push(Value::String("slow_stage".to_string()));
                    }
                }
            }
        }
        serde_json::to_string(&val).unwrap_or_else(|_| redact_checkpoint_text(raw_json))
    }
}
