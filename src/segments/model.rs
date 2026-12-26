use crate::index::{DocRecord, MemoryIndex, TemporalQueryContext};
use crate::query_semantics::parse_reference_date;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use super::catalog::*;
use super::query::*;
use super::routing::*;

pub(crate) const KL_SMOOTHING: f32 = 1.0e-6;
pub(crate) const LOCAL_IDF_FLOOR: f32 = 1.0;
pub(crate) const LOCAL_MEMORY_DECAY: f32 = 0.82;
pub(crate) const LOCAL_MEMORY_PRUNE_BELOW: f32 = 0.015;
pub(crate) const LOCAL_MEMORY_BASE_SIGNAL: f32 = 0.04;
pub(crate) const LOCAL_MEMORY_IMPORTANT_TERM_WEIGHT: f32 = 1.0;
pub(crate) const LOCAL_MEMORY_ENTITY_WEIGHT: f32 = 1.4;
pub(crate) const LOCAL_MEMORY_TOPIC_WEIGHT: f32 = 0.8;
pub(crate) const LOCAL_MEMORY_NEARBY_REINFORCEMENT: f32 = 0.08;
pub(crate) const LOCAL_MEMORY_PROFILE_WEIGHT: f32 = 0.35;
pub(crate) const LOCAL_MEMORY_RECORD_TERM_LIMIT: usize = 24;
pub(crate) const LOCAL_FREQUENCY_MAX_SOURCE_POSTINGS: usize = 64;
pub(crate) const LOCAL_MEMORY_SEGMENT_TERM_LIMIT: usize = 96;
pub(crate) const SEGMENT_ENRICHMENT_TERM_LIMIT: usize = 6;
pub(crate) const ADAPTIVE_MIN_QUERY_COVERAGE: f32 = 0.80;
pub(crate) const ADAPTIVE_CLOSE_SCORE_RATIO: f32 = 0.80;
pub(crate) const RERANK_NORMALIZED_RESULT_WEIGHT: f32 = 1.0;
pub(crate) const RERANK_ROUTE_WEIGHT: f32 = 0.35;
pub(crate) const RERANK_QUERY_EVIDENCE_WEIGHT: f32 = 0.18;
pub(crate) const RERANK_ENRICHED_EVIDENCE_WEIGHT: f32 = 0.14;
pub(crate) const RERANK_LOCAL_EVIDENCE_WEIGHT: f32 = 0.12;
pub(crate) const RERANK_TEMPORAL_WEIGHT: f32 = 0.10;
pub(crate) const RERANK_COMMON_ONLY_PENALTY: f32 = 0.18;
pub(crate) const CONNECTED_EXPANSION_POOL_MULTIPLIER: usize = 3;
pub(crate) const CONNECTED_NEIGHBOR_CANDIDATE_LIMIT: usize = 128;
pub(crate) const CONNECTED_EXPANSION_MIN_SCORE: f32 = 1.4;
pub(crate) const CONNECTED_EXPANSION_MAX_SWAP_PENALTY: f32 = 0.35;
pub(crate) const TYPED_EVIDENCE_ROUTE_WEIGHT: f32 = 1.15;
/// Saturation constant for the multiplicative typed-evidence gate:
/// typed_factor = typed_score / (typed_score + k), so typed evidence can
/// amplify the coverage-local base score but never elect a zero-content segment.
pub(crate) const TYPED_EVIDENCE_GATE_SATURATION: f32 = 4.0;
pub(crate) const MISSING_COVERAGE_RECOVERY_POOL_LIMIT: usize = 20;
pub(crate) const MISSING_COVERAGE_MIN_GAIN: f32 = 1.8;
pub(crate) const MISSING_COVERAGE_MIN_WEAK_SCORE: f32 = 1.5;
pub(crate) const MAX_LOCAL_SEGMENT_QUERY_CONCURRENCY: usize = 8;
pub(crate) const SEGMENT_CANDIDATE_OVERSAMPLE: usize = 2;
pub(crate) const ROUTING_POSTINGS_PER_TERM: usize = 16;
pub(crate) const ROUTING_CANDIDATE_POOL_LIMIT: usize = 64;

#[derive(Clone)]
pub struct MemoryIndexSegment {
    pub segment_id: String,
    pub doc_ids: Vec<String>,
    /// Shared by value across snapshots: a segment's index is immutable once
    /// built, so refreshes reuse unchanged segments instead of rebuilding them.
    pub index: Arc<MemoryIndex>,
    /// Lazily computed sorted unique record dates for the anchored temporal
    /// pre-filter. The index is immutable once built, so every record
    /// timestamp is parsed at most once per segment instead of once per
    /// anchored query.
    pub(crate) record_dates: OnceLock<Vec<NaiveDate>>,
    /// This segment's folder under the store's `segment-lexical` directory,
    /// or `None` when its lexical index lives only in memory.
    pub(crate) lexical_dir: Option<Arc<SegmentLexicalDir>>,
}

/// One hold on a stable logical segment folder under `segment-lexical`.
/// Multiple generations share the folder; Tantivy commits provide the reader
/// generations. A folder is deleted only when its segment disappears and the
/// last snapshot that references it is released.
pub(crate) struct SegmentLexicalDir {
    path: PathBuf,
}

#[derive(Default)]
struct SegmentLexicalDirHolds {
    counts: HashMap<PathBuf, usize>,
    retired: HashSet<PathBuf>,
    removable_roots: HashSet<PathBuf>,
}

fn segment_lexical_dir_holds() -> MutexGuard<'static, SegmentLexicalDirHolds> {
    static HOLDS: OnceLock<Mutex<SegmentLexicalDirHolds>> = OnceLock::new();
    HOLDS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Let this process delete folders under `lexical_root` once nothing in it
/// holds them. Only the workspace owner may call this: it is the one process
/// that rebuilds segments, so no other process starts using an old folder.
pub(crate) fn remove_segment_lexical_dirs_when_unused(lexical_root: &Path) {
    segment_lexical_dir_holds()
        .removable_roots
        .insert(lexical_root.to_path_buf());
}

/// Mark the folders `previous` used and `next` does not as replaced. Each is
/// deleted once the readers still holding the older snapshot let it go.
pub(crate) fn retire_replaced_segment_lexical_dirs(
    previous: &[MemoryIndexSegment],
    next: &[MemoryIndexSegment],
) {
    let kept = next
        .iter()
        .filter_map(|segment| segment.lexical_dir.as_deref())
        .map(SegmentLexicalDir::path)
        .collect::<HashSet<_>>();
    let replaced = previous
        .iter()
        .filter_map(|segment| segment.lexical_dir.as_deref())
        .map(SegmentLexicalDir::path)
        .filter(|path| !kept.contains(path))
        .collect::<Vec<_>>();
    if replaced.is_empty() {
        return;
    }
    let mut holds = segment_lexical_dir_holds();
    for path in replaced {
        holds.retired.insert(path.to_path_buf());
    }
}

impl SegmentLexicalDir {
    /// Take a hold before the folder is opened or built, so the folder cannot
    /// be deleted under the build by an older segment dropping its last hold.
    /// A folder built again for current content is no longer replaced.
    fn hold(path: PathBuf) -> Arc<Self> {
        let mut holds = segment_lexical_dir_holds();
        holds.retired.remove(&path);
        *holds.counts.entry(path.clone()).or_default() += 1;
        Arc::new(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

impl Drop for SegmentLexicalDir {
    fn drop(&mut self) {
        let mut holds = segment_lexical_dir_holds();
        let Some(count) = holds.counts.get_mut(&self.path) else {
            return;
        };
        *count -= 1;
        if *count > 0 {
            return;
        }
        holds.counts.remove(&self.path);
        let replaced = holds.retired.remove(&self.path);
        let removable = self
            .path
            .parent()
            .is_some_and(|root| holds.removable_roots.contains(root));
        if !replaced || !removable {
            return;
        }
        // Deleted while the lock is held, so a new hold on the same folder
        // waits and then rebuilds it from scratch.
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => tracing::debug!(
                folder = %self.path.display(),
                "removed unused segment lexical folder"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                folder = %self.path.display(),
                "could not remove unused segment lexical folder: {error}"
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentManifest {
    pub generation: u64,
    pub segments: Vec<SegmentManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentManifestEntry {
    pub segment_id: String,
    pub doc_ids: Vec<String>,
    /// The segment's `segment-lexical` folder when the snapshot that wrote
    /// this manifest had one on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentRoute {
    pub segment_id: String,
    pub score: f32,
    pub fallback: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SegmentLocalEvidence {
    pub segment_id: String,
    pub differentiators: Vec<LocalDifferentiator>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalDifferentiator {
    pub term: String,
    pub weight: f32,
    pub evidence_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShardQueryFailure {
    pub segment_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ShardQueryCompleteness {
    pub expected_segments: Vec<String>,
    pub successful_segments: Vec<String>,
    pub failures: Vec<ShardQueryFailure>,
}

impl ShardQueryCompleteness {
    pub fn is_complete(&self) -> bool {
        self.failures.is_empty() && self.successful_segments.len() == self.expected_segments.len()
    }
}

pub(crate) fn validate_segments(segments: &[MemoryIndexSegment]) -> Result<(), String> {
    let mut segment_ids = HashSet::new();
    let mut assigned_doc_ids = HashSet::new();
    for segment in segments {
        if segment.segment_id.trim().is_empty() {
            return Err("segment id must not be empty".to_string());
        }
        if !segment_ids.insert(segment.segment_id.as_str()) {
            return Err(format!("duplicate segment id: {}", segment.segment_id));
        }
        if segment.doc_ids.is_empty() || segment.index.docs.is_empty() {
            return Err(format!("segment is empty: {}", segment.segment_id));
        }

        let mut local_doc_ids = HashSet::new();
        for doc_id in &segment.doc_ids {
            if !local_doc_ids.insert(doc_id.as_str()) {
                return Err(format!(
                    "duplicate document id in segment {}: {doc_id}",
                    segment.segment_id
                ));
            }
            if !assigned_doc_ids.insert(doc_id.as_str()) {
                return Err(format!(
                    "document is assigned to multiple segments: {doc_id}"
                ));
            }
        }
        let indexed_doc_ids = segment
            .index
            .docs
            .keys()
            .map(String::as_str)
            .collect::<HashSet<_>>();
        if local_doc_ids != indexed_doc_ids {
            return Err(format!(
                "segment doc_ids do not match indexed documents: {}",
                segment.segment_id
            ));
        }
    }
    Ok(())
}

pub(crate) fn build_segments_by_group_id(records: &[DocRecord]) -> Vec<MemoryIndexSegment> {
    let mut grouped: HashMap<String, Vec<DocRecord>> = HashMap::new();
    for record in records {
        let segment_id = record
            .group_id
            .clone()
            .unwrap_or_else(|| "ungrouped".to_string());
        grouped.entry(segment_id).or_default().push(record.clone());
    }

    let mut segments = grouped
        .into_iter()
        .map(|(segment_id, segment_records)| {
            build_memory_index_segment(segment_id, segment_records)
        })
        .collect::<Vec<_>>();
    segments.sort_by(|a, b| a.segment_id.cmp(&b.segment_id));
    segments
}

pub(crate) fn build_memory_index_segment(
    segment_id: String,
    segment_records: Vec<DocRecord>,
) -> MemoryIndexSegment {
    build_memory_index_segment_with_shared_records(
        segment_id,
        segment_records.into_iter().map(Arc::new).collect(),
        None,
    )
}

pub(crate) fn build_memory_index_segment_with_lexical_root(
    segment_id: String,
    segment_records: Vec<DocRecord>,
    lexical_root: Option<&Path>,
) -> MemoryIndexSegment {
    build_memory_index_segment_with_shared_records(
        segment_id,
        segment_records.into_iter().map(Arc::new).collect(),
        lexical_root,
    )
}

pub(crate) fn build_memory_index_segment_with_shared_records(
    segment_id: String,
    mut segment_records: Vec<Arc<DocRecord>>,
    lexical_root: Option<&Path>,
) -> MemoryIndexSegment {
    segment_records.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
    let doc_ids = segment_records
        .iter()
        .map(|record| record.doc_id.clone())
        .collect::<Vec<_>>();
    let lexical_dir =
        lexical_root.map(|root| SegmentLexicalDir::hold(segment_lexical_dir(root, &segment_id)));
    let index = if let Some(lexical_dir) = lexical_dir.as_deref() {
        MemoryIndex::from_shared_records_with_lexical_dir(
            segment_records,
            Some(lexical_dir.path()),
            false,
            false,
            false,
        )
    } else {
        MemoryIndex::from_shared_records_with_lexical_dir(
            segment_records,
            None,
            false,
            false,
            false,
        )
    };
    let index = Arc::new(index.release_data_search_never_reads());
    MemoryIndexSegment {
        segment_id,
        doc_ids,
        index,
        record_dates: OnceLock::new(),
        lexical_dir,
    }
}

/// Build a segment whose live lexical index lives only in RAM. The previous
/// snapshot's segment index is carried forward with a delta and an in-RAM
/// commit, so a publication never opens, garbage-collects, or fsyncs a disk
/// index. A disk-backed previous index (built at load) migrates to a fresh
/// RAM index once; later refreshes carry that RAM index forward. A brand-new
/// segment (no previous) is populated in RAM from its records.
///
/// The segment still holds its stable folder under `lexical_root`: the
/// folder is the segment's on-disk home for the manifest and for load-time
/// rebuilds, and it is created here so the "one lexical folder per live
/// segment" invariant holds. Its content is written at the next checkpoint,
/// not on the publish path, so it may fall behind; load reuses it only when
/// its fingerprint matches the records, which are the truth, and rebuilds it
/// otherwise.
pub(crate) fn build_memory_index_segment_with_ram_lexical(
    segment_id: String,
    mut segment_records: Vec<Arc<DocRecord>>,
    previous: Option<&MemoryIndexSegment>,
    changed_doc_ids: HashSet<String>,
    removed_doc_ids: HashSet<String>,
    lexical_root: Option<&Path>,
) -> MemoryIndexSegment {
    segment_records.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
    let doc_ids = segment_records
        .iter()
        .map(|record| record.doc_id.clone())
        .collect::<Vec<_>>();
    let lexical_dir = lexical_root.map(|root| {
        let dir = segment_lexical_dir(root, &segment_id);
        let _ = std::fs::create_dir_all(&dir);
        SegmentLexicalDir::hold(dir)
    });
    let index = match previous.and_then(|segment| segment.index.lexical.as_ref()) {
        Some(previous_lexical) => MemoryIndex::from_shared_records_with_previous_lexical(
            segment_records,
            previous_lexical,
            changed_doc_ids,
            removed_doc_ids,
            false,
            false,
            false,
        ),
        None => MemoryIndex::from_shared_records_with_lexical_dir(
            segment_records, None, false, false, false,
        ),
    };
    let index = Arc::new(index.release_data_search_never_reads());
    MemoryIndexSegment {
        segment_id,
        doc_ids,
        index,
        record_dates: OnceLock::new(),
        lexical_dir,
    }
}

fn segment_lexical_dir(root: &Path, segment_id: &str) -> PathBuf {
    // The directory identifies the logical segment. Document changes are
    // committed inside this stable Tantivy index instead of changing paths.
    let mut hasher = Sha256::new();
    hasher.update(b"membrick-segment-lexical-v2");
    hasher.update(segment_id.as_bytes());
    root.join(format!("{:x}", hasher.finalize()))
}

impl MemoryIndexSegment {
    /// Sorted unique dates of the segment's records with parseable
    /// timestamps, computed once per segment. The anchored temporal
    /// pre-filter binary-searches this per query instead of re-parsing
    /// every record timestamp.
    pub(crate) fn record_dates(&self) -> &Vec<NaiveDate> {
        self.record_dates.get_or_init(|| {
            let mut dates = self
                .index
                .docs
                .values()
                .filter_map(|record| record.timestamp.as_deref().and_then(parse_reference_date))
                .collect::<Vec<_>>();
            dates.sort();
            dates.dedup();
            dates
        })
    }

    pub(crate) fn team_coverage_gain(
        &self,
        query_terms: &HashSet<String>,
        corpus_stats: &SegmentCorpusStats,
        coverage: &TeamCoverageState,
    ) -> f32 {
        if query_terms.is_empty() {
            return 0.0;
        }

        let total_query_idf = sorted_query_terms(query_terms)
            .iter()
            .map(|term| corpus_stats.idf(term))
            .sum::<f32>()
            .max(f32::EPSILON);
        let mut gain = 0.0;
        let mut newly_covered_idf = 0.0;
        let mut newly_covered_count = 0usize;
        let mut new_evidence_keys = 0usize;

        for term in query_terms {
            let summary = corpus_stats.summary(&self.segment_id);
            let local_weight = summary.local_term_weight(term);
            if local_weight <= 0.0 {
                continue;
            }

            let idf = corpus_stats.idf(term);
            let evidence_multiplier = summary.coverage_evidence_multiplier(term);
            if !coverage.covered_terms.contains(term) {
                gain += local_weight * idf * evidence_multiplier * 1.35;
                newly_covered_idf += idf;
                newly_covered_count += 1;
            } else {
                gain += local_weight * idf * evidence_multiplier * 0.18;
            }

            for evidence_type in summary.evidence_types_for_term(term) {
                let evidence_key = format!("{evidence_type}:{term}");
                if coverage.covered_evidence_keys.contains(&evidence_key) {
                    continue;
                }
                new_evidence_keys += 1;
                gain += match evidence_type.as_str() {
                    "entity" => 0.75,
                    "local_memory" => 0.65,
                    "topic" => 0.45,
                    _ => 0.30,
                } * idf;
            }
        }

        let new_connection_terms = self
            .connection_terms(corpus_stats)
            .into_iter()
            .filter(|term| !coverage.covered_connection_terms.contains(term))
            .take(4)
            .count();
        let temporal_gain = if self.has_temporal_signal() && !coverage.has_temporal_signal {
            0.9
        } else {
            0.0
        };

        if newly_covered_count == 0 && new_evidence_keys == 0 && new_connection_terms == 0 {
            return temporal_gain;
        }

        let rare_coverage_gain = newly_covered_idf / total_query_idf;
        let term_coverage_gain = newly_covered_count as f32 / query_terms.len() as f32;
        gain * (1.0 + rare_coverage_gain)
            + rare_coverage_gain * 2.8
            + term_coverage_gain
            + (new_evidence_keys as f32 * 0.45)
            + (new_connection_terms as f32 * 0.20)
            + temporal_gain
    }

    pub(crate) fn connection_terms(&self, corpus_stats: &SegmentCorpusStats) -> HashSet<String> {
        let summary = corpus_stats.summary(&self.segment_id);
        let mut terms = HashSet::new();
        terms.extend(top_weighted_keys(&summary.entities, 16));
        terms.extend(top_weighted_keys(&summary.topics, 8));
        terms.extend(
            top_weighted_keys(&summary.local_memory, 16)
                .into_iter()
                .filter(|term| is_segment_enrichment_candidate(term)),
        );
        terms
    }

    pub(crate) fn has_temporal_signal(&self) -> bool {
        self.index
            .docs
            .values()
            .any(|record| record.timestamp.is_some() || !record.temporal_terms.is_empty())
    }

    pub(crate) fn enriched_query(
        &self,
        query: &str,
        query_terms: &HashSet<String>,
        temporal: TemporalQueryContext<'_>,
        corpus_stats: &SegmentCorpusStats,
    ) -> SegmentQueryEnrichment {
        let summary = corpus_stats.summary(&self.segment_id);
        let mut candidates: HashMap<String, (f32, HashSet<String>)> = HashMap::new();
        add_local_frequency_candidates(&mut candidates, &self.index, query_terms);
        collect_profile_candidates(&mut candidates, &summary.local_memory, "local_memory", 1.6);
        collect_profile_candidates(&mut candidates, &summary.entities, "entity", 1.4);
        collect_profile_candidates(&mut candidates, &summary.topics, "topic", 1.1);
        collect_profile_candidates(&mut candidates, &summary.terms, "term", 0.8);
        let temporal_signal =
            collect_temporal_candidates(&mut candidates, self, temporal, query_terms);

        let mut ranked = candidates
            .into_iter()
            .filter(|(term, _)| !query_terms.contains(term))
            .filter(|(term, _)| is_segment_enrichment_candidate(term))
            .filter(|(term, (_, evidence))| {
                // Temporal labels describe query-time context rather than reusable
                // lexical enrichment. Keep those signals even when their words
                // occur in multiple segments; all lexical/local candidates must
                // be unique to this segment.
                evidence.iter().all(|kind| kind.starts_with("temporal"))
                    || corpus_stats.is_unique_to_segment(term, &self.segment_id)
            })
            .collect::<Vec<_>>();
        ranked.sort_by(|a, b| {
            b.1 .0
                .partial_cmp(&a.1 .0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut added_terms = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .map(|(term, _)| term.clone())
            .collect::<Vec<_>>();
        added_terms.sort();

        let mut evidence_types = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .flat_map(|(_, (_, evidence))| evidence.iter().cloned())
            .collect::<Vec<_>>();
        evidence_types.sort();
        evidence_types.dedup();
        let temporal_added_terms = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .filter(|(_, (_, evidence))| evidence.contains("temporal"))
            .map(|(term, _)| term.clone())
            .collect::<Vec<_>>();
        let mut temporal_evidence = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .flat_map(|(_, (_, evidence))| {
                evidence
                    .iter()
                    .filter(|evidence_type| evidence_type.starts_with("temporal"))
                    .cloned()
            })
            .collect::<Vec<_>>();
        temporal_evidence.sort();
        temporal_evidence.dedup();

        let term_weights = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .map(|(term, (weight, _))| (term.clone(), *weight))
            .collect::<HashMap<_, _>>();
        let term_evidence_types = ranked
            .iter()
            .take(SEGMENT_ENRICHMENT_TERM_LIMIT)
            .map(|(term, (_, evidence))| {
                let mut evidence = evidence.iter().cloned().collect::<Vec<_>>();
                evidence.sort();
                (term.clone(), evidence)
            })
            .collect::<HashMap<_, _>>();

        let enriched_query = if added_terms.is_empty() {
            query.to_string()
        } else {
            format!("{query} {}", added_terms.join(" "))
        };

        SegmentQueryEnrichment {
            enriched_query,
            added_terms,
            evidence_types,
            temporal_added_terms,
            temporal_evidence,
            temporal_signal,
            term_weights,
            term_evidence_types,
        }
    }

    pub(crate) fn local_evidence(
        &self,
        query_terms: &HashSet<String>,
        corpus_stats: &SegmentCorpusStats,
    ) -> SegmentLocalEvidence {
        let mut differentiators = query_terms
            .iter()
            .filter_map(|term| {
                let summary = corpus_stats.summary(&self.segment_id);
                let local_weight = summary.local_term_weight(term);
                (local_weight > 0.0).then(|| LocalDifferentiator {
                    term: term.clone(),
                    weight: local_weight * corpus_stats.idf(term),
                    evidence_types: summary.evidence_types_for_term(term),
                })
            })
            .collect::<Vec<_>>();
        differentiators.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.term.cmp(&b.term))
        });
        differentiators.truncate(8);
        SegmentLocalEvidence {
            segment_id: self.segment_id.clone(),
            differentiators,
        }
    }
}
