//! Stores written before record files kept their records as JSON: 64 files
//! under `records-shards/`, and before that one `records.json`.
//!
//! The first start converts such a store and moves the JSON to a backup
//! folder. As long as JSON is in its original place it is the truth, so a
//! conversion that stops partway is simply done again.

use super::record_files::{open_record_files, plan_record_files, write_record_files};
use super::{
    chunk_lifecycle_path, current_store_metadata, persist_store_metadata, store_layout_is_json, write_text_file_atomic,
    ChunkLifecycleMeta, PersistedSemanticRecords, PipelineOptions, StorePaths,
    CHUNK_LIFECYCLE_FILE, JSON_LAYOUT_VERSION, STORE_SCHEMA_VERSION,
};
use crate::index::DocRecord;
use anyhow::{Context, Result};
use fs4::fs_std::FileExt;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SINGLE_FILE: &str = "records.json";
const SHARD_COUNT: usize = 64;
const SHARD_DIR: &str = "records-shards";
const SHARD_MANIFEST_FILE: &str = "manifest.json";
const BACKUP_DIR: &str = "json-backup";
const LOCK_FILE: &str = ".json-upgrade.lock";

#[derive(serde::Deserialize)]
struct ShardManifest {
    schema_version: u32,
    layout_version: String,
    /// The file for each shard, or `None` for a shard with no records.
    files: Vec<Option<String>>,
}

#[derive(Default)]
pub(crate) struct JsonRecords {
    pub(crate) records: Vec<DocRecord>,
    chunk_lifecycle: Vec<ChunkLifecycleMeta>,
}

fn read_shard_manifest(shard_dir: &Path) -> Result<Option<ShardManifest>> {
    let manifest_path = shard_dir.join(SHARD_MANIFEST_FILE);
    let text = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let manifest: ShardManifest = serde_json::from_str(&text)?;
    anyhow::ensure!(
        manifest.schema_version == STORE_SCHEMA_VERSION
            && manifest.layout_version == JSON_LAYOUT_VERSION
            && manifest.files.len() == SHARD_COUNT
            && manifest.files.iter().flatten().all(|name| {
                Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
                    && name != SHARD_MANIFEST_FILE
            }),
        "unsupported record shard manifest at {}",
        manifest_path.display()
    );
    Ok(Some(manifest))
}

fn read_json_file(path: &Path) -> Result<JsonRecords> {
    // Parsing from memory is faster than parsing from a stream.
    let bytes = fs::read(path).with_context(|| path.display().to_string())?;
    let persisted: PersistedSemanticRecords =
        serde_json::from_slice(&bytes).with_context(|| path.display().to_string())?;
    anyhow::ensure!(
        persisted.schema_version == STORE_SCHEMA_VERSION
            && persisted.layout_version == JSON_LAYOUT_VERSION,
        "unsupported version {} {} at {}",
        persisted.schema_version,
        persisted.layout_version,
        path.display()
    );
    Ok(JsonRecords {
        records: persisted.records.into_iter().map(Into::into).collect(),
        chunk_lifecycle: persisted.chunk_lifecycle,
    })
}

/// The records of a store that still has its JSON files, or `None`.
pub(crate) fn read_json_records(semantic_dir: &Path) -> Result<Option<JsonRecords>> {
    let shard_dir = semantic_dir.join(SHARD_DIR);
    if let Some(manifest) = read_shard_manifest(&shard_dir)? {
        let shards = manifest
            .files
            .par_iter()
            .flatten()
            .map(|name| Ok(read_json_file(&shard_dir.join(name))?.records))
            .collect::<Result<Vec<_>>>()?;
        return Ok(Some(JsonRecords {
            records: shards.into_iter().flatten().collect(),
            chunk_lifecycle: Vec::new(),
        }));
    }
    let single = semantic_dir.join(SINGLE_FILE);
    if single.exists() {
        return read_json_file(&single).map(Some);
    }
    Ok(None)
}

fn has_json_records(semantic_dir: &Path) -> bool {
    semantic_dir
        .join(SHARD_DIR)
        .join(SHARD_MANIFEST_FILE)
        .exists()
        || semantic_dir.join(SINGLE_FILE).exists()
}

/// Bring a store written by an older version to the current layout.
pub(crate) fn upgrade_json_store(paths: &StorePaths, options: &PipelineOptions) -> Result<()> {
    let Some(semantic_dir) = paths.semantic_dir.as_deref() else {
        return Ok(());
    };
    if !has_json_records(semantic_dir) {
        // A store of the older layout without records has nothing to convert.
        if store_layout_is_json(paths)? {
            persist_store_metadata(paths, options)?;
        }
        return Ok(());
    }
    // The project's owner lock keeps other processes out. This one covers two
    // openings of the same store inside the owner.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(semantic_dir.join(LOCK_FILE))?;
    lock.lock_exclusive()?;
    let Some(json) = read_json_records(semantic_dir)? else {
        return Ok(());
    };

    let records = json
        .records
        .into_iter()
        .map(|record| (record.doc_id.clone(), Arc::new(record)))
        .collect::<HashMap<_, _>>();
    let records = Arc::new(records);
    let plan = plan_record_files(&records, None);
    write_record_files(semantic_dir, &plan)?.commit()?;
    let lifecycle_path = chunk_lifecycle_path(paths).expect("the store has a semantic folder");
    if !json.chunk_lifecycle.is_empty() && !lifecycle_path.exists() {
        write_text_file_atomic(
            &lifecycle_path,
            &serde_json::to_string(&json.chunk_lifecycle)?,
        )?;
    }
    check_conversion(semantic_dir, &records)?;
    let backup = back_up_json(paths, options, semantic_dir)?;
    tracing::info!(
        records = records.len(),
        "converted the store to record files; the JSON files are kept in {}",
        backup.display()
    );
    Ok(())
}

/// Read the new files back before the JSON is put aside.
fn check_conversion(
    semantic_dir: &Path,
    records: &HashMap<String, Arc<DocRecord>>,
) -> Result<()> {
    let written = open_record_files(semantic_dir)?.context("the converted store has no files")?;
    let same = |doc_id: &String, record: &Arc<DocRecord>| {
        written.records.get(doc_id).is_some_and(|written| {
            written.content == record.content && written.stored.bytes() == record.stored.bytes()
        })
    };
    anyhow::ensure!(
        written.records.len() == records.len()
            && records.iter().all(|(doc_id, record)| same(doc_id, record)),
        "the converted records do not match the JSON records at {}",
        semantic_dir.display()
    );
    Ok(())
}

/// Move the JSON files, with the metadata an older version needs to read them,
/// to a folder of their own. Moving the files that were read ends the
/// conversion, so that is the last step.
fn back_up_json(
    paths: &StorePaths,
    options: &PipelineOptions,
    semantic_dir: &Path,
) -> Result<PathBuf> {
    let mut backup = semantic_dir.join(BACKUP_DIR);
    let mut number = 1;
    while backup.exists() {
        number += 1;
        backup = semantic_dir.join(format!("{BACKUP_DIR}-{number}"));
    }
    fs::create_dir_all(&backup)?;
    let lifecycle = semantic_dir.join(CHUNK_LIFECYCLE_FILE);
    if lifecycle.exists() {
        fs::copy(&lifecycle, backup.join(CHUNK_LIFECYCLE_FILE))?;
    }
    let mut metadata = current_store_metadata(options);
    metadata.layout_version = JSON_LAYOUT_VERSION.to_string();
    write_text_file_atomic(
        &backup.join("metadata.json"),
        &serde_json::to_string_pretty(&metadata)?,
    )?;
    // From here on an older version refuses the store instead of adding to
    // JSON files that are about to move.
    persist_store_metadata(paths, options)?;
    let mut moves = [SINGLE_FILE, SHARD_DIR];
    if !semantic_dir
        .join(SHARD_DIR)
        .join(SHARD_MANIFEST_FILE)
        .exists()
    {
        moves.reverse();
    }
    for name in moves {
        let from = semantic_dir.join(name);
        if from.exists() {
            fs::rename(&from, backup.join(name))
                .with_context(|| format!("{} cannot be moved", from.display()))?;
        }
    }
    Ok(backup)
}
