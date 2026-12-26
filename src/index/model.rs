use crate::interned_text::InternedText;
use crate::query_semantics::{QueryEvidenceRequirements, QueryIntent, QueryRoutingIntent};
use crate::source::{KeyPhrase, SourceDocument};
use crate::tier1::{RankedTerm, Tier1Entity};
use chrono::NaiveDate;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use tantivy::query::{Bm25StatisticsProvider, Weight};
use tantivy::schema::Field;
use tantivy::{Index, IndexReader, Searcher, Term};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provenance {
    pub source: String,
    pub timestamp: Option<String>,
    pub ner_provider: String,
    pub term_ranker: String,
    pub index_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStatus {
    Planned,
    Ongoing,
    Completed,
    Negated,
}

impl ClaimStatus {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "planned" => Some(Self::Planned),
            "ongoing" => Some(Self::Ongoing),
            "completed" => Some(Self::Completed),
            "negated" => Some(Self::Negated),
            _ => None,
        }
    }
}

/// Source-grounding for one claim. `source_document_id` and `source` identify
/// the containing document; turn and chunk ids narrow that provenance when
/// the source provides them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimEvidence {
    pub source_document_id: String,
    pub source: String,
    // Evidence is also written to the binary relation cache, which reads
    // fields by position, so the optional fields are always written.
    #[serde(default)]
    pub source_turn_id: Option<String>,
    #[serde(default)]
    pub source_chunk_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub start_byte: Option<usize>,
    #[serde(default)]
    pub end_byte: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Claim {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub confidence: f32,
    /// Assertion modality/polarity. Missing on legacy or unclassified claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ClaimStatus>,
    /// Time the claimed event occurs, distinct from the document timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_time: Option<String>,
    /// Exact evidence and its source location when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ClaimEvidence>,
}

#[cfg(test)]
mod claim_contract_tests {
    use super::{Claim, ClaimStatus};

    #[test]
    fn claim_round_trips_status_event_time_and_evidence() {
        let value = serde_json::json!({
            "subject": "user",
            "predicate": "participated_in",
            "object": "company charity soccer tournament",
            "confidence": 0.9,
            "status": "planned",
            "event_time": "2023-06-17T00:00:00Z",
            "evidence": {
                "source_document_id": "turn-17",
                "source": "memory://user/session/17",
                "source_turn_id": "17",
                "source_chunk_id": "turn-17::chunk-0",
                "text": "I will participate in the company charity soccer tournament today.",
                "start_byte": 0,
                "end_byte": 69
            }
        });

        let claim: Claim = serde_json::from_value(value.clone()).unwrap();
        let encoded = serde_json::to_value(claim).unwrap();
        assert_eq!(encoded["subject"], value["subject"]);
        assert_eq!(encoded["predicate"], value["predicate"]);
        assert_eq!(encoded["object"], value["object"]);
        assert_eq!(encoded["status"], value["status"]);
        assert_eq!(encoded["event_time"], value["event_time"]);
        assert_eq!(encoded["evidence"], value["evidence"]);
    }

    #[test]
    fn legacy_claims_deserialize_with_unavailable_contract_fields() {
        let value = serde_json::json!({
            "subject": "user",
            "predicate": "participated_in",
            "object": "race",
            "confidence": 0.8
        });

        let claim: Claim = serde_json::from_value(value).unwrap();
        assert!(claim.status.is_none());
        assert!(claim.event_time.is_none());
        assert!(claim.evidence.is_none());
    }

    #[test]
    fn claim_status_accepts_only_contract_values() {
        assert_eq!(ClaimStatus::parse("planned"), Some(ClaimStatus::Planned));
        assert_eq!(ClaimStatus::parse("ongoing"), Some(ClaimStatus::Ongoing));
        assert_eq!(
            ClaimStatus::parse("completed"),
            Some(ClaimStatus::Completed)
        );
        assert_eq!(ClaimStatus::parse("negated"), Some(ClaimStatus::Negated));
        assert_eq!(ClaimStatus::parse("positive"), None);
    }
}

/// Read-only text that clones by reference. It is all of a text in memory or
/// one piece of it, so a record and its chunks can use one copy. Two values
/// are equal when they read the same, wherever the text is held.
#[derive(Clone)]
pub struct SharedText {
    text: Arc<str>,
    /// The piece this value reads, as byte offsets on character boundaries.
    start: usize,
    end: usize,
}

impl SharedText {
    pub fn as_str(&self) -> &str {
        &self.text[self.start..self.end]
    }

    /// Whether both values read from the same text in memory.
    pub fn shares_with(&self, other: &SharedText) -> bool {
        Arc::ptr_eq(&self.text, &other.text)
    }

    /// The first place at or after byte `from` where this text reads `piece`,
    /// as a value that shares this text. Also returns the byte it starts at.
    fn find_piece(&self, piece: &str, from: usize) -> Option<(usize, SharedText)> {
        let at = from + self.as_str().get(from..)?.find(piece)?;
        let start = self.start + at;
        let found = SharedText {
            text: Arc::clone(&self.text),
            start,
            end: start + piece.len(),
        };
        Some((at, found))
    }
}

impl From<Arc<str>> for SharedText {
    fn from(text: Arc<str>) -> Self {
        let end = text.len();
        Self {
            text,
            start: 0,
            end,
        }
    }
}

impl Default for SharedText {
    fn default() -> Self {
        Self::from("")
    }
}

impl PartialEq for SharedText {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for SharedText {}

impl std::hash::Hash for SharedText {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl PartialOrd for SharedText {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SharedText {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl std::ops::Deref for SharedText {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for SharedText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for SharedText {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for SharedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for SharedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.as_str(), f)
    }
}

impl From<String> for SharedText {
    fn from(text: String) -> Self {
        Self::from(Arc::<str>::from(text))
    }
}

impl From<&str> for SharedText {
    fn from(text: &str) -> Self {
        Self::from(Arc::<str>::from(text))
    }
}

impl From<SharedText> for String {
    fn from(text: SharedText) -> Self {
        text.as_str().to_string()
    }
}

impl PartialEq<str> for SharedText {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for SharedText {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for SharedText {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Serialize for SharedText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SharedText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionChunk {
    pub chunk_id: String,
    pub heading: String,
    pub content: SharedText,
    #[serde(default)]
    pub start_line: usize,
    #[serde(default)]
    pub end_line: usize,
    #[serde(default)]
    pub timestamp: Option<String>,
    pub key_entities: Vec<InternedText>,
    pub important_terms: Vec<InternedText>,
}

/// What the index derives from one source document. The document's own fields
/// (id, text, filters and so on) read as fields of the record.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "crate::pipeline::PersistedDocRecord")]
pub struct DocRecord {
    /// The document this record was built from. The store holds the same one,
    /// so its fields are in memory once. A changed document is a new value:
    /// the record keeps the old one until it is rebuilt.
    pub(crate) document: Arc<SourceDocument>,
    pub probable_topic: Option<String>,
    pub doc_type_guess: Option<String>,
    pub temporal_terms: Vec<InternedText>,
    pub key_entities: Vec<Tier1Entity>,
    pub important_terms: Vec<RankedTerm>,
    pub section_chunks: Vec<SectionChunk>,
    /// Key phrases extracted from the source content. They feed the lexical
    /// side of retrieval; persisting them here (in addition to the derived
    /// `key_entities`) lets a reopened index restore the source document
    /// verbatim, including its extraction state. Unlike the document's own
    /// phrases, these include the semantic tags.
    pub key_phrases: Vec<KeyPhrase>,
    /// Content hash the key phrases above were extracted from. An empty
    /// string means extraction has never completed for the current content;
    /// a hash matching the content means extraction is done (even when
    /// `key_phrases` is legitimately empty). A mismatch means the content
    /// changed after extraction and the phrases must be recomputed.
    pub key_phrase_extraction_hash: String,
    pub embedding: Option<Vec<f32>>,
    pub top_claims: Vec<Claim>,
    pub provenance: Provenance,
    /// SHA-256 over every input that can change the record (source fields +
    /// extraction option identities). Empty means "unknown" (legacy persisted
    /// records) and forces a rebuild. See `doc_record_content_hash`.
    pub content_hash: String,
    /// Synthetic semantic tags (Luyi 2026-10-07): bekind's canonical
    /// judgments (scope words like "weekend", "habitual", admitted kind
    /// tags) indexed as ordinary terms. Computed once at write time by
    /// MemoryService (the single write path), stored here, read by the
    /// index builder. No recomputation at index time.
    pub semantic_tags: Vec<String>,
}

impl std::ops::Deref for DocRecord {
    type Target = SourceDocument;

    fn deref(&self) -> &SourceDocument {
        &self.document
    }
}

/// Lets tests adjust one field of a fixture. Production code never changes
/// the document under a record.
#[cfg(test)]
impl std::ops::DerefMut for DocRecord {
    fn deref_mut(&mut self) -> &mut SourceDocument {
        Arc::make_mut(&mut self.document)
    }
}

/// One flat object without the text. Stored records and cache fingerprints
/// depend on these names and their order.
impl Serialize for DocRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let document = &self.document;
        let mut record = serializer.serialize_struct("DocRecord", 22)?;
        record.serialize_field("doc_id", &document.doc_id)?;
        record.serialize_field("source", &document.source)?;
        record.serialize_field("timestamp", &document.timestamp)?;
        record.serialize_field("doc_length", &document.doc_length)?;
        record.serialize_field("author_agent", &document.author_agent)?;
        record.serialize_field("group_id", &document.group_id)?;
        record.serialize_field("filters", &document.filters)?;
        record.serialize_field("probable_topic", &self.probable_topic)?;
        record.serialize_field("doc_type_guess", &self.doc_type_guess)?;
        record.serialize_field("headings", &document.headings)?;
        record.serialize_field("doc_links", &document.links)?;
        record.serialize_field("temporal_terms", &self.temporal_terms)?;
        record.serialize_field("key_entities", &self.key_entities)?;
        record.serialize_field("important_terms", &self.important_terms)?;
        record.serialize_field("section_chunks", &self.section_chunks)?;
        record.serialize_field("key_phrases", &self.key_phrases)?;
        record.serialize_field("key_phrase_extraction_hash", &self.key_phrase_extraction_hash)?;
        record.serialize_field("embedding", &self.embedding)?;
        record.serialize_field("top_claims", &self.top_claims)?;
        record.serialize_field("provenance", &self.provenance)?;
        record.serialize_field("content_hash", &self.content_hash)?;
        record.serialize_field("semantic_tags", &self.semantic_tags)?;
        record.end()
    }
}

impl DocRecord {
    /// Point every chunk at its piece of the record's text. Without this the
    /// store would hold all of its text twice. A chunk that is not an exact
    /// piece, for example because its line endings differ, keeps its own copy.
    pub fn share_chunk_text(&mut self) {
        let content = &self.document.content;
        // Chunks are in reading order, so each search starts where the last
        // chunk was found and a long record is not read again for every chunk.
        let mut last_start = 0;
        for chunk in &mut self.section_chunks {
            if chunk.content.shares_with(content) {
                continue;
            }
            let found = content
                .find_piece(&chunk.content, last_start)
                .or_else(|| content.find_piece(&chunk.content, 0));
            if let Some((start, piece)) = found {
                chunk.content = piece;
                last_start = start;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityPosting {
    pub doc_id: InternedText,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermPosting {
    pub doc_id: InternedText,
    pub score: f32,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub(crate) struct SemanticChunkState {
    pub chunk_id: String,
    pub doc_id: String,
    pub heading: String,
    pub start_line: usize,
    pub end_line: usize,
    pub key_entities: Vec<InternedText>,
    pub important_terms: Vec<InternedText>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SemanticDocState {
    pub doc_id: String,
    pub chunk_ids: Vec<String>,
    pub chunks: HashMap<String, SemanticChunkState>,
    pub entity_to_docs: HashMap<String, Vec<EntityPosting>>,
    pub term_to_docs: HashMap<String, Vec<TermPosting>>,
    pub claim_to_docs: HashMap<String, Vec<TermPosting>>,
    pub topic: Option<String>,
    pub doc_type: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SemanticAggregate {
    pub chunk_to_doc: HashMap<String, String>,
    pub doc_to_chunks: HashMap<String, Vec<String>>,
    pub chunk_ranges: HashMap<String, (usize, usize)>,
    pub term_to_chunks: HashMap<String, Vec<(String, f32)>>,
    pub entity_to_chunks: HashMap<String, Vec<(String, f32)>>,
    pub entity_to_docs: HashMap<String, Vec<EntityPosting>>,
    pub term_to_docs: HashMap<String, Vec<TermPosting>>,
    pub claim_to_docs: HashMap<String, Vec<TermPosting>>,
    pub topic_to_docs: HashMap<String, Vec<String>>,
    pub doc_type_to_docs: HashMap<String, Vec<String>>,
    pub pending_entity_posting_keys: HashSet<String>,
    pub pending_term_posting_keys: HashSet<String>,
    pub pending_claim_posting_keys: HashSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChunkMeta {
    pub(crate) doc_u32: u32,
    pub(crate) chunk_id: String,
    pub(crate) start_line: usize,
    pub(crate) end_line: usize,
}

/// The words of one index in sorted order, each with its id. All words share
/// one string: every segment holds two of these, so a tree with a map per
/// letter costs far more memory than the words themselves.
#[derive(Debug, Default, Clone)]
pub(crate) struct SortedLexicon {
    text: String,
    /// Where each word ends in `text`; it starts where the previous one ends.
    ends: Vec<usize>,
    ids: Vec<u32>,
}

impl SortedLexicon {
    pub(crate) fn from_ids(lexicon: &HashMap<String, u32>) -> Self {
        let mut words = lexicon.iter().collect::<Vec<_>>();
        words.sort_unstable();
        let mut sorted = Self {
            text: String::with_capacity(words.iter().map(|(word, _)| word.len()).sum()),
            ends: Vec::with_capacity(words.len()),
            ids: Vec::with_capacity(words.len()),
        };
        for (word, &id) in words {
            sorted.text.push_str(word);
            sorted.ends.push(sorted.text.len());
            sorted.ids.push(id);
        }
        sorted
    }

    fn word(&self, position: usize) -> &str {
        let start = position.checked_sub(1).map_or(0, |i| self.ends[i]);
        &self.text[start..self.ends[position]]
    }

    /// Position of the first word that is not before `key`.
    fn lower_bound(&self, key: &str) -> usize {
        let (mut low, mut high) = (0, self.ids.len());
        while low < high {
            let middle = low + (high - low) / 2;
            if self.word(middle) < key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    pub(crate) fn get(&self, key: &str) -> Option<u32> {
        let position = self.lower_bound(key);
        (position < self.ids.len() && self.word(position) == key).then(|| self.ids[position])
    }

    /// Up to `limit` entries that start with `prefix`, shortest first and
    /// alphabetical within a length.
    pub(crate) fn prefix_ids(&self, prefix: &str, limit: usize) -> Vec<u32> {
        let mut matches = (self.lower_bound(prefix)..self.ids.len())
            .map(|position| (self.word(position), position))
            .take_while(|(word, _)| word.starts_with(prefix))
            .map(|(word, position)| (word.chars().count(), position))
            .collect::<Vec<_>>();
        // Positions are already alphabetical.
        matches.sort_unstable();
        matches
            .into_iter()
            .take(limit)
            .map(|(_, position)| self.ids[position])
            .collect()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IntervalEntry {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) chunk_u32: u32,
}

#[derive(Debug, Clone)]
struct IntervalNode {
    center: usize,
    overlaps: Vec<IntervalEntry>,
    left: Option<Box<IntervalNode>>,
    right: Option<Box<IntervalNode>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct IntervalTree {
    root: Option<Box<IntervalNode>>,
}

impl IntervalTree {
    pub(crate) fn build(entries: Vec<IntervalEntry>) -> Self {
        fn build_rec(mut entries: Vec<IntervalEntry>) -> Option<Box<IntervalNode>> {
            if entries.is_empty() {
                return None;
            }
            let mut points = entries
                .iter()
                .map(|e| e.start + (e.end.saturating_sub(e.start) / 2))
                .collect::<Vec<_>>();
            points.sort_unstable();
            let center = points[points.len() / 2];
            let mut left = Vec::new();
            let mut right = Vec::new();
            let mut overlaps = Vec::new();
            for e in entries.drain(..) {
                if e.end < center {
                    left.push(e);
                } else if e.start > center {
                    right.push(e);
                } else {
                    overlaps.push(e);
                }
            }
            Some(Box::new(IntervalNode {
                center,
                overlaps,
                left: build_rec(left),
                right: build_rec(right),
            }))
        }
        Self {
            root: build_rec(entries),
        }
    }

    pub(crate) fn query(&self, start: usize, end: usize) -> Vec<u32> {
        fn walk(node: &Option<Box<IntervalNode>>, start: usize, end: usize, out: &mut Vec<u32>) {
            let Some(node) = node else {
                return;
            };
            for e in &node.overlaps {
                if e.start <= end && start <= e.end {
                    out.push(e.chunk_u32);
                }
            }
            if start <= node.center {
                walk(&node.left, start, end, out);
            }
            if end >= node.center {
                walk(&node.right, start, end, out);
            }
        }
        let mut out = Vec::new();
        walk(&self.root, start, end, &mut out);
        out
    }
}

#[derive(Serialize)]
pub struct MemoryIndex {
    pub docs: HashMap<String, Arc<DocRecord>>,
    /// Empty in an index that belongs to a segment. See
    /// `MemoryIndex::release_data_search_never_reads`.
    pub entity_to_docs: HashMap<String, Vec<EntityPosting>>,
    pub term_to_docs: HashMap<String, Vec<TermPosting>>,
    pub claim_to_docs: HashMap<String, Vec<TermPosting>>,
    pub topic_to_docs: HashMap<String, Vec<String>>,
    pub doc_type_to_docs: HashMap<String, Vec<String>>,
    #[serde(skip_serializing)]
    pub(crate) filter_postings: HashMap<String, HashMap<String, RoaringBitmap>>,
    #[serde(skip_serializing)]
    pub(crate) lexical: Option<LexicalIndex>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) doc_id_to_u32: HashMap<String, u32>,
    #[serde(skip_serializing)]
    pub(crate) doc_u32_to_id: Vec<String>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) chunk_id_to_u32: HashMap<String, u32>,
    #[serde(skip_serializing)]
    pub(crate) chunks: Vec<ChunkMeta>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) doc_to_chunks: Vec<Vec<u32>>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) term_lexicon: HashMap<String, u32>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) entity_lexicon: HashMap<String, u32>,
    #[serde(skip_serializing)]
    pub(crate) term_postings_chunk: Vec<Vec<(u32, f32)>>,
    #[serde(skip_serializing)]
    pub(crate) entity_postings_chunk: Vec<Vec<(u32, f32)>>,
    #[serde(skip_serializing)]
    pub(crate) entity_postings_doc: Vec<Vec<(u32, f32)>>,
    #[serde(skip_serializing)]
    pub(crate) term_postings_doc: Vec<Vec<(u32, f32)>>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) chunk_terms: Vec<Vec<u32>>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    pub(crate) chunk_entities: Vec<Vec<u32>>,
    #[serde(skip_serializing)]
    pub(crate) sorted_terms: SortedLexicon,
    #[serde(skip_serializing)]
    pub(crate) sorted_entities: SortedLexicon,
    #[serde(skip_serializing)]
    pub(crate) doc_interval_trees: Vec<IntervalTree>,
    #[serde(skip_serializing)]
    pub(crate) doc_key_entities: Vec<Vec<InternedText>>,
    #[serde(skip_serializing)]
    pub(crate) doc_rerank_texts: Vec<String>,
    #[serde(skip_serializing)]
    pub(crate) doc_rerank_tokens: Vec<Vec<u32>>,
    #[serde(skip_serializing)]
    pub(crate) rerank_token_lexicon: Vec<InternedText>,
    #[serde(skip_serializing)]
    pub(crate) doc_topic_tokens: Vec<Vec<String>>,
    #[serde(skip_serializing)]
    pub(crate) doc_type_tokens: Vec<Vec<String>>,
    #[serde(skip_serializing)]
    pub(crate) doc_claim_tokens: Vec<Vec<Vec<String>>>,
    #[serde(skip_serializing)]
    pub(crate) doc_has_number: Vec<bool>,
    #[serde(skip_serializing)]
    pub(crate) claim_scoring: bool,
    #[serde(skip_serializing)]
    pub(crate) text_rerank_ngram: bool,
    #[serde(skip_serializing)]
    pub(crate) text_rerank_lcs: bool,
}

pub(crate) struct LexicalIndex {
    pub(crate) index: Index,
    pub(crate) reader: IndexReader,
    /// True when the tantivy index lives only in RAM (no on-disk directory).
    /// A RAM index is carried forward across publications with a delta and an
    /// in-RAM commit, so publishing never opens, garbage-collects, or fsyncs
    /// a disk index. A disk-backed index (built at load) migrates to RAM on
    /// its first refresh; the on-disk folder is written at a checkpoint or by
    /// a load-time rebuild, never per publish.
    pub(crate) ram_only: bool,
    /// Whether the segment's folder on disk holds this index. Snapshots share
    /// the index, so a checkpoint writes each changed segment once.
    pub(crate) saved: std::sync::atomic::AtomicBool,
    /// Built when a search first needs it.
    pub(crate) conversations: OnceLock<super::whole_conversation::ConversationMap>,
    pub(crate) doc_id_f: Field,
    pub(crate) content_f: Field,
    pub(crate) headings_f: Field,
    pub(crate) terms_f: Field,
    pub(crate) entities_f: Field,
    pub(crate) temporal_f: Field,
    /// Definitional semantic tags (closed-set temporal words, "habitual",
    /// admitted kind tags). Indexed as ordinary TEXT terms so tag matches
    /// score through BM25 like every other term (Luyi 2026-09-28:
    /// definitional knowledge is a match, not a bonus).
    pub(crate) tags_f: Field,
    /// Subword field (Luyi 2026-10-07): character 4-grams for morphological
    /// matching. Uses the "subword" tokenizer.
    pub(crate) subword_f: Field,
    /// Session synthetic document marker (Luyi 2026-10-07): "true" for
    /// session_doc, absent for regular docs.
    pub(crate) is_synthetic_f: Field,
    /// Tag->doc_ids JSON mapping for session_doc provenance (Luyi 2026-10-07).
    /// e.g. {"weekend": ["doc-1"], "food": ["doc-2"]}. STORED only.
    pub(crate) tag_links_f: Field,
}

/// Lexical changes to apply to a stable on-disk segment index. `None` means
/// reconcile the index from the complete record set; a delta updates only
/// these IDs and removes IDs that no longer belong to the segment.
pub(crate) struct LexicalIndexDelta {
    pub(crate) changed_doc_ids: HashSet<String>,
    pub(crate) removed_doc_ids: HashSet<String>,
}

/// A live corpus-wide BM25 statistics provider assembled from shard searchers.
/// Tantivy asks for statistics only for terms present in the parsed query, so
/// this avoids copying a corpus-sized term dictionary into the coordinator.
#[derive(Clone)]
pub struct GlobalBm25Statistics {
    searchers: Arc<Vec<Searcher>>,
    cache: Arc<GlobalBm25StatisticsCache>,
    generation: u64,
    /// The query of one running search, prepared with these statistics.
    prepared: Option<(Arc<str>, Arc<dyn Weight>)>,
}

struct GlobalBm25StatisticsCache {
    total_num_docs: Mutex<Option<u64>>,
    total_num_tokens: Mutex<HashMap<Field, u64>>,
    doc_freq: Mutex<HashMap<Term, u64>>,
}

impl GlobalBm25Statistics {
    pub fn from_indexes<'a>(indexes: impl IntoIterator<Item = &'a MemoryIndex>) -> Self {
        Self::from_indexes_with_generation(indexes, 0)
    }

    pub fn from_indexes_with_generation<'a>(
        indexes: impl IntoIterator<Item = &'a MemoryIndex>,
        generation: u64,
    ) -> Self {
        let searchers = indexes
            .into_iter()
            .filter_map(|index| index.lexical.as_ref())
            .map(|lexical| lexical.reader.searcher())
            .collect();
        Self {
            searchers: Arc::new(searchers),
            cache: Arc::new(GlobalBm25StatisticsCache {
                total_num_docs: Mutex::new(None),
                total_num_tokens: Mutex::new(HashMap::new()),
                doc_freq: Mutex::new(HashMap::new()),
            }),
            generation,
            prepared: None,
        }
    }

    /// These statistics together with `query`, prepared once for all
    /// `indexes`. When it cannot be prepared, each index prepares its own and
    /// reports the error.
    pub(crate) fn prepared_for<'a>(
        &self,
        query: &str,
        indexes: impl IntoIterator<Item = &'a MemoryIndex>,
    ) -> Self {
        let weight = indexes
            .into_iter()
            .find(|index| index.lexical.is_some())
            .and_then(|index| index.shared_lexical_weight(query, self).ok().flatten());
        Self {
            prepared: weight.map(|weight| (Arc::from(query), weight)),
            ..self.clone()
        }
    }

    pub(super) fn shared_weight(&self, query: &str) -> Option<Arc<dyn Weight>> {
        self.prepared
            .as_ref()
            .filter(|(prepared, _)| prepared.as_ref() == query)
            .map(|(_, weight)| Arc::clone(weight))
    }

    pub fn shard_count(&self) -> usize {
        self.searchers.len()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Bm25StatisticsProvider for GlobalBm25Statistics {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        if let Some(total) = self
            .cache
            .total_num_tokens
            .lock()
            .expect("global BM25 token cache lock poisoned")
            .get(&field)
            .copied()
        {
            return Ok(total);
        }
        let total =
            self.searchers
                .iter()
                .try_fold(0u64, |total, searcher| -> tantivy::Result<u64> {
                    Ok(total + Bm25StatisticsProvider::total_num_tokens(searcher, field)?)
                })?;
        self.cache
            .total_num_tokens
            .lock()
            .expect("global BM25 token cache lock poisoned")
            .insert(field, total);
        Ok(total)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        if let Some(total) = *self
            .cache
            .total_num_docs
            .lock()
            .expect("global BM25 document cache lock poisoned")
        {
            return Ok(total);
        }
        let total =
            self.searchers
                .iter()
                .try_fold(0u64, |total, searcher| -> tantivy::Result<u64> {
                    Ok(total + Bm25StatisticsProvider::total_num_docs(searcher)?)
                })?;
        *self
            .cache
            .total_num_docs
            .lock()
            .expect("global BM25 document cache lock poisoned") = Some(total);
        Ok(total)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        if let Some(total) = self
            .cache
            .doc_freq
            .lock()
            .expect("global BM25 doc-frequency cache lock poisoned")
            .get(term)
            .copied()
        {
            return Ok(total);
        }
        let total =
            self.searchers
                .iter()
                .try_fold(0u64, |total, searcher| -> tantivy::Result<u64> {
                    Ok(total + Bm25StatisticsProvider::doc_freq(searcher, term)?)
                })?;
        self.cache
            .doc_freq
            .lock()
            .expect("global BM25 doc-frequency cache lock poisoned")
            .insert(term.clone(), total);
        Ok(total)
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ScoreBreakdown {
    pub lexical_score: f32,
    pub entity_score: f32,
    pub term_score: f32,
    pub claim_score: f32,
    pub semantic_score: f32,
    pub topic_score: f32,
    pub doc_type_score: f32,
    pub recency_score: f32,
    pub graph_link_score: f32,
    pub entity_graph_score: f32,
    pub sequence_rerank_score: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub doc_id: String,
    pub source: String,
    pub group_id: Option<String>,
    pub score: f32,
    pub score_breakdown: ScoreBreakdown,
    pub matched_entities: Vec<String>,
    pub matched_terms: Vec<String>,
    pub probable_topic: Option<String>,
    pub doc_type_guess: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_status: Option<crate::semantic_relations::SemanticStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relation_evidence: Vec<String>,
    /// Operands whose independently prepared queries retrieved this hit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparison_operands: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryTimings {
    pub total_ms: f64,
    pub refresh_ms: f64,
    pub lexical_bm25_ms: f64,
    pub snapshot_query_ms: f64,
    pub rerank_ms: f64,
    pub parse_ms: f64,
    pub sparse_scoring_ms: f64,
    pub lexical_merge_ms: f64,
    pub posting_scoring_ms: f64,
    pub routing_seed_ms: f64,
    pub candidate_accumulation_ms: f64,
    pub candidate_rank_ms: f64,
    pub metadata_ms: f64,
    pub graph_ms: f64,
    pub entity_graph_ms: f64,
    pub sequence_rerank_ms: f64,
    pub evidence_ms: f64,
    pub group_build_ms: f64,
    pub group_sort_ms: f64,
    pub ranking_ms: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct QueryDiagnostics {
    pub query_terms: usize,
    pub expanded_terms: usize,
    pub lexical_hits: usize,
    pub candidates: usize,
    /// Generation of the immutable snapshot used for the query. Single-index
    /// callers use zero because they do not publish segmented snapshots.
    pub snapshot_generation: u64,
    /// Present for segmented queries so callers can distinguish no hits from
    /// an incomplete fan-out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_completeness: Option<crate::segments::ShardQueryCompleteness>,
    /// Per-group evidence scoring details for the single-question diagnostic
    /// harness. Kept out of the serialized diagnostics API.
    #[serde(skip)]
    pub(crate) evidence_groups: Vec<EvidenceGroupDiagnostics>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct EvidenceGroupDiagnostics {
    pub group_id: String,
    pub pre_evidence_rank: usize,
    pub base_score: f32,
    pub evidence_score: f32,
    pub evidence_boost: f32,
    pub final_score: f32,
    pub supporting_docs: usize,
    pub term_matches: usize,
    pub numbers: usize,
    pub units: usize,
    pub dates: usize,
    pub predicates: usize,
    pub required_relation_docs: usize,
    pub penalty: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct TemporalQueryContext<'a> {
    pub starts_from: Option<&'a str>,
    pub ends_at: Option<&'a str>,
    /// Resolved absolute date (`YYYY-MM-DD`) of the query's relative time
    /// anchor, e.g. "last Tuesday" asked on 2023-04-18 resolves to
    /// "2023-04-11". When present, temporal scoring centers on this date
    /// instead of `ends_at`.
    pub anchor_date: Option<&'a str>,
    /// Inclusive date range for anchored pre-filtering: when present, routing
    /// is restricted to segments holding a record inside this range before
    /// content ranking. Point anchors ("last Tuesday") resolve to ±7 days
    /// around the anchor; range anchors ("in the past two months") resolve
    /// to [anchor, reference]. Computed by `resolve_anchor_window`.
    pub anchor_window: Option<(NaiveDate, NaiveDate)>,
    pub window_days: i64,
    pub hard_filter: bool,
    pub time_hint: Option<TemporalQueryHint>,
    pub query_routing_intent: Option<QueryRoutingIntent>,
    pub evidence_requirements: QueryEvidenceRequirements,
    pub has_explicit_temporal: bool,
    /// Query intent determines how much freshness can influence ranking.
    pub intent: QueryIntent,
    /// One request-scoped reference date shared by all routed segments.
    pub freshness_as_of: Option<&'a str>,
    pub freshness_policy: crate::temporal::FreshnessPolicy,
    pub allowed_doc_ids: Option<&'a HashSet<String>>,
    pub allowed_doc_bitmap: Option<&'a RoaringBitmap>,
    pub allowed_segment_doc_bitmaps: Option<&'a HashMap<String, RoaringBitmap>>,
}

impl<'a> Default for TemporalQueryContext<'a> {
    fn default() -> Self {
        Self {
            starts_from: None,
            ends_at: None,
            anchor_date: None,
            anchor_window: None,
            window_days: 7,
            hard_filter: false,
            time_hint: None,
            query_routing_intent: None,
            evidence_requirements: QueryEvidenceRequirements::default(),
            has_explicit_temporal: false,
            intent: QueryIntent::Lookup,
            freshness_as_of: None,
            freshness_policy: crate::temporal::FreshnessPolicy::default(),
            allowed_doc_ids: None,
            allowed_doc_bitmap: None,
            allowed_segment_doc_bitmaps: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CandidateState {
    pub(crate) score: f32,
    pub(crate) breakdown: ScoreBreakdown,
    pub(crate) matched_entities: Vec<String>,
    pub(crate) matched_terms: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct EvidenceFeatures {
    pub(crate) score: f32,
    pub(crate) matched_terms: usize,
    pub(crate) has_number: bool,
    pub(crate) has_unit: bool,
    pub(crate) has_date: bool,
    pub(crate) has_temporal_terms: bool,
    pub(crate) predicate_signal: bool,
    pub(crate) required_relation_supported: bool,
    pub(crate) distractor_penalty: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct RedactedDocRecord {
    pub doc_id: String,
    pub source: String,
    pub timestamp: Option<String>,
    pub doc_length: usize,
    pub group_id: Option<String>,
    pub probable_topic: Option<String>,
    pub doc_type_guess: Option<String>,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, Serialize)]
pub struct RedactedMemoryIndex {
    pub docs: HashMap<String, RedactedDocRecord>,
    pub topic_to_docs: HashMap<String, Vec<String>>,
    pub doc_type_to_docs: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TemporalQueryHint {
    Past,
    Present,
    Ongoing,
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedMemoryCore {
    pub(crate) entity_to_docs: HashMap<String, Vec<EntityPosting>>,
    pub(crate) term_to_docs: HashMap<String, Vec<TermPosting>>,
    #[serde(default)]
    pub(crate) claim_to_docs: HashMap<String, Vec<TermPosting>>,
    pub(crate) topic_to_docs: HashMap<String, Vec<String>>,
    pub(crate) doc_type_to_docs: HashMap<String, Vec<String>>,
    pub(crate) doc_id_to_u32: HashMap<String, u32>,
    pub(crate) doc_u32_to_id: Vec<String>,
    pub(crate) chunk_id_to_u32: HashMap<String, u32>,
    pub(crate) chunks: Vec<ChunkMeta>,
    pub(crate) doc_to_chunks: Vec<Vec<u32>>,
    pub(crate) term_lexicon: HashMap<String, u32>,
    pub(crate) entity_lexicon: HashMap<String, u32>,
    pub(crate) term_postings_chunk: Vec<Vec<(u32, f32)>>,
    pub(crate) entity_postings_chunk: Vec<Vec<(u32, f32)>>,
    pub(crate) chunk_terms: Vec<Vec<u32>>,
    pub(crate) chunk_entities: Vec<Vec<u32>>,
}
