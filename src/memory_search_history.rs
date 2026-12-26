//! Private snapshots of user-scoped API searches that can be reviewed later
//! by their search ID.
//!
//! A search does not wait for its snapshot: a background thread writes it. A
//! crash can lose the latest snapshots, never a memory.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

/// Snapshots that may wait in memory. Past this, searches write their own, so
/// a slow disk slows searches down instead of filling the memory.
const MAX_WAITING: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MemorySearchHistoryRecord {
    pub search_id: String,
    pub user_id: String,
    pub request: Value,
    pub response: crate::memory_api::SearchResponse,
    pub created_at_ms: u64,
}

pub(crate) fn new_search_id() -> String {
    format!("memory:{}", crate::memory_client::generated_id())
}

/// Snapshots that are not on disk yet, by the path they will have.
type Waiting = Arc<Mutex<HashMap<PathBuf, Arc<MemorySearchHistoryRecord>>>>;

struct Writer {
    queue: Sender<(PathBuf, Arc<MemorySearchHistoryRecord>)>,
    thread: std::thread::JoinHandle<()>,
}

/// Keeps the snapshots of every project a server answers for, each in its own
/// project's folder.
#[derive(Default)]
pub(crate) struct MemorySearchHistory {
    waiting: Waiting,
    /// Started by the first search, and gone after `finish`.
    writer: Mutex<Option<Writer>>,
}

impl MemorySearchHistory {
    /// Keep one search for review. Returns before it is on disk, unless too
    /// many are waiting already.
    pub(crate) fn record(
        &self,
        project_root: &Path,
        record: MemorySearchHistoryRecord,
    ) -> anyhow::Result<()> {
        let path = record_path(project_root, &record.search_id);
        let record = Arc::new(record);
        {
            let mut waiting = lock(&self.waiting);
            if waiting.len() >= MAX_WAITING {
                drop(waiting);
                return write_record(&path, &record);
            }
            waiting.insert(path.clone(), Arc::clone(&record));
        }
        let queued = {
            let mut writer = lock(&self.writer);
            if writer.is_none() {
                *writer = start_writer(Arc::clone(&self.waiting));
            }
            writer.as_ref().is_some_and(|writer| {
                writer
                    .queue
                    .send((path.clone(), Arc::clone(&record)))
                    .is_ok()
            })
        };
        if queued {
            return Ok(());
        }
        let written = write_record(&path, &record);
        lock(&self.waiting).remove(&path);
        written
    }

    pub(crate) fn read(
        &self,
        project_root: &Path,
        search_id: &str,
    ) -> anyhow::Result<Option<MemorySearchHistoryRecord>> {
        let path = record_path(project_root, search_id);
        if let Some(record) = lock(&self.waiting).get(&path) {
            return Ok(Some(record.as_ref().clone()));
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                let record: MemorySearchHistoryRecord = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(record.search_id == search_id, "search ID digest mismatch");
                Ok(Some(record))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Wait until every snapshot recorded so far is written.
    pub(crate) fn finish(&self) {
        let writer = lock(&self.writer).take();
        if let Some(Writer { queue, thread }) = writer {
            drop(queue);
            if thread.join().is_err() {
                tracing::warn!("the search review writer stopped early");
            }
        }
    }
}

impl Drop for MemorySearchHistory {
    fn drop(&mut self) {
        self.finish();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn start_writer(waiting: Waiting) -> Option<Writer> {
    let (queue, records) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("membrick-search-history".into())
        .spawn(move || write_records(&waiting, records))
        .map(|thread| Writer { queue, thread })
        .map_err(|error| tracing::warn!("the search review writer did not start: {error}"))
        .ok()
}

fn write_records(waiting: &Waiting, records: Receiver<(PathBuf, Arc<MemorySearchHistoryRecord>)>) {
    for (path, record) in records {
        if let Err(error) = write_record(&path, &record) {
            tracing::warn!("search review record failed: {error:#}");
        }
        lock(waiting).remove(&path);
    }
}

fn write_record(path: &Path, record: &MemorySearchHistoryRecord) -> anyhow::Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    let mut file = options.open(path)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    Ok(())
}

fn record_path(project_root: &Path, search_id: &str) -> PathBuf {
    let digest = Sha256::digest(search_id.as_bytes());
    let filename = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    project_root
        .join(".membrick")
        .join("memory-search-history")
        .join(format!("{filename}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "membrick-search-history-{name}-{}",
            crate::memory_client::generated_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn record(search_id: &str) -> MemorySearchHistoryRecord {
        MemorySearchHistoryRecord {
            search_id: search_id.into(),
            user_id: "alice".into(),
            request: serde_json::json!({"query": "deployment"}),
            response: crate::memory_api::SearchResponse { data: Vec::new() },
            created_at_ms: 1,
        }
    }

    #[test]
    fn a_search_can_be_reviewed_at_once_and_after_a_restart() {
        let root = test_root("review");
        let other = test_root("other");
        let history = MemorySearchHistory::default();
        let ids = (0..MAX_WAITING * 2)
            .map(|number| format!("memory:{number}"))
            .collect::<Vec<_>>();
        for id in &ids {
            history.record(&root, record(id)).unwrap();
            assert_eq!(history.read(&root, id).unwrap().unwrap().search_id, *id);
            assert!(
                history.read(&other, id).unwrap().is_none(),
                "another project must not see it"
            );
        }
        history.finish();
        assert!(lock(&history.waiting).is_empty());

        // A search that ends after the writer stopped is kept as well.
        history.record(&root, record("memory:late")).unwrap();
        drop(history);
        let reopened = MemorySearchHistory::default();
        for id in ids.iter().map(String::as_str).chain(["memory:late"]) {
            assert!(
                reopened.read(&root, id).unwrap().is_some(),
                "{id} was not written"
            );
        }
        assert!(reopened.read(&root, "memory:unknown").unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    #[test]
    fn a_full_queue_writes_the_snapshot_directly() {
        let root = test_root("full");
        let history = MemorySearchHistory::default();
        for number in 0..MAX_WAITING {
            let id = format!("memory:{number}");
            lock(&history.waiting).insert(record_path(&root, &id), Arc::new(record(&id)));
        }
        history.record(&root, record("memory:next")).unwrap();
        let path = record_path(&root, "memory:next");
        assert!(path.exists());
        assert!(!lock(&history.waiting).contains_key(&path));
        std::fs::remove_dir_all(root).unwrap();
    }
}
