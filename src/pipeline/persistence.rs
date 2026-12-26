use super::json_records::read_json_records;
use super::record_files::{
    open_record_files, plan_record_files, write_record_files, RecordFilePlan, SavedRecords,
};
use super::{
    ChunkLifecycleMeta, IndexLocation, MemoryIndexLayout, MemoryIndexSegmentInspection,
    MemoryIndexSnapshot, MemoryIndexSnapshotInspection, PipelineOptions, StoreMetadata, StorePaths,
    CHUNK_LIFECYCLE_FILE, JSON_LAYOUT_VERSION, SEGMENT_MANIFEST_FILE, SEMANTIC_CORE_FILE,
    SEMANTIC_RELATIONS_FILE, STORE_LAYOUT_VERSION, STORE_SCHEMA_VERSION,
};
use crate::index::{
    ChunkView, DocRecord, KeyPhraseView, MemoryIndex, QueryDiagnostics, QueryTimings, SearchResult,
};
use crate::query_plan::PreparedQuery;
use crate::segments::SegmentManifest;
use crate::semantic_relations::{SemanticRelationStore, SupersessionOptions};
use crate::source::SourceDocument;
use anyhow::Result;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
pub(crate) fn execute_prepared_on_snapshot_parts(
    options: &PipelineOptions,
    source_docs: &HashMap<String, Arc<SourceDocument>>,
    records: &HashMap<String, Arc<DocRecord>>,
    semantic_relations: &SemanticRelationStore,
    snapshot: Option<&MemoryIndexSnapshot>,
    prepared: &PreparedQuery,
    top_k: usize,
    filters: &std::collections::BTreeMap<String, String>,
    // Stored documents that already match `filters`.
    additional_allowed_doc_ids: Option<&HashSet<String>>,
) -> Result<(Vec<SearchResult>, QueryTimings, QueryDiagnostics)> {
    let profile = std::env::var_os("MEMBRICK_QUERY_TIMINGS").is_some();
    let query_started = std::time::Instant::now();
    let Some(snapshot) = snapshot else {
        return Ok((
            Vec::new(),
            QueryTimings::default(),
            QueryDiagnostics::default(),
        ));
    };
    let filter_started = std::time::Instant::now();
    let needs_semantic_visibility =
        prepared.semantic_visibility_requires_doc_ids(semantic_relations);
    let filter_bitmap = if additional_allowed_doc_ids.is_some()
        || filters.is_empty()
        || (filters.len() == 1
            && needs_semantic_visibility
            && matches!(snapshot, MemoryIndexSnapshot::Single(_)))
    {
        None
    } else {
        match snapshot {
            MemoryIndexSnapshot::Single(index) => index.doc_bitmap_matching_filters(filters),
            MemoryIndexSnapshot::Segmented(_) => None,
        }
    };
    // For a one-filter, one-segment query, apply semantic supersession as a
    // bitmap subtraction. This avoids scanning every source document and
    // materializing an allow-list containing nearly the whole corpus.
    let effective_filter_bitmap = if additional_allowed_doc_ids.is_some() {
        None
    } else {
        match snapshot {
            MemoryIndexSnapshot::Single(index)
                if filters.len() == 1 && needs_semantic_visibility =>
            {
                let (key, value) = filters.first_key_value().expect("one filter");
                index
                    .doc_bitmap_for_single_filter(key, value)
                    .map(|mut allowed| {
                        allowed -= index
                            .doc_bitmap_for_id_iter(semantic_relations.superseded_document_ids());
                        allowed
                    })
            }
            MemoryIndexSnapshot::Segmented(segmented)
                if filters.len() == 1
                    && segmented.segment_count() == 1
                    && needs_semantic_visibility =>
            {
                let (key, value) = filters.first_key_value().expect("one filter");
                let index = &segmented.segments[0].index;
                index
                    .doc_bitmap_for_single_filter(key, value)
                    .map(|mut allowed| {
                        allowed -= index
                            .doc_bitmap_for_id_iter(semantic_relations.superseded_document_ids());
                        allowed
                    })
            }
            _ => None,
        }
    };
    let filter_allowed = if additional_allowed_doc_ids.is_some()
        || filters.is_empty()
        || effective_filter_bitmap.is_some()
    {
        None
    } else if let MemoryIndexSnapshot::Segmented(segmented) = snapshot {
        // Build the routing scope from the per-segment bitmap postings. This
        // preserves filter-aware segment selection without scanning records.
        // Per-segment filter bitmaps below are enough to prune routing and
        // constrain local queries. Materialize IDs only when semantic
        // supersession needs an explicit allow-list.
        if needs_semantic_visibility {
            segmented.doc_ids_matching_filters(filters)
        } else {
            None
        }
    } else if let MemoryIndexSnapshot::Single(index) = snapshot {
        // Only materialize IDs when semantic supersession must be intersected
        // with the filter. Without that policy, the query can enforce filters
        // directly from the index bitmap.
        if needs_semantic_visibility {
            index.doc_ids_matching_filters(filters)
        } else {
            None
        }
    } else {
        Some(
            records
                .iter()
                .filter(|(_, record)| {
                    filters.iter().all(|(key, value)| {
                        record
                            .filters
                            .get(key)
                            .is_some_and(|actual| actual == value)
                    })
                })
                .map(|(doc_id, _)| doc_id.clone())
                .collect::<HashSet<_>>(),
        )
    };
    // The common HTTP path scopes by one user filter. With a one-segment
    // snapshot, borrow that immutable posting directly instead of cloning the
    // bitmap into a temporary HashMap for every request.
    let single_segment_filter_bitmap = if additional_allowed_doc_ids.is_some() {
        None
    } else {
        match snapshot {
            MemoryIndexSnapshot::Segmented(segmented)
                if filters.len() == 1
                    && segmented.segment_count() == 1
                    && !needs_semantic_visibility =>
            {
                let (key, value) = filters.first_key_value().expect("one filter");
                segmented.segments[0]
                    .index
                    .doc_bitmap_for_single_filter(key, value)
            }
            _ => None,
        }
    };
    let filter_segment_bitmaps = if additional_allowed_doc_ids.is_some()
        || filters.is_empty()
        || single_segment_filter_bitmap.is_some()
        || effective_filter_bitmap.is_some()
    {
        None
    } else {
        match snapshot {
            MemoryIndexSnapshot::Segmented(segmented) => {
                Some(segmented.doc_bitmaps_matching_filters(filters))
            }
            MemoryIndexSnapshot::Single(_) => None,
        }
    };
    if profile {
        eprintln!(
            "query_timing filter_ms={:.3} filters={} segments={} semantics_empty={}",
            filter_started.elapsed().as_secs_f64() * 1000.0,
            filters.len(),
            match snapshot {
                MemoryIndexSnapshot::Single(_) => 1,
                MemoryIndexSnapshot::Segmented(segmented) => segmented.segment_count(),
            },
            semantic_relations.is_empty(),
        );
    }
    // With no semantic relations, semantic visibility is a no-op and the
    // document IDs are never read, and neither are they when a filter already
    // names the allowed documents. Avoid cloning every ID for those queries.
    let document_ids = if !needs_semantic_visibility
        || additional_allowed_doc_ids.is_some()
        || effective_filter_bitmap.is_some()
        || filter_allowed.is_some()
    {
        Vec::new()
    } else {
        source_docs.keys().cloned().collect::<Vec<_>>()
    };
    let allowed_doc_ids = match additional_allowed_doc_ids {
        // A caller's list is often every memory, so copy it only when
        // something in it has to go.
        Some(allowed)
            if needs_semantic_visibility
                && semantic_relations
                    .superseded_document_ids()
                    .any(|doc_id| allowed.contains(doc_id)) =>
        {
            Some(Cow::Owned(
                allowed
                    .iter()
                    .filter(|doc_id| !semantic_relations.is_superseded(doc_id))
                    .cloned()
                    .collect::<HashSet<_>>(),
            ))
        }
        Some(allowed) => Some(Cow::Borrowed(allowed)),
        None => prepared
            .semantic_allowed_doc_ids(filter_allowed, semantic_relations, &document_ids)
            .map(Cow::Owned),
    };
    let allowed_doc_ids = allowed_doc_ids.as_deref();

    let (results, timings, diagnostics) = match snapshot {
        MemoryIndexSnapshot::Segmented(segmented) => {
            let (query_top_n, max_query_n, routing_strategy, adaptive) =
                match &options.memory_index_layout {
                    MemoryIndexLayout::Segmented {
                        query_top_n,
                        routing_strategy,
                    } => (*query_top_n, *query_top_n, *routing_strategy, false),
                    MemoryIndexLayout::AdaptiveSegmented {
                        query_top_n,
                        max_query_n,
                        routing_strategy,
                    } => (*query_top_n, *max_query_n, *routing_strategy, true),
                    MemoryIndexLayout::Single => {
                        anyhow::bail!("segmented snapshot published under single-index options")
                    }
                };
            let mut context = prepared.temporal_context();
            context.freshness_policy = options.freshness_policy;
            context.allowed_doc_ids = allowed_doc_ids;
            context.allowed_doc_bitmap = filter_bitmap.as_ref();
            context.allowed_segment_doc_bitmaps = filter_segment_bitmaps.as_ref();
            let started = std::time::Instant::now();
            let multi_segment = segmented.segment_count() > 1;
            let output = if !multi_segment {
                let local_bitmap = filter_segment_bitmaps
                    .as_ref()
                    .and_then(|maps| maps.values().next())
                    .or(effective_filter_bitmap.as_ref())
                    .or(single_segment_filter_bitmap.as_ref());
                let mut local_context = context;
                if allowed_doc_ids.is_some() {
                    // The ID allow-list is materialized (field filters,
                    // possibly intersected with the semantic supersession
                    // allow-list): it is authoritative. Drop the bitmap --
                    // downstream prefers the bitmap over the ID set, and the
                    // bitmap cannot express supersession.
                    local_context.allowed_doc_bitmap = None;
                } else {
                    local_context.allowed_doc_ids = None;
                    local_context.allowed_doc_bitmap = local_bitmap;
                }
                let (results, query_timings) = segmented
                    .query_single_segment(
                        prepared.search_query(),
                        top_k,
                        local_context,
                        prepared.reference_date(),
                    )
                    .unwrap_or_default();
                if profile {
                    eprintln!(
                        "query_timing index_total_ms={:.3} lexical_ms={:.3} snapshot_ms={:.3} rerank_ms={:.3}",
                        query_timings.total_ms,
                        query_timings.lexical_bm25_ms,
                        query_timings.snapshot_query_ms,
                        query_timings.rerank_ms,
                    );
                }
                crate::segments::SegmentQueryOutput {
                    results,
                    diagnostics: Default::default(),
                }
            } else if options.fuse_global_arm {
                // Rank every segment once. The routed segments are part of
                // this ranking, so merging in a second, routed-only ranking
                // would count them twice and lift them over better matches in
                // segments the router did not pick.
                segmented.query_all_segments_with_temporal_context_at_and_diagnostics(
                    prepared.search_query(),
                    top_k,
                    context,
                    prepared.reference_date(),
                )
            } else if adaptive {
                segmented
                    .query_with_adaptive_segment_enrichment_temporal_context_and_strategy(
                        prepared.search_query(),
                        top_k,
                        query_top_n.max(1),
                        max_query_n.max(query_top_n).max(1),
                        routing_strategy,
                        context,
                        prepared.reference_date(),
                    )
                    .0
            } else {
                segmented.query_with_temporal_context_at_and_diagnostics_and_strategy(
                    prepared.search_query(),
                    top_k,
                    query_top_n.max(1),
                    routing_strategy,
                    context,
                    prepared.reference_date(),
                )
            };
            let timings = QueryTimings {
                total_ms: started.elapsed().as_secs_f64() * 1000.0,
                ..QueryTimings::default()
            };
            if profile {
                eprintln!(
                    "query_timing segmented_ms={:.3} total_ms={:.3} segments={}",
                    timings.total_ms,
                    query_started.elapsed().as_secs_f64() * 1000.0,
                    output.diagnostics.queried_segment_count
                );
            }
            let diagnostics = QueryDiagnostics {
                candidates: output.diagnostics.merged_result_count,
                snapshot_generation: output.diagnostics.snapshot_generation,
                shard_completeness: output.diagnostics.shard_completeness,
                ..QueryDiagnostics::default()
            };
            (
                prepared.annotate_semantic_results(output.results, semantic_relations, top_k),
                timings,
                diagnostics,
            )
        }
        MemoryIndexSnapshot::Single(index) => {
            let mut context = prepared.temporal_context();
            context.freshness_policy = options.freshness_policy;
            context.allowed_doc_ids = allowed_doc_ids;
            context.allowed_doc_bitmap = effective_filter_bitmap
                .as_ref()
                .or_else(|| filter_bitmap.as_ref().filter(|_| allowed_doc_ids.is_none()));
            let (results, timings, diagnostics) = index.query_with_temporal_context_at(
                prepared.search_query(),
                top_k,
                context,
                prepared.reference_date(),
            );
            (
                prepared.annotate_semantic_results(results, semantic_relations, top_k),
                timings,
                diagnostics,
            )
        }
    };

    Ok((results, timings, diagnostics))
}

pub(crate) fn inspect_memory_index_snapshot(
    snapshot: &MemoryIndexSnapshot,
) -> MemoryIndexSnapshotInspection {
    match snapshot {
        MemoryIndexSnapshot::Single(index) => {
            let mut doc_ids = index.docs.keys().cloned().collect::<Vec<_>>();
            doc_ids.sort();
            MemoryIndexSnapshotInspection {
                layout: "single".to_string(),
                segment_count: 1,
                global_document_count: index.docs.len(),
                segments: vec![MemoryIndexSegmentInspection {
                    segment_id: "global".to_string(),
                    document_count: doc_ids.len(),
                    doc_ids,
                    profile_term_count: 0,
                    profile_entity_count: 0,
                    profile_topic_count: 0,
                    profile_local_memory_count: 0,
                }],
            }
        }
        MemoryIndexSnapshot::Segmented(index) => MemoryIndexSnapshotInspection {
            layout: "segmented".to_string(),
            segment_count: index.segments.len(),
            global_document_count: index
                .segments
                .iter()
                .map(|segment| segment.doc_ids.len())
                .sum(),
            segments: index
                .segments
                .iter()
                .map(|segment| {
                    let (term_count, entity_count, topic_count, local_memory_count) =
                        index.routing_summary_counts(&segment.segment_id);
                    MemoryIndexSegmentInspection {
                        segment_id: segment.segment_id.clone(),
                        document_count: segment.doc_ids.len(),
                        doc_ids: segment.doc_ids.clone(),
                        profile_term_count: term_count,
                        profile_entity_count: entity_count,
                        profile_topic_count: topic_count,
                        profile_local_memory_count: local_memory_count,
                    }
                })
                .collect(),
        },
    }
}

fn index_location_name(index_location: &IndexLocation) -> String {
    match index_location {
        IndexLocation::InMemory => "in_memory".to_string(),
        IndexLocation::UnderCorpusRoot => "under_corpus_root".to_string(),
        IndexLocation::Explicit(_) => "explicit".to_string(),
    }
}

pub(crate) fn current_store_metadata(options: &PipelineOptions) -> StoreMetadata {
    StoreMetadata {
        schema_version: STORE_SCHEMA_VERSION,
        layout_version: STORE_LAYOUT_VERSION.to_string(),
        crate_version: env!("CARGO_PKG_VERSION").to_string(),
        index_location: index_location_name(&options.index_location),
    }
}

fn load_store_metadata(metadata_path: &Path) -> Result<Option<StoreMetadata>> {
    if !metadata_path.exists() {
        return Ok(None);
    }
    let contents = fs::read_to_string(metadata_path)?;
    Ok(Some(serde_json::from_str(&contents)?))
}

/// Whether an older version, which kept records as JSON, wrote the store last.
pub(crate) fn store_layout_is_json(store_paths: &StorePaths) -> Result<bool> {
    let Some(metadata_path) = store_paths.metadata_path.as_ref() else {
        return Ok(false);
    };
    let metadata = load_store_metadata(metadata_path)?;
    Ok(metadata.is_some_and(|metadata| metadata.layout_version == JSON_LAYOUT_VERSION))
}

pub(crate) fn persist_store_metadata(
    store_paths: &StorePaths,
    options: &PipelineOptions,
) -> Result<()> {
    let Some(metadata_path) = store_paths.metadata_path.as_ref() else {
        return Ok(());
    };
    let metadata = current_store_metadata(options);
    write_text_file_atomic(metadata_path, &serde_json::to_string_pretty(&metadata)?)?;
    Ok(())
}

pub(crate) fn ensure_store_metadata(
    store_paths: &StorePaths,
    options: &PipelineOptions,
) -> Result<()> {
    let Some(metadata_path) = store_paths.metadata_path.as_ref() else {
        return Ok(());
    };
    if let Some(root) = store_paths.root.as_ref() {
        fs::create_dir_all(root)?;
    }
    if let Some(existing) = load_store_metadata(metadata_path)? {
        let current = current_store_metadata(options);
        if existing.schema_version != current.schema_version {
            anyhow::bail!(
                "index schema mismatch at {}: found {}, expected {}",
                metadata_path.display(),
                existing.schema_version,
                current.schema_version
            );
        }
        // `upgrade_json_store` converts the older layout.
        if existing.layout_version != current.layout_version
            && existing.layout_version != JSON_LAYOUT_VERSION
        {
            anyhow::bail!(
                "index layout mismatch at {}: found {}, expected {}",
                metadata_path.display(),
                existing.layout_version,
                current.layout_version
            );
        }
        return Ok(());
    }
    persist_store_metadata(store_paths, options)
}

pub(crate) fn is_directory_empty(dir: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(dir)?;
    Ok(entries.next().is_none())
}

fn semantic_core_path(store_paths: &StorePaths) -> Option<PathBuf> {
    store_paths
        .semantic_dir
        .as_ref()
        .map(|dir| dir.join(SEMANTIC_CORE_FILE))
}

fn segment_manifest_path(store_paths: &StorePaths) -> Option<PathBuf> {
    store_paths
        .semantic_dir
        .as_ref()
        .map(|dir| dir.join(SEGMENT_MANIFEST_FILE))
}

pub(crate) fn load_segment_manifest(store_paths: &StorePaths) -> Result<Option<SegmentManifest>> {
    let Some(path) = segment_manifest_path(store_paths) else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&fs::read_to_string(path)?)?))
}

pub(crate) fn persist_segment_manifest(
    store_paths: &StorePaths,
    manifest: &SegmentManifest,
) -> Result<()> {
    let Some(semantic_dir) = store_paths.semantic_dir.as_ref() else {
        return Ok(());
    };
    fs::create_dir_all(semantic_dir)?;
    let path = segment_manifest_path(store_paths)
        .expect("segment manifest path should exist when semantic dir exists");
    write_text_file_atomic(&path, &serde_json::to_string_pretty(manifest)?)?;
    Ok(())
}

pub(crate) fn chunk_lifecycle_path(store_paths: &StorePaths) -> Option<PathBuf> {
    store_paths
        .semantic_dir
        .as_ref()
        .map(|dir| dir.join(CHUNK_LIFECYCLE_FILE))
}

pub(crate) fn chunk_lineage_key(doc_id: &str, chunk: ChunkView<'_>) -> String {
    format!(
        "{}::{}::{}::{}",
        doc_id,
        chunk.start_line,
        chunk.end_line,
        chunk.heading.trim().to_lowercase()
    )
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Records do not store `concept`; a reopened store derives it this way.
pub(crate) fn reconstructed_concept<'a>(
    headings: &'a [String],
    probable_topic: Option<&'a String>,
    doc_id: &'a String,
) -> &'a str {
    headings.first().or(probable_topic).unwrap_or(doc_id)
}

fn record_concept(record: &DocRecord) -> &str {
    reconstructed_concept(
        &record.headings,
        record.probable_topic.as_ref(),
        &record.doc_id,
    )
}

pub(crate) fn source_document_from_record(record: &DocRecord) -> SourceDocument {
    SourceDocument {
        doc_id: record.doc_id.clone(),
        source: record.source.clone(),
        // A reopened store keeps one copy: the document shares the record's text.
        content: record.content.clone(),
        concept: record_concept(record).to_string(),
        group_id: record.group_id.clone(),
        filters: record.filters.clone(),
        headings: record.headings.clone(),
        links: record.links.clone(),
        timestamp: record.timestamp.clone(),
        doc_length: record.doc_length,
        author_agent: record.author_agent.clone(),
        // Restore the persisted phrases and their extraction stamp so a
        // reopened index knows which documents are already done (an empty
        // phrase list with a matching stamp is a legitimate empty result,
        // not a document still waiting for extraction).
        key_phrases: record
            .all_key_phrases()
            .map(KeyPhraseView::to_key_phrase)
            .collect(),
        key_phrase_extraction_hash: record.key_phrase_extraction_hash.clone(),
    }
}

/// Whether `doc` equals what [`source_document_from_record`] rebuilds from
/// `record`, for every field relation extraction reads. Keep this in step with
/// that function. Key phrases are restored too but never read by relations.
fn matches_reconstruction(doc: &SourceDocument, record: &DocRecord) -> bool {
    doc.doc_id == record.doc_id
        && doc.source == record.source
        && record.content == doc.content
        && doc.concept == record_concept(record)
        && doc.group_id == record.group_id
        && doc.filters == record.filters
        && doc.headings == record.headings
        && doc.links == record.links
        && doc.timestamp == record.timestamp
        && doc.doc_length == record.doc_length
        && doc.author_agent == record.author_agent
}

/// Bump when claim extraction or relation detection changes, so caches
/// written by older code are rebuilt instead of reused.
const SEMANTIC_RELATIONS_CACHE_VERSION: u32 = 1;

#[derive(serde::Deserialize)]
struct PersistedSemanticRelations {
    version: u32,
    fingerprint: String,
    store: SemanticRelationStore,
}

#[derive(serde::Serialize)]
struct PersistedSemanticRelationsRef<'a> {
    version: u32,
    fingerprint: &'a str,
    store: &'a SemanticRelationStore,
}

fn semantic_relations_path(store_paths: &StorePaths) -> Option<PathBuf> {
    store_paths
        .semantic_dir
        .as_ref()
        .map(|dir| dir.join(SEMANTIC_RELATIONS_FILE))
}

/// Identifies the documents a restart would rebuild relations from. It covers
/// every record field [`source_document_from_record`] copies. Content enters
/// through the record content hash, which is derived from it.
fn semantic_relations_fingerprint(
    records: &HashMap<String, Arc<DocRecord>>,
    options: SupersessionOptions,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    fn field(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    fn optional(hasher: &mut Sha256, value: &Option<String>) {
        hasher.update([u8::from(value.is_some())]);
        if let Some(value) = value {
            field(hasher, value.as_bytes());
        }
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, b"membrick-semantic-relations-cache");
    hasher.update(SEMANTIC_RELATIONS_CACHE_VERSION.to_le_bytes());
    field(&mut hasher, &serde_json::to_vec(&options)?);
    let mut ordered = records.values().map(AsRef::as_ref).collect::<Vec<_>>();
    ordered.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
    for record in ordered {
        field(&mut hasher, record.doc_id.as_bytes());
        if record.content_hash.is_empty() {
            field(&mut hasher, b"content");
            field(&mut hasher, record.content.as_bytes());
        } else {
            field(&mut hasher, b"hash");
            field(&mut hasher, record.content_hash.as_bytes());
        }
        field(&mut hasher, record.source.as_bytes());
        optional(&mut hasher, &record.group_id);
        hasher.update((record.filters.len() as u64).to_le_bytes());
        for (key, value) in &record.filters {
            field(&mut hasher, key.as_bytes());
            field(&mut hasher, value.as_bytes());
        }
        hasher.update((record.headings.len() as u64).to_le_bytes());
        for heading in &record.headings {
            field(&mut hasher, heading.as_bytes());
        }
        optional(&mut hasher, &record.probable_topic);
        hasher.update((record.links.len() as u64).to_le_bytes());
        for link in &record.links {
            field(&mut hasher, link.as_bytes());
        }
        optional(&mut hasher, &record.timestamp);
        hasher.update((record.doc_length as u64).to_le_bytes());
        optional(&mut hasher, &record.author_agent);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Serialize `relations` as the cache a restart would load, or `None` when the
/// live documents cannot be matched to `records`. Live documents that differ
/// from their reconstruction (for example in `concept`) are replaced by the
/// reconstruction through the incremental update, so the cached store equals
/// a full rebuild from `records`.
pub(crate) fn prepare_semantic_relations(
    relations: &SemanticRelationStore,
    source_docs: &HashMap<String, Arc<SourceDocument>>,
    records: &HashMap<String, Arc<DocRecord>>,
    options: SupersessionOptions,
) -> Result<Option<Vec<u8>>> {
    if source_docs.len() != records.len() {
        return Ok(None);
    }
    let mut reconstructed = Vec::new();
    for (doc_id, record) in records {
        let Some(doc) = source_docs.get(doc_id) else {
            return Ok(None);
        };
        if !matches_reconstruction(doc, record) {
            reconstructed.push(Arc::new(source_document_from_record(record)));
        }
    }
    let rebased;
    let relations = if reconstructed.is_empty() {
        relations
    } else {
        let mut all_docs = source_docs.clone();
        for doc in &reconstructed {
            all_docs.insert(doc.doc_id.clone(), doc.clone());
        }
        let changed = reconstructed.iter().map(AsRef::as_ref).collect::<Vec<_>>();
        let mut store = relations.clone();
        store.update_documents_borrowed(&all_docs, &changed, &[], options)?;
        rebased = store;
        &rebased
    };
    let fingerprint = semantic_relations_fingerprint(records, options)?;
    let payload = PersistedSemanticRelationsRef {
        version: SEMANTIC_RELATIONS_CACHE_VERSION,
        fingerprint: &fingerprint,
        store: relations,
    };
    Ok(Some(oxicode::serde::encode_to_vec(
        &payload,
        oxicode::config::standard(),
    )?))
}

pub(crate) fn persist_semantic_relations(paths: &StorePaths, bytes: &[u8]) -> Result<()> {
    let Some(path) = semantic_relations_path(paths) else {
        return Ok(());
    };
    write_bytes_file_atomic(&path, bytes)
}

/// Prepare and write the relation cache. A cache that cannot be written only
/// costs the next start a rebuild, so failures are reported, not returned.
pub(crate) fn persist_semantic_relations_best_effort(
    paths: &StorePaths,
    relations: &SemanticRelationStore,
    source_docs: &HashMap<String, Arc<SourceDocument>>,
    records: &HashMap<String, Arc<DocRecord>>,
    options: SupersessionOptions,
) {
    if paths.semantic_dir.is_none() {
        return;
    }
    let result = prepare_semantic_relations(relations, source_docs, records, options)
        .and_then(|bytes| bytes.map_or(Ok(()), |bytes| persist_semantic_relations(paths, &bytes)));
    if let Err(error) = result {
        tracing::warn!("could not write semantic relation cache: {error:#}");
    }
}

/// The cached relation store, when it was built from exactly these records
/// with these options by this version of the relation code.
pub(crate) fn load_semantic_relations(
    paths: &StorePaths,
    records: &HashMap<String, Arc<DocRecord>>,
    options: SupersessionOptions,
) -> Option<SemanticRelationStore> {
    let bytes = fs::read(semantic_relations_path(paths)?).ok()?;
    let (cached, _): (PersistedSemanticRelations, _) =
        oxicode::serde::decode_from_slice(&bytes, oxicode::config::standard()).ok()?;
    if cached.version != SEMANTIC_RELATIONS_CACHE_VERSION {
        return None;
    }
    let fingerprint = semantic_relations_fingerprint(records, options).ok()?;
    (cached.fingerprint == fingerprint).then_some(cached.store)
}

/// Every record saved in a semantic directory. Only reads: a store that still
/// has JSON files is not converted. Empty when nothing is saved.
pub(crate) fn load_persisted_records(semantic_dir: &Path) -> Result<Vec<DocRecord>> {
    if let Some(json) = read_json_records(semantic_dir)? {
        return Ok(json.records);
    }
    let Some(saved) = open_record_files(semantic_dir)? else {
        return Ok(Vec::new());
    };
    Ok(Arc::unwrap_or_clone(saved.records)
        .into_values()
        .map(Arc::unwrap_or_clone)
        .collect())
}

type SemanticState = (
    HashMap<String, Arc<SourceDocument>>,
    HashMap<String, Arc<DocRecord>>,
    HashMap<String, ChunkLifecycleMeta>,
    Option<MemoryIndex>,
    // The records as they are on disk, so a checkpoint writes only changes.
    Option<SavedRecords>,
);

pub(crate) fn load_semantic_state(
    store_paths: &StorePaths,
    layout: &MemoryIndexLayout,
) -> Result<SemanticState> {
    let empty = || Ok((HashMap::new(), HashMap::new(), HashMap::new(), None, None));
    let Some(semantic_dir) = store_paths.semantic_dir.as_deref() else {
        return empty();
    };
    let Some(saved) = open_record_files(semantic_dir)? else {
        return empty();
    };
    let core_path = semantic_core_path(store_paths);
    if matches!(layout, MemoryIndexLayout::Single)
        && !core_path.as_ref().is_some_and(|p| p.exists())
    {
        return empty();
    }

    let persisted_lifecycle: Vec<ChunkLifecycleMeta> = match chunk_lifecycle_path(store_paths) {
        Some(path) if path.exists() => serde_json::from_str(&fs::read_to_string(path)?)?,
        _ => Vec::new(),
    };
    let snapshot = match layout {
        MemoryIndexLayout::Single => Some(MemoryIndex::load_with_binary_core(
            saved
                .records
                .values()
                .map(|record| record.as_ref().clone())
                .collect(),
            core_path
                .as_ref()
                .expect("single layout requires a core path"),
            None,
            false,
        )?),
        MemoryIndexLayout::Segmented { .. } | MemoryIndexLayout::AdaptiveSegmented { .. } => None,
    };
    let records = saved.records.as_ref().clone();
    let source_docs = records
        .iter()
        .map(|(doc_id, record)| (doc_id.clone(), record.document.clone()))
        .collect();
    let mut chunk_lifecycle = persisted_lifecycle
        .into_iter()
        .map(|meta| (meta.chunk_id.clone(), meta))
        .collect::<HashMap<_, _>>();
    if chunk_lifecycle.is_empty() {
        for record in records.values().map(AsRef::as_ref) {
            for chunk in record.section_chunks() {
                let chunk_id = chunk.chunk_id.to_string();
                chunk_lifecycle.insert(
                    chunk_id.clone(),
                    ChunkLifecycleMeta {
                        chunk_id,
                        doc_id: record.doc_id.clone(),
                        lineage_key: chunk_lineage_key(&record.doc_id, chunk),
                        version: 1,
                        is_latest: true,
                        supersedes_chunk_id: None,
                        updated_at_ms: current_time_ms(),
                        change_reason: Some("bootstrap".to_string()),
                    },
                );
            }
        }
    }
    Ok((source_docs, records, chunk_lifecycle, snapshot, Some(saved)))
}

pub(crate) struct PreparedSemanticState {
    files: RecordFilePlan,
    lifecycle: String,
    core: Option<Vec<u8>>,
}

/// Collect a matching generation without touching the filesystem. Records
/// never change once they are built, so holding them is enough.
///
/// `saved` is what is on disk already, see [`plan_record_files`].
pub(crate) fn prepare_semantic_state(
    snapshot: Option<&MemoryIndex>,
    records: &Arc<HashMap<String, Arc<DocRecord>>>,
    chunk_lifecycle_map: &HashMap<String, ChunkLifecycleMeta>,
    saved: Option<&SavedRecords>,
) -> Result<PreparedSemanticState> {
    let mut lifecycle = chunk_lifecycle_map.values().collect::<Vec<_>>();
    lifecycle.sort_by(|a, b| a.chunk_id.cmp(&b.chunk_id));
    Ok(PreparedSemanticState {
        files: plan_record_files(records, saved),
        lifecycle: serde_json::to_string(&lifecycle)?,
        core: snapshot.map(MemoryIndex::to_bytes).transpose()?,
    })
}

/// Write what [`prepare_semantic_state`] collected. Returns what is on disk
/// afterwards, or `None` for a store that is only in memory.
pub(crate) fn persist_prepared_semantic_state(
    paths: &StorePaths,
    prepared: &PreparedSemanticState,
) -> Result<Option<SavedRecords>> {
    let Some(semantic_dir) = paths.semantic_dir.as_ref() else {
        return Ok(None);
    };
    let written = write_record_files(semantic_dir, &prepared.files)?;
    write_text_file_atomic(
        &chunk_lifecycle_path(paths).expect("lifecycle path"),
        &prepared.lifecycle,
    )?;
    if let Some(core) = &prepared.core {
        write_bytes_file_atomic(&semantic_core_path(paths).expect("core path"), core)?;
    }
    written.commit().map(Some)
}

pub(crate) fn persist_semantic_state(
    paths: &StorePaths,
    snapshot: Option<&MemoryIndex>,
    records: &Arc<HashMap<String, Arc<DocRecord>>>,
    lifecycle: &HashMap<String, ChunkLifecycleMeta>,
    saved: Option<&SavedRecords>,
) -> Result<Option<SavedRecords>> {
    if paths.semantic_dir.is_none() {
        return Ok(None);
    }
    let prepared = prepare_semantic_state(snapshot, records, lifecycle, saved)?;
    persist_prepared_semantic_state(paths, &prepared)
}

pub(crate) fn ensure_safe_output_path(path: &Path) -> Result<()> {
    if path.is_dir() {
        anyhow::bail!("refusing to write: output path is a directory");
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to write: output path is a symlink");
        }
    }
    if let Some(parent) = path.parent() {
        let mut cur = if parent.is_absolute() {
            PathBuf::from("/")
        } else {
            std::env::current_dir()?
        };
        for comp in parent.components() {
            use std::path::Component;
            match comp {
                Component::RootDir | Component::CurDir => continue,
                Component::ParentDir => {
                    anyhow::bail!("refusing to write: parent traversal is not allowed")
                }
                Component::Normal(seg) => {
                    cur.push(seg);
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            anyhow::bail!(
                                "refusing to write: parent path component is a symlink ({})",
                                cur.display()
                            );
                        }
                    }
                }
                Component::Prefix(_) => {}
            }
        }
    }
    Ok(())
}

fn atomic_temp_path(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("output");
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..1000u32 {
        let candidate = parent.join(format!(".{}.{}.{}.tmp", stem, pid, nanos + attempt as u128));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    anyhow::bail!(
        "unable to allocate temporary file path for {}",
        path.display()
    )
}

pub(crate) fn write_text_file_atomic(path: &Path, content: &str) -> Result<()> {
    write_text_file_atomic_with_permissions(path, content, false)
}

pub(crate) fn write_private_text_file_atomic(path: &Path, content: &str) -> Result<()> {
    write_text_file_atomic_with_permissions(path, content, true)
}

fn write_text_file_atomic_with_permissions(
    path: &Path,
    content: &str,
    private: bool,
) -> Result<()> {
    write_bytes_file_atomic_with_permissions(path, content.as_bytes(), private)
}

pub(crate) fn write_bytes_file_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_bytes_file_atomic_with_permissions(path, content, false)
}

fn write_bytes_file_atomic_with_permissions(
    path: &Path,
    content: &[u8],
    private: bool,
) -> Result<()> {
    write_file_atomic_with(path, private, |file| {
        file.write_all(content)?;
        Ok(())
    })
}

fn write_file_atomic_with(
    path: &Path,
    private: bool,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    ensure_safe_output_path(path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let temp_path = atomic_temp_path(path)?;
    let mut created = false;
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(&temp_path)?;
        created = true;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(&temp_path);
    }
    result?;
    // Unix permits opening and syncing a directory to make the rename durable.
    // Windows does not expose directory fsync through `File::open`; doing so
    // fails with ERROR_ACCESS_DENIED after the destination was already replaced.
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod record_checkpoint_tests {
    use super::super::json_records::upgrade_json_store;
    use super::super::record_files::record_file_dir;
    use super::*;

    type Records = Arc<HashMap<String, Arc<DocRecord>>>;

    fn records(count: usize, content: &str) -> Records {
        let record = |i| {
            let doc_id = format!("doc-{i}");
            let record = record(&doc_id, content);
            (doc_id, record)
        };
        Arc::new((0..count).map(record).collect())
    }

    fn save(paths: &StorePaths, records: &Records, saved: Option<&SavedRecords>) -> SavedRecords {
        persist_semantic_state(paths, None, records, &HashMap::new(), saved)
            .unwrap()
            .unwrap()
    }

    fn files_on_disk(paths: &StorePaths) -> Vec<String> {
        let dir = record_file_dir(paths.semantic_dir.as_deref().unwrap());
        let mut names = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "manifest.json")
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn names(saved: &SavedRecords) -> Vec<String> {
        let mut names = saved
            .files
            .iter()
            .map(|file| file.name.clone())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn record(doc_id: &str, content: &str) -> Arc<DocRecord> {
        Arc::new(
            serde_json::from_value(serde_json::json!({
                "doc_id":doc_id, "source":format!("test://{doc_id}"), "content":content,
                "timestamp":null, "doc_length":content.len(), "author_agent":null,
                "group_id":null, "probable_topic":null, "doc_type_guess":null,
                "headings":[], "key_entities":[], "important_terms":[],
                "section_chunks":[], "embedding":null, "top_claims":[],
                "provenance":{"source":format!("test://{doc_id}"), "timestamp":null,
                    "ner_provider":"heuristic", "term_ranker":"yake", "index_version":"test"}
            }))
            .unwrap(),
        )
    }

    fn temp_paths(name: &str) -> StorePaths {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("mb-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        StorePaths {
            root: Some(root.clone()),
            semantic_dir: Some(root),
            lexical_dir: None,
            metadata_path: None,
        }
    }

    fn loaded_contents(paths: &StorePaths) -> (HashMap<String, String>, SavedRecords) {
        let (_, records, _, _, saved) = load_semantic_state(
            paths,
            &MemoryIndexLayout::Segmented {
                query_top_n: 4,
                routing_strategy: crate::segments::SegmentRoutingStrategy::SparseOverlap,
            },
        )
        .unwrap();
        let contents = records
            .into_iter()
            .map(|(doc_id, record)| (doc_id, record.content.to_string()))
            .collect();
        (contents, saved.expect("record files"))
    }

    /// Large enough that a few hundred records fill several files.
    fn long(word: &str) -> String {
        word.repeat(200_000 / word.len())
    }

    #[test]
    fn a_checkpoint_keeps_the_files_without_changes() {
        let paths = temp_paths("checkpoint-files");
        let first = records(200, &long("first "));
        let saved = save(&paths, &first, None);
        assert!(saved.files.len() > 3);

        // Loading gives new values, so continue from what a restart sees.
        let (_, saved) = loaded_contents(&paths);
        let mut changed = saved.records.as_ref().clone();
        changed.insert("doc-7".into(), record("doc-7", "second"));
        changed.remove("doc-42");
        changed.insert("doc-new".into(), record("doc-new", "added"));
        let touched = |file: &crate::pipeline::record_files::SavedFile| {
            file.doc_ids
                .iter()
                .any(|doc_id| *doc_id == "doc-7" || *doc_id == "doc-42")
        };
        let untouched = saved
            .files
            .iter()
            .filter(|file| !touched(file) && file.record_bytes > 4 * 1024 * 1024)
            .map(|file| file.name.clone())
            .collect::<Vec<_>>();
        assert!(!untouched.is_empty());
        let after = save(&paths, &Arc::new(changed), Some(&saved));
        for name in &untouched {
            assert!(names(&after).contains(name), "{name} was written again");
        }
        for file in saved.files.iter().filter(|file| touched(file)) {
            assert!(!names(&after).contains(&file.name));
        }
        assert_eq!(files_on_disk(&paths), names(&after));

        let (contents, _) = loaded_contents(&paths);
        assert_eq!(contents.len(), 200);
        assert_eq!(contents["doc-7"], "second");
        assert_eq!(contents["doc-new"], "added");
        assert!(!contents.contains_key("doc-42"));
        // Records read from a file that was deleted meanwhile stay readable.
        assert_eq!(saved.records["doc-42"].content, long("first "));
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }

    #[test]
    fn many_small_checkpoints_leave_few_files() {
        let paths = temp_paths("checkpoint-small");
        let mut current = HashMap::new();
        let mut saved = None;
        for i in 0..200 {
            let doc_id = format!("doc-{i}");
            current.insert(doc_id.clone(), record(&doc_id, "small"));
            saved = Some(save(&paths, &Arc::new(current.clone()), saved.as_ref()));
        }
        assert!(files_on_disk(&paths).len() <= 10, "{:?}", files_on_disk(&paths));
        assert_eq!(loaded_contents(&paths).0.len(), 200);

        // Removing everything leaves no files.
        save(&paths, &Arc::default(), saved.as_ref());
        assert!(files_on_disk(&paths).is_empty());
        assert!(loaded_contents(&paths).0.is_empty());
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }

    /// A checkpoint that stops after writing some of its files must leave the
    /// previous checkpoint whole, not a mix of new and old files.
    #[test]
    fn checkpoint_stopped_partway_keeps_the_previous_records() {
        let paths = temp_paths("checkpoint-partial");
        let saved = save(&paths, &records(200, &long("first ")), None);
        let second = records(200, &long("second "));
        // One new file cannot be written, while the others can.
        let blocked =
            record_file_dir(paths.semantic_dir.as_deref().unwrap()).join("2-1.records");
        fs::create_dir(&blocked).unwrap();
        let stopped =
            persist_semantic_state(&paths, None, &second, &HashMap::new(), Some(&saved));
        assert!(stopped.is_err());
        assert!(files_on_disk(&paths).len() > saved.files.len() + 1);
        let (contents, _) = loaded_contents(&paths);
        assert_eq!(contents.len(), 200);
        assert!(contents.values().all(|content| *content == long("first ")));

        // The next checkpoint completes and removes what the stopped one left.
        fs::remove_dir(&blocked).unwrap();
        let saved = save(&paths, &second, Some(&saved));
        let (contents, _) = loaded_contents(&paths);
        assert!(contents.values().all(|content| *content == long("second ")));
        assert_eq!(files_on_disk(&paths), names(&saved));
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_file_fails_the_load_instead_of_dropping_its_records() {
        let paths = temp_paths("damaged-file");
        let saved = save(&paths, &records(200, "kept"), None);
        assert_eq!(loaded_contents(&paths).0.len(), 200);
        let semantic_dir = paths.semantic_dir.as_deref().unwrap();
        let path = record_file_dir(semantic_dir).join(&saved.files[0].name);
        let whole = fs::read(&path).unwrap();

        let error = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            format!("{:#}", open_record_files(semantic_dir).unwrap_err())
        };
        assert!(error(&whole[..whole.len() / 2]).contains("not a complete record file"));
        assert!(error(b"").contains("not a complete record file"));
        // One changed bit anywhere is noticed.
        for at in [8, whole.len() / 3, whole.len() / 2, whole.len() - 25] {
            let mut bytes = whole.clone();
            bytes[at] ^= 1;
            assert!(error(&bytes).contains(&saved.files[0].name), "byte {at}");
        }
        fs::remove_file(&path).unwrap();
        assert!(open_record_files(semantic_dir).is_err());
        fs::write(&path, &whole).unwrap();
        assert_eq!(loaded_contents(&paths).0.len(), 200);
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }

    fn json_records(records: &[&Arc<DocRecord>]) -> String {
        serde_json::json!({
            "schema_version": STORE_SCHEMA_VERSION,
            "layout_version": JSON_LAYOUT_VERSION,
            "records": records.iter().map(|record| {
                serde_json::to_value(crate::pipeline::PersistedDocRecord::from(
                    record.as_ref().clone(),
                ))
                .unwrap()
            }).collect::<Vec<_>>(),
        })
        .to_string()
    }

    /// The layout version 0.7.0 to 0.13.0 wrote.
    fn write_json_shards(paths: &StorePaths, records: &Records) {
        let dir = paths.semantic_dir.as_ref().unwrap().join("records-shards");
        fs::create_dir_all(&dir).unwrap();
        let all = records.values().collect::<Vec<_>>();
        let (left, right) = all.split_at(all.len() / 2);
        fs::write(dir.join("00-1.json"), json_records(left)).unwrap();
        fs::write(dir.join("01-1.json"), json_records(right)).unwrap();
        let mut files = vec![None; 64];
        files[0] = Some("00-1.json");
        files[1] = Some("01-1.json");
        let manifest = serde_json::json!({
            "schema_version": STORE_SCHEMA_VERSION,
            "layout_version": JSON_LAYOUT_VERSION,
            "generation": 1,
            "files": files,
        });
        fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    }

    fn with_metadata(mut paths: StorePaths) -> StorePaths {
        let path = paths.root.as_ref().unwrap().join("metadata.json");
        let mut metadata = current_store_metadata(&PipelineOptions::default());
        metadata.layout_version = JSON_LAYOUT_VERSION.into();
        fs::write(&path, serde_json::to_string(&metadata).unwrap()).unwrap();
        paths.metadata_path = Some(path);
        paths
    }

    fn layout(path: &Path) -> String {
        load_store_metadata(path).unwrap().unwrap().layout_version
    }

    #[test]
    fn a_json_store_is_converted_once_and_kept_as_a_backup() {
        let options = PipelineOptions::default();
        for single_file in [false, true] {
            let paths = with_metadata(temp_paths(&format!("json-store-{single_file}")));
            let dir = paths.semantic_dir.clone().unwrap();
            let old = records(20, "Le café 東京");
            let moved = if single_file {
                let all = old.values().collect::<Vec<_>>();
                fs::write(dir.join("records.json"), json_records(&all)).unwrap();
                "records.json"
            } else {
                write_json_shards(&paths, &old);
                "records-shards"
            };
            // Looking at a store does not convert it.
            assert_eq!(load_persisted_records(&dir).unwrap().len(), 20);
            assert!(dir.join(moved).exists());

            upgrade_json_store(&paths, &options).unwrap();
            assert!(!dir.join(moved).exists());
            assert_eq!(layout(paths.metadata_path.as_ref().unwrap()), STORE_LAYOUT_VERSION);
            let (contents, _) = loaded_contents(&paths);
            assert_eq!(contents.len(), 20);
            assert!(contents.values().all(|content| content == "Le café 東京"));

            // A second start has nothing to do.
            let files = files_on_disk(&paths);
            upgrade_json_store(&paths, &options).unwrap();
            assert_eq!(files_on_disk(&paths), files);

            // The backup is a store an older version can read.
            let backup = dir.join("json-backup");
            assert_eq!(layout(&backup.join("metadata.json")), JSON_LAYOUT_VERSION);
            assert_eq!(
                read_json_records(&backup).unwrap().unwrap().records.len(),
                20
            );
            fs::remove_dir_all(paths.root.unwrap()).unwrap();
        }
    }

    /// Until the JSON is moved it is the truth, whatever is there already.
    #[test]
    fn a_conversion_that_stopped_partway_is_done_again() {
        let paths = with_metadata(temp_paths("json-stopped"));
        save(&paths, &records(5, "from a stopped conversion"), None);
        write_json_shards(&paths, &records(20, "json"));
        upgrade_json_store(&paths, &PipelineOptions::default()).unwrap();
        let (contents, saved) = loaded_contents(&paths);
        assert_eq!(contents.len(), 20);
        assert!(contents.values().all(|content| content == "json"));
        assert_eq!(files_on_disk(&paths), names(&saved));
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_json_store_is_left_as_it_is() {
        let paths = with_metadata(temp_paths("json-damaged"));
        write_json_shards(&paths, &records(20, "json"));
        let dir = paths.semantic_dir.clone().unwrap();
        fs::write(dir.join("records-shards/01-1.json"), "{").unwrap();
        assert!(upgrade_json_store(&paths, &PipelineOptions::default()).is_err());
        assert!(dir.join("records-shards/manifest.json").exists());
        assert!(!dir.join("json-backup").exists());
        assert_eq!(layout(paths.metadata_path.as_ref().unwrap()), JSON_LAYOUT_VERSION);
        fs::remove_dir_all(paths.root.unwrap()).unwrap();
    }
}

/// Every persisted record as JSON, text included.
#[cfg(test)]
pub(crate) fn persisted_record_values(semantic_dir: &Path) -> Vec<serde_json::Value> {
    let mut records = load_persisted_records(semantic_dir)
        .unwrap()
        .into_iter()
        .map(|record| {
            let record = crate::pipeline::PersistedDocRecord::from(record);
            // Through text, which is how JSON rounds the scores.
            serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&record).unwrap())
                .unwrap()
        })
        .collect::<Vec<_>>();
    records.sort_by(|a, b| a["doc_id"].as_str().cmp(&b["doc_id"].as_str()));
    records
}
