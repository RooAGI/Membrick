//! What the index derives from one document, held as one FlatBuffers buffer.
//!
//! [`RecordDetails`] is the plain form used while a record is built or edited.
//! [`StoredDetails`] is the compact form a finished record keeps. It is read in
//! place: each accessor returns values that borrow from the buffer.

use super::model::{
    Claim, ClaimEvidence, ClaimStatus, Provenance, SectionChunk, SharedText,
};
use crate::record_format as format;
use crate::source::{KeyPhrase, KeyPhraseOrigin};
use crate::tier1::{RankedTerm, Tier1Entity};
use crate::interned_text::InternedText;
use crate::mapped_file::MappedFile;
use flatbuffers::{FlatBufferBuilder, ForwardsUOffset, Vector, VerifierOptions, WIPOffset};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct RecordDetails {
    pub temporal_terms: Vec<InternedText>,
    pub key_entities: Vec<Tier1Entity>,
    pub important_terms: Vec<RankedTerm>,
    pub section_chunks: Vec<SectionChunk>,
    /// Key phrases extracted from the source content. They feed the lexical
    /// side of retrieval; keeping them here (in addition to the derived
    /// `key_entities`) lets a reopened index restore the source document
    /// verbatim, including its extraction state. Unlike the document's own
    /// phrases, these include the semantic tags.
    pub key_phrases: Vec<KeyPhrase>,
    pub embedding: Option<Vec<f32>>,
    pub top_claims: Vec<Claim>,
    pub provenance: Provenance,
    /// Synthetic semantic tags (Luyi 2026-10-07): bekind's canonical
    /// judgments (scope words like "weekend", "habitual", admitted kind
    /// tags) indexed as ordinary terms. Computed once at write time by
    /// MemoryService (the single write path), stored here, read by the
    /// index builder. No recomputation at index time.
    pub semantic_tags: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct EntityView<'a> {
    pub text: &'a str,
    pub label: &'a str,
    pub start: usize,
    pub end: usize,
    pub score: Option<f32>,
    pub source: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct TermView<'a> {
    pub term: &'a str,
    pub score: f32,
    pub source: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct KeyPhraseView<'a> {
    pub text: &'a str,
    pub kind: &'a str,
    pub origin: Option<KeyPhraseOrigin>,
}

#[derive(Clone, Copy)]
pub struct ClaimView<'a> {
    pub subject: &'a str,
    pub predicate: &'a str,
    pub object: &'a str,
    pub confidence: f32,
    pub status: Option<ClaimStatus>,
    pub event_time: Option<&'a str>,
    stored: format::Claim<'a>,
}

#[derive(Clone, Copy)]
pub struct ChunkView<'a> {
    pub chunk_id: &'a str,
    pub heading: &'a str,
    pub content: &'a str,
    pub start_line: usize,
    pub end_line: usize,
    pub timestamp: Option<&'a str>,
    stored: format::Chunk<'a>,
}

/// The defaults limit messages from strangers. These files are our own, their
/// checksum is tested first, and a very long record may exceed those limits.
pub(crate) const VERIFIER_OPTIONS: VerifierOptions = VerifierOptions {
    max_depth: 64,
    max_tables: usize::MAX,
    max_apparent_size: usize::MAX,
    ignore_missing_null_terminator: false,
};

type StoredTexts<'a> = Vector<'a, ForwardsUOffset<&'a str>>;

impl<'a> ChunkView<'a> {
    pub fn key_entities(self) -> impl ExactSizeIterator<Item = &'a str> {
        self.stored.key_entities().iter()
    }

    pub fn important_terms(self) -> impl ExactSizeIterator<Item = &'a str> {
        self.stored.important_terms().iter()
    }

    /// The chunk with text and terms of its own.
    pub fn to_chunk(self) -> SectionChunk {
        self.to_chunk_with(SharedText::from(self.content))
    }

    fn to_chunk_with(self, content: SharedText) -> SectionChunk {
        SectionChunk {
            chunk_id: self.chunk_id.to_string(),
            heading: self.heading.to_string(),
            content,
            start_line: self.start_line,
            end_line: self.end_line,
            timestamp: self.timestamp.map(str::to_string),
            key_entities: self.key_entities().map(InternedText::from).collect(),
            important_terms: self.important_terms().map(InternedText::from).collect(),
        }
    }
}

impl ClaimView<'_> {
    pub fn to_claim(self) -> Claim {
        Claim {
            subject: self.subject.to_string(),
            predicate: self.predicate.to_string(),
            object: self.object.to_string(),
            confidence: self.confidence,
            status: self.status,
            event_time: self.event_time.map(str::to_string),
            evidence: self.stored.evidence().map(|evidence| ClaimEvidence {
                source_document_id: evidence.source_document_id().to_string(),
                source: evidence.source().to_string(),
                source_turn_id: evidence.source_turn_id().map(str::to_string),
                source_chunk_id: evidence.source_chunk_id().map(str::to_string),
                text: evidence.text().to_string(),
                start_byte: evidence.start_byte().map(|at| at as usize),
                end_byte: evidence.end_byte().map(|at| at as usize),
            }),
        }
    }
}

impl KeyPhraseView<'_> {
    pub fn to_key_phrase(self) -> KeyPhrase {
        KeyPhrase {
            text: self.text.to_string(),
            kind: self.kind.to_string(),
            origin: self.origin,
        }
    }
}

/// One finished buffer. Cloning shares it.
///
/// It is always a complete `format::Details` buffer: written by `encode`, or
/// checked by `check` before it got here.
#[derive(Clone)]
pub(crate) enum StoredDetails {
    Memory(Arc<[u8]>),
    File {
        file: Arc<MappedFile>,
        range: Range<usize>,
    },
}

impl std::fmt::Debug for StoredDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StoredDetails({} bytes)", self.bytes().len())
    }
}

impl StoredDetails {
    /// `text` is the record's text. Chunks that read a piece of it are stored
    /// as positions.
    pub(crate) fn encode(details: &RecordDetails, text: &SharedText) -> Self {
        thread_local! {
            static ENCODER: std::cell::RefCell<Encoder> = std::cell::RefCell::default();
        }
        ENCODER.with_borrow_mut(|encoder| {
            Self::Memory(Arc::from(encoder.encode(details, text)))
        })
    }

    /// Whether `bytes` are a complete buffer for a record with this text.
    pub(crate) fn check(bytes: &[u8], text: &str) -> anyhow::Result<()> {
        let details = flatbuffers::root_with_opts::<format::Details>(&VERIFIER_OPTIONS, bytes)?;
        for chunk in details.chunks() {
            anyhow::ensure!(
                chunk.own_text().is_some()
                    || text
                        .get(chunk.text_start() as usize..chunk.text_end() as usize)
                        .is_some(),
                "chunk {} is outside its record's text",
                chunk.chunk_id()
            );
        }
        Ok(())
    }

    /// The bytes `range` of a saved file.
    ///
    /// # Safety
    ///
    /// They must be inside the file and have passed [`Self::check`].
    pub(crate) unsafe fn in_file(file: &Arc<MappedFile>, range: Range<usize>) -> Self {
        Self::File {
            file: Arc::clone(file),
            range,
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::File { file, range } => &file[range.clone()],
        }
    }

    fn view(&self) -> format::Details<'_> {
        // SAFETY: `bytes` is a complete `Details` buffer, see the type.
        unsafe { flatbuffers::root_unchecked::<format::Details>(self.bytes()) }
    }

    pub(crate) fn temporal_terms(&self) -> StoredTexts<'_> {
        self.view().temporal_terms()
    }

    pub(crate) fn semantic_tags(&self) -> StoredTexts<'_> {
        self.view().semantic_tags()
    }

    pub(crate) fn key_entities(&self) -> impl ExactSizeIterator<Item = EntityView<'_>> {
        self.view().key_entities().iter().map(|entity| EntityView {
            text: entity.text(),
            label: entity.label(),
            start: entity.start() as usize,
            end: entity.end() as usize,
            score: entity.score(),
            source: entity.source(),
        })
    }

    pub(crate) fn important_terms(&self) -> impl ExactSizeIterator<Item = TermView<'_>> {
        self.view().important_terms().iter().map(|term| TermView {
            term: term.term(),
            score: term.score(),
            source: term.source(),
        })
    }

    pub(crate) fn key_phrases(&self) -> impl ExactSizeIterator<Item = KeyPhraseView<'_>> {
        self.view().key_phrases().iter().map(|phrase| KeyPhraseView {
            text: phrase.text(),
            kind: phrase.kind(),
            origin: read_origin(phrase.origin()),
        })
    }

    pub(crate) fn claims(&self) -> impl ExactSizeIterator<Item = ClaimView<'_>> {
        self.view().claims().iter().map(|claim| ClaimView {
            subject: claim.subject(),
            predicate: claim.predicate(),
            object: claim.object(),
            confidence: claim.confidence(),
            status: read_status(claim.status()),
            event_time: claim.event_time(),
            stored: claim,
        })
    }

    pub(crate) fn chunks<'a>(
        &'a self,
        text: &'a str,
    ) -> impl ExactSizeIterator<Item = ChunkView<'a>> {
        self.view()
            .chunks()
            .iter()
            .map(move |chunk| chunk_view(chunk, text))
    }

    pub(crate) fn provenance(&self) -> Provenance {
        let provenance = self.view().provenance();
        Provenance {
            source: provenance.source().to_string(),
            timestamp: provenance.timestamp().map(str::to_string),
            ner_provider: provenance.ner_provider().to_string(),
            term_ranker: provenance.term_ranker().to_string(),
            index_version: provenance.index_version().to_string(),
        }
    }

    pub(crate) fn decode(&self, text: &SharedText) -> RecordDetails {
        let view = self.view();
        RecordDetails {
            temporal_terms: view.temporal_terms().iter().map(Into::into).collect(),
            key_entities: self
                .key_entities()
                .map(|entity| Tier1Entity {
                    text: entity.text.into(),
                    label: entity.label.into(),
                    start: entity.start,
                    end: entity.end,
                    score: entity.score,
                    source: entity.source.into(),
                })
                .collect(),
            important_terms: self
                .important_terms()
                .map(|term| RankedTerm {
                    term: term.term.into(),
                    score: term.score,
                    source: term.source.into(),
                })
                .collect(),
            section_chunks: view
                .chunks()
                .iter()
                .map(|chunk| {
                    let content = match chunk.own_text() {
                        Some(own) => SharedText::from(own),
                        None => text
                            .piece(chunk.text_start() as usize, chunk.text_end() as usize)
                            .unwrap_or_default(),
                    };
                    chunk_view(chunk, text).to_chunk_with(content)
                })
                .collect(),
            key_phrases: self.key_phrases().map(KeyPhraseView::to_key_phrase).collect(),
            embedding: view.embedding().map(|values| values.iter().collect()),
            top_claims: self.claims().map(ClaimView::to_claim).collect(),
            provenance: self.provenance(),
            semantic_tags: view.semantic_tags().iter().map(str::to_string).collect(),
        }
    }
}

fn chunk_view<'a>(chunk: format::Chunk<'a>, text: &'a str) -> ChunkView<'a> {
    ChunkView {
        chunk_id: chunk.chunk_id(),
        heading: chunk.heading(),
        content: chunk.own_text().unwrap_or_else(|| {
            text.get(chunk.text_start() as usize..chunk.text_end() as usize)
                .unwrap_or_default()
        }),
        start_line: chunk.start_line() as usize,
        end_line: chunk.end_line() as usize,
        timestamp: chunk.timestamp(),
        stored: chunk,
    }
}

fn read_origin(origin: format::KeyPhraseOrigin) -> Option<KeyPhraseOrigin> {
    match origin {
        format::KeyPhraseOrigin::Extractor => Some(KeyPhraseOrigin::Extractor),
        format::KeyPhraseOrigin::ProviderEnrichment => Some(KeyPhraseOrigin::ProviderEnrichment),
        format::KeyPhraseOrigin::SemanticTag => Some(KeyPhraseOrigin::SemanticTag),
        _ => None,
    }
}

fn read_status(status: format::ClaimStatus) -> Option<ClaimStatus> {
    match status {
        format::ClaimStatus::Planned => Some(ClaimStatus::Planned),
        format::ClaimStatus::Ongoing => Some(ClaimStatus::Ongoing),
        format::ClaimStatus::Completed => Some(ClaimStatus::Completed),
        format::ClaimStatus::Negated => Some(ClaimStatus::Negated),
        _ => None,
    }
}

/// Writes repeated texts, such as labels and terms, once per buffer.
#[derive(Default)]
struct Encoder {
    builder: FlatBufferBuilder<'static>,
    texts: HashMap<String, WIPOffset<&'static str>>,
}

impl Encoder {
    fn text(&mut self, text: &str) -> WIPOffset<&'static str> {
        if let Some(written) = self.texts.get(text) {
            return *written;
        }
        let written = WIPOffset::new(self.builder.create_string(text).value());
        self.texts.insert(text.to_string(), written);
        written
    }

    fn optional(&mut self, text: Option<&str>) -> Option<WIPOffset<&'static str>> {
        text.map(|text| self.text(text))
    }

    fn texts<'t>(
        &mut self,
        texts: impl IntoIterator<Item = &'t str>,
    ) -> WIPOffset<Vector<'static, ForwardsUOffset<&'static str>>> {
        let written = texts
            .into_iter()
            .map(|text| self.text(text))
            .collect::<Vec<_>>();
        self.builder.create_vector(&written)
    }

    fn encode(&mut self, details: &RecordDetails, text: &SharedText) -> &[u8] {
        self.builder.reset();
        self.texts.clear();

        let temporal_terms = self.texts(details.temporal_terms.iter().map(|term| term.as_str()));
        let semantic_tags = self.texts(details.semantic_tags.iter().map(String::as_str));
        let entities = details
            .key_entities
            .iter()
            .map(|entity| {
                let args = format::EntityArgs {
                    text: Some(self.text(&entity.text)),
                    label: Some(self.text(&entity.label)),
                    start: entity.start as u64,
                    end: entity.end as u64,
                    score: entity.score,
                    source: Some(self.text(&entity.source)),
                };
                format::Entity::create(&mut self.builder, &args)
            })
            .collect::<Vec<_>>();
        let entities = self.builder.create_vector(&entities);
        let terms = details
            .important_terms
            .iter()
            .map(|term| {
                let args = format::TermArgs {
                    term: Some(self.text(&term.term)),
                    score: term.score,
                    source: Some(self.text(&term.source)),
                };
                format::Term::create(&mut self.builder, &args)
            })
            .collect::<Vec<_>>();
        let terms = self.builder.create_vector(&terms);
        let chunks = details
            .section_chunks
            .iter()
            .map(|chunk| {
                let place = chunk.content.place_in(text);
                let (text_start, text_end) = place.unwrap_or_default();
                let args = format::ChunkArgs {
                    chunk_id: Some(self.text(&chunk.chunk_id)),
                    heading: Some(self.text(&chunk.heading)),
                    text_start: text_start as u64,
                    text_end: text_end as u64,
                    own_text: match place {
                        Some(_) => None,
                        None => Some(self.text(&chunk.content)),
                    },
                    start_line: chunk.start_line as u64,
                    end_line: chunk.end_line as u64,
                    timestamp: self.optional(chunk.timestamp.as_deref()),
                    key_entities: Some(
                        self.texts(chunk.key_entities.iter().map(|entity| entity.as_str())),
                    ),
                    important_terms: Some(
                        self.texts(chunk.important_terms.iter().map(|term| term.as_str())),
                    ),
                };
                format::Chunk::create(&mut self.builder, &args)
            })
            .collect::<Vec<_>>();
        let chunks = self.builder.create_vector(&chunks);
        let key_phrases = details
            .key_phrases
            .iter()
            .map(|phrase| {
                let args = format::KeyPhraseArgs {
                    text: Some(self.text(&phrase.text)),
                    kind: Some(self.text(&phrase.kind)),
                    origin: match phrase.origin {
                        None => format::KeyPhraseOrigin::Unknown,
                        Some(KeyPhraseOrigin::Extractor) => format::KeyPhraseOrigin::Extractor,
                        Some(KeyPhraseOrigin::ProviderEnrichment) => {
                            format::KeyPhraseOrigin::ProviderEnrichment
                        }
                        Some(KeyPhraseOrigin::SemanticTag) => format::KeyPhraseOrigin::SemanticTag,
                    },
                };
                format::KeyPhrase::create(&mut self.builder, &args)
            })
            .collect::<Vec<_>>();
        let key_phrases = self.builder.create_vector(&key_phrases);
        let claims = details
            .top_claims
            .iter()
            .map(|claim| self.claim(claim))
            .collect::<Vec<_>>();
        let claims = self.builder.create_vector(&claims);
        let embedding = details
            .embedding
            .as_ref()
            .map(|values| self.builder.create_vector(values));
        let provenance = format::ProvenanceArgs {
            source: Some(self.text(&details.provenance.source)),
            timestamp: self.optional(details.provenance.timestamp.as_deref()),
            ner_provider: Some(self.text(&details.provenance.ner_provider)),
            term_ranker: Some(self.text(&details.provenance.term_ranker)),
            index_version: Some(self.text(&details.provenance.index_version)),
        };
        let provenance = format::Provenance::create(&mut self.builder, &provenance);
        let root = format::Details::create(
            &mut self.builder,
            &format::DetailsArgs {
                temporal_terms: Some(temporal_terms),
                key_entities: Some(entities),
                important_terms: Some(terms),
                chunks: Some(chunks),
                key_phrases: Some(key_phrases),
                embedding,
                claims: Some(claims),
                provenance: Some(provenance),
                semantic_tags: Some(semantic_tags),
            },
        );
        self.builder.finish_minimal(root);
        self.builder.finished_data()
    }

    fn claim(&mut self, claim: &Claim) -> WIPOffset<format::Claim<'static>> {
        let evidence = claim.evidence.as_ref().map(|evidence| {
            let args = format::ClaimEvidenceArgs {
                source_document_id: Some(self.text(&evidence.source_document_id)),
                source: Some(self.text(&evidence.source)),
                source_turn_id: self.optional(evidence.source_turn_id.as_deref()),
                source_chunk_id: self.optional(evidence.source_chunk_id.as_deref()),
                text: Some(self.text(&evidence.text)),
                start_byte: evidence.start_byte.map(|at| at as u64),
                end_byte: evidence.end_byte.map(|at| at as u64),
            };
            format::ClaimEvidence::create(&mut self.builder, &args)
        });
        let args = format::ClaimArgs {
            subject: Some(self.text(&claim.subject)),
            predicate: Some(self.text(&claim.predicate)),
            object: Some(self.text(&claim.object)),
            confidence: claim.confidence,
            status: match claim.status {
                None => format::ClaimStatus::Unknown,
                Some(ClaimStatus::Planned) => format::ClaimStatus::Planned,
                Some(ClaimStatus::Ongoing) => format::ClaimStatus::Ongoing,
                Some(ClaimStatus::Completed) => format::ClaimStatus::Completed,
                Some(ClaimStatus::Negated) => format::ClaimStatus::Negated,
            },
            event_time: self.optional(claim.event_time.as_deref()),
            evidence,
        };
        format::Claim::create(&mut self.builder, &args)
    }
}
