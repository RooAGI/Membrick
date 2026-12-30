//! Memory packs: portable, shareable bundles of source documents.
//!
//! A pack is a directory with two files:
//!
//! - `pack.json` — the manifest (name, description, author, source,
//!   license, version, tags, document count).
//! - `documents.jsonl` — one [`SourceDocument`] per line.
//!
//! Packs carry documents, not index files: documents are portable across
//! machines and Membrick versions, reviewable in a pull request, and
//! re-index cleanly on import. A shared repository of packs lets people
//! import curated memory (a tutorial's steps, a project's decisions, a
//! session's findings) and start using it immediately.
//!
//! Import namespaces document ids by pack name (`pack:<name>:<doc_id>`),
//! stamps provenance filters (`pack_name`, `pack_version`), groups the
//! documents under `pack:<name>` (the origin group and session are kept
//! as `origin_group_id` / `origin_session_id` filters), and replaces the
//! previous import of the same pack, so re-importing a newer version
//! updates in place instead of duplicating. Packs are data only: import
//! validates the manifest and every document, caps counts and sizes, and
//! never executes anything from the pack.
//!
//! Order is structural: export writes documents in `seq` order (the
//! reserved `seq` filter, assigned from recorded order where missing),
//! the manifest `sequence` lists doc_ids as a table of contents that
//! import validates and restores, and prev/next navigation rides the
//! document `links` field. Packs without a sequence import in file
//! order.
//!
//! A session pack is the shareable form of a recorded session: capture
//! is toggled with the `record_session` MCP tool, recorded documents
//! carry the session in `group_id`, and `membrick session
//! promote/replay` works with recorded sessions locally. Exporting a
//! session as a pack makes that same session importable elsewhere; the
//! manifest records the origin session id, provider, and recorded time
//! range.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::memory_api::MemoryService;
use crate::source::SourceDocument;

/// Manifest format identifier written to `pack.json`.
pub const PACK_FORMAT: &str = "membrick-pack/1";
/// Manifest file name inside a pack directory.
pub const PACK_MANIFEST_FILE: &str = "pack.json";
/// Documents file name inside a pack directory.
pub const PACK_DOCUMENTS_FILE: &str = "documents.jsonl";

/// Import safety caps. A pack is shared data from another machine, so it
/// is treated as untrusted input even though it is never executed.
const MAX_PACK_DOCUMENTS: usize = 100_000;
const MAX_PACK_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PACK_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Manifest cap. The manifest carries the ordered doc_id sequence, so
/// it grows with document count (a 10k-document pack needs roughly a
/// megabyte of ids); 16 MiB covers realistic packs while still bounding
/// untrusted input.
const MAX_PACK_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILTERS_PER_DOCUMENT: usize = 128;
const MAX_LINKS_PER_DOCUMENT: usize = 1_024;

/// Filters that describe the exporting store's internals. They are stripped
/// on export: request fingerprints and owner ids are meaningless (and
/// mildly identifying) on another machine, and expiry belongs to the
/// exporting store's lifecycle, not to shared knowledge.
const STRIPPED_EXPORT_FILTERS: &[&str] = &[
    "memory_user_id",
    "request_id",
    "request_fingerprint",
    "expires_at_ms",
    // An approval holds only where the person gave it.
    crate::source::REVIEW_FILTER,
    crate::source::REVIEWED_AT_FILTER,
];

/// Which documents an export includes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackScope {
    /// Every document in the store.
    All,
    /// Documents whose `group_id` equals this value.
    Group(String),
    /// Documents captured in one conversation session. Matches the raw
    /// session id used by `add_memory` (`group_id` equals the session),
    /// provider session groups (`{provider}-session:...:{session}`,
    /// including compaction epochs), and `memory://` session sources.
    Session(String),
}

impl PackScope {
    fn describe(&self) -> String {
        match self {
            Self::All => "all".to_string(),
            Self::Group(group) => format!("group:{group}"),
            Self::Session(session) => format!("session:{session}"),
        }
    }
}

/// Caller-supplied manifest fields for an export.
#[derive(Debug, Clone)]
pub struct PackExportOptions {
    pub name: String,
    pub description: String,
    pub author: String,
    pub source: String,
    pub license: String,
    pub version: String,
    pub tags: Vec<String>,
    pub scope: PackScope,
    /// Provider the exported session was recorded with (claude, codex,
    /// ...), recorded in the manifest for session packs. The MCP
    /// `export_pack` tool passes its own provider; the CLI takes
    /// `--provider`.
    pub origin_provider: Option<String>,
    /// Replace an existing pack directory at the output path.
    pub overwrite: bool,
    /// Output format: the native pack directory, a Harbor task, or an
    /// Agent Skill.
    pub format: PackExportFormat,
    /// Harbor package organization (`<org>/<name>` in task.toml).
    pub harbor_org: String,
}

/// Export format. The pack is Membrick's native format; Harbor
/// (https://docs.harborframework.com/tasks) and Agent Skills
/// (https://agentskills.io/specification) are additional export targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackExportFormat {
    #[default]
    Pack,
    Harbor,
    Skill,
}

impl PackExportFormat {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "pack" => Ok(Self::Pack),
            "harbor" => Ok(Self::Harbor),
            "skill" => Ok(Self::Skill),
            other => anyhow::bail!("format must be \"pack\", \"harbor\", or \"skill\": {other}"),
        }
    }
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Pack => "pack",
            Self::Harbor => "harbor",
            Self::Skill => "skill",
        }
    }
}

impl PackExportOptions {
    pub fn new(name: impl Into<String>, scope: PackScope) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            author: String::new(),
            source: String::new(),
            license: String::new(),
            version: "1.0.0".to_string(),
            tags: Vec::new(),
            scope,
            origin_provider: None,
            overwrite: false,
            format: PackExportFormat::Pack,
            harbor_org: "membrick".to_string(),
        }
    }
}

/// The `pack.json` manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackManifest {
    pub format: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    /// Where the knowledge came from (a URL, a tutorial, a project).
    /// Credit travels with the pack.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub license: String,
    #[serde(default = "default_pack_version")]
    pub version: String,
    #[serde(default)]
    pub created_at: String,
    pub document_count: usize,
    /// Ordered doc_ids: the pack's table of contents. Export writes
    /// `documents.jsonl` in this order; import validates the documents
    /// against it and restores this order. Empty in packs written
    /// before ordering existed, where file order is the order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sequence: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Export scope that produced the pack (`all`, `group:<id>`,
    /// `session:<id>`), for provenance. Empty for hand-authored packs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scope: String,
    /// For session packs: the recorded session this pack was exported
    /// from. A session pack is the shareable form of a recorded session
    /// (see `record_session` and `membrick session promote/replay`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin_session_id: String,
    /// Provider that recorded the origin session, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin_provider: String,
    /// Earliest document timestamp in the pack, when documents carry
    /// timestamps. With `recorded_to`, the recorded time range.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recorded_from: String,
    /// Latest document timestamp in the pack.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recorded_to: String,
}

fn default_pack_version() -> String {
    "1.0.0".to_string()
}

/// Outcome of an export.
#[derive(Debug, Clone, Serialize)]
pub struct PackExportReport {
    pub name: String,
    pub path: String,
    pub document_count: usize,
    pub scope: String,
    pub format: String,
}

/// Outcome of an import.
#[derive(Debug, Clone, Serialize)]
pub struct PackImportReport {
    pub name: String,
    pub version: String,
    pub document_count: usize,
    /// Documents that were not already present from this pack.
    pub added: usize,
    /// Documents replaced from a previous import of this pack.
    pub updated: usize,
    /// Documents from a previous import that the new pack no longer has.
    pub removed: usize,
}

/// Pack names become part of every imported document id, so they stay
/// short, single-line, and path-safe.
pub fn validate_pack_name(name: &str) -> Result<()> {
    anyhow::ensure!(!name.is_empty(), "pack name must not be empty");
    anyhow::ensure!(name.len() <= 128, "pack name must be at most 128 bytes");
    anyhow::ensure!(
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
        "pack name may only contain letters, digits, '-', '_' and '.': {name}"
    );
    anyhow::ensure!(
        !name.starts_with('.') && !name.contains(".."),
        "pack name must not start with '.' or contain '..': {name}"
    );
    Ok(())
}

fn document_in_session(document: &SourceDocument, session_id: &str) -> bool {
    if let Some(group_id) = document.group_id.as_deref() {
        let base = crate::provider_sources::session_group(group_id);
        if base == session_id || base.ends_with(&format!(":{session_id}")) {
            return true;
        }
    }
    // add_memory sources are memory://{user}/{session}/{index}; provider
    // captures use {provider}://.../session/{session}/... shapes.
    let source = &document.source;
    source.contains(&format!("/session/{session_id}/"))
        || source
            .strip_prefix("memory://")
            .and_then(|rest| rest.split('/').nth(1))
            .is_some_and(|segment| segment == session_id)
}

fn is_session_observation(document: &SourceDocument) -> bool {
    document
        .filters
        .get("document_type")
        .is_some_and(|kind| kind == "session-observation")
}

/// Select the documents an export includes, sanitized for sharing and
/// ordered deterministically: by `seq` where documents carry one, then
/// by recorded order (timestamp, doc_id tie-break) for the rest. Never
/// hash order: doc_ids of added memories are hashes, so sorting by
/// doc_id alone shuffled ordered material like tutorial steps.
///
/// Documents without a `seq` are assigned one in the exported pack,
/// continuing after the highest existing `seq` (or from 1 when none
/// exist), in recorded order. The store itself is not modified; the
/// assignment lives in the pack, so an imported session pack is
/// ordered and addressable even when the session was recorded before
/// writers set `seq`.
pub fn select_pack_documents(service: &MemoryService, scope: &PackScope) -> Vec<SourceDocument> {
    let mut documents: Vec<SourceDocument> = service
        .source_documents()
        .into_iter()
        .filter(|document| !is_session_observation(document))
        .filter(|document| !crate::source::is_rejected(&document.filters))
        .filter(|document| match scope {
            PackScope::All => true,
            PackScope::Group(group) => document.group_id.as_deref() == Some(group.as_str()),
            PackScope::Session(session) => document_in_session(document, session),
        })
        .cloned()
        .collect();
    for document in &mut documents {
        for key in STRIPPED_EXPORT_FILTERS {
            document.filters.remove(*key);
        }
        document.doc_length = document.content.len();
    }
    documents.sort_by(|left, right| left.doc_id.cmp(&right.doc_id));
    documents.dedup_by(|left, right| left.doc_id == right.doc_id);
    order_pack_documents(&mut documents);
    documents
}

/// Order documents for a pack and assign `seq` where missing. Existing
/// `seq` values are preserved (duplicates keep recorded-order
/// tie-break); missing values continue after the maximum present.
fn order_pack_documents(documents: &mut [SourceDocument]) {
    fn recorded_order(left: &SourceDocument, right: &SourceDocument) -> std::cmp::Ordering {
        // Timestamped documents first in time order; untimestamped
        // documents after, doc_id as the stable tie-break.
        match (&left.timestamp, &right.timestamp) {
            (Some(a), Some(b)) => a.cmp(b).then_with(|| left.doc_id.cmp(&right.doc_id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => left.doc_id.cmp(&right.doc_id),
        }
    }
    documents.sort_by(|left, right| match (left.seq(), right.seq()) {
        (Some(a), Some(b)) => a.cmp(&b).then_with(|| recorded_order(left, right)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => recorded_order(left, right),
    });
    let mut next_seq = documents
        .iter()
        .filter_map(SourceDocument::seq)
        .max()
        .map_or(1, |max| max + 1);
    for document in documents.iter_mut() {
        if document.seq().is_none() {
            document.set_seq(next_seq);
            next_seq += 1;
        }
    }
    // Assigned values continue after every existing one, so the sort
    // above is already the final order.
}

fn now_rfc3339() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default();
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// Export the selected documents as a pack directory at `output`.
pub fn export_pack(
    service: &MemoryService,
    options: &PackExportOptions,
    output: &Path,
) -> Result<PackExportReport> {
    validate_pack_name(&options.name)?;
    let mut documents = select_pack_documents(service, &options.scope);
    // Packs are made to be shared, and the store can hold memories written
    // before credentials were removed on every write.
    documents
        .iter_mut()
        .for_each(crate::secret_redaction::redact_document);
    anyhow::ensure!(
        !documents.is_empty(),
        "no documents match pack scope {}; nothing to export",
        options.scope.describe()
    );
    anyhow::ensure!(
        documents.len() <= MAX_PACK_DOCUMENTS,
        "pack would contain {} documents, over the {MAX_PACK_DOCUMENTS} limit; export a narrower scope",
        documents.len()
    );

    anyhow::ensure!(
        !output
            .components()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair[0].as_os_str() == ".membrick" && pair[1].as_os_str() == "memory"),
        "pack output must not be inside the .membrick/memory store: {}",
        output.display()
    );
    if options.format == PackExportFormat::Pack && output.join(PACK_MANIFEST_FILE).exists() && !options.overwrite {
        anyhow::bail!(
            "a pack already exists at {}; pass overwrite to replace it",
            output.display()
        );
    }
    if options.format == PackExportFormat::Skill {
        crate::skill_export::validate_skill_export(options, output)?;
    }
    fs::create_dir_all(output)
        .with_context(|| format!("cannot create pack directory {}", output.display()))?;

    let timestamps: Vec<&str> = documents
        .iter()
        .filter_map(|document| document.timestamp.as_deref())
        .collect();
    let manifest = PackManifest {
        format: PACK_FORMAT.to_string(),
        name: options.name.clone(),
        description: options.description.clone(),
        author: options.author.clone(),
        source: options.source.clone(),
        license: options.license.clone(),
        version: options.version.clone(),
        created_at: now_rfc3339(),
        document_count: documents.len(),
        sequence: documents
            .iter()
            .map(|document| document.doc_id.clone())
            .collect(),
        tags: options.tags.clone(),
        scope: options.scope.describe(),
        origin_session_id: match &options.scope {
            PackScope::Session(session) => session.clone(),
            _ => String::new(),
        },
        origin_provider: options.origin_provider.clone().unwrap_or_default(),
        recorded_from: timestamps
            .iter()
            .min()
            .copied()
            .unwrap_or_default()
            .to_string(),
        recorded_to: timestamps
            .iter()
            .max()
            .copied()
            .unwrap_or_default()
            .to_string(),
    };

    let mut jsonl = String::new();
    for document in &documents {
        jsonl.push_str(&serde_json::to_string(document)?);
        jsonl.push('\n');
    }
    if options.format == PackExportFormat::Harbor {
        if output.join("task.toml").exists() && !options.overwrite {
            anyhow::bail!(
                "a Harbor task already exists at {}; pass overwrite to replace it",
                output.display()
            );
        }
        write_harbor_task(output, options, &manifest, &documents, &jsonl)?;
    } else if options.format == PackExportFormat::Skill {
        crate::skill_export::write_skill(output, &manifest, &documents)?;
    } else {
        write_pack_file(output, PACK_DOCUMENTS_FILE, jsonl.as_bytes())?;
        let manifest_json = serde_json::to_string_pretty(&manifest)?;
        write_pack_file(output, PACK_MANIFEST_FILE, manifest_json.as_bytes())?;
    }

    Ok(PackExportReport {
        name: manifest.name,
        path: output.display().to_string(),
        document_count: manifest.document_count,
        scope: manifest.scope,
        format: options.format.describe().to_string(),
    })
}

fn write_pack_file(directory: &Path, file_name: &str, bytes: &[u8]) -> Result<()> {
    let temporary = directory.join(format!(".{file_name}.tmp"));
    fs::write(&temporary, bytes)
        .with_context(|| format!("cannot write {}", temporary.display()))?;
    fs::rename(&temporary, directory.join(file_name)).with_context(|| {
        format!(
            "cannot finish writing {file_name} in {}",
            directory.display()
        )
    })
}

/// Read and validate a pack directory. Returns the manifest and its
/// documents exactly as stored; import-time namespacing happens in
/// [`import_pack`].
pub fn read_pack(path: &Path) -> Result<(PackManifest, Vec<SourceDocument>)> {
    anyhow::ensure!(
        path.is_dir(),
        "pack path is not a directory: {} (packs are directories containing {PACK_MANIFEST_FILE} and {PACK_DOCUMENTS_FILE})",
        path.display()
    );
    let canonical = path
        .canonicalize()
        .with_context(|| format!("cannot resolve pack path {}", path.display()))?;
    let manifest_path = pack_member_path(&canonical, PACK_MANIFEST_FILE)?;
    let documents_path = pack_member_path(&canonical, PACK_DOCUMENTS_FILE)?;

    let manifest_bytes = read_bounded(&manifest_path, MAX_PACK_MANIFEST_BYTES)?;
    let manifest: PackManifest = serde_json::from_slice(&manifest_bytes)
        .with_context(|| format!("invalid pack manifest {}", manifest_path.display()))?;
    anyhow::ensure!(
        manifest.format == PACK_FORMAT,
        "unsupported pack format {:?}; expected {PACK_FORMAT:?}",
        manifest.format
    );
    validate_pack_name(&manifest.name)?;
    anyhow::ensure!(
        manifest.document_count <= MAX_PACK_DOCUMENTS,
        "pack declares {} documents, over the {MAX_PACK_DOCUMENTS} limit",
        manifest.document_count
    );

    let documents_bytes = read_bounded(&documents_path, MAX_PACK_FILE_BYTES)?;
    let text = String::from_utf8(documents_bytes)
        .with_context(|| format!("pack documents are not UTF-8: {}", documents_path.display()))?;
    let mut documents = Vec::with_capacity(manifest.document_count);
    let mut seen_ids = BTreeSet::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        anyhow::ensure!(
            line.len() <= MAX_PACK_DOCUMENT_BYTES,
            "pack document on line {} is {} bytes, over the {MAX_PACK_DOCUMENT_BYTES} limit",
            index + 1,
            line.len()
        );
        let document: SourceDocument = serde_json::from_str(line)
            .with_context(|| format!("invalid pack document on line {}", index + 1))?;
        validate_pack_document(&document, index + 1)?;
        anyhow::ensure!(
            seen_ids.insert(document.doc_id.clone()),
            "pack contains duplicate doc_id {:?}",
            document.doc_id
        );
        documents.push(document);
        anyhow::ensure!(
            documents.len() <= MAX_PACK_DOCUMENTS,
            "pack contains more than {MAX_PACK_DOCUMENTS} documents"
        );
    }
    anyhow::ensure!(
        documents.len() == manifest.document_count,
        "pack manifest declares {} documents but {} contains {}",
        manifest.document_count,
        PACK_DOCUMENTS_FILE,
        documents.len()
    );
    // Manifest sequence is the pack's table of contents. When present
    // it must name exactly the documents in the pack; a mismatch is
    // reported, never silently repaired, because order is content.
    // Packs written before ordering existed have no sequence and keep
    // file order.
    if !manifest.sequence.is_empty() {
        let mut sequence_seen = BTreeSet::new();
        for doc_id in &manifest.sequence {
            anyhow::ensure!(
                sequence_seen.insert(doc_id.clone()),
                "pack manifest sequence contains duplicate doc_id {doc_id:?}"
            );
        }
        let missing: Vec<&String> = manifest
            .sequence
            .iter()
            .filter(|doc_id| !seen_ids.contains(*doc_id))
            .collect();
        let extra: Vec<&String> = seen_ids
            .iter()
            .filter(|doc_id| !sequence_seen.contains(*doc_id))
            .collect();
        anyhow::ensure!(
            missing.is_empty() && extra.is_empty(),
            "pack manifest sequence does not match {PACK_DOCUMENTS_FILE}: {} missing (first: {:?}), {} not in sequence (first: {:?})",
            missing.len(),
            missing.first(),
            extra.len(),
            extra.first()
        );
        let position: std::collections::HashMap<&str, usize> = manifest
            .sequence
            .iter()
            .enumerate()
            .map(|(index, doc_id)| (doc_id.as_str(), index))
            .collect();
        documents.sort_by_key(|document| position[document.doc_id.as_str()]);
    }
    Ok((manifest, documents))
}

/// Resolve one pack member file, rejecting symlinks or traversal that
/// would read outside the pack directory.
fn pack_member_path(pack_directory: &Path, file_name: &str) -> Result<PathBuf> {
    let candidate = pack_directory.join(file_name);
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("pack is missing {file_name}: {}", candidate.display()))?;
    anyhow::ensure!(
        canonical.parent() == Some(pack_directory),
        "pack file {file_name} resolves outside the pack directory"
    );
    anyhow::ensure!(canonical.is_file(), "pack file {file_name} is not a file");
    Ok(canonical)
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let metadata = fs::metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
    anyhow::ensure!(
        metadata.len() <= max_bytes,
        "{} is {} bytes, over the {max_bytes} limit",
        path.display(),
        metadata.len()
    );
    fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

fn validate_pack_document(document: &SourceDocument, line: usize) -> Result<()> {
    anyhow::ensure!(
        !document.doc_id.trim().is_empty() && document.doc_id.len() <= 512,
        "pack document on line {line} has an invalid doc_id"
    );
    anyhow::ensure!(
        !document.content.trim().is_empty(),
        "pack document {:?} has empty content",
        document.doc_id
    );
    anyhow::ensure!(
        document.filters.len() <= MAX_FILTERS_PER_DOCUMENT,
        "pack document {:?} has too many filters",
        document.doc_id
    );
    anyhow::ensure!(
        document.links.len() <= MAX_LINKS_PER_DOCUMENT
            && document.headings.len() <= MAX_LINKS_PER_DOCUMENT,
        "pack document {:?} has too many links or headings",
        document.doc_id
    );
    for (key, value) in &document.filters {
        anyhow::ensure!(
            !key.is_empty() && key.len() <= 128 && value.len() <= 4096,
            "pack document {:?} has an oversized filter",
            document.doc_id
        );
    }
    if let Some(seq) = document.filters.get(crate::source::SEQ_FILTER) {
        anyhow::ensure!(
            seq.trim().parse::<i64>().is_ok_and(|seq| seq >= 0),
            "pack document {:?} has invalid seq {seq:?}; expected a non-negative integer",
            document.doc_id
        );
    }
    Ok(())
}

/// The imported form of a pack document id. Namespacing by pack name
/// keeps two packs (or a pack and local memory) from colliding, and is
/// stable across re-imports of the same pack.
fn imported_doc_id(pack_name: &str, doc_id: &str) -> String {
    let prefix = format!("pack:{pack_name}:");
    if doc_id.starts_with(&prefix) {
        doc_id.to_string()
    } else {
        format!("{prefix}{doc_id}")
    }
}

/// Import a pack directory into the store. Re-importing the same pack
/// replaces its previous documents (added/updated/removed are reported),
/// so importing a newer version updates in place.
pub fn import_pack(service: &mut MemoryService, path: &Path) -> Result<PackImportReport> {
    let (manifest, documents) = read_pack(path)?;
    let pack_ids: BTreeSet<String> = documents
        .iter()
        .map(|document| imported_doc_id(&manifest.name, &document.doc_id))
        .collect();
    let previous_ids: BTreeSet<String> = service
        .source_documents()
        .into_iter()
        .filter(|document| {
            document.filters.get("pack_name").map(String::as_str) == Some(manifest.name.as_str())
        })
        .map(|document| document.doc_id.clone())
        .collect();

    let mut imported = Vec::with_capacity(documents.len());
    for mut document in documents {
        crate::secret_redaction::redact_document(&mut document);
        let original_id = document.doc_id.clone();
        document.doc_id = imported_doc_id(&manifest.name, &original_id);
        // Links and supersession that point inside the pack follow the
        // namespacing; a supersedes_id pointing outside the pack is
        // dropped so an import can never retire local memory by accident.
        document.links = document
            .links
            .into_iter()
            .map(|link| {
                let namespaced = imported_doc_id(&manifest.name, &link);
                if pack_ids.contains(&namespaced) {
                    namespaced
                } else {
                    link
                }
            })
            .collect();
        if let Some(supersedes) = document.filters.get("supersedes_id").cloned() {
            let namespaced = imported_doc_id(&manifest.name, &supersedes);
            if pack_ids.contains(&namespaced) {
                document
                    .filters
                    .insert("supersedes_id".to_string(), namespaced);
            } else {
                document.filters.remove("supersedes_id");
            }
        }
        for key in STRIPPED_EXPORT_FILTERS {
            document.filters.remove(*key);
        }
        document.filters.insert(
            "memory_user_id".to_string(),
            crate::MCP_MEMORY_USER_ID.to_string(),
        );
        document
            .filters
            .insert("pack_name".to_string(), manifest.name.clone());
        document
            .filters
            .insert("pack_version".to_string(), manifest.version.clone());
        // Group handling: imported documents group under the pack
        // (`pack:<name>`), not under their origin session. The origin
        // group and session stay available as filters, so provenance is
        // preserved without pretending the importing workspace recorded
        // that session. Re-exporting the pack is then a group export.
        if let Some(origin_group) = document.group_id.take() {
            document
                .filters
                .entry("origin_group_id".to_string())
                .or_insert(origin_group);
        }
        if !manifest.origin_session_id.is_empty() {
            document
                .filters
                .entry("origin_session_id".to_string())
                .or_insert_with(|| manifest.origin_session_id.clone());
        }
        if !manifest.origin_provider.is_empty() {
            document
                .filters
                .entry("origin_provider".to_string())
                .or_insert_with(|| manifest.origin_provider.clone());
        }
        document.group_id = Some(format!("pack:{}", manifest.name));
        document.doc_length = document.content.len();
        document.normalize_timestamp_metadata();
        imported.push(document);
    }

    let added = pack_ids.difference(&previous_ids).count();
    let updated = pack_ids.intersection(&previous_ids).count();
    let removed_ids = previous_ids
        .difference(&pack_ids)
        .cloned()
        .collect::<Vec<_>>();
    let removed = removed_ids.len();
    // Recorded before the write, like other mutations: an import that cannot
    // be logged is not applied.
    let imported_ids = imported
        .iter()
        .map(|document| document.doc_id.clone())
        .collect::<Vec<_>>();
    let action = format!("import_pack:{}", manifest.name);
    service.append_mutation_audit(&action, crate::MCP_MEMORY_USER_ID, None, &imported_ids)?;
    if !removed_ids.is_empty() {
        service.append_mutation_audit("delete", crate::MCP_MEMORY_USER_ID, None, &removed_ids)?;
    }
    // Replace the whole pack group atomically: documents the new pack
    // dropped are removed, the rest upsert under stable namespaced ids.
    service.replace_source_group("pack_name", &manifest.name, imported)?;

    Ok(PackImportReport {
        name: manifest.name,
        version: manifest.version,
        document_count: pack_ids.len(),
        added,
        updated,
        removed,
    })
}

/// Default pack output directory for a project root.
pub fn default_pack_output(root: &Path, name: &str) -> PathBuf {
    root.join(".membrick").join("packs").join(name)
}

/// Default output directory for an export format. Skills get their own
/// folder, so exporting a pack and a skill of one name keeps them apart.
pub fn default_export_output(root: &Path, name: &str, format: PackExportFormat) -> PathBuf {
    match format {
        PackExportFormat::Skill => root.join(".membrick").join("skills").join(name),
        PackExportFormat::Pack | PackExportFormat::Harbor => default_pack_output(root, name),
    }
}

/// Open the project's shared memory store and run `operation` against it.
/// This is the CLI path; MCP tools run against the resident's service.
pub fn with_project_store<T>(
    root: &Path,
    operation: impl FnOnce(&mut MemoryService) -> Result<T>,
) -> Result<T> {
    #[cfg(any(
        feature = "claude-code",
        feature = "codex",
        feature = "gemini-cli",
        feature = "agy",
        feature = "copilot-cli",
        feature = "muse-code",
        feature = "openclaw",
        feature = "hermes",
        feature = "roo-runtime"
    ))]
    {
        MemoryService::with_shared_memory(root, operation)
    }
    #[cfg(not(any(
        feature = "claude-code",
        feature = "codex",
        feature = "gemini-cli",
        feature = "agy",
        feature = "copilot-cli",
        feature = "muse-code",
        feature = "openclaw",
        feature = "hermes",
        feature = "roo-runtime"
    )))]
    {
        let memory_root = root.join(".membrick").join("memory");
        let mut service =
            MemoryService::at_path(&memory_root, crate::pipeline::PipelineOptions::default())?;
        operation(&mut service)
    }
}

/// Filter map helper for tests and callers building documents.
pub fn pack_filters(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// Harbor task export. The pack stays the native format; this writes the
/// same documents as a Harbor task directory (instruction, environment,
/// tests, solution) per https://docs.harborframework.com/tasks/overview
/// so the knowledge can be run and measured as an agent task. The pack
/// itself is embedded under `environment/pack/` and imported at image
/// build time, so the task is self-contained and the agent starts with
/// the memory loaded. Documents grouped by a `part` filter become
/// Harbor multi-step steps (https://docs.harborframework.com/tasks/multi-step);
/// anything else is a single-step task.
fn harbor_steps(documents: &[SourceDocument]) -> Vec<(String, Vec<&SourceDocument>)> {
    let mut parts: Vec<String> = Vec::new();
    for document in documents {
        if let Some(part) = document.filters.get("part") {
            if !parts.contains(part) {
                parts.push(part.clone());
            }
        }
    }
    if parts.len() < 2 {
        return Vec::new();
    }
    parts.sort_by(|a, b| {
        a.parse::<i64>()
            .unwrap_or(i64::MAX)
            .cmp(&b.parse::<i64>().unwrap_or(i64::MAX))
            .then_with(|| a.cmp(b))
    });
    parts
        .into_iter()
        .map(|part| {
            let docs = documents
                .iter()
                .filter(|d| d.filters.get("part") == Some(&part))
                .collect();
            (format!("part-{part}"), docs)
        })
        .collect()
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn harbor_task_toml(
    options: &PackExportOptions,
    manifest: &PackManifest,
    steps: &[(String, Vec<&SourceDocument>)],
) -> String {
    let org = if options.harbor_org.trim().is_empty() {
        "membrick"
    } else {
        options.harbor_org.trim()
    };
    let mut out = String::new();
    out.push_str("# Generated by `membrick export pack --format harbor`.\n");
    out.push_str("schema_version = \"1.4\"\n");
    if !steps.is_empty() {
        out.push_str("multi_step_reward_strategy = \"mean\"\n");
    }
    out.push_str("\n[task]\n");
    out.push_str(&format!(
        "name = {}\n",
        toml_string(&format!("{org}/{}", manifest.name))
    ));
    out.push_str(&format!("version = {}\n", toml_string(&manifest.version)));
    out.push_str(&format!(
        "description = {}\n",
        toml_string(&manifest.description)
    ));
    if manifest.author.trim().is_empty() {
        out.push_str("authors = []\n");
    } else {
        out.push_str(&format!(
            "authors = [{{ name = {} }}]\n",
            toml_string(manifest.author.trim())
        ));
    }
    let keywords: Vec<String> = manifest.tags.iter().map(|t| toml_string(t)).collect();
    out.push_str(&format!("keywords = [{}]\n", keywords.join(", ")));
    out.push_str("\n[metadata]\n");
    out.push_str("generated_by = \"membrick export pack --format harbor\"\n");
    out.push_str(&format!(
        "membrick_pack = {}\n",
        toml_string(&manifest.name)
    ));
    out.push_str(&format!(
        "document_count = {}\n",
        manifest.document_count
    ));
    if !manifest.source.trim().is_empty() {
        out.push_str(&format!("source = {}\n", toml_string(&manifest.source)));
    }
    if !manifest.license.trim().is_empty() {
        out.push_str(&format!(
            "license = {}\n",
            toml_string(&manifest.license)
        ));
    }
    out.push_str("\n[verifier]\ntimeout_sec = 600.0\n");
    out.push_str("\n[agent]\ntimeout_sec = 3600.0\n");
    out.push_str("\n[environment]\nbuild_timeout_sec = 1800.0\nworkdir = \"/workspace\"\n");
    out.push_str(
        "\n[[environment.mcp_servers]]\nname = \"membrick\"\ntransport = \"stdio\"\ncommand = \"membrick\"\nargs = [\"serve\", \"claude\", \"/workspace\"]\n",
    );
    for (name, _) in steps {
        out.push_str(&format!("\n[[steps]]\nname = {}\n", toml_string(name)));
    }
    out
}

fn harbor_instruction(
    manifest: &PackManifest,
    title: &str,
    documents: &[&SourceDocument],
    step_label: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {title}\n\n"));
    if !manifest.description.trim().is_empty() {
        out.push_str(manifest.description.trim());
        out.push_str("\n\n");
    }
    out.push_str(
        "The knowledge for this task is in your Membrick memory: the pack \
         was imported into /workspace before you started. Search Membrick \
         (the `search` MCP tool, or `membrick query \"<text>\" /workspace`) \
         for each step before acting, follow the steps in order, and save \
         your progress with `add_memory` after each completed step so a \
         fresh session can resume where you stopped.\n\n",
    );
    if let Some(label) = step_label {
        out.push_str(&format!("This step covers {label}.\n\n"));
    }
    if !manifest.source.trim().is_empty() {
        out.push_str(&format!("Source: {}\n\n", manifest.source.trim()));
    }
    out.push_str("## Steps\n\n");
    for document in documents {
        let content = document
            .content
            .trim()
            .strip_prefix("assistant:")
            .map(str::trim)
            .unwrap_or_else(|| document.content.trim());
        out.push_str(content);
        out.push_str("\n\n");
    }
    out
}

fn harbor_test_script(step_label: &str, last_seq: Option<i64>) -> String {
    let seq_check = match last_seq {
        Some(seq) => format!(
            "# Progress through seq {seq} should be recorded in memory.\n\
             if membrick query \"tutorial progress next step\" \"$WORKSPACE\" 2>/dev/null | grep -qi \"step\"; then\n  score=1\nfi\n"
        ),
        None => "if membrick query \"progress\" \"$WORKSPACE\" 2>/dev/null | grep -qi \"step\"; then\n  score=1\nfi\n".to_string(),
    };
    format!(
        "#!/bin/bash\n\
         # Verifier for {step_label}, generated by membrick export pack --format harbor.\n\
         # Generic check: the agent recorded progress in Membrick memory.\n\
         # Task authors: add domain checks here (expected files, scene state,\n\
         # values from the pack documents) and set score from those.\n\
         set -u\n\
         WORKSPACE=\"${{MEMBRICK_WORKSPACE:-/workspace}}\"\n\
         REWARD_DIR=\"${{HARBOR_REWARD_DIR:-/logs/verifier}}\"\n\
         mkdir -p \"$REWARD_DIR\"\n\
         score=0\n\
         {seq_check}\
         echo \"$score\" > \"$REWARD_DIR/reward.txt\"\n"
    )
}

fn harbor_dockerfile(manifest: &PackManifest) -> String {
    let blender = manifest
        .tags
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case("blender"));
    let mut out = String::new();
    out.push_str("# Generated by `membrick export pack --format harbor`.\n");
    out.push_str("FROM python:3.12-slim\n\n");
    out.push_str("RUN pip install --no-cache-dir membrick\n");
    if blender {
        // Tag-driven extra: blender-tagged packs get Blender installed.
        out.push_str(
            "RUN apt-get update && apt-get install -y --no-install-recommends blender \\\n    && rm -rf /var/lib/apt/lists/*\n",
        );
    }
    out.push_str("\nWORKDIR /workspace\n");
    out.push_str("COPY pack/ /opt/membrick-pack/\n");
    out.push_str(
        "RUN membrick install claude /workspace \\\n    && membrick import pack /opt/membrick-pack /workspace\n",
    );
    out
}

fn write_harbor_file(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(path, contents).with_context(|| format!("cannot write {}", path.display()))
}

fn write_harbor_task(
    output: &Path,
    options: &PackExportOptions,
    manifest: &PackManifest,
    documents: &[SourceDocument],
    documents_jsonl: &str,
) -> Result<()> {
    let steps = harbor_steps(documents);
    write_harbor_file(
        &output.join("task.toml"),
        harbor_task_toml(options, manifest, &steps).as_bytes(),
    )?;
    // The embedded pack makes the task self-contained.
    let pack_dir = output.join("environment").join("pack");
    write_harbor_file(
        &pack_dir.join(PACK_DOCUMENTS_FILE),
        documents_jsonl.as_bytes(),
    )?;
    write_harbor_file(
        &pack_dir.join(PACK_MANIFEST_FILE),
        serde_json::to_string_pretty(manifest)?.as_bytes(),
    )?;
    write_harbor_file(
        &output.join("environment").join("Dockerfile"),
        harbor_dockerfile(manifest).as_bytes(),
    )?;
    let solution_readme = "# Reference solution\n\n\
        Generated by `membrick export pack --format harbor`. Add a \
        `solve.sh` here that completes the task without an agent (the \
        oracle run), following the steps in the instruction. Until then \
        this task has no reference solution.\n";
    if steps.is_empty() {
        let all: Vec<&SourceDocument> = documents.iter().collect();
        write_harbor_file(
            &output.join("instruction.md"),
            harbor_instruction(manifest, &manifest.name, &all, None).as_bytes(),
        )?;
        let last_seq = documents.iter().filter_map(SourceDocument::seq).max();
        write_harbor_file(
            &output.join("tests").join("test.sh"),
            harbor_test_script(&manifest.name, last_seq).as_bytes(),
        )?;
        write_harbor_file(
            &output.join("solution").join("README.md"),
            solution_readme.as_bytes(),
        )?;
    } else {
        // Multi-step: per-step instruction/tests/solution under steps/,
        // plus a base tests/test.sh fallback (Harbor overlays step tests
        // on the base tests directory).
        let last_seq = documents.iter().filter_map(SourceDocument::seq).max();
        write_harbor_file(
            &output.join("tests").join("test.sh"),
            harbor_test_script(&manifest.name, last_seq).as_bytes(),
        )?;
        for (name, docs) in &steps {
            let step_dir = output.join("steps").join(name);
            let label = format!(
                "{} ({} steps)",
                name.replace('-', " "),
                docs.len()
            );
            write_harbor_file(
                &step_dir.join("instruction.md"),
                harbor_instruction(manifest, &manifest.name, docs, Some(&label)).as_bytes(),
            )?;
            let step_last_seq = docs.iter().filter_map(|d| d.seq()).max();
            write_harbor_file(
                &step_dir.join("tests").join("test.sh"),
                harbor_test_script(&label, step_last_seq).as_bytes(),
            )?;
            write_harbor_file(
                &step_dir.join("solution").join("README.md"),
                solution_readme.as_bytes(),
            )?;
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_api::{AddRequest, Message, SearchRequest};
    use crate::pipeline::PipelineOptions;

    fn service() -> MemoryService {
        MemoryService::in_memory(PipelineOptions {
            key_phrase_enrichment: false,
            ..PipelineOptions::default()
        })
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("membrick-pack-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn add(service: &mut MemoryService, request_id: &str, session: &str, content: &str) {
        service
            .add(AddRequest {
                request_id: request_id.to_string(),
                messages: vec![Message {
                    role: "assistant".to_string(),
                    timestamp: None,
                    content: content.to_string(),
                    expires_at_ms: None,
                    supersedes_id: None,
                }],
                user_id: crate::MCP_MEMORY_USER_ID.to_string(),
                session_id: session.to_string(),
            })
            .unwrap();
    }

    fn search(service: &mut MemoryService, query: &str) -> Vec<String> {
        service
            .search(SearchRequest {
                query: query.to_string(),
                options: None,
                user_id: crate::MCP_MEMORY_USER_ID.to_string(),
                top_k: 5,
                session_id: None,
                scope: None,
                filters: None,
                reference_date: None,
            })
            .unwrap()
            .data
            .into_iter()
            .map(|hit| hit.content)
            .collect()
    }

    #[test]
    fn session_export_round_trips_into_fresh_store_and_is_searchable() {
        let dir = temp_dir("round-trip");
        let pack_dir = dir.join("christmas-steps");
        let mut source = service();
        add(
            &mut source,
            "req-1",
            "session-a",
            "The ornament material is deep red with metallic 1 and roughness 0.1.",
        );
        add(
            &mut source,
            "req-2",
            "session-a",
            "Warm lighting comes from the fireplace point light at energy 800.",
        );
        add(
            &mut source,
            "req-3",
            "session-b",
            "Unrelated note about database indexing.",
        );

        let options = PackExportOptions::new(
            "christmas-steps",
            PackScope::Session("session-a".to_string()),
        );
        let report = export_pack(&source, &options, &pack_dir).unwrap();
        assert_eq!(report.document_count, 2, "only session-a documents export");

        let (manifest, documents) = read_pack(&pack_dir).unwrap();
        assert_eq!(manifest.format, PACK_FORMAT);
        assert_eq!(manifest.document_count, 2);
        assert_eq!(manifest.origin_session_id, "session-a");
        assert_eq!(manifest.scope, "session:session-a");
        for document in &documents {
            assert!(
                !document.filters.contains_key("request_fingerprint"),
                "internal filters are stripped"
            );
            assert!(!document.filters.contains_key("memory_user_id"));
        }

        let mut target = service();
        let import = import_pack(&mut target, &pack_dir).unwrap();
        assert_eq!(import.document_count, 2);
        assert_eq!(import.added, 2);
        let hits = search(&mut target, "ornament material metallic roughness");
        assert!(
            hits.iter().any(|hit| hit.contains("deep red")),
            "imported pack is searchable: {hits:?}"
        );
        let hits = search(&mut target, "database indexing");
        assert!(
            !hits.iter().any(|hit| hit.contains("database indexing")),
            "other session did not travel: {hits:?}"
        );
        for document in target.source_documents() {
            assert_eq!(
                document.group_id.as_deref(),
                Some("pack:christmas-steps"),
                "imported documents group under the pack"
            );
            assert_eq!(
                document
                    .filters
                    .get("origin_session_id")
                    .map(String::as_str),
                Some("session-a")
            );
            assert_eq!(
                document.filters.get("origin_group_id").map(String::as_str),
                Some("session-a")
            );
            assert_eq!(
                document.filters.get("pack_name").map(String::as_str),
                Some("christmas-steps")
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn packs_neither_carry_nor_import_credentials() {
        let dir = temp_dir("secrets");
        let pack_dir = dir.join("pack");
        let mut source = service();
        add(&mut source, "req-1", "s1", "Deploy notes PLACEHOLDER end.");
        let options = PackExportOptions::new("deploy", PackScope::All);
        export_pack(&source, &options, &pack_dir).unwrap();
        // A pack from someone else, with a credential in it.
        let documents = pack_dir.join(PACK_DOCUMENTS_FILE);
        let text = fs::read_to_string(&documents)
            .unwrap()
            .replace("PLACEHOLDER", "password=hunter2hunter2");
        fs::write(&documents, text).unwrap();

        let mut target = service();
        import_pack(&mut target, &pack_dir).unwrap();
        let stored = target.source_documents()[0].content.to_string();
        assert!(!stored.contains("hunter2"), "{stored}");
        assert!(stored.contains("Deploy notes password=[REDACTED] end."));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reimport_updates_in_place_without_duplicates() {
        let dir = temp_dir("reimport");
        let pack_dir = dir.join("pack");
        let mut source = service();
        add(
            &mut source,
            "req-1",
            "s1",
            "The star goes on top of the tree.",
        );
        let options = PackExportOptions::new("tree", PackScope::All);
        export_pack(&source, &options, &pack_dir).unwrap();

        let store = dir.join("store");
        fs::create_dir(&store).unwrap();
        let store = store.canonicalize().unwrap();
        let log = store.join("mutations.jsonl");
        let mut target = MemoryService::at_path(&store, PipelineOptions::default()).unwrap();
        // An import that cannot be logged changes nothing.
        fs::create_dir(&log).unwrap();
        assert!(import_pack(&mut target, &pack_dir).is_err());
        assert!(target.source_documents().is_empty());
        fs::remove_dir(&log).unwrap();
        import_pack(&mut target, &pack_dir).unwrap();
        let second = import_pack(&mut target, &pack_dir).unwrap();
        assert_eq!(second.added, 0);
        assert_eq!(second.updated, 1);
        assert_eq!(second.removed, 0);
        let count = target
            .source_documents()
            .iter()
            .filter(|doc| doc.filters.get("pack_name").map(String::as_str) == Some("tree"))
            .count();
        assert_eq!(count, 1, "re-import must not duplicate");

        // A newer pack version that drops the document removes it.
        let mut empty_source = service();
        add(
            &mut empty_source,
            "req-9",
            "s2",
            "Presents go under the tree.",
        );
        let mut options = PackExportOptions::new("tree", PackScope::All);
        options.version = "2.0.0".to_string();
        options.overwrite = true;
        export_pack(&empty_source, &options, &pack_dir).unwrap();
        let third = import_pack(&mut target, &pack_dir).unwrap();
        assert_eq!(third.version, "2.0.0");
        assert_eq!(third.added, 1);
        assert_eq!(third.removed, 1);
        let hits = search(&mut target, "star top of the tree");
        assert!(
            !hits.iter().any(|hit| hit.contains("star goes on top")),
            "dropped document is removed: {hits:?}"
        );
        let actions = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(record["memory_ids"].as_array().unwrap().len(), 1);
                record["action"].as_str().unwrap().to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actions,
            [
                "import_pack:tree",
                "import_pack:tree",
                "import_pack:tree",
                "delete"
            ]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn group_export_and_provider_session_matching() {
        let mut source = service();
        let mut doc = SourceDocument::with_stable_doc_id_from_source(
            "claude-code://project/session/abc/outcome".to_string(),
            "Decided to use warm lighting for the Christmas scene.".to_string(),
            "lighting decision".to_string(),
            Some("claude-session:project:abc".to_string()),
            vec![],
            vec![],
            None,
            Some("claude".to_string()),
        );
        doc.filters = pack_filters(&[("provider", "claude")]);
        source.upsert(doc);
        source.refresh().unwrap();

        let by_session = select_pack_documents(&source, &PackScope::Session("abc".to_string()));
        assert_eq!(
            by_session.len(),
            1,
            "provider session group matches by suffix"
        );
        let by_group = select_pack_documents(
            &source,
            &PackScope::Group("claude-session:project:abc".to_string()),
        );
        assert_eq!(by_group.len(), 1);
        let by_other = select_pack_documents(&source, &PackScope::Session("xyz".to_string()));
        assert!(by_other.is_empty());
    }

    #[test]
    fn malformed_packs_are_rejected_cleanly() {
        let dir = temp_dir("malformed");

        // Missing files.
        assert!(read_pack(&dir).is_err());

        // Wrong format.
        fs::write(
            dir.join(PACK_MANIFEST_FILE),
            r#"{"format":"other/9","name":"x","document_count":0}"#,
        )
        .unwrap();
        fs::write(dir.join(PACK_DOCUMENTS_FILE), "").unwrap();
        assert!(read_pack(&dir).is_err());

        // Count mismatch.
        fs::write(
            dir.join(PACK_MANIFEST_FILE),
            r#"{"format":"membrick-pack/1","name":"x","document_count":2}"#,
        )
        .unwrap();
        assert!(read_pack(&dir).is_err());

        // Path-unsafe pack name.
        fs::write(
            dir.join(PACK_MANIFEST_FILE),
            r#"{"format":"membrick-pack/1","name":"../evil","document_count":0}"#,
        )
        .unwrap();
        assert!(read_pack(&dir).is_err());

        // Invalid document line.
        fs::write(
            dir.join(PACK_MANIFEST_FILE),
            r#"{"format":"membrick-pack/1","name":"x","document_count":1}"#,
        )
        .unwrap();
        fs::write(dir.join(PACK_DOCUMENTS_FILE), "not json\n").unwrap();
        assert!(read_pack(&dir).is_err());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn export_refuses_empty_scope_and_existing_pack() {
        let dir = temp_dir("refusals");
        let source = service();
        let options = PackExportOptions::new("empty", PackScope::All);
        assert!(export_pack(&source, &options, &dir.join("empty")).is_err());

        let mut source = service();
        add(&mut source, "req-1", "s1", "Something worth packing.");
        let options = PackExportOptions::new("one", PackScope::All);
        export_pack(&source, &options, &dir.join("one")).unwrap();
        assert!(
            export_pack(&source, &options, &dir.join("one")).is_err(),
            "existing pack needs overwrite"
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn add_ordered(
        service: &mut MemoryService,
        request_id: &str,
        session: &str,
        content: &str,
        seq: i64,
        links: Vec<String>,
        filters: BTreeMap<String, String>,
    ) {
        use crate::memory_api::{AddRequest, AddRequestWithMetadata, Message};
        service
            .add_with_metadata(AddRequestWithMetadata {
                request: AddRequest {
                    request_id: request_id.to_string(),
                    messages: vec![Message {
                        role: "assistant".to_string(),
                        timestamp: None,
                        content: content.to_string(),
                        expires_at_ms: None,
                        supersedes_id: None,
                    }],
                    user_id: crate::MCP_MEMORY_USER_ID.to_string(),
                    session_id: session.to_string(),
                },
                metadata: BTreeMap::new(),
                seq: Some(seq),
                links,
                filters,
            })
            .unwrap();
    }

    #[test]
    fn export_orders_by_seq_and_manifest_carries_sequence() {
        let dir = temp_dir("ordered");
        let pack_dir = dir.join("steps");
        let mut source = service();
        // Written out of order on purpose: export must sort by seq,
        // not by hash doc_id or insertion order.
        add_ordered(
            &mut source,
            "step-3",
            "tutorial",
            "Step three: hang the ornaments.",
            3,
            vec![],
            pack_filters(&[("part", "1")]),
        );
        add_ordered(
            &mut source,
            "step-1",
            "tutorial",
            "Step one: download the bark texture.",
            1,
            vec![],
            pack_filters(&[("part", "1"), ("executable", "manual")]),
        );
        add_ordered(
            &mut source,
            "step-2",
            "tutorial",
            "Step two: generate the sapling tree.",
            2,
            vec![],
            pack_filters(&[("part", "1"), ("executable", "mcp")]),
        );

        let options = PackExportOptions::new(
            "steps",
            PackScope::Session("tutorial".to_string()),
        );
        export_pack(&source, &options, &pack_dir).unwrap();

        // documents.jsonl is in step order on disk.
        let jsonl = fs::read_to_string(pack_dir.join(PACK_DOCUMENTS_FILE)).unwrap();
        let seqs: Vec<i64> = jsonl
            .lines()
            .map(|line| {
                let doc: SourceDocument = serde_json::from_str(line).unwrap();
                doc.seq().expect("exported document carries seq")
            })
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);

        let (manifest, documents) = read_pack(&pack_dir).unwrap();
        assert_eq!(
            manifest.sequence,
            documents
                .iter()
                .map(|doc| doc.doc_id.clone())
                .collect::<Vec<_>>(),
            "manifest sequence is the table of contents in file order"
        );
        assert_eq!(documents[0].seq(), Some(1));
        assert_eq!(
            documents[0].filters.get("executable").map(String::as_str),
            Some("manual"),
            "plain filters survive export"
        );

        // Deterministic: re-export produces identical documents.jsonl.
        let pack_dir2 = dir.join("steps2");
        export_pack(&source, &options, &pack_dir2).unwrap();
        assert_eq!(
            jsonl,
            fs::read_to_string(pack_dir2.join(PACK_DOCUMENTS_FILE)).unwrap()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn export_assigns_seq_by_recorded_order_when_missing() {
        let mut source = service();
        // Session documents recorded without seq, with timestamps out
        // of insertion order.
        for (request_id, content, timestamp) in [
            ("r2", "Second recorded decision.", 2_000_i64),
            ("r1", "First recorded decision.", 1_000_i64),
            ("r3", "Third recorded decision.", 3_000_i64),
        ] {
            use crate::memory_api::{AddRequest, Message};
            source
                .add(AddRequest {
                    request_id: request_id.to_string(),
                    messages: vec![Message {
                        role: "assistant".to_string(),
                        timestamp: Some(timestamp),
                        content: content.to_string(),
                        expires_at_ms: None,
                        supersedes_id: None,
                    }],
                    user_id: crate::MCP_MEMORY_USER_ID.to_string(),
                    session_id: "recorded".to_string(),
                })
                .unwrap();
        }
        let documents =
            select_pack_documents(&source, &PackScope::Session("recorded".to_string()));
        let ordered: Vec<(i64, &str)> = documents
            .iter()
            .map(|doc| (doc.seq().expect("seq assigned on export"), doc.content.as_str()))
            .collect();
        assert_eq!(ordered[0].0, 1);
        assert!(ordered[0].1.contains("First recorded"), "{ordered:?}");
        assert_eq!(ordered[1].0, 2);
        assert!(ordered[1].1.contains("Second recorded"), "{ordered:?}");
        assert_eq!(ordered[2].0, 3);
        assert!(ordered[2].1.contains("Third recorded"), "{ordered:?}");
        // The store itself is untouched by export-time assignment.
        assert!(
            source
                .source_documents()
                .iter()
                .all(|doc| doc.seq().is_none()),
            "export must not mutate store documents"
        );
    }

    #[test]
    fn round_trip_preserves_seq_links_and_filters() {
        let dir = temp_dir("round-trip-order");
        let pack_dir = dir.join("steps");
        let mut source = service();
        // Doc ids are deterministic from request id; link step 36 to
        // step 37 the way a tutorial bridge would.
        let id36 = crate::memory_api::memory_document_id(
            crate::MCP_MEMORY_USER_ID,
            "step-36",
            0,
        );
        let id37 = crate::memory_api::memory_document_id(
            crate::MCP_MEMORY_USER_ID,
            "step-37",
            0,
        );
        add_ordered(
            &mut source,
            "step-37",
            "tutorial",
            "Step 37: add a large backdrop plane.",
            37,
            vec![id36.clone()],
            pack_filters(&[("part", "2"), ("executable", "mcp")]),
        );
        add_ordered(
            &mut source,
            "step-36",
            "tutorial",
            "Step 36: save the finished Part 1 scene.",
            36,
            vec![id37.clone()],
            pack_filters(&[("part", "1"), ("executable", "mcp")]),
        );
        let options = PackExportOptions::new("steps", PackScope::All);
        export_pack(&source, &options, &pack_dir).unwrap();

        let mut target = service();
        import_pack(&mut target, &pack_dir).unwrap();
        let imported36 = target
            .source_documents()
            .into_iter()
            .find(|doc| doc.seq() == Some(36))
            .expect("step 36 imported with seq");
        assert_eq!(imported36.doc_id, format!("pack:steps:{id36}"));
        assert_eq!(
            imported36.links,
            vec![format!("pack:steps:{id37}")],
            "prev/next link follows pack namespacing"
        );
        assert_eq!(
            imported36.filters.get("part").map(String::as_str),
            Some("1")
        );
        // Step 1-style addressing: seq is an exact search filter.
        let hits = target
            .search(SearchRequest {
                query: "backdrop plane".to_string(),
                options: None,
                user_id: crate::MCP_MEMORY_USER_ID.to_string(),
                top_k: 5,
                session_id: None,
                scope: None,
                filters: Some(pack_filters(&[("seq", "37")])),
                reference_date: None,
            })
            .unwrap()
            .data;
        assert_eq!(hits.len(), 1, "seq filter addresses one step: {hits:?}");
        assert!(hits[0].content.contains("Step 37"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn manifest_sequence_mismatch_is_rejected() {
        let dir = temp_dir("sequence-mismatch");
        let pack_dir = dir.join("steps");
        let mut source = service();
        add_ordered(
            &mut source,
            "step-1",
            "tutorial",
            "Step one.",
            1,
            vec![],
            BTreeMap::new(),
        );
        let options = PackExportOptions::new("steps", PackScope::All);
        export_pack(&source, &options, &pack_dir).unwrap();

        // Corrupt the sequence: name a document that is not in the pack.
        let manifest_path = pack_dir.join(PACK_MANIFEST_FILE);
        let mut manifest: PackManifest =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest.sequence = vec!["doc:does-not-exist".to_string()];
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let error = read_pack(&pack_dir).unwrap_err().to_string();
        assert!(
            error.contains("sequence does not match"),
            "mismatch is reported: {error}"
        );

        // Duplicate sequence entries are rejected too.
        let (manifest, documents) = {
            let mut options = PackExportOptions::new("steps", PackScope::All);
            options.overwrite = true;
            export_pack(&source, &options, &pack_dir).unwrap();
            read_pack(&pack_dir).unwrap()
        };
        let mut manifest = manifest;
        manifest.sequence = vec![
            documents[0].doc_id.clone(),
            documents[0].doc_id.clone(),
        ];
        fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        assert!(read_pack(&pack_dir).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn old_pack_without_sequence_still_imports_in_file_order() {
        let dir = temp_dir("old-pack");
        // Hand-authored pre-ordering pack: no sequence field, no seq.
        let doc = |id: &str, content: &str| {
            serde_json::json!({
                "doc_id": id,
                "source": format!("memory://mcp/old/{id}"),
                "content": content,
                "concept": "memory",
                "group_id": "old",
                "headings": [],
                "links": [],
                "timestamp": null,
                "doc_length": content.len(),
                "author_agent": "assistant",
                "filters": {},
            })
            .to_string()
        };
        fs::write(
            dir.join(PACK_MANIFEST_FILE),
            r#"{"format":"membrick-pack/1","name":"old","document_count":2}"#,
        )
        .unwrap();
        fs::write(
            dir.join(PACK_DOCUMENTS_FILE),
            format!(
                "{}\n{}\n",
                doc("b-doc", "Second in file order."),
                doc("a-doc", "First by id, second in file.")
            ),
        )
        .unwrap();
        let (manifest, documents) = read_pack(&dir).unwrap();
        assert!(manifest.sequence.is_empty());
        assert_eq!(documents[0].doc_id, "b-doc", "file order is preserved");
        let mut target = service();
        let report = import_pack(&mut target, &dir).unwrap();
        assert_eq!(report.added, 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn harbor_export_multi_step_from_parts() {
        let dir = temp_dir("harbor-multi");
        let task_dir = dir.join("tree-task");
        let mut source = service();
        add_ordered(&mut source, "s2", "tutorial", "Step two: Branch Rings 100.", 2, vec![], pack_filters(&[("part", "1")]));
        add_ordered(&mut source, "s1", "tutorial", "Step one: download bark.", 1, vec![], pack_filters(&[("part", "1")]));
        add_ordered(&mut source, "s3", "tutorial", "Step three: emission strength 20.", 3, vec![], pack_filters(&[("part", "2")]));
        let mut options = PackExportOptions::new("tree", PackScope::Session("tutorial".into()));
        options.format = PackExportFormat::Harbor;
        options.description = "Build the tree.".into();
        options.author = "RooAGI".into();
        options.tags = vec!["blender".into(), "tutorial".into()];
        let report = export_pack(&source, &options, &task_dir).unwrap();
        assert_eq!(report.format, "harbor");
        assert_eq!(report.document_count, 3);
        let toml = fs::read_to_string(task_dir.join("task.toml")).unwrap();
        assert!(toml.contains("schema_version = \"1.4\""), "{toml}");
        assert!(toml.contains("name = \"membrick/tree\""), "{toml}");
        assert!(toml.contains("multi_step_reward_strategy = \"mean\""), "{toml}");
        assert!(toml.contains("[[steps]]\nname = \"part-1\""), "{toml}");
        assert!(toml.contains("[[steps]]\nname = \"part-2\""), "{toml}");
        assert!(toml.contains("[[environment.mcp_servers]]"), "{toml}");
        let part1 = fs::read_to_string(task_dir.join("steps/part-1/instruction.md")).unwrap();
        assert!(part1.find("Step one").unwrap() < part1.find("Branch Rings 100").unwrap(), "{part1}");
        assert!(!part1.contains("emission strength 20"), "{part1}");
        let part2 = fs::read_to_string(task_dir.join("steps/part-2/instruction.md")).unwrap();
        assert!(part2.contains("emission strength 20"), "{part2}");
        for rel in ["tests/test.sh", "steps/part-1/tests/test.sh", "steps/part-2/tests/test.sh",
                    "steps/part-1/solution/README.md", "environment/Dockerfile",
                    "environment/pack/pack.json", "environment/pack/documents.jsonl"] {
            assert!(task_dir.join(rel).exists(), "missing {rel}");
        }
        let test_sh = fs::read_to_string(task_dir.join("steps/part-1/tests/test.sh")).unwrap();
        assert!(test_sh.contains("/logs/verifier"), "{test_sh}");
        assert!(test_sh.contains("reward.txt"), "{test_sh}");
        let dockerfile = fs::read_to_string(task_dir.join("environment/Dockerfile")).unwrap();
        assert!(dockerfile.contains("pip install --no-cache-dir membrick"), "{dockerfile}");
        assert!(dockerfile.contains("blender"), "blender tag installs blender: {dockerfile}");
        assert!(dockerfile.contains("membrick import pack /opt/membrick-pack /workspace"), "{dockerfile}");
        // Embedded pack is a valid pack in step order.
        let (manifest, documents) = read_pack(&task_dir.join("environment/pack")).unwrap();
        assert_eq!(manifest.document_count, 3);
        assert_eq!(documents[0].seq(), Some(1));
        // Deterministic: re-export elsewhere, same task.toml and instructions.
        let task2 = dir.join("tree-task-2");
        export_pack(&source, &options, &task2).unwrap();
        assert_eq!(toml, fs::read_to_string(task2.join("task.toml")).unwrap());
        assert_eq!(part1, fs::read_to_string(task2.join("steps/part-1/instruction.md")).unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn harbor_export_single_step_fallback() {
        let dir = temp_dir("harbor-single");
        let task_dir = dir.join("notes-task");
        let mut source = service();
        add(&mut source, "n1", "session-a", "A remembered decision.");
        let mut options = PackExportOptions::new("notes", PackScope::Session("session-a".into()));
        options.format = PackExportFormat::Harbor;
        options.harbor_org = "rooagi".into();
        export_pack(&source, &options, &task_dir).unwrap();
        let toml = fs::read_to_string(task_dir.join("task.toml")).unwrap();
        assert!(toml.contains("name = \"rooagi/notes\""), "{toml}");
        assert!(!toml.contains("[[steps]]"), "{toml}");
        assert!(task_dir.join("instruction.md").exists());
        assert!(task_dir.join("tests/test.sh").exists());
        assert!(task_dir.join("solution/README.md").exists());
        assert!(!task_dir.join("steps").exists());
        let dockerfile = fs::read_to_string(task_dir.join("environment/Dockerfile")).unwrap();
        assert!(!dockerfile.contains("install -y"), "no blender without the tag: {dockerfile}");
        let _ = fs::remove_dir_all(dir);
    }
}
