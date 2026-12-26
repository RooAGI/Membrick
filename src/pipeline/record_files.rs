//! The files that hold saved records.
//!
//! Each file holds many records, the records of one session next to each
//! other. A file is written once and never changed: a checkpoint writes the
//! records that changed to new files and stops using the files they were in.
//! `manifest.json` names the files in use and is replaced last, so a
//! checkpoint that stops partway leaves the previous one whole.
//!
//! One file, with every number in little-endian order:
//!
//! ```text
//! MAGIC
//! per record: its `Details` buffer, starting at a multiple of 8, then its text
//! `Directory` buffer: the other fields of each record, and where the rest is
//! footer: directory offset (u64), directory length (u64),
//!         CRC-32 of everything before it (u32), MAGIC
//! ```
//!
//! See `schemas/record_format.fbs` for the buffers.

use super::{reconstructed_concept, write_bytes_file_atomic, write_text_file_atomic};
use super::{STORE_LAYOUT_VERSION, STORE_SCHEMA_VERSION};
use crate::index::{DocRecord, KeyPhraseView, SharedText, StoredDetails, VERIFIER_OPTIONS};
use crate::interned_text::InternedText;
use crate::mapped_file::MappedFile;
use crate::record_format as format;
use crate::source::SourceDocument;
use anyhow::{Context, Result};
use flatbuffers::FlatBufferBuilder;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RECORD_FILE_DIR: &str = "record-files";
const RECORD_FILE_MANIFEST: &str = "manifest.json";
const RECORD_FILE_EXTENSION: &str = "records";
const MAGIC: [u8; 8] = *b"MBRECS01";
const FOOTER_LEN: usize = 8 + 8 + 4 + MAGIC.len();
/// Changing one record rewrites its file, so files stay small. A record that
/// is larger on its own gets a file of its own.
const FILE_TARGET_BYTES: usize = 8 * 1024 * 1024;
/// A checkpoint also takes in files up to the size of what it writes, so many
/// small checkpoints do not leave many small files. Files above this size are
/// not worth writing again.
const MERGE_BELOW_BYTES: usize = FILE_TARGET_BYTES / 2;
/// Files up to this size are always taken in: writing them again costs less
/// than opening them at every start.
const ALWAYS_MERGE_BYTES: usize = 64 * 1024;

/// One file in use.
#[derive(Clone, Debug)]
pub(crate) struct SavedFile {
    pub(crate) name: String,
    /// The sum of [`stored_bytes`] over its records.
    pub(crate) record_bytes: usize,
    pub(crate) doc_ids: Arc<[InternedText]>,
}

/// What is on disk: the records as they were saved, and their files.
#[derive(Debug)]
pub(crate) struct SavedRecords {
    pub(crate) records: Arc<HashMap<String, Arc<DocRecord>>>,
    pub(crate) files: Vec<SavedFile>,
}

/// The files one checkpoint keeps, and the records it writes to new ones.
pub(crate) struct RecordFilePlan {
    records: Arc<HashMap<String, Arc<DocRecord>>>,
    pub(crate) keep: Vec<SavedFile>,
    pub(crate) write: Vec<Vec<Arc<DocRecord>>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RecordFileManifest {
    schema_version: u32,
    layout_version: String,
    generation: u64,
    files: Vec<String>,
}

pub(crate) fn record_file_dir(semantic_dir: &Path) -> PathBuf {
    semantic_dir.join(RECORD_FILE_DIR)
}

fn read_manifest(dir: &Path) -> Result<Option<RecordFileManifest>> {
    let path = dir.join(RECORD_FILE_MANIFEST);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| path.display().to_string()),
    };
    let manifest: RecordFileManifest =
        serde_json::from_str(&text).with_context(|| path.display().to_string())?;
    anyhow::ensure!(
        manifest.schema_version == STORE_SCHEMA_VERSION
            && manifest.layout_version == STORE_LAYOUT_VERSION
            && manifest.files.iter().all(|name| {
                Path::new(name).file_name() == Some(std::ffi::OsStr::new(name))
                    && name != RECORD_FILE_MANIFEST
            }),
        "unsupported record file manifest at {}",
        path.display()
    );
    Ok(Some(manifest))
}

fn stored_bytes(record: &DocRecord) -> usize {
    record.stored.bytes().len() + record.content.len()
}

fn saved_file<'a>(
    name: String,
    records: impl Iterator<Item = &'a DocRecord> + Clone,
) -> SavedFile {
    SavedFile {
        name,
        record_bytes: records.clone().map(stored_bytes).sum(),
        doc_ids: records
            .map(|record| InternedText::from(&record.doc_id))
            .collect(),
    }
}

/// Decide what a checkpoint of `records` has to write. With nothing saved
/// yet, that is every record.
pub(crate) fn plan_record_files(
    records: &Arc<HashMap<String, Arc<DocRecord>>>,
    saved: Option<&SavedRecords>,
) -> RecordFilePlan {
    let is_saved = |doc_id: &str, record: &Arc<DocRecord>| {
        saved
            .and_then(|saved| saved.records.get(doc_id))
            .is_some_and(|previous| Arc::ptr_eq(previous, record))
    };
    let mut write = records
        .iter()
        .filter(|(doc_id, record)| !is_saved(doc_id, record))
        .map(|(_, record)| Arc::clone(record))
        .collect::<Vec<_>>();
    let mut take = |file: &SavedFile| {
        let unchanged = file.doc_ids.iter().filter_map(|doc_id| {
            let record = records.get(doc_id.as_str())?;
            is_saved(doc_id, record).then(|| Arc::clone(record))
        });
        write.extend(unchanged);
    };
    // A file with a changed or removed record is replaced.
    let mut keep = Vec::new();
    for file in saved.map_or(&[][..], |saved| &saved.files) {
        let current = file.doc_ids.iter().all(|doc_id| {
            records
                .get(doc_id.as_str())
                .is_some_and(|record| is_saved(doc_id, record))
        });
        if current {
            keep.push(file.clone());
        } else {
            take(file);
        }
    }
    keep.sort_by_key(|file| file.record_bytes);
    let mut merged = 0;
    if !write.is_empty() {
        let mut total = write.iter().map(|record| stored_bytes(record)).sum::<usize>();
        for file in &keep {
            if file.record_bytes > total.max(ALWAYS_MERGE_BYTES)
                || file.record_bytes > MERGE_BELOW_BYTES
            {
                break;
            }
            total += file.record_bytes;
            merged += 1;
        }
    }
    for file in keep.drain(..merged) {
        write.extend(
            file.doc_ids
                .iter()
                .filter_map(|doc_id| records.get(doc_id.as_str()).cloned()),
        );
    }

    write.sort_by(|a, b| (&a.group_id, &a.doc_id).cmp(&(&b.group_id, &b.doc_id)));
    let mut files: Vec<Vec<Arc<DocRecord>>> = Vec::new();
    let mut file_bytes = 0;
    for record in write {
        let bytes = stored_bytes(&record);
        match files.last_mut() {
            Some(file) if file_bytes + bytes <= FILE_TARGET_BYTES => {
                file.push(record);
                file_bytes += bytes;
            }
            _ => {
                files.push(vec![record]);
                file_bytes = bytes;
            }
        }
    }
    RecordFilePlan {
        records: Arc::clone(records),
        keep,
        write: files,
    }
}

/// Write the new files of `plan`. They are not in use until
/// [`WrittenRecordFiles::commit`].
pub(crate) fn write_record_files(
    semantic_dir: &Path,
    plan: &RecordFilePlan,
) -> Result<WrittenRecordFiles> {
    let dir = record_file_dir(semantic_dir);
    fs::create_dir_all(&dir)?;
    let previous = read_manifest(&dir)?;
    let in_use = previous
        .as_ref()
        .map(|manifest| manifest.files.iter().collect::<HashSet<_>>())
        .unwrap_or_default();
    if let Some(missing) = plan.keep.iter().find(|file| !in_use.contains(&file.name)) {
        anyhow::bail!(
            "record file {} is not in use at {}",
            missing.name,
            dir.display()
        );
    }
    let generation = previous.map_or(0, |manifest| manifest.generation) + 1;
    let written = plan
        .write
        .par_iter()
        .enumerate()
        .map(|(number, records)| {
            let name = format!("{generation}-{number}.{RECORD_FILE_EXTENSION}");
            write_bytes_file_atomic(&dir.join(&name), &encode_record_file(records))?;
            Ok(saved_file(name, records.iter().map(AsRef::as_ref)))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut files = plan.keep.clone();
    files.extend(written);
    Ok(WrittenRecordFiles {
        dir,
        generation,
        saved: SavedRecords {
            records: Arc::clone(&plan.records),
            files,
        },
    })
}

pub(crate) struct WrittenRecordFiles {
    dir: PathBuf,
    generation: u64,
    saved: SavedRecords,
}

impl WrittenRecordFiles {
    /// Put the files in use, then delete the ones no longer in use.
    pub(crate) fn commit(self) -> Result<SavedRecords> {
        let manifest = RecordFileManifest {
            schema_version: STORE_SCHEMA_VERSION,
            layout_version: STORE_LAYOUT_VERSION.to_string(),
            generation: self.generation,
            files: self
                .saved
                .files
                .iter()
                .map(|file| file.name.clone())
                .collect(),
        };
        write_text_file_atomic(
            &self.dir.join(RECORD_FILE_MANIFEST),
            &serde_json::to_string(&manifest)?,
        )?;
        remove_unused_files(&self.dir, &manifest);
        Ok(self.saved)
    }
}

/// Includes files left by a checkpoint that stopped before its manifest was
/// written. Windows refuses to delete a file that is still read in place, so
/// a file that cannot be deleted is left for a later checkpoint.
fn remove_unused_files(dir: &Path, manifest: &RecordFileManifest) {
    let in_use = manifest
        .files
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let unused = path
            .extension()
            .is_some_and(|extension| extension == RECORD_FILE_EXTENSION)
            && name.to_str().is_some_and(|name| !in_use.contains(name));
        if unused {
            if let Err(error) = fs::remove_file(&path) {
                tracing::debug!("record file {} stays for now: {error}", path.display());
            }
        }
    }
}

/// Every saved record, or `None` when the store has no record files.
pub(crate) fn open_record_files(semantic_dir: &Path) -> Result<Option<SavedRecords>> {
    let dir = record_file_dir(semantic_dir);
    let Some(manifest) = read_manifest(&dir)? else {
        return Ok(None);
    };
    let opened = manifest
        .files
        .par_iter()
        .map(|name| {
            let path = dir.join(name);
            open_record_file(&path)
                .with_context(|| format!("record file {} cannot be read", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut records = HashMap::with_capacity(opened.iter().map(Vec::len).sum());
    let mut files = Vec::with_capacity(opened.len());
    for (name, file_records) in manifest.files.into_iter().zip(opened) {
        files.push(saved_file(name, file_records.iter()));
        for record in file_records {
            let doc_id = record.doc_id.clone();
            if records.insert(doc_id, Arc::new(record)).is_some() {
                anyhow::bail!("a record is in two files at {}", dir.display());
            }
        }
    }
    Ok(Some(SavedRecords {
        records: Arc::new(records),
        files,
    }))
}

fn encode_record_file(records: &[Arc<DocRecord>]) -> Vec<u8> {
    fn align(bytes: &mut Vec<u8>) {
        bytes.resize(bytes.len().next_multiple_of(8), 0);
    }
    fn append(bytes: &mut Vec<u8>, part: &[u8]) -> Range<usize> {
        let start = bytes.len();
        bytes.extend_from_slice(part);
        start..bytes.len()
    }
    let size = records.iter().map(|record| stored_bytes(record)).sum::<usize>();
    let mut bytes = Vec::with_capacity(size + records.len() * 512);
    bytes.extend_from_slice(&MAGIC);
    let mut builder = FlatBufferBuilder::new();
    let mut entries = Vec::with_capacity(records.len());
    for record in records {
        align(&mut bytes);
        let details = append(&mut bytes, record.stored.bytes());
        let text = append(&mut bytes, record.content.as_bytes());
        entries.push(record_entry(&mut builder, record, details, text));
    }
    let entries = builder.create_vector(&entries);
    let layout_version = builder.create_string(STORE_LAYOUT_VERSION);
    let directory = format::Directory::create(
        &mut builder,
        &format::DirectoryArgs {
            schema_version: STORE_SCHEMA_VERSION,
            layout_version: Some(layout_version),
            records: Some(entries),
        },
    );
    builder.finish_minimal(directory);
    align(&mut bytes);
    let directory = append(&mut bytes, builder.finished_data());
    bytes.extend_from_slice(&(directory.start as u64).to_le_bytes());
    bytes.extend_from_slice(&(directory.len() as u64).to_le_bytes());
    let checksum = crc32fast::hash(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes.extend_from_slice(&MAGIC);
    bytes
}

fn record_entry<'b>(
    builder: &mut FlatBufferBuilder<'b>,
    record: &DocRecord,
    details: Range<usize>,
    text: Range<usize>,
) -> flatbuffers::WIPOffset<format::RecordEntry<'b>> {
    let filters = record
        .filters
        .iter()
        .map(|(name, value)| {
            let args = format::FilterArgs {
                name: Some(builder.create_string(name)),
                value: Some(builder.create_string(value)),
            };
            format::Filter::create(builder, &args)
        })
        .collect::<Vec<_>>();
    let headings = record
        .headings
        .iter()
        .map(|heading| builder.create_string(heading))
        .collect::<Vec<_>>();
    let links = record
        .links
        .iter()
        .map(|link| builder.create_string(link))
        .collect::<Vec<_>>();
    let mut optional =
        |text: &Option<String>| text.as_deref().map(|text| builder.create_string(text));
    let group_id = optional(&record.group_id);
    let timestamp = optional(&record.timestamp);
    let author_agent = optional(&record.author_agent);
    let probable_topic = optional(&record.probable_topic);
    let doc_type_guess = optional(&record.doc_type_guess);
    let args = format::RecordEntryArgs {
        doc_id: Some(builder.create_string(&record.doc_id)),
        source: Some(builder.create_string(&record.source)),
        group_id,
        timestamp,
        author_agent,
        doc_length: record.doc_length as u64,
        headings: Some(builder.create_vector(&headings)),
        links: Some(builder.create_vector(&links)),
        filters: Some(builder.create_vector(&filters)),
        probable_topic,
        doc_type_guess,
        key_phrase_extraction_hash: Some(builder.create_string(&record.key_phrase_extraction_hash)),
        content_hash: Some(builder.create_string(&record.content_hash)),
        details_offset: details.start as u64,
        details_len: details.len() as u64,
        text_offset: text.start as u64,
        text_len: text.len() as u64,
    };
    format::RecordEntry::create(builder, &args)
}

/// The records of one file. Everything is checked here, once, so they can
/// later be read in place without checks.
fn open_record_file(path: &Path) -> Result<Vec<DocRecord>> {
    let mut file = fs::File::open(path)?;
    // Checked through an ordinary read, not through the map: that keeps text
    // nobody asked for out of memory, and a failing disk returns an error
    // here instead of ending the process.
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let directory = check_record_file(&bytes)?;
    let map = MappedFile::map(&file)?;
    anyhow::ensure!(map.len() == bytes.len(), "the file changed while it was read");
    directory
        .records()
        .iter()
        .map(|entry| {
            let details = checked_range(&bytes, entry.details_offset(), entry.details_len())?;
            let text = checked_range(&bytes, entry.text_offset(), entry.text_len())?;
            anyhow::ensure!(details.start % 8 == 0, "a record starts at a wrong place");
            StoredDetails::check(
                &bytes[details.clone()],
                std::str::from_utf8(&bytes[text.clone()])?,
            )
            .with_context(|| format!("record {}", entry.doc_id()))?;
            // SAFETY: both ranges are inside the file, and were just checked
            // in a copy of the same file, which never changes.
            let (stored, content) = unsafe {
                (
                    StoredDetails::in_file(&map, details),
                    SharedText::in_file(&map, text),
                )
            };
            Ok(restore_record(entry, stored, content))
        })
        .collect()
}

fn checked_range(bytes: &[u8], start: u64, len: u64) -> Result<Range<usize>> {
    let start = usize::try_from(start)?;
    let end = start
        .checked_add(usize::try_from(len)?)
        .filter(|end| *end <= bytes.len())
        .context("a part is outside the file")?;
    Ok(start..end)
}

fn check_record_file(bytes: &[u8]) -> Result<format::Directory<'_>> {
    let number = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    anyhow::ensure!(
        bytes.len() >= MAGIC.len() + FOOTER_LEN
            && bytes.starts_with(&MAGIC)
            && bytes.ends_with(&MAGIC),
        "not a complete record file"
    );
    let checksum_at = bytes.len() - MAGIC.len() - 4;
    let checksum = crc32fast::hash(&bytes[..checksum_at]);
    anyhow::ensure!(
        checksum.to_le_bytes() == bytes[checksum_at..checksum_at + 4],
        "the file is damaged: its checksum does not match"
    );
    let footer = bytes.len() - FOOTER_LEN;
    let directory = checked_range(bytes, number(footer), number(footer + 8))?;
    let directory = flatbuffers::root_with_opts::<format::Directory>(
        &VERIFIER_OPTIONS,
        &bytes[directory],
    )?;
    anyhow::ensure!(
        directory.schema_version() == STORE_SCHEMA_VERSION
            && directory.layout_version() == STORE_LAYOUT_VERSION,
        "unsupported version {} {}",
        directory.schema_version(),
        directory.layout_version()
    );
    Ok(directory)
}

fn restore_record(
    entry: format::RecordEntry<'_>,
    stored: StoredDetails,
    content: SharedText,
) -> DocRecord {
    let optional = |text: Option<&str>| text.map(str::to_string);
    let doc_id = entry.doc_id().to_string();
    let headings = entry
        .headings()
        .iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let probable_topic = optional(entry.probable_topic());
    let key_phrase_extraction_hash = entry.key_phrase_extraction_hash().to_string();
    let document = SourceDocument {
        concept: reconstructed_concept(&headings, probable_topic.as_ref(), &doc_id).to_string(),
        doc_id,
        source: entry.source().to_string(),
        content,
        group_id: optional(entry.group_id()),
        headings,
        links: entry.links().iter().map(str::to_string).collect(),
        timestamp: optional(entry.timestamp()),
        doc_length: entry.doc_length() as usize,
        author_agent: optional(entry.author_agent()),
        filters: entry
            .filters()
            .iter()
            .map(|filter| (filter.name().to_string(), filter.value().to_string()))
            .collect(),
        key_phrases: stored
            .key_phrases()
            .map(KeyPhraseView::to_key_phrase)
            .collect(),
        key_phrase_extraction_hash: key_phrase_extraction_hash.clone(),
    };
    DocRecord {
        document: Arc::new(document),
        probable_topic,
        doc_type_guess: optional(entry.doc_type_guess()),
        key_phrase_extraction_hash,
        content_hash: entry.content_hash().to_string(),
        stored,
    }
}
