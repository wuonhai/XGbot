//! Async per-canonical-path mutation queue serializing concurrent writes/edits to the same file
//! while allowing operations on distinct files to execute concurrently.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use tokio::sync::{watch, Mutex};

use crate::path_utils::get_path_comparison_key;

struct QueueEntry {
    id: u64,
    rx: watch::Receiver<bool>,
}

struct QueueState {
    next_id: u64,
    tails: HashMap<String, QueueEntry>,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            next_id: 1,
            tails: HashMap::new(),
        }
    }
}

/// Async FIFO per-canonical-path mutation queue.
#[derive(Clone, Default)]
pub struct FileMutationQueue {
    state: Arc<Mutex<QueueState>>,
}

struct ReleaseGuard {
    state: Arc<Mutex<QueueState>>,
    keys: Vec<String>,
    id: u64,
    tx: Option<watch::Sender<bool>>,
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(true);
        }
        // Best-effort cleanup of map entries that still point to this completed operation.
        if let Ok(mut guard) = self.state.try_lock() {
            for key in &self.keys {
                if guard.tails.get(key).is_some_and(|e| e.id == self.id) {
                    guard.tails.remove(key);
                }
            }
        }
    }
}

async fn resolve_mutation_key(file_path: &Path) -> String {
    match tokio::fs::canonicalize(file_path).await {
        Ok(canonical) => get_path_comparison_key(canonical),
        Err(_) => get_path_comparison_key(file_path),
    }
}

impl FileMutationQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Serialize a mutation targeting `file_path`. Operations on other paths run in parallel.
    pub async fn with_queue<T, F, Fut>(&self, file_path: PathBuf, f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        self.with_queues(&[file_path], f).await
    }

    /// Serialize a mutation across multiple candidate paths in FIFO request order without deadlocking.
    pub async fn with_queues<T, F, Fut>(&self, file_paths: &[PathBuf], f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        // Hold the short registration mutex across key resolution + tail chaining so
        // concurrent requests preserve strict request order (matching Pi's `registrationQueue`).
        let (wait_for, _guard) = {
            let mut state = self.state.lock().await;
            let mut seen = HashSet::new();
            let mut keys = Vec::with_capacity(file_paths.len());
            for path in file_paths {
                let key = resolve_mutation_key(path).await;
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }

            let mut wait_for: Vec<watch::Receiver<bool>> = Vec::new();
            for key in &keys {
                if let Some(existing) = state.tails.get(key) {
                    wait_for.push(existing.rx.clone());
                }
            }

            let id = state.next_id;
            state.next_id += 1;
            let (tx, rx) = watch::channel(false);
            for key in &keys {
                state.tails.insert(
                    key.clone(),
                    QueueEntry {
                        id,
                        rx: rx.clone(),
                    },
                );
            }

            let guard = ReleaseGuard {
                state: Arc::clone(&self.state),
                keys,
                id,
                tx: Some(tx),
            };
            (wait_for, guard)
        };

        for mut prev in wait_for {
            while !*prev.borrow() {
                if prev.changed().await.is_err() {
                    break;
                }
            }
        }

        f().await
    }
}

static GLOBAL_MUTATION_QUEUE: LazyLock<FileMutationQueue> = LazyLock::new(FileMutationQueue::new);

/// Serialize a file mutation using the shared process-wide mutation queue.
pub async fn with_file_mutation_queue<T, F, Fut>(file_path: impl Into<PathBuf>, f: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    GLOBAL_MUTATION_QUEUE.with_queue(file_path.into(), f).await
}

/// Serialize a multi-candidate file mutation using the shared process-wide mutation queue.
pub async fn with_file_mutation_queues<T, F, Fut>(file_paths: &[PathBuf], f: F) -> T
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    GLOBAL_MUTATION_QUEUE.with_queues(file_paths, f).await
}
