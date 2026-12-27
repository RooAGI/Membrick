use crate::integrations::session_recording::{provider_state_dir, RecordingProvider};
use crate::memory_api::{MemoryService, MemoryStore};
pub use crate::pipeline::WorkspaceWatcher;
use crate::pipeline::{MemoryIndexLayout, PipelineOptions};
use crate::segments::SegmentRoutingStrategy;
use crate::source::SourceDocument;
use anyhow::Result;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::thread;
use std::time::Duration;
use walkdir::WalkDir;

const STORE_INIT_LOCK_WAIT: Duration = Duration::from_secs(30);
const STORE_INIT_LOCK_RETRY: Duration = Duration::from_millis(100);

/// Exclusive ownership shared with standalone `MemoryService` instances.
/// The resident retains this guard while it serves the project.
pub(crate) use crate::state_paths::ProjectOwnerLock as WorkspaceOwnerLock;

/// Kernel-released file-lock primitive shared by both guards below.
///
/// `File::try_lock` uses an OS lock on Unix and Windows. The OS releases the
/// lock when the holding process exits or crashes, so a leftover lock file is
/// harmless and never blocks recovery. Holding the returned `File` open holds
/// the lock; dropping it releases.
fn acquire_file_lock(path: &Path, wait: Duration, retry: Duration, what: &str) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(path)?;
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Err(anyhow::anyhow!(
                        "timed out waiting for {what} at {}",
                        path.display()
                    ));
                }
                thread::sleep(retry);
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

struct StoreInitLock {
    _file: File,
}

impl StoreInitLock {
    fn acquire(index_root: &Path) -> Result<Self> {
        fs::create_dir_all(index_root)?;
        let path = index_root.join(".initialization.lock");
        let file = acquire_file_lock(
            &path,
            STORE_INIT_LOCK_WAIT,
            STORE_INIT_LOCK_RETRY,
            "persistent store initialization lock",
        )?;
        Ok(Self { _file: file })
    }
}

/// Bounded wait for the shared-store write lock: acquisition retries, then
/// errors after ~10s — hooks must never hang indefinitely on contention.
const SHARED_STORE_WRITE_LOCK_WAIT: Duration = Duration::from_secs(10);
const SHARED_STORE_WRITE_LOCK_RETRY: Duration = Duration::from_millis(50);

/// Open the persistent shared-memory service under the cross-process write
/// lock and run `operation` against it. This is the write gate for ALL
/// shared-store mutations — extension operations, memory upserts, hook captures,
/// migration: everything written here survives the process and is visible to
/// hooks and other providers. Persistence happens inside `operation` via the
/// usual mutation APIs.
///
/// MCP adapters keep a separate, composed in-memory service for workspace
/// search. Extension and memory writes must use this persistent service so another
/// provider MCP process and later invocations see the same documents. The
/// advisory file lock serializes mutations across those processes, so
/// sequence assignment and request-id recovery run against the latest
/// persisted state; the kernel releases the lock on holder death (even
/// SIGKILL), so a crashed writer can never wedge the store. Acquisition
/// waits ~10s with retries, then errors — hooks must never hang
/// indefinitely on contention.
///
/// Luyi's architectural rule: external paths go through `MemoryService`;
/// this helper opens one on the shared store — it never touches
/// `IndexStore` directly.
pub(super) fn with_shared_memory_service<T>(
    root: &Path,
    operation: impl FnOnce(&mut MemoryService) -> Result<T>,
) -> Result<T> {
    with_shared_memory_service_timeout(root, SHARED_STORE_WRITE_LOCK_WAIT, operation)
}

fn with_shared_memory_service_timeout<T>(
    root: &Path,
    lock_wait: Duration,
    operation: impl FnOnce(&mut MemoryService) -> Result<T>,
) -> Result<T> {
    crate::state_paths::migrate_legacy_state_dir(root)?;
    let memory_root = shared_memory_root(root);
    fs::create_dir_all(&memory_root)?;
    let lock_path = memory_root.join(".board-operation.lock");
    let _lock = acquire_file_lock(
        &lock_path,
        lock_wait,
        SHARED_STORE_WRITE_LOCK_RETRY,
        "shared store write lock",
    )?;

    let mut service =
        MemoryService::at_path_without_owner_lock(&memory_root, segmented_store_options())?;
    operation(&mut service)
}

/// Directory name (under `.membrick/`) for the shared cross-provider memory
/// store. All agents read and write the same memory; the provider is kept as
/// per-document attribution (`filters.provider`, `author_agent`, and the
/// `{provider}-session:{id}` group id) rather than as a storage silo.
pub const SHARED_MEMORY_DIR: &str = "memory";

/// Legacy per-provider memory directories, migrated into [`SHARED_MEMORY_DIR`]
/// on first use. Kept in sync with the providers that used to own a silo.
const LEGACY_PROVIDERS: &[RecordingProvider] = &[
    RecordingProvider::Claude,
    RecordingProvider::Codex,
    RecordingProvider::Gemini,
    RecordingProvider::Agy,
    RecordingProvider::Muse,
    RecordingProvider::OpenClaw,
    RecordingProvider::RooRuntime,
];

/// Directory name (under `.membrick/`) of the legacy per-provider memory silo
/// for `provider`, e.g. `codex-memory`.
fn legacy_provider_memory_dir(provider: RecordingProvider) -> String {
    format!("{}-memory", provider.as_str())
}

/// Path to the shared memory store for a workspace root.
pub fn shared_memory_root(root: &Path) -> std::path::PathBuf {
    root.join(".membrick").join(SHARED_MEMORY_DIR)
}

/// One-time, idempotent migration of legacy per-provider memory stores into
/// the shared store. Each legacy store's documents are upserted (provider
/// attribution travels with the documents, so nothing is lost or duplicated),
/// and the legacy directory is removed only after the shared store refreshes
/// successfully. Failures leave the legacy directory untouched.
pub(super) fn migrate_legacy_provider_memory_dirs(root: &Path) -> Result<()> {
    let membrick = root.join(".membrick");
    let mut migrated_any = false;
    for provider in LEGACY_PROVIDERS {
        let provider = *provider;
        let legacy_root = membrick.join(legacy_provider_memory_dir(provider));
        if !legacy_root.exists() {
            continue;
        }
        // The per-provider on/off state (`integration.json`) now lives outside
        // the legacy directory; carry it over before the directory is removed
        // so a disabled provider is not silently re-enabled by migration.
        // A state file already at the new location wins (it is fresher).
        let legacy_state = legacy_root.join("integration.json");
        if legacy_state.is_file() {
            let state_dir = provider_state_dir(provider, root);
            let new_state = state_dir.join("integration.json");
            if !new_state.exists() {
                fs::create_dir_all(&state_dir)?;
                fs::rename(&legacy_state, &new_state)?;
            }
        }
        let documents: Vec<SourceDocument> = match MemoryService::at_path_without_owner_lock(
            &legacy_root,
            segmented_store_options(),
        ) {
            Ok(legacy_store) => legacy_store
                .source_documents()
                .into_iter()
                .cloned()
                .collect(),
            // A concurrent server migrated and removed the directory first.
            Err(error) if is_not_found(&error) => continue,
            Err(error) => return Err(error),
        };
        if documents.is_empty() {
            let _ = fs::remove_dir_all(&legacy_root);
            continue;
        }
        with_shared_memory_service(root, |shared| {
            for mut document in documents {
                normalize_migrated_document(&mut document, provider);
                shared.upsert(document);
            }
            shared.refresh_index()
        })?;
        match fs::remove_dir_all(&legacy_root) {
            Ok(()) => {}
            // A concurrent server removed it first; the documents are already
            // in the shared store.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        migrated_any = true;
    }
    if migrated_any {
        tracing::info!("migrated legacy provider memory stores into shared memory");
    }
    Ok(())
}

/// Normalize a document copied out of a legacy per-provider silo.
/// Older Membrick versions stamped documents with `filters.integration`
/// (values like "claude-code", and the key itself is pre-canonicalization);
/// the shared store and the MCP `provider` search argument use the
/// canonical `filters.provider` values. The legacy directory is
/// authoritative for which provider captured a document, so migration
/// stamps the canonical value and drops the old key. Without this, a
/// provider-filtered search would miss every migrated memory.
fn normalize_migrated_document(document: &mut SourceDocument, provider: RecordingProvider) {
    document.filters.remove("integration");
    document
        .filters
        .insert("provider".to_string(), provider.as_str().to_string());
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

pub fn segmented_store_options() -> PipelineOptions {
    PipelineOptions {
        memory_index_layout: MemoryIndexLayout::Segmented {
            query_top_n: 3,
            routing_strategy: SegmentRoutingStrategy::LocalDistinctiveness,
        },
        ..PipelineOptions::default()
    }
}

/// The shared project corpus contains workspace files once. Captured memories
/// live in the shared memory store. One resident owner publishes both stores
/// into the immutable view searched by every provider.
pub const WORKSPACE_MEMORY_NAME: &str = "workspace-memory";

/// Open the project index, rebuilding it only when the workspace it describes
/// has moved on. `ignore_paths` is part of that description: the documents the
/// caller hands over depend on it, so an index built under different ignores is
/// as stale as one built at a different revision.
pub(super) fn open_persistent_store(
    root: &Path,
    index_name: &str,
    memory_name: &str,
    ignore_paths: &[String],
    source_documents: impl FnOnce() -> Result<Vec<SourceDocument>>,
) -> Result<MemoryService> {
    crate::state_paths::migrate_legacy_state_dir(root)?;
    let index_root = root.join(".membrick").join(index_name);
    let _init_lock = StoreInitLock::acquire(&index_root)?;
    let mut store =
        MemoryService::at_path_without_owner_lock(&index_root, segmented_store_options())?;
    let state = workspace_state(root, ignore_paths)?;
    if store.is_empty() || !index_is_current(&index_root, &state) {
        rebuild_file_index(&mut store, MemoryStore::Captured, source_documents()?)?;
        write_index_state(&index_root, &state)?;
    }
    if sync_memory_documents(&root.join(".membrick").join(memory_name), &mut store)? {
        store.refresh_index()?;
    }
    Ok(store)
}

/// Open the persistent workspace and shared captured-memory stores and return
/// their detached read view for legacy library adapters. The composed store is intentionally in-memory: it
/// transfers the already-published workspace and provider segments rather than
/// reprocessing source documents, then recomputes only cross-store routing and
/// ranking statistics.
pub(super) fn open_workspace_memory_store(
    root: &Path,
    memory_name: &str,
    ignore_paths: &[String],
    source_documents: impl FnOnce() -> Result<Vec<SourceDocument>>,
) -> Result<MemoryService> {
    open_workspace_memory_owner(root, memory_name, ignore_paths, source_documents)?
        .published_read_view()
}

/// Open one resident owner for a workspace. It retains the persistent
/// workspace store and the writable provider-memory store; staged
/// publication composes their snapshots for search without reopening either
/// store on each request.
pub(super) fn open_workspace_memory_owner(
    root: &Path,
    memory_name: &str,
    ignore_paths: &[String],
    source_documents: impl FnOnce() -> Result<Vec<SourceDocument>>,
) -> Result<MemoryService> {
    let workspace_root = root.join(".membrick").join(WORKSPACE_MEMORY_NAME);
    open_workspace_memory_owner_at(
        root,
        &workspace_root,
        memory_name,
        ignore_paths,
        source_documents,
    )
}

pub(super) fn open_workspace_memory_owner_at(
    root: &Path,
    workspace_root: &Path,
    memory_name: &str,
    ignore_paths: &[String],
    source_documents: impl FnOnce() -> Result<Vec<SourceDocument>>,
) -> Result<MemoryService> {
    open_workspace_memory_owner_with_options_at(
        root,
        workspace_root,
        memory_name,
        ignore_paths,
        segmented_store_options(),
        source_documents,
    )
}

pub(super) fn open_workspace_memory_owner_with_options_at(
    root: &Path,
    workspace_root: &Path,
    memory_name: &str,
    ignore_paths: &[String],
    options: PipelineOptions,
    source_documents: impl FnOnce() -> Result<Vec<SourceDocument>>,
) -> Result<MemoryService> {
    crate::state_paths::migrate_legacy_state_dir(root)?;
    anyhow::ensure!(
        matches!(
            options.memory_index_layout,
            MemoryIndexLayout::Segmented { .. } | MemoryIndexLayout::AdaptiveSegmented { .. }
        ),
        "resident workspace and provider stores require segmented indexes"
    );
    // One-time migration: legacy per-provider silos (e.g. `claude-memory/`)
    // merge into the shared `memory/` store. New callers pass
    // `SHARED_MEMORY_DIR`; the parameter is kept for the transition.
    if memory_name == SHARED_MEMORY_DIR {
        migrate_legacy_provider_memory_dirs(root)?;
    }
    let _init_lock = StoreInitLock::acquire(workspace_root)?;
    let workspace = MemoryService::at_path_without_owner_lock(workspace_root, options.clone())?;
    let memory_root = root.join(".membrick").join(memory_name);
    let provider_memory = MemoryService::at_path_without_owner_lock(&memory_root, options)?;
    // Both stores are open before the rebuild, because a note on a file can
    // cite a captured memory.
    let mut owner = MemoryService::retain_workspace_store(provider_memory, workspace);
    let state = workspace_state(root, ignore_paths)?;
    let workspace = owner.memory_store(MemoryStore::Workspace);
    if workspace.is_empty() || !index_is_current(&workspace_root, &state) {
        rebuild_file_index(&mut owner, MemoryStore::Workspace, source_documents()?)?;
        write_index_state(workspace_root, &state)?;
    }

    // Opening rebuilt any segment that changed since the last owner ran, into
    // a new folder. The owner lock guarantees nothing still reads the old one.
    for (store, store_root) in [
        (owner.memory_store(MemoryStore::Workspace), workspace_root),
        (owner.memory_store(MemoryStore::Captured), &memory_root),
    ] {
        match store.remove_unused_segment_lexical_dirs() {
            Ok(0) => {}
            Ok(removed) => tracing::info!(
                removed,
                store = %store_root.display(),
                "removed unused segment lexical folders"
            ),
            Err(error) => tracing::warn!(
                store = %store_root.display(),
                "could not remove unused segment lexical folders: {error:#}"
            ),
        }
    }
    Ok(owner)
}

/// Make `documents` the only ones in the store at `target`. Files that are
/// still there keep their notes, their reviews and the time they were recorded.
fn rebuild_file_index(
    owner: &mut MemoryService,
    target: MemoryStore,
    mut documents: Vec<SourceDocument>,
) -> Result<()> {
    if cfg!(windows) {
        super::backslash_ids::move_to_forward_slashes(owner, target, &documents)?;
    }
    owner.preserve_project_file_enrichment(target, &mut documents);
    let present = documents
        .iter()
        .map(|document| document.doc_id.clone())
        .collect::<HashSet<_>>();
    let store = owner.memory_store_mut(target);
    for doc_id in store
        .source_documents()
        .into_iter()
        .filter(|document| !present.contains(&document.doc_id))
        .map(|document| document.doc_id.clone())
        .collect::<Vec<_>>()
    {
        store.remove(&doc_id);
    }
    for document in documents {
        store.upsert(document);
    }
    store.refresh_index()
}

pub(super) fn sync_memory_documents(
    memory_root: &Path,
    target: &mut MemoryService,
) -> Result<bool> {
    if !memory_root.exists() {
        return Ok(false);
    }
    let memory = MemoryService::at_path_without_owner_lock(memory_root, segmented_store_options())?;
    let mut changed = false;
    for document in memory.source_documents() {
        let unchanged = target
            .source_document_by_id(&document.doc_id)
            .map(|current| {
                current.source == document.source
                    && current.content == document.content
                    && current.group_id == document.group_id
                    && current.timestamp == document.timestamp
                    && current.filters == document.filters
                    && current.headings == document.headings
                    && current.links == document.links
            })
            .unwrap_or(false);
        if !unchanged {
            target.upsert(document.clone());
            changed = true;
        }
    }
    Ok(changed)
}

/// Produce a deterministic state from the actual project filesystem. Git is
/// deliberately not consulted: a workspace can be outside a repository, and
/// Git's two-state dirty marker cannot distinguish successive saves.
fn workspace_state(root: &Path, ignore_paths: &[String]) -> Result<Value> {
    let mut ignore_paths = ignore_paths.to_vec();
    ignore_paths
        .iter_mut()
        .for_each(|path| *path = path.to_lowercase());
    ignore_paths.sort();
    // The graph adapter scans Markdown and HTML across the workspace. Match
    // that corpus while avoiding invalidation from unrelated source files.
    let mut entries = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
            !workspace_path_is_ignored(relative, &ignore_paths)
        })
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| crate::adapters::is_indexed_source_path(entry.path()))
        .filter_map(|entry| {
            let relative = entry.path().strip_prefix(root).ok()?.to_path_buf();
            let metadata = entry.metadata().ok()?;
            Some((relative, metadata.len(), metadata.modified().ok()))
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut fingerprint = Sha256::new();
    for (relative, length, modified) in entries {
        // Written as in the document IDs, so that a Windows index from when they
        // had backslashes is rebuilt.
        fingerprint.update(
            crate::graph::forward_slashes(&relative.to_string_lossy()).as_bytes(),
        );
        fingerprint.update([0]);
        fingerprint.update(length.to_le_bytes());
        let modified = modified
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        fingerprint.update(modified.as_secs().to_le_bytes());
        fingerprint.update(modified.subsec_nanos().to_le_bytes());
    }
    Ok(json!({
        "version": 3,
        "filesystem_fingerprint": format!("{:x}", fingerprint.finalize()),
        "ignore_paths": ignore_paths,
    }))
}

fn workspace_path_is_ignored(relative: &Path, ignore_paths: &[String]) -> bool {
    let path = relative.to_string_lossy().replace('\\', "/").to_lowercase();
    path.split('/')
        .any(|component| component == ".git" || component == ".membrick")
        || ignore_paths.iter().any(|fragment| path.contains(fragment))
}

fn index_is_current(index_root: &Path, state: &Value) -> bool {
    fs::read_to_string(index_root.join("workspace-state.json"))
        .ok()
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        .as_ref()
        == Some(state)
}

fn write_index_state(index_root: &Path, state: &Value) -> Result<()> {
    fs::create_dir_all(index_root)?;
    fs::write(
        index_root.join("workspace-state.json"),
        serde_json::to_string_pretty(state)?,
    )?;
    Ok(())
}

pub(crate) fn persist_workspace_index_state(
    root: &Path,
    index_root: &Path,
    ignore_paths: &[String],
) -> Result<()> {
    let _init_lock = StoreInitLock::acquire(&index_root)?;
    let state = workspace_state(root, ignore_paths)?;
    write_index_state(&index_root, &state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::IndexStore;
    use std::collections::BTreeMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn board_test_root(name: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let root = base.join(format!(
            "membrick-shared-board-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn resident_owner_retains_the_persistent_workspace_service() {
        let root = board_test_root("resident-workspace-owner");
        fs::create_dir_all(&root).unwrap();
        let mut owner = open_workspace_memory_owner(&root, SHARED_MEMORY_DIR, &[], || {
            Ok(vec![document(
                "workspace-initial",
                "docs/readme.md",
                "initial workspace guide",
            )])
        })
        .unwrap();
        assert!(owner.has_workspace_store());
        {
            let workspace = owner.memory_store_mut(MemoryStore::Workspace);
            workspace.upsert(document(
                "workspace-updated",
                "docs/updated.md",
                "resident workspace update is visible",
            ));
            workspace.refresh_index().unwrap();
        }
        let published = owner.published_read_view().unwrap();
        assert!(published
            .source_document_by_id("workspace-updated")
            .is_some());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reveals_bug_owner_startup_keeps_lexical_folders_of_earlier_segment_versions() {
        let root = board_test_root("lexical-folder-sweep");
        fs::create_dir_all(&root).unwrap();
        let open = || {
            open_workspace_memory_owner(&root, SHARED_MEMORY_DIR, &[], || {
                Ok(vec![document(
                    "workspace-initial",
                    "docs/readme.md",
                    "guide",
                )])
            })
            .unwrap()
        };
        // Each owner run changes one session segment, so each start builds
        // that segment's lexical index into a new content-addressed folder.
        for content in ["first capture", "second capture", "third capture"] {
            let mut owner = open();
            let mut turn = document("session-turn", "session/turn.md", content);
            turn.group_id = Some("session-a".to_string());
            owner.upsert(turn);
            owner.refresh_index().unwrap();
        }
        drop(open());

        let memory_root = root.join(".membrick").join(SHARED_MEMORY_DIR);
        let manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(memory_root.join("semantic").join("segments.json")).unwrap(),
        )
        .unwrap();
        let entries = manifest["segments"].as_array().unwrap();
        let mut on_disk = fs::read_dir(memory_root.join("segment-lexical"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        on_disk.sort();
        assert_eq!(
            on_disk.len(),
            entries.len(),
            "one lexical folder per live segment, found {on_disk:?}"
        );
        let mut listed = entries
            .iter()
            .map(|entry| entry["lexical_dir"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        listed.sort();
        assert_eq!(
            on_disk, listed,
            "only the folders the manifest lists should remain after an owner start"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reveals_bug_running_owner_keeps_rebuilt_segments_off_disk_and_old_folders_on_disk() {
        let root = board_test_root("lexical-folder-runtime");
        fs::create_dir_all(&root).unwrap();
        let mut owner = open_workspace_memory_owner(&root, SHARED_MEMORY_DIR, &[], || {
            Ok(vec![document(
                "workspace-initial",
                "docs/readme.md",
                "guide",
            )])
        })
        .unwrap();
        // One running owner rebuilds the session segment on every change,
        // through the same staged write and background publication the
        // resident uses.
        for content in ["first capture", "second capture", "third capture"] {
            let mut turn = document("session-turn", "session/turn.md", content);
            turn.group_id = Some("session-a".to_string());
            owner.stage_upsert_batch(vec![turn]).unwrap();
            owner.begin_checkpoint_publication().unwrap();
            owner.wait_publication().unwrap();
        }

        let live = owner.store.segment_lexical_dir_names();
        assert!(
            live.iter().all(Option::is_some),
            "rebuilt segments should keep their lexical index on disk, got {live:?}"
        );
        let mut live = live.into_iter().flatten().collect::<Vec<_>>();
        live.sort();
        let memory_root = root.join(".membrick").join(SHARED_MEMORY_DIR);
        let mut on_disk = fs::read_dir(memory_root.join("segment-lexical"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        on_disk.sort();
        assert_eq!(
            on_disk, live,
            "a folder no snapshot uses should be removed while the owner runs"
        );
        drop(owner);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn only_one_resident_can_own_a_project_at_a_time() {
        let root = board_test_root("exclusive-resident-owner");
        fs::create_dir_all(&root).unwrap();
        let first = WorkspaceOwnerLock::acquire(&root).unwrap();
        assert!(WorkspaceOwnerLock::acquire(&root).is_err());
        drop(first);
        // A child that another test is starting can hold a copy of the lock
        // between fork and exec, so the release may show a moment late.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while WorkspaceOwnerLock::acquire(&root).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the released owner lock is still held"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shared_memory_lock_preserves_concurrent_provider_writes() {
        const WRITERS: usize = 6;
        let root = board_test_root("provider-memory-race");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRITERS));

        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let root = root.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    with_shared_memory_service(&root, |service| {
                        let id = format!("provider-memory-{writer}");
                        let content = format!("concurrent provider capture {writer}");
                        service.upsert(document(
                            &id,
                            &format!("provider://session/{writer}"),
                            &content,
                        ));
                        service.refresh_index()
                    })
                    .unwrap();
                })
            })
            .collect();

        for writer in writers {
            writer.join().unwrap();
        }

        with_shared_memory_service(&root, |service| {
            for writer in 0..WRITERS {
                let id = format!("provider-memory-{writer}");
                let document = service
                    .source_document_by_id(&id)
                    .unwrap_or_else(|| panic!("concurrent write {id} was lost"));
                assert_eq!(
                    document.content,
                    format!("concurrent provider capture {writer}")
                );
            }
            Ok(())
        })
        .unwrap();

        let _ = fs::remove_dir_all(root);
    }

    fn document(doc_id: &str, source: &str, content: &str) -> SourceDocument {
        SourceDocument {
            doc_id: doc_id.to_string(),
            source: source.to_string(),
            content: content.into(),
            concept: "test".to_string(),
            group_id: None,
            filters: BTreeMap::new(),
            headings: vec![],
            links: vec![],
            timestamp: None,
            doc_length: content.len(),
            author_agent: None,
            key_phrases: Vec::new(),
            key_phrase_extraction_hash: String::new(),
        }
    }

    #[test]
    fn file_notes_survive_the_rescan_at_startup() {
        let root = board_test_root("file-notes-restart");
        fs::create_dir_all(root.join("docs")).unwrap();
        let open = || {
            open_workspace_memory_owner(&root, SHARED_MEMORY_DIR, &[], || {
                let read = |path: &str| {
                    let content = fs::read_to_string(root.join(path)).unwrap();
                    document(path, path, &content)
                };
                Ok(vec![read("docs/guide.md"), read("docs/other.md")])
            })
            .unwrap()
        };
        fs::write(root.join("docs/guide.md"), "Requests are retried.").unwrap();
        fs::write(root.join("docs/other.md"), "First version.").unwrap();
        let mut owner = open();
        // The note cites a captured memory, which is in the other store.
        owner
            .stage_upsert_batch(vec![document("decision", "session/turn", "Three retries.")])
            .unwrap();
        owner.flush().unwrap();
        let hash = |document: Option<&SourceDocument>| {
            crate::source::source_document_hash(document.unwrap()).unwrap()
        };
        let guide = |owner: &MemoryService| {
            owner
                .memory_store(MemoryStore::Workspace)
                .source_document_by_id("docs/guide.md")
                .unwrap()
                .clone()
        };
        let proposal = crate::source::SourceDocumentEnrichment {
            doc_id: "docs/guide.md".into(),
            expected_source_hash: hash(Some(&guide(&owner))),
            key_phrases: vec![crate::source::KeyPhrase {
                text: "retry ceiling".into(),
                kind: "thing".into(),
                origin: None,
            }],
            session_conclusion: None,
            headings: vec![],
            links: vec![],
            supersedes_document_id: None,
            evidence: vec![crate::source::SourceDocumentEvidence {
                doc_id: "decision".into(),
                expected_source_hash: hash(owner.source_document_by_id("decision")),
            }],
        };
        owner
            .enrich_source_documents_for_operation(vec![proposal], Some("note"))
            .unwrap();
        owner
            .memory_store_mut(MemoryStore::Workspace)
            .flush()
            .unwrap();
        let recorded_at = |document: SourceDocument| {
            document.filters[crate::pipeline::RECORDED_AT_FILTER].clone()
        };
        let recorded_first = recorded_at(guide(&owner));
        drop(owner);
        std::thread::sleep(Duration::from_millis(5));

        fs::write(root.join("docs/other.md"), "Second version, now longer.").unwrap();
        let owner = open();
        let other = owner
            .memory_store(MemoryStore::Workspace)
            .source_document_by_id("docs/other.md")
            .unwrap();
        assert!(other.content.contains("Second version"));
        assert!(guide(&owner)
            .key_phrases
            .iter()
            .any(|phrase| phrase.text == "retry ceiling"));
        assert_eq!(recorded_at(guide(&owner)), recorded_first);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_documents_are_shared_without_copying_provider_indexes() {
        let temp_base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let root = temp_base.join(format!(
            "membrick-workspace-memory-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        // Legacy per-provider silos, as written by older Membrick versions.
        for (memory_name, id) in [
            ("codex-memory", "codex-session"),
            ("claude-memory", "claude-session"),
        ] {
            let memory_root = root.join(".membrick").join(memory_name);
            let mut memory = IndexStore::at_path(&memory_root, segmented_store_options()).unwrap();
            memory.upsert(document(id, &format!("{memory_name}://session"), id));
            memory.refresh().unwrap();
        }

        // Opening with the shared dir migrates the silos and composes one
        // store where every provider's memories are visible.
        let shared = open_workspace_memory_store(&root, SHARED_MEMORY_DIR, &[], || {
            Ok(vec![document(
                "workspace-guide",
                "docs/guide.md",
                "shared workspace architecture",
            )])
        })
        .unwrap();

        assert!(root
            .join(".membrick/workspace-memory/metadata.json")
            .is_file());
        assert!(!root.join(".membrick/codex-memory").exists());
        assert!(!root.join(".membrick/claude-memory").exists());
        assert!(shared.source_document_by_id("workspace-guide").is_some());
        assert!(shared.source_document_by_id("codex-session").is_some());
        assert!(shared.source_document_by_id("claude-session").is_some());

        // Second open reuses the migrated state without re-running migration.
        let reopened = open_workspace_memory_store(&root, SHARED_MEMORY_DIR, &[], || {
            panic!("the current workspace store must be reused")
        })
        .unwrap();
        assert!(reopened.source_document_by_id("codex-session").is_some());
        assert!(reopened.source_document_by_id("claude-session").is_some());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_state_tracks_every_scanned_source_format() {
        let root = board_test_root("state-formats");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("guide.md"), "# Guide").unwrap();

        let mut previous = workspace_state(&root, &[]).unwrap();
        for (name, bytes) in [
            ("page.html", b"<h1>Page</h1>".as_slice()),
            ("old.htm", b"<p>Old</p>".as_slice()),
            ("notes.txt", b"Notes".as_slice()),
            ("photo.JPG", [0xFF, 0xD8].as_slice()),
            ("diagram.png", [0x89, 0x50].as_slice()),
        ] {
            fs::write(root.join(name), bytes).unwrap();
            let next = workspace_state(&root, &[]).unwrap();
            assert_ne!(next, previous, "adding {name} must change the workspace state");
            previous = next;
        }
        for name in ["main.rs", "animation.gif"] {
            fs::write(root.join(name), "unrelated").unwrap();
            assert_eq!(
                workspace_state(&root, &[]).unwrap(),
                previous,
                "adding {name} must not"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn migration_preserves_provider_integration_state() {
        use crate::integrations::session_recording::{membrick_enabled, set_membrick_state};

        let temp_base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let root = temp_base.join(format!(
            "membrick-migration-state-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        // A provider disabled under the old layout: state file lives in the
        // legacy directory, which holds no memory documents.
        let legacy = root.join(".membrick").join("codex-memory");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("integration.json"),
            r#"{"enabled": false, "provider": "codex"}"#,
        )
        .unwrap();

        migrate_legacy_provider_memory_dirs(&root).unwrap();

        // The legacy directory is gone, but the disabled state survived at the
        // new location instead of being silently reset to enabled.
        assert!(!legacy.exists());
        assert!(root
            .join(".membrick/codex-state/integration.json")
            .is_file());
        assert!(!membrick_enabled(RecordingProvider::Codex, &root).unwrap());

        // The new location round-trips through the public state API.
        set_membrick_state(RecordingProvider::Codex, &root, true).unwrap();
        assert!(membrick_enabled(RecordingProvider::Codex, &root).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn migration_normalizes_legacy_provider_filters() {
        use crate::integrations::mcp_tools::search_provider_filters;
        use crate::query_plan::PreparedQuery;
        use serde_json::json;

        let temp_base = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let root = temp_base.join(format!(
            "membrick-migration-provider-filter-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        // Legacy silos, as written by older Membrick versions: documents carry
        // the old `filters.integration` key (values like "claude-code", not
        // the canonical "claude") instead of `filters.provider`.
        fn legacy_document(doc_id: &str, integration: &str) -> SourceDocument {
            let mut doc = document(
                doc_id,
                &format!("{integration}://session"),
                "The deployment pipeline codename is cobalt",
            );
            doc.filters
                .insert("integration".to_string(), integration.to_string());
            doc
        }

        for (memory_name, doc_id, integration) in [
            ("codex-memory", "legacy-codex-memory", "codex"),
            ("claude-memory", "legacy-claude-memory", "claude-code"),
        ] {
            let memory_root = root.join(".membrick").join(memory_name);
            let mut memory = IndexStore::at_path(&memory_root, segmented_store_options()).unwrap();
            memory.upsert(legacy_document(doc_id, integration));
            memory.refresh().unwrap();
        }

        migrate_legacy_provider_memory_dirs(&root).unwrap();

        let shared_root = root.join(".membrick").join(SHARED_MEMORY_DIR);
        let mut shared = IndexStore::at_path(&shared_root, segmented_store_options()).unwrap();

        // Metadata was normalized to the canonical provider values.
        for (doc_id, provider) in [
            ("legacy-codex-memory", "codex"),
            ("legacy-claude-memory", "claude"),
        ] {
            let doc = shared.source_document_by_id(doc_id).unwrap();
            assert_eq!(
                doc.filters.get("provider").map(String::as_str),
                Some(provider),
                "{doc_id} was not stamped with the canonical provider"
            );
            assert!(
                !doc.filters.contains_key("integration"),
                "{doc_id} still carries the legacy integration filter"
            );
        }

        // The MCP provider filter finds the migrated memories.
        for (provider, doc_id) in [
            ("codex", "legacy-codex-memory"),
            ("claude", "legacy-claude-memory"),
        ] {
            let filters =
                search_provider_filters(&json!({"query": "x", "provider": provider})).unwrap();
            let hits = shared
                .query_prepared(
                    &PreparedQuery::new("deployment pipeline codename"),
                    10,
                    &filters,
                )
                .unwrap();
            assert_eq!(
                hits.iter()
                    .map(|hit| hit.doc_id.as_str())
                    .collect::<Vec<_>>(),
                vec![doc_id],
                "provider filter {provider:?} missed its migrated memory"
            );
        }

        // Unfiltered search still sees the whole shared pool.
        let unfiltered = shared
            .query_prepared(
                &PreparedQuery::new("deployment pipeline codename"),
                10,
                &BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(unfiltered.len(), 2);

        let _ = fs::remove_dir_all(root);
    }

    fn write_lock_test_root(name: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(
                "membrick-{name}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
    }

    /// A second writer must time out instead of hanging forever when the
    /// write lock is held by a genuinely concurrent writer. (A crashed
    /// holder is covered by
    /// `shared_store_write_lock_survives_crashed_holder`: the kernel
    /// releases its lock on death.)
    #[test]
    fn shared_store_write_lock_times_out_when_held() {
        let root = write_lock_test_root("write-lock-held");
        let memory_root = shared_memory_root(&root);
        fs::create_dir_all(&memory_root).expect("lock dir");
        let lock_path = memory_root.join(".board-operation.lock");
        let _held = acquire_file_lock(
            &lock_path,
            Duration::from_secs(30),
            Duration::from_millis(50),
            "test-held lock",
        )
        .expect("first acquire");
        let error = with_shared_memory_service(&root, |_| Ok(())).unwrap_err();
        assert!(
            error.to_string().contains("timed out"),
            "expected a timeout error, got: {error:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Sequential writes through the helper both succeed (the lock is
    /// released between calls — no self-deadlock) and land on disk,
    /// visible to a fresh opener.
    #[test]
    fn shared_store_write_persists_and_releases_lock() {
        let root = write_lock_test_root("write-lock-persist");
        with_shared_memory_service(&root, |store| {
            store.upsert(document("doc-1", "test", "persistent content"));
            store.refresh_index()
        })
        .expect("first write");
        with_shared_memory_service(&root, |store| {
            store.upsert(document("doc-2", "test", "more content"));
            store.refresh_index()
        })
        .expect("second write");
        // The lock file itself is never deleted — only the lock state
        // matters — so assert prompt re-acquisition instead of absence.
        let start = std::time::Instant::now();
        with_shared_memory_service(&root, |_| Ok(())).expect("re-acquire after release");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "lock was not released promptly"
        );
        let store = MemoryService::at_path(shared_memory_root(&root), segmented_store_options())
            .expect("reopen");
        assert!(store.source_document_by_id("doc-1").is_some());
        assert!(store.source_document_by_id("doc-2").is_some());
        let _ = fs::remove_dir_all(&root);
    }

    /// A SIGKILLed lock holder must not wedge the store: the kernel
    /// releases the lock on process death, so a fresh writer re-acquires
    /// promptly. (With a create_new + Drop-remove scheme this test fails:
    /// the orphaned lock file makes every later acquisition time out.)
    #[cfg(unix)]
    #[test]
    fn shared_store_write_lock_survives_crashed_holder() {
        use std::process::Command;
        // Child mode: the re-executed test binary holds the lock, signals
        // readiness, then sleeps until killed.
        if std::env::var_os("MEMBRICK_LOCK_CRASH_CHILD").is_some() {
            let root = std::path::PathBuf::from(
                std::env::var("MEMBRICK_LOCK_CRASH_ROOT").expect("crash child root"),
            );
            let ready = root.join("holder-ready");
            let _ = with_shared_memory_service(&root, |_| {
                fs::write(&ready, b"ready").expect("signal readiness");
                std::thread::sleep(Duration::from_secs(120));
                Ok(())
            });
            return;
        }
        let root = write_lock_test_root("write-lock-crash");
        fs::create_dir_all(&root).expect("crash test root");
        let exe = std::env::current_exe().expect("test binary path");
        let mut child = Command::new(exe)
            .arg("--exact")
            .arg(
                "memory_api::workspace::tests::\
                 shared_store_write_lock_survives_crashed_holder",
            )
            .arg("--nocapture")
            .env("MEMBRICK_LOCK_CRASH_CHILD", "1")
            .env("MEMBRICK_LOCK_CRASH_ROOT", &root)
            .spawn()
            .expect("spawn crash child");
        // Wait until the child actually holds the lock.
        let ready = root.join("holder-ready");
        let start = std::time::Instant::now();
        while !ready.exists() {
            if start.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                panic!("crash child never acquired the lock");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // SIGKILL: no Drop runs, no userspace cleanup is possible.
        unsafe {
            assert_eq!(libc::kill(child.id() as libc::pid_t, libc::SIGKILL), 0);
        }
        let _ = child.wait();
        // Re-acquisition must succeed promptly — well under the ~10s
        // contention timeout.
        let start = std::time::Instant::now();
        with_shared_memory_service(&root, |_| Ok(())).expect("re-acquire after crash");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "lock was not released by the kernel after holder death"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
