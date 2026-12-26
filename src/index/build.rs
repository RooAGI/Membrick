use crate::index::lexical_reuse::{lexical_fingerprint, reuse_refusal, LexicalDocTexts};
use crate::index::write_lock::with_guarded_index_writer;
use crate::interned_text::InternedText;
use crate::query_expansion::normalize_for_index;
use anyhow::Result;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tantivy::collector::TopDocs;
use tantivy::query::{
    BooleanQuery, EnableScoring, FuzzyTermQuery, Occur, PhraseQuery, Query, QueryParser,
    TermSetQuery, Weight,
};
use tantivy::schema::document::TantivyDocument;
use tantivy::schema::{Field, IndexRecordOption, Schema, STORED, STRING, TEXT};
use tantivy::tokenizer::TokenStream;
use tantivy::Term;
use tantivy::{doc, Index, ReloadPolicy};

use super::helpers::*;
use super::model::*;
use super::query_terms::*;
use super::search_tables::{tables_fingerprint, tables_version, SearchTableParts, SearchTables};
use super::shared_weight::SharedWeightQuery;
use super::summed_query::SummedQuery;

/// Whether a word is written like a code or file name: an underscore or `::`
/// inside it, or a dot followed by a letter. Hyphens and slashes alone are not
/// enough, since "opt-in" and "and/or" are ordinary words.
pub(super) fn looks_like_code_name(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
    let chars = word.chars().collect::<Vec<_>>();
    word.contains("::")
        || chars.windows(3).any(|w| {
            // "e.g" and "i.e" have a dot and a letter too, so a dotted name
            // needs more than four characters.
            w[0].is_alphanumeric()
                && ((w[1] == '_' && w[2].is_alphanumeric())
                    || (w[1] == '.' && w[2].is_alphabetic() && chars.len() > 4))
        })
}

/// The code and file names of the query, each as a phrase of the words the
/// index splits it into. A name the index keeps as one word needs no phrase.
fn exact_name_phrases(index: &Index, field: Field, query: &str) -> Vec<PhraseQuery> {
    let Ok(mut analyzer) = index.tokenizer_for_field(field) else {
        return Vec::new();
    };
    let mut names: Vec<Vec<Term>> = Vec::new();
    for word in query
        .split_whitespace()
        .filter(|word| looks_like_code_name(word))
    {
        let mut terms = Vec::new();
        analyzer
            .token_stream(word)
            .process(&mut |token| terms.push(Term::from_field_text(field, &token.text)));
        if terms.len() > 1 && !names.contains(&terms) {
            names.push(terms);
        }
    }
    names.into_iter().map(PhraseQuery::new).collect()
}

/// Stem query words that match known semantic tag vocabulary (Luyi 2026-10-07).
///
/// Only stems words that could be tags ("weekends"->"weekend", "habitual" stays).
/// Does NOT stem arbitrary words ("library" stays "library") to avoid breaking
/// existing ranking. The tag vocabulary is the closed set from semantic_tags.rs.
fn stem_query_porter(query: &str) -> String {
    // Known tag base forms (canonical). If a query word stems to one of these,
    // use the stemmed form so "weekends" matches the "weekend" tag.
    // Luyi 2026-10-09: beKIND categories ("gardening", "doctor") are canonical
    // as-is; do NOT add their stems ("garden") or queries won't match tags.
    // Luyi 2026-10-10: location tags use natural forms ("United States"),
    // no normalization. Tantivy tokenizes naturally; tags field boost
    // distinguishes tag matches from content keyword matches.
    const TAG_BASES: &[&str] = &[
        "weekend",
        "weekday",
        "habitual",
        "herb",
        "food",
        "gardening",
        "doctor",
        "culinary",
        "sports",
        "art",
        "music",
    ];

    // Systematic (Luyi 2026-10-10): tokenize on non-alphanumeric, mirroring
    // Tantivy's default tokenizer used for the tags field at index time.
    // This guarantees query tokens align with indexed tags — no per-symbol
    // patching (hyphen, slash, etc.). Each token is lowercased, then replaced
    // by its stem only if the stem is a known tag base.
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| {
            // Systematic stopword filtering (Luyi 2026-10-10):
            // Remove stopwords for all supported languages before Tantivy.
            // Uses the canonical lists from crate::tokenizer.
            let lower = w.to_lowercase();
            !crate::tokenizer::english_stopwords().contains(lower.as_str())
                && !crate::tokenizer::chinese_stopwords().contains(lower.as_str())
                && !crate::tokenizer::korean_stopwords().contains(lower.as_str())
        })
        .map(|word| {
            let lower = word.to_lowercase();
            let stemmed = crate::porter_stemmer::porter_stem(&lower);
            // Only use stemmed form if it's a known tag base.
            // Otherwise keep the original word.
            if TAG_BASES.contains(&stemmed.as_str()) {
                stemmed
            } else {
                lower
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn bekind_tags_query(index: &Index, tags_field: Field, tags: &[String]) -> Option<Box<dyn Query>> {
    use tantivy::query::{BooleanQuery, Occur, PhraseQuery, TermQuery};
    use tantivy::tokenizer::TokenStream;

    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    let mut tokenizer = index.tokenizers().get("default")?;
    for tag in tags {
        let mut stream = tokenizer.token_stream(tag);
        let mut tokens: Vec<(usize, String)> = Vec::new();
        stream.process(&mut |token| {
            // The CJK tokenizer may emit a folded synonym at the same position.
            // Keep one term per position so phrase offsets match index-time tokens.
            if tokens.last().map(|(position, _)| *position) != Some(token.position) {
                tokens.push((token.position, token.text.clone()));
            }
        });
        let Some(first_position) = tokens.first().map(|(position, _)| *position) else {
            continue;
        };
        let terms: Vec<(usize, Term)> = tokens
            .into_iter()
            .map(|(position, text)| {
                (
                    position - first_position,
                    Term::from_field_text(tags_field, &text),
                )
            })
            .collect();
        let query: Box<dyn Query> = if terms.len() == 1 {
            Box::new(TermQuery::new(terms[0].1.clone(), IndexRecordOption::Basic))
        } else {
            Box::new(PhraseQuery::new_with_offset(terms))
        };
        clauses.push((Occur::Should, query));
    }

    (!clauses.is_empty()).then(|| Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>)
}

/// The chunk-content text indexed in the tantivy `content` field (and the
/// text bekind judges for definitional semantic tags). Single helper so the
/// indexed text and the judged text cannot drift apart.
pub(super) fn lexical_content_text(doc: &DocRecord) -> String {
    doc.section_chunks()
        .map(|c| c.content)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A record that uses everything the search tables are made from, with text
/// in every script the tokenizer treats differently.
fn sample_record() -> DocRecord {
    use super::lexical_reuse::TOKENIZER_PROBE;
    let term = |text: &str| crate::tier1::RankedTerm {
        term: text.into(),
        score: 0.7,
        source: "sample".into(),
    };
    let entity = |text: &str| crate::tier1::Tier1Entity {
        text: text.into(),
        label: "NAME".into(),
        start: 0,
        end: text.len(),
        score: Some(0.6),
        source: "sample".into(),
    };
    let chunk = |number: usize, heading: &str| SectionChunk {
        chunk_id: format!("sample::{number}"),
        heading: heading.to_string(),
        content: TOKENIZER_PROBE.into(),
        start_line: number,
        end_line: number,
        timestamp: None,
        key_entities: vec!["Ana Niño".into(), "清华大学".into()],
        important_terms: vec!["Rebuilt".into(), "snake_case".into()],
    };
    crate::pipeline::PersistedDocRecord {
        doc_id: "sample".to_string(),
        source: "sample".to_string(),
        content: TOKENIZER_PROBE.into(),
        timestamp: None,
        doc_length: 10,
        author_agent: None,
        group_id: Some("session".to_string()),
        filters: [("user".to_string(), "ana".to_string())].into(),
        probable_topic: Some("Release Planning, 2nd week".to_string()),
        doc_type_guess: Some("Meeting-notes".to_string()),
        headings: vec!["Kebab-case Heading".to_string()],
        doc_links: Vec::new(),
        temporal_terms: vec!["next Friday".into()],
        key_entities: vec![entity("Ana Niño"), entity("İstanbul Office")],
        important_terms: vec![term("weekends"), term("학교에")],
        key_phrases: Vec::new(),
        key_phrase_extraction_hash: String::new(),
        section_chunks: vec![chunk(1, "First Steps"), chunk(2, "Rebuilt 3 times")],
        embedding: None,
        top_claims: Vec::new(),
        provenance: Provenance {
            source: String::new(),
            timestamp: None,
            ner_provider: String::new(),
            term_ranker: String::new(),
            index_version: String::new(),
        },
        content_hash: String::new(),
        semantic_tags: Vec::new(),
    }
    .into()
}

/// The words of every claim, for each document. Empty unless claims are scored.
fn build_doc_claim_tokens(
    docs: &HashMap<String, Arc<DocRecord>>,
    doc_u32_to_id: &[String],
    claim_scoring: bool,
) -> Vec<Vec<Vec<String>>> {
    if !claim_scoring {
        return Vec::new();
    }
    doc_u32_to_id
        .iter()
        .map(|doc_id| {
            docs.get(doc_id)
                .map(|doc| doc.top_claims().map(claim_tokens).collect())
                .unwrap_or_default()
        })
        .collect()
}

/// Add what the search tables keep for each document. `record` is `None` for
/// a document whose record is missing, which keeps the numbering whole.
fn add_document_tables(
    parts: &mut SearchTableParts<'_>,
    document: u32,
    record: Option<&DocRecord>,
) {
    let Some(record) = record else {
        parts.texts.push(String::new());
        parts.text_words.push(Vec::new());
        parts.entities.push(Vec::new());
        parts.topic_words.push(Vec::new());
        parts.type_words.push(Vec::new());
        parts.has_number.push(false);
        return;
    };
    for (key, value) in &record.filters {
        parts.add_label(key, value, document);
    }
    // Stamp the document's session group as an exact-match filter so
    // callers can explicitly scope a search to one historical session.
    // This never activates implicitly: the query path only consults
    // the "group_id" label when the caller supplies an explicit
    // group filter.
    if let Some(group_id) = record.group_id.as_deref() {
        parts.add_label("group_id", group_id, document);
    }
    let (text, text_words) = build_doc_rerank_cache(record);
    parts.has_number.push(contains_number_like(&text));
    parts.texts.push(text);
    parts.text_words.push(parts.words.add_all(text_words));
    parts
        .entities
        .push(parts.words.add_all(normalized_entity_keys(record)));
    for (label, words) in [
        (&record.probable_topic, &mut parts.topic_words),
        (&record.doc_type_guess, &mut parts.type_words),
    ] {
        let label_words = label.as_deref().map(tokenize_query_terms);
        words.push(parts.words.add_all(label_words.unwrap_or_default()));
    }
}

/// For each term, the documents of the chunks that hold it, best chunk first.
fn documents_by_best_chunk(
    chunk_postings: &[Vec<(u32, f32)>],
    chunks: &[ChunkMeta],
) -> Vec<Vec<u32>> {
    chunk_postings
        .iter()
        .map(|postings| {
            let mut postings = postings.clone();
            postings.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            postings
                .into_iter()
                .map(|(chunk, _)| chunks[chunk as usize].doc_u32)
                .collect()
        })
        .collect()
}

/// Add the record's claims to the dedicated beKIND candidate channel.
fn add_participation_claims(
    record: &DocRecord,
    claim_to_docs: &mut HashMap<String, Vec<TermPosting>>,
) {
    for claim in record.top_claims() {
        if is_participation_claim(claim.predicate) {
            claim_to_docs
                .entry(BEKIND_PARTICIPATION_POSTING.to_string())
                .or_default()
                .push(TermPosting {
                    doc_id: InternedText::from(&record.doc_id),
                    score: claim.confidence.max(0.1),
                });
        }
    }
}

fn sort_best_first(claim_to_docs: &mut HashMap<String, Vec<TermPosting>>) {
    for postings in claim_to_docs.values_mut() {
        postings.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

/// The tantivy field handles a lexical document is written with. Shared by
/// the on-disk builder and the in-RAM refresh so both write identical
/// documents and cannot drift apart.
struct LexicalFields {
    doc_id_f: Field,
    content_f: Field,
    headings_f: Field,
    terms_f: Field,
    entities_f: Field,
    temporal_f: Field,
    tags_f: Field,
    subword_f: Field,
}

impl LexicalFields {
    fn from_lexical(lex: &LexicalIndex) -> Self {
        Self {
            doc_id_f: lex.doc_id_f,
            content_f: lex.content_f,
            headings_f: lex.headings_f,
            terms_f: lex.terms_f,
            entities_f: lex.entities_f,
            temporal_f: lex.temporal_f,
            tags_f: lex.tags_f,
            subword_f: lex.subword_f,
        }
    }
}

impl MemoryIndex {
    pub fn from_records(records: Vec<DocRecord>) -> Self {
        Self::from_records_with_lexical_dir(records, None, false, false, false)
    }

    pub fn from_records_with_lexical_dir(
        records: Vec<DocRecord>,
        lexical_dir: Option<&Path>,
        text_rerank_ngram: bool,
        text_rerank_lcs: bool,
        claim_scoring: bool,
    ) -> Self {
        Self::from_records_internal(
            records.into_iter().map(std::sync::Arc::new).collect(),
            lexical_dir,
            None,
            None,
            None,
            text_rerank_ngram,
            text_rerank_lcs,
            claim_scoring,
        )
    }

    pub(crate) fn from_shared_records_with_lexical_dir(
        records: Vec<std::sync::Arc<DocRecord>>,
        lexical_dir: Option<&Path>,
        text_rerank_ngram: bool,
        text_rerank_lcs: bool,
        claim_scoring: bool,
    ) -> Self {
        Self::from_records_internal(
            records,
            lexical_dir,
            None,
            None,
            None,
            text_rerank_ngram,
            text_rerank_lcs,
            claim_scoring,
        )
    }

    pub(crate) fn from_shared_records_with_previous_lexical(
        records: Vec<std::sync::Arc<DocRecord>>,
        previous_lexical: &LexicalIndex,
        changed_doc_ids: std::collections::HashSet<String>,
        removed_doc_ids: std::collections::HashSet<String>,
        text_rerank_ngram: bool,
        text_rerank_lcs: bool,
        claim_scoring: bool,
    ) -> Self {
        let delta = LexicalIndexDelta {
            changed_doc_ids,
            removed_doc_ids,
        };
        Self::from_records_internal(
            records,
            None,
            None,
            Some((delta, false)),
            Some(previous_lexical),
            text_rerank_ngram,
            text_rerank_lcs,
            claim_scoring,
        )
    }

    pub(crate) fn from_records_with_semantic_aggregate(
        records: Vec<DocRecord>,
        mut semantic_aggregate: SemanticAggregate,
        text_rerank_ngram: bool,
        text_rerank_lcs: bool,
        claim_scoring: bool,
    ) -> Self {
        semantic_aggregate.sort_pending_postings();
        Self::from_records_internal(
            records.into_iter().map(std::sync::Arc::new).collect(),
            None,
            Some(semantic_aggregate),
            None,
            None,
            text_rerank_ngram,
            text_rerank_lcs,
            claim_scoring,
        )
    }

    fn from_records_internal(
        records: Vec<std::sync::Arc<DocRecord>>,
        lexical_dir: Option<&Path>,
        semantic_aggregate: Option<SemanticAggregate>,
        lexical_delta: Option<(LexicalIndexDelta, bool)>,
        previous_lexical: Option<&LexicalIndex>,
        text_rerank_ngram: bool,
        text_rerank_lcs: bool,
        claim_scoring: bool,
    ) -> Self {
        let mut docs = HashMap::new();
        let mut entity_to_docs: HashMap<String, Vec<EntityPosting>> = HashMap::new();
        let mut term_to_docs: HashMap<String, Vec<TermPosting>> = HashMap::new();
        let mut claim_to_docs: HashMap<String, Vec<TermPosting>> = HashMap::new();
        let mut topic_to_docs: HashMap<String, Vec<String>> = HashMap::new();
        let mut doc_type_to_docs: HashMap<String, Vec<String>> = HashMap::new();
        let mut parts = SearchTableParts::default();
        let mut doc_id_to_u32: HashMap<String, u32> = HashMap::new();
        let mut doc_u32_to_id: Vec<String> = Vec::new();
        let mut chunk_id_to_u32: HashMap<String, u32> = HashMap::new();
        let mut chunks: Vec<ChunkMeta> = Vec::new();
        let mut doc_to_chunks: Vec<Vec<u32>> = Vec::new();
        let mut term_lexicon: HashMap<String, u32> = HashMap::new();
        let mut entity_lexicon: HashMap<String, u32> = HashMap::new();
        let mut term_postings_chunk: Vec<Vec<(u32, f32)>> = Vec::new();
        let mut entity_postings_chunk: Vec<Vec<(u32, f32)>> = Vec::new();
        let mut chunk_terms: Vec<Vec<u32>> = Vec::new();
        let mut chunk_entities: Vec<Vec<u32>> = Vec::new();

        for mut record in records {
            if let Some(whole) = record.with_document_chunk() {
                record = std::sync::Arc::new(whole);
            }
            let doc_id = record.doc_id.clone();
            let posting_doc_id = InternedText::from(&doc_id);
            let doc_u32 = doc_u32_to_id.len() as u32;
            doc_id_to_u32.insert(doc_id.clone(), doc_u32);
            doc_u32_to_id.push(doc_id.clone());
            doc_to_chunks.push(Vec::new());
            add_document_tables(&mut parts, doc_u32, Some(&record));
            if semantic_aggregate.is_none() {
                for chunk in record.section_chunks() {
                    let chunk_u32 = chunks.len() as u32;
                    chunk_id_to_u32.insert(chunk.chunk_id.to_string(), chunk_u32);
                    chunks.push(ChunkMeta {
                        doc_u32,
                        chunk_id: chunk.chunk_id.to_string(),
                        start_line: chunk.start_line,
                        end_line: chunk.end_line,
                    });
                    doc_to_chunks[doc_u32 as usize].push(chunk_u32);
                    chunk_terms.push(Vec::new());
                    chunk_entities.push(Vec::new());

                    for term in chunk.important_terms() {
                        let key = normalize_for_index(term);
                        if key.is_empty() {
                            continue;
                        }
                        let term_u32 = *term_lexicon.entry(key).or_insert_with(|| {
                            term_postings_chunk.push(Vec::new());
                            (term_postings_chunk.len() - 1) as u32
                        });
                        term_postings_chunk[term_u32 as usize].push((chunk_u32, 0.8));
                        chunk_terms[chunk_u32 as usize].push(term_u32);
                    }
                    let heading_tokens = tokenize_query_terms(chunk.heading);
                    for token in heading_tokens {
                        let term_u32 = *term_lexicon.entry(token).or_insert_with(|| {
                            term_postings_chunk.push(Vec::new());
                            (term_postings_chunk.len() - 1) as u32
                        });
                        term_postings_chunk[term_u32 as usize].push((chunk_u32, 0.4));
                        chunk_terms[chunk_u32 as usize].push(term_u32);
                    }
                    for entity in chunk.key_entities() {
                        let key = normalize_for_index(entity);
                        if key.is_empty() {
                            continue;
                        }
                        let entity_u32 = *entity_lexicon.entry(key).or_insert_with(|| {
                            entity_postings_chunk.push(Vec::new());
                            (entity_postings_chunk.len() - 1) as u32
                        });
                        entity_postings_chunk[entity_u32 as usize].push((chunk_u32, 0.9));
                        chunk_entities[chunk_u32 as usize].push(entity_u32);
                    }
                }
            }
            if semantic_aggregate.is_none() {
                for entity in record.key_entities() {
                    let key = normalize_for_index(entity.text);
                    if key.is_empty() {
                        continue;
                    }
                    let score = entity.score.unwrap_or(0.5);
                    entity_to_docs.entry(key).or_default().push(EntityPosting {
                        doc_id: posting_doc_id.clone(),
                        score,
                    });
                }
                if let Some(topic) = record.probable_topic.as_ref() {
                    topic_to_docs
                        .entry(topic.to_lowercase())
                        .or_default()
                        .push(doc_id.clone());
                }
                if let Some(doc_type) = record.doc_type_guess.as_ref() {
                    doc_type_to_docs
                        .entry(doc_type.to_lowercase())
                        .or_default()
                        .push(doc_id.clone());
                }
            }
            add_participation_claims(&record, &mut claim_to_docs);
            if claim_scoring {
                for claim in record.top_claims() {
                    for token in claim_tokens(claim) {
                        claim_to_docs.entry(token).or_default().push(TermPosting {
                            doc_id: posting_doc_id.clone(),
                            score: claim.confidence.max(0.1),
                        });
                    }
                }
            }
            docs.insert(doc_id, record);
        }

        let mut term_u32_to_key: Vec<String> = vec![String::new(); term_lexicon.len()];
        for (k, &v) in &term_lexicon {
            term_u32_to_key[v as usize] = k.clone();
        }
        let mut entity_u32_to_key: Vec<String> = vec![String::new(); entity_lexicon.len()];
        for (k, &v) in &entity_lexicon {
            entity_u32_to_key[v as usize] = k.clone();
        }

        if let Some(semantic_aggregate) = semantic_aggregate {
            for (doc_u32, doc_id) in doc_u32_to_id.iter().enumerate() {
                let mut doc_chunk_ids = semantic_aggregate
                    .doc_to_chunks
                    .get(doc_id)
                    .cloned()
                    .unwrap_or_default();
                doc_chunk_ids.sort();
                for chunk_id in doc_chunk_ids {
                    let Some((start_line, end_line)) =
                        semantic_aggregate.chunk_ranges.get(&chunk_id).copied()
                    else {
                        continue;
                    };
                    let chunk_u32 = chunks.len() as u32;
                    chunk_id_to_u32.insert(chunk_id.clone(), chunk_u32);
                    chunks.push(ChunkMeta {
                        doc_u32: doc_u32 as u32,
                        chunk_id: chunk_id.clone(),
                        start_line,
                        end_line,
                    });
                    doc_to_chunks[doc_u32].push(chunk_u32);
                    chunk_terms.push(Vec::new());
                    chunk_entities.push(Vec::new());
                }
            }
            for (key, postings) in &semantic_aggregate.term_to_chunks {
                let term_u32 = *term_lexicon.entry(key.clone()).or_insert_with(|| {
                    term_postings_chunk.push(Vec::new());
                    (term_postings_chunk.len() - 1) as u32
                });
                for (chunk_id, score) in postings {
                    let Some(&chunk_u32) = chunk_id_to_u32.get(chunk_id) else {
                        continue;
                    };
                    term_postings_chunk[term_u32 as usize].push((chunk_u32, *score));
                    chunk_terms[chunk_u32 as usize].push(term_u32);
                }
            }
            for (key, postings) in &semantic_aggregate.entity_to_chunks {
                let entity_u32 = *entity_lexicon.entry(key.clone()).or_insert_with(|| {
                    entity_postings_chunk.push(Vec::new());
                    (entity_postings_chunk.len() - 1) as u32
                });
                for (chunk_id, score) in postings {
                    let Some(&chunk_u32) = chunk_id_to_u32.get(chunk_id) else {
                        continue;
                    };
                    entity_postings_chunk[entity_u32 as usize].push((chunk_u32, *score));
                    chunk_entities[chunk_u32 as usize].push(entity_u32);
                }
            }
            entity_to_docs = semantic_aggregate.entity_to_docs;
            term_to_docs = semantic_aggregate.term_to_docs;
            if claim_scoring {
                claim_to_docs = semantic_aggregate.claim_to_docs;
            }
            topic_to_docs = semantic_aggregate.topic_to_docs;
            doc_type_to_docs = semantic_aggregate.doc_type_to_docs;
        } else {
            term_to_docs.clear();
            entity_to_docs.clear();
            // Keep only the dedicated beKIND candidate channel when general
            // claim scoring is disabled.
            if !claim_scoring {
                claim_to_docs.retain(|key, _| key == BEKIND_PARTICIPATION_POSTING);
            }
            let posting_doc_ids = doc_u32_to_id
                .iter()
                .map(InternedText::from)
                .collect::<Vec<_>>();
            for (term_u32, postings) in term_postings_chunk.iter().enumerate() {
                let key = &term_u32_to_key[term_u32];
                for (chunk_u32, score) in postings {
                    let doc_u32 = chunks[*chunk_u32 as usize].doc_u32;
                    let doc_id = &posting_doc_ids[doc_u32 as usize];
                    term_to_docs
                        .entry(key.clone())
                        .or_default()
                        .push(TermPosting {
                            doc_id: doc_id.clone(),
                            score: *score,
                        });
                }
            }
            for (entity_u32, postings) in entity_postings_chunk.iter().enumerate() {
                let key = &entity_u32_to_key[entity_u32];
                for (chunk_u32, score) in postings {
                    let doc_u32 = chunks[*chunk_u32 as usize].doc_u32;
                    let doc_id = &posting_doc_ids[doc_u32 as usize];
                    entity_to_docs
                        .entry(key.clone())
                        .or_default()
                        .push(EntityPosting {
                            doc_id: doc_id.clone(),
                            score: *score,
                        });
                }
            }
        }

        if claim_scoring || claim_to_docs.contains_key(BEKIND_PARTICIPATION_POSTING) {
            sort_best_first(&mut claim_to_docs);
        }

        let mut entity_postings_doc = derive_doc_postings(
            &entity_postings_chunk,
            &chunks,
            &doc_u32_to_id,
            MAX_DOC_POSTINGS,
        );
        let term_postings_doc = derive_doc_postings(
            &term_postings_chunk,
            &chunks,
            &doc_u32_to_id,
            MAX_DOC_POSTINGS,
        );

        // Semantic aggregation retains document-level entities that are not
        // repeated verbatim inside a text chunk (for example, provider-added
        // key phrases). Keep those searchable even though they cannot have a
        // chunk posting. These fallback postings are weak signals because
        // they lack chunk-local text evidence; a full entity confidence must
        // not outweigh direct lexical matches for a narrower query.
        // In document order, so equal scores are always listed the same way.
        for record in doc_u32_to_id.iter().filter_map(|doc_id| docs.get(doc_id)) {
            for entity in record.key_entities() {
                let key = normalize_for_index(entity.text);
                if key.is_empty() {
                    continue;
                }
                let entity_u32 = if let Some(&entity_u32) = entity_lexicon.get(&key) {
                    entity_u32
                } else {
                    let entity_u32 = entity_lexicon.len() as u32;
                    entity_lexicon.insert(key.clone(), entity_u32);
                    entity_u32
                };
                if entity_postings_doc.len() <= entity_u32 as usize {
                    entity_postings_doc.resize_with(entity_u32 as usize + 1, Vec::new);
                }
                let doc_postings = &mut entity_postings_doc[entity_u32 as usize];
                let Some(&doc_u32) = doc_id_to_u32.get(&record.doc_id) else {
                    continue;
                };
                let score = entity.score.unwrap_or(0.25).min(0.25);
                if let Some(existing) = doc_postings
                    .iter_mut()
                    .find(|(existing_doc_u32, _)| *existing_doc_u32 == doc_u32)
                {
                    existing.1 = existing.1.max(score);
                } else {
                    doc_postings.push((doc_u32, score));
                }
            }
        }
        for postings in &mut entity_postings_doc {
            postings.sort_by(|left, right| {
                right
                    .1
                    .partial_cmp(&left.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        let tables = SearchTables::pack(SearchTableParts {
            terms: Some(&term_lexicon),
            term_postings: term_postings_doc,
            term_chunk_documents: documents_by_best_chunk(&term_postings_chunk, &chunks),
            entity_terms: Some(&entity_lexicon),
            entity_postings: entity_postings_doc,
            ..parts
        });

        for postings in entity_to_docs.values_mut() {
            postings.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        for postings in term_to_docs.values_mut() {
            postings.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        // A carried-forward RAM index is refreshed in memory (delta + in-RAM
        // commit, no disk write). Every other path builds through the
        // on-disk/RAM builder below. A failed lexical build only disables
        // BM25 for this segment; the in-memory postings still answer.
        let lexical = match previous_lexical {
            Some(previous) => {
                match Self::refresh_lexical_index_in_ram(previous, &docs, lexical_delta) {
                    Ok(index) => Some(index),
                    Err(err) => {
                        tracing::warn!("lexical BM25 index disabled: {}", err);
                        None
                    }
                }
            }
            None => match Self::build_lexical_index(&docs, lexical_dir) {
                Ok(index) => Some(index),
                Err(err) => {
                    tracing::warn!("lexical BM25 index disabled: {}", err);
                    None
                }
            },
        };

        let doc_claim_tokens = build_doc_claim_tokens(&docs, &doc_u32_to_id, claim_scoring);

        Self {
            docs,
            entity_to_docs,
            term_to_docs,
            claim_to_docs,
            topic_to_docs,
            doc_type_to_docs,
            lexical,
            doc_id_to_u32,
            doc_u32_to_id,
            chunk_id_to_u32,
            chunks,
            doc_to_chunks,
            term_lexicon,
            entity_lexicon,
            term_postings_chunk,
            entity_postings_chunk,
            chunk_terms,
            chunk_entities,
            tables,
            doc_claim_tokens,
            claim_scoring,
            text_rerank_ngram,
            text_rerank_lcs,
        }
    }

    /// Free what only building or saving a whole-store index needs. Segments
    /// are rebuilt from records and never saved in that form, so each one
    /// calls this once it is built.
    pub(crate) fn release_data_search_never_reads(mut self) -> Self {
        self.entity_to_docs = HashMap::new();
        self.term_to_docs = HashMap::new();
        self.topic_to_docs = HashMap::new();
        self.doc_type_to_docs = HashMap::new();
        self.chunks = Vec::new();
        self.term_postings_chunk = Vec::new();
        self.entity_postings_chunk = Vec::new();
        self.term_lexicon = HashMap::new();
        self.entity_lexicon = HashMap::new();
        self.chunk_id_to_u32 = HashMap::new();
        self.doc_to_chunks = Vec::new();
        self.chunk_terms = Vec::new();
        self.chunk_entities = Vec::new();
        self
    }

    pub fn load_with_binary_core(
        records: Vec<DocRecord>,
        core_path: &Path,
        lexical_dir: Option<&Path>,
        claim_scoring: bool,
    ) -> Result<Self> {
        let bytes = fs::read(core_path)?;
        let (core, _): (PersistedMemoryCore, usize) =
            oxicode::serde::decode_from_slice(&bytes, oxicode::config::standard())?;
        Self::load_from_core_with_options(core, records, lexical_dir, claim_scoring)
    }

    fn load_from_core(
        core: PersistedMemoryCore,
        records: Vec<DocRecord>,
        lexical_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::load_from_core_with_options(core, records, lexical_dir, false)
    }

    fn load_from_core_with_options(
        mut core: PersistedMemoryCore,
        records: Vec<DocRecord>,
        lexical_dir: Option<&Path>,
        claim_scoring: bool,
    ) -> Result<Self> {
        if core.doc_u32_to_id.is_empty() && !records.is_empty() {
            anyhow::bail!("invalid binary core: empty doc table");
        }
        let mut docs = HashMap::new();
        for mut record in records {
            if let Some(whole) = record.with_document_chunk() {
                record = whole;
            }
            docs.insert(record.doc_id.clone(), std::sync::Arc::new(record));
        }
        // Recreate the dedicated evidence posting from persisted records so
        // stores written before this posting existed gain it on open too.
        core.claim_to_docs.remove(BEKIND_PARTICIPATION_POSTING);
        for (doc_id, record) in &docs {
            let confidence = record
                .top_claims()
                .filter(|claim| is_participation_claim(claim.predicate))
                .map(|claim| claim.confidence.max(0.1))
                .fold(0.0f32, f32::max);
            if confidence > 0.0 {
                core.claim_to_docs
                    .entry(BEKIND_PARTICIPATION_POSTING.to_string())
                    .or_default()
                    .push(TermPosting {
                        doc_id: doc_id.into(),
                        score: confidence,
                    });
            }
        }
        let lexical = match Self::build_lexical_index(&docs, lexical_dir) {
            Ok(index) => Some(index),
            Err(err) => {
                tracing::warn!("lexical BM25 index disabled: {}", err);
                None
            }
        };
        let entity_postings_doc = derive_doc_postings(
            &core.entity_postings_chunk,
            &core.chunks,
            &core.doc_u32_to_id,
            MAX_DOC_POSTINGS,
        );
        let term_postings_doc = derive_doc_postings(
            &core.term_postings_chunk,
            &core.chunks,
            &core.doc_u32_to_id,
            MAX_DOC_POSTINGS,
        );
        let mut parts = SearchTableParts::default();
        for (doc_u32, doc_id) in core.doc_u32_to_id.iter().enumerate() {
            let record = docs.get(doc_id).map(AsRef::as_ref);
            add_document_tables(&mut parts, doc_u32 as u32, record);
        }
        let tables = SearchTables::pack(SearchTableParts {
            terms: Some(&core.term_lexicon),
            term_postings: term_postings_doc,
            term_chunk_documents: documents_by_best_chunk(&core.term_postings_chunk, &core.chunks),
            entity_terms: Some(&core.entity_lexicon),
            entity_postings: entity_postings_doc,
            ..parts
        });
        let doc_claim_tokens = build_doc_claim_tokens(&docs, &core.doc_u32_to_id, claim_scoring);
        Ok(Self {
            docs,
            entity_to_docs: core.entity_to_docs,
            term_to_docs: core.term_to_docs,
            claim_to_docs: if claim_scoring {
                core.claim_to_docs
            } else {
                core.claim_to_docs
                    .into_iter()
                    .filter(|(key, _)| key == BEKIND_PARTICIPATION_POSTING)
                    .collect()
            },
            topic_to_docs: core.topic_to_docs,
            doc_type_to_docs: core.doc_type_to_docs,
            lexical,
            doc_id_to_u32: core.doc_id_to_u32,
            doc_u32_to_id: core.doc_u32_to_id,
            chunk_id_to_u32: core.chunk_id_to_u32,
            chunks: core.chunks,
            doc_to_chunks: core.doc_to_chunks,
            term_lexicon: core.term_lexicon,
            entity_lexicon: core.entity_lexicon,
            term_postings_chunk: core.term_postings_chunk,
            entity_postings_chunk: core.entity_postings_chunk,
            chunk_terms: core.chunk_terms,
            chunk_entities: core.chunk_entities,
            tables,
            doc_claim_tokens,
            claim_scoring,
            text_rerank_ngram: false,
            text_rerank_lcs: false,
        })
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let core = PersistedMemoryCore {
            entity_to_docs: self.entity_to_docs.clone(),
            term_to_docs: self.term_to_docs.clone(),
            claim_to_docs: self.claim_to_docs.clone(),
            topic_to_docs: self.topic_to_docs.clone(),
            doc_type_to_docs: self.doc_type_to_docs.clone(),
            doc_id_to_u32: self.doc_id_to_u32.clone(),
            doc_u32_to_id: self.doc_u32_to_id.clone(),
            chunk_id_to_u32: self.chunk_id_to_u32.clone(),
            chunks: self.chunks.clone(),
            doc_to_chunks: self.doc_to_chunks.clone(),
            term_lexicon: self.term_lexicon.clone(),
            entity_lexicon: self.entity_lexicon.clone(),
            term_postings_chunk: self.term_postings_chunk.clone(),
            entity_postings_chunk: self.entity_postings_chunk.clone(),
            chunk_terms: self.chunk_terms.clone(),
            chunk_entities: self.chunk_entities.clone(),
        };
        Ok(oxicode::serde::encode_to_vec(
            &core,
            oxicode::config::standard(),
        )?)
    }

    pub fn from_bytes(bytes: &[u8], records: Vec<DocRecord>) -> Result<Self> {
        let (core, _): (PersistedMemoryCore, usize) =
            oxicode::serde::decode_from_slice(bytes, oxicode::config::standard())?;
        Self::load_from_core(core, records, None)
    }

    pub fn save_binary_core(&self, core_path: &Path) -> Result<()> {
        if let Some(parent) = core_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let core = PersistedMemoryCore {
            entity_to_docs: self.entity_to_docs.clone(),
            term_to_docs: self.term_to_docs.clone(),
            claim_to_docs: self.claim_to_docs.clone(),
            topic_to_docs: self.topic_to_docs.clone(),
            doc_type_to_docs: self.doc_type_to_docs.clone(),
            doc_id_to_u32: self.doc_id_to_u32.clone(),
            doc_u32_to_id: self.doc_u32_to_id.clone(),
            chunk_id_to_u32: self.chunk_id_to_u32.clone(),
            chunks: self.chunks.clone(),
            doc_to_chunks: self.doc_to_chunks.clone(),
            term_lexicon: self.term_lexicon.clone(),
            entity_lexicon: self.entity_lexicon.clone(),
            term_postings_chunk: self.term_postings_chunk.clone(),
            entity_postings_chunk: self.entity_postings_chunk.clone(),
            chunk_terms: self.chunk_terms.clone(),
            chunk_entities: self.chunk_entities.clone(),
        };
        fs::write(
            core_path,
            oxicode::serde::encode_to_vec(&core, oxicode::config::standard())?,
        )?;
        Ok(())
    }

    /// Semantic tags for one document: the `semantic_tag` key phrases (Luyi
    /// 2026-10-08: "use key_phrases for semantic tags"), sorted and deduped.
    fn semantic_tags_for(doc: &DocRecord) -> Vec<String> {
        let mut tags: Vec<String> = doc
            .all_key_phrases()
            .filter(|kp| kp.kind == "semantic_tag")
            .map(|kp| kp.text.to_string())
            .collect();
        tags.sort();
        tags.dedup();
        tags
    }

    /// Write one document into a tantivy writer with the field layout the
    /// on-disk builder uses. The caller deletes a changed document first
    /// (delete-then-add), so the index holds exactly one entry per doc_id,
    /// the same as a full rebuild.
    fn add_lexical_document(
        writer: &mut tantivy::IndexWriter,
        doc: &DocRecord,
        tags: &[String],
        fields: &LexicalFields,
    ) -> Result<()> {
        let texts = LexicalDocTexts::new(doc, tags);
        writer.add_document(doc!(
            fields.doc_id_f => texts.doc_id,
            fields.content_f => texts.content.clone(),
            fields.headings_f => texts.headings,
            fields.terms_f => texts.terms,
            fields.entities_f => texts.entities,
            fields.temporal_f => texts.temporal,
            fields.tags_f => texts.tags,
            fields.subword_f => texts.content
        ))?;
        Ok(())
    }

    /// Refresh a segment's lexical index in RAM from the previous snapshot's
    /// index, applying only the delta. The previous index is cloned (a
    /// tantivy `Index` is cheap to clone), a writer applies deletes plus
    /// changed documents, and the commit lands in the RAM directory only:
    /// no index open, no directory scan, no fsync. Readers on the previous
    /// snapshot stay pinned to their generation (manual reload policy), so
    /// the old snapshot keeps answering pre-refresh results.
    ///
    /// Only pure additions can be carried forward exactly. Deleted documents
    /// linger in a tantivy index until a merge purges them, and they still
    /// count toward BM25 statistics: `total_num_tokens` counts "all
    /// documents (including deleted documents)" and term doc_freqs include
    /// deleted postings, so a delta that deletes or rewrites a document
    /// would score differently from a full rebuild. A delta with any removal
    /// or rewrite therefore rebuilds the RAM index from the full record set
    /// instead, which is exactly a full rebuild. A disk-backed previous
    /// index (built at load) migrates the same way, once; later refreshes
    /// carry that RAM index forward.
    fn refresh_lexical_index_in_ram(
        previous: &LexicalIndex,
        docs: &HashMap<String, std::sync::Arc<DocRecord>>,
        lexical_delta: Option<(LexicalIndexDelta, bool)>,
    ) -> Result<LexicalIndex> {
        if !previous.ram_only {
            return Self::build_lexical_index(docs, None);
        }
        let Some((delta, _)) = lexical_delta else {
            return Self::build_lexical_index(docs, None);
        };
        if !delta.removed_doc_ids.is_empty() {
            return Self::build_lexical_index(docs, None);
        }
        // A changed doc_id already present in the index is a rewrite, not a
        // new document: its old entry would linger as a deleted doc and skew
        // the statistics. Only when every changed doc_id is absent is the
        // delta pure additions.
        let searcher = previous.reader.searcher();
        for doc_id in &delta.changed_doc_ids {
            let term = Term::from_field_text(previous.doc_id_f, doc_id);
            if searcher.doc_freq(&term).unwrap_or(0) > 0 {
                return Self::build_lexical_index(docs, None);
            }
        }
        let index = previous.index.clone();
        let fields = LexicalFields::from_lexical(previous);
        let mut writer = index.writer(50_000_000)?;
        writer.garbage_collect_files().wait()?;
        let mut changed: Vec<&String> = delta.changed_doc_ids.iter().collect();
        changed.sort();
        for doc_id in changed {
            let Some(doc) = docs.get(doc_id) else {
                continue;
            };
            let tags = Self::semantic_tags_for(doc);
            Self::add_lexical_document(&mut writer, doc, &tags, &fields)?;
        }
        writer.commit()?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(LexicalIndex {
            index,
            reader,
            doc_id_f: fields.doc_id_f,
            content_f: fields.content_f,
            headings_f: fields.headings_f,
            terms_f: fields.terms_f,
            entities_f: fields.entities_f,
            temporal_f: fields.temporal_f,
            tags_f: fields.tags_f,
            subword_f: fields.subword_f,
            is_synthetic_f: previous.is_synthetic_f,
            tag_links_f: previous.tag_links_f,
            ram_only: true,
            saved: false.into(),
            conversations: Default::default(),
        })
    }

    /// Write this index to `lexical_dir` unless it is already there, so the
    /// next start opens the folder instead of rebuilding it. An interrupted
    /// write leaves the previous commit, which its fingerprint rejects.
    pub(crate) fn save_lexical_index(&self, lexical_dir: &Path) -> Result<()> {
        use std::sync::atomic::Ordering;
        let Some(lexical) = &self.lexical else {
            return Ok(());
        };
        if !lexical.saved.load(Ordering::Acquire) {
            Self::build_lexical_index(&self.docs, Some(lexical_dir))?;
            self.tables.save(lexical_dir, &self.tables_fingerprint())?;
            lexical.saved.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// The index of one session at a start. What the last checkpoint left in
    /// `dir` is used in place; what is missing there or no longer fits the
    /// records is made again and saved.
    pub(crate) fn for_saved_segment(records: Vec<Arc<DocRecord>>, dir: &Path) -> Self {
        let records = records
            .into_iter()
            .map(|record| record.with_document_chunk().map_or(record, Arc::new))
            .collect::<Vec<_>>();
        let fingerprint = Self::fingerprint_of(records.iter().map(AsRef::as_ref));
        if let Some(tables) = SearchTables::open(dir, &fingerprint) {
            return Self::from_saved_tables(records, dir, tables);
        }
        let mut index =
            Self::from_shared_records_with_lexical_dir(records, Some(dir), false, false, false)
                .release_data_search_never_reads();
        // Without a lexical index the folder may be unusable, and Tantivy
        // only starts a new index in an empty one.
        if index.lexical.is_some() {
            match index.tables.save(dir, &fingerprint) {
                Ok(()) => {
                    if let Some(saved) = SearchTables::open(dir, &fingerprint) {
                        index.tables = saved;
                    }
                }
                Err(error) => {
                    tracing::warn!("could not save a session's search tables: {error:#}");
                }
            }
        }
        index
    }

    fn from_saved_tables(records: Vec<Arc<DocRecord>>, dir: &Path, tables: SearchTables) -> Self {
        let mut claim_to_docs = HashMap::new();
        let mut doc_id_to_u32 = HashMap::with_capacity(records.len());
        let mut doc_u32_to_id = Vec::with_capacity(records.len());
        let mut docs = HashMap::with_capacity(records.len());
        for (doc_u32, record) in records.into_iter().enumerate() {
            add_participation_claims(&record, &mut claim_to_docs);
            doc_id_to_u32.insert(record.doc_id.clone(), doc_u32 as u32);
            doc_u32_to_id.push(record.doc_id.clone());
            docs.insert(record.doc_id.clone(), record);
        }
        sort_best_first(&mut claim_to_docs);
        let lexical = Self::build_lexical_index(&docs, Some(dir))
            .inspect_err(|error| tracing::warn!("lexical BM25 index disabled: {error}"))
            .ok();
        Self {
            docs,
            entity_to_docs: HashMap::new(),
            term_to_docs: HashMap::new(),
            claim_to_docs,
            topic_to_docs: HashMap::new(),
            doc_type_to_docs: HashMap::new(),
            lexical,
            doc_id_to_u32,
            doc_u32_to_id,
            chunk_id_to_u32: HashMap::new(),
            chunks: Vec::new(),
            doc_to_chunks: Vec::new(),
            term_lexicon: HashMap::new(),
            entity_lexicon: HashMap::new(),
            term_postings_chunk: Vec::new(),
            entity_postings_chunk: Vec::new(),
            chunk_terms: Vec::new(),
            chunk_entities: Vec::new(),
            tables,
            doc_claim_tokens: Vec::new(),
            claim_scoring: false,
            text_rerank_ngram: false,
            text_rerank_lcs: false,
        }
    }

    fn tables_fingerprint(&self) -> String {
        Self::fingerprint_of(
            self.doc_u32_to_id
                .iter()
                .filter_map(|doc_id| self.docs.get(doc_id))
                .map(AsRef::as_ref),
        )
    }

    fn fingerprint_of<'a>(records: impl IntoIterator<Item = &'a DocRecord>) -> String {
        // One record: with more, equal scores would have to be ordered.
        let version = tables_version(|| Self::from_records(vec![sample_record()]).tables);
        tables_fingerprint(records, version)
    }

    fn build_lexical_index(
        docs: &HashMap<String, std::sync::Arc<DocRecord>>,
        lexical_dir: Option<&Path>,
    ) -> Result<LexicalIndex> {
        let mut schema_builder = Schema::builder();
        let doc_id_f = schema_builder.add_text_field("doc_id", STRING | STORED);
        let content_f = schema_builder.add_text_field("content", TEXT);
        let headings_f = schema_builder.add_text_field("headings", TEXT);
        let terms_f = schema_builder.add_text_field("important_terms", TEXT);
        let entities_f = schema_builder.add_text_field("entities", TEXT);
        let temporal_f = schema_builder.add_text_field("temporal_terms", TEXT);
        // Definitional semantic tags (Luyi 2026-09-28): closed-set temporal
        // words ("weekend"/"weekday"), "habitual", admitted kind tags.
        // Plain lowercase single words; the default TEXT analyzer keeps
        // them intact.
        let tags_f = schema_builder.add_text_field("semantic_tags", TEXT);
        // Subword field (Luyi 2026-10-07): Porter stems for
        // morphological matching ("allergies" vs "allergic"). Uses the
        // Subword content field (Luyi 2026-10-07): currently unused.
        // Kept as TEXT to avoid custom tokenizer registration issues.
        // The field is populated but not queried.
        let subword_f = schema_builder.add_text_field("subword_content", TEXT);
        // Session synthetic document fields (Luyi 2026-10-07): one session_doc
        // per session aggregates tags. is_synthetic marks it; tag_links stores
        // JSON tag->doc_ids mapping for provenance.
        let is_synthetic_f = schema_builder.add_text_field("is_synthetic", STRING | STORED);
        let tag_links_f = schema_builder.add_text_field("tag_links", STRING | STORED);
        let schema = schema_builder.build();
        // Deterministic doc order so the batched bekind verdicts map back
        // to documents by position.
        let mut ordered: Vec<&DocRecord> = docs.values().map(AsRef::as_ref).collect();
        ordered.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
        // Tags are precomputed at write time by MemoryService (the single
        // write path) and stored in DocRecord.semantic_tags. If empty
        // (legacy docs, or MemoryService didn't populate), compute them
        // here as a fallback. The index builder just reads them — the
        // computation is owned by the write path.
        // Semantic tags from key_phrases (Luyi 2026-10-08): "use key_phrases
        // for semantic tags". The beKIND scope/kind judgments are stored as
        // KeyPhrase entries with kind="semantic_tag" in the DocRecord.
        // Single truth: SourceDocument (via DocRecord.key_phrases) is the
        // basic unit; no separate derivation path.
        let tags_per_doc: Vec<Vec<String>> =
            ordered.iter().map(|doc| Self::semantic_tags_for(doc)).collect();
        let index = if let Some(dir) = lexical_dir {
            // Index open, schema migration, and population run through the
            // shared guarded writer entry point.
            let mut selected = Index::create_in_ram(schema.clone());
            let fingerprint = lexical_fingerprint(&schema, &ordered, &tags_per_doc);
            with_guarded_index_writer(
                &mut selected,
                Some(dir),
                50_000_000,
                Some(&fingerprint),
                |dir, schema| {
                    fs::create_dir_all(dir)?;
                    match Index::open_in_dir(dir) {
                        Ok(existing)
                            if existing.schema().get_field("semantic_tags").is_ok()
                                && existing.schema().get_field("subword_content").is_ok() =>
                        {
                            // Register tokenizers on the open path too:
                            // QueryParser resolves the field tokenizer
                            // through the index's manager.
                            crate::index::cjk_tokenizer::register_cjk_tokenizer(&existing);
                            let refusal = reuse_refusal(&existing, &fingerprint, ordered.len());
                            if let Some(reason) = &refusal {
                                tracing::debug!(
                                    folder = %dir.display(),
                                    "rebuilding the stored lexical index: {reason}"
                                );
                            }
                            let should_write = refusal.is_some();
                            return Ok((existing, should_write));
                        }
                        // Only a confirmed old schema authorizes replacement.
                        Ok(_) => fs::remove_dir_all(dir)?,
                        Err(_) if fs::read_dir(dir)?.next().is_none() => {}
                        Err(error) => return Err(error.into()),
                    }
                    fs::create_dir_all(dir)?;
                    let new_index = Index::create_in_dir(dir, schema.clone())?;
                    // Register tokenizers before the writer uses them.
                    crate::index::cjk_tokenizer::register_cjk_tokenizer(&new_index);
                    Ok((new_index, true))
                },
                |writer| {
                    writer.delete_all_documents()?;
                    let fields = LexicalFields {
                        doc_id_f,
                        content_f,
                        headings_f,
                        terms_f,
                        entities_f,
                        temporal_f,
                        tags_f,
                        subword_f,
                    };
                    for (doc, tags) in ordered.iter().zip(tags_per_doc.iter()) {
                        Self::add_lexical_document(writer, doc, tags, &fields)?;
                    }
                    Ok(())
                },
            )?;
            selected
        } else {
            let ram = Index::create_in_ram(schema);
            Self::populate_lexical_index(
                &ram,
                15_000_001,
                &ordered,
                &tags_per_doc,
                doc_id_f,
                content_f,
                headings_f,
                terms_f,
                entities_f,
                temporal_f,
                tags_f,
                subword_f,
                is_synthetic_f,
                tag_links_f,
            )?;
            ram
        };
        // Unified script-aware tokenization for all TEXT fields (overrides
        // the built-in "default"): Han runs index as character bigrams,
        // Hangul runs as eojeol + particle-stripped stem, and Latin runs
        // replicate tantivy's default tokenizer plus deunicode folding
        // ("niño" -> "nino") so accented terms agree with the deunicoded
        // boosted fields. Pure-ASCII text is unaffected. QueryParser
        // resolves the field tokenizer through this manager, so index-time
        // and query-time segmentation agree.
        crate::index::cjk_tokenizer::register_cjk_tokenizer(&index);
        // Segment indexes are immutable once built, so the reader never needs
        // to follow later commits. The default policy would start a thread per
        // index that polls meta.json every 500 ms.
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let schema_ref = index.schema();
        let doc_id_f = schema_ref.get_field("doc_id")?;
        let content_f = schema_ref.get_field("content")?;
        let headings_f = schema_ref.get_field("headings")?;
        let terms_f = schema_ref.get_field("important_terms")?;
        let entities_f = schema_ref.get_field("entities")?;
        let temporal_f = schema_ref.get_field("temporal_terms")?;
        let tags_f = schema_ref.get_field("semantic_tags")?;
        let subword_f = schema_ref.get_field("subword_content")?;
        let is_synthetic_f = schema_ref.get_field("is_synthetic")?;
        let tag_links_f = schema_ref.get_field("tag_links")?;
        Ok(LexicalIndex {
            index,
            reader,
            ram_only: lexical_dir.is_none(),
            saved: lexical_dir.is_some().into(),
            conversations: Default::default(),
            doc_id_f,
            content_f,
            headings_f,
            terms_f,
            entities_f,
            temporal_f,
            tags_f,
            subword_f,
            is_synthetic_f,
            tag_links_f,
        })
    }

    /// Writes every document (plus its precomputed semantic tags) into a
    /// fresh tantivy index and commits. Shared by the on-disk and
    /// in-RAM build paths.
    #[allow(clippy::too_many_arguments)]
    fn populate_lexical_index(
        index: &Index,
        writer_heap: usize,
        ordered: &[&DocRecord],
        tags_per_doc: &[Vec<String>],
        doc_id_f: Field,
        content_f: Field,
        headings_f: Field,
        terms_f: Field,
        entities_f: Field,
        temporal_f: Field,
        tags_f: Field,
        subword_f: Field,
        _is_synthetic_f: Field,
        _tag_links_f: Field,
    ) -> Result<()> {
        let mut index = index.clone();
        with_guarded_index_writer(
            &mut index,
            None,
            writer_heap,
            None,
            |_, schema| Ok((Index::create_in_ram(schema.clone()), true)),
            |writer| {
                for (doc, tags) in ordered.iter().zip(tags_per_doc.iter()) {
                    let texts = LexicalDocTexts::new(doc, tags);
                    writer.add_document(doc!(
                        doc_id_f => texts.doc_id,
                        content_f => texts.content.clone(),
                        headings_f => texts.headings,
                        terms_f => texts.terms,
                        entities_f => texts.entities,
                        temporal_f => texts.temporal,
                        tags_f => texts.tags,
                        subword_f => texts.content
                    ))?;
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Lexical BM25 over the tantivy index, plus definitional semantic-tag
    /// matching (Luyi 2026-09-28; synthetic-document since 2026-10-07).
    ///
    /// Each document's canonical tags (closed-set temporal words,
    /// "habitual", admitted kind tags) are indexed as ordinary terms in the
    /// `semantic_tags` field, and the multi-field QueryParser searches that
    /// field like every other field — scored by plain BM25 (IDF, length
    /// norm, saturation) like every other term, no fixed multiplier. Tags
    /// never filter: a doc without tags simply has an empty field.
    pub(crate) fn lexical_bm25(
        &self,
        query: &str,
        top_k: usize,
        statistics: Option<&GlobalBm25Statistics>,
    ) -> Result<HashMap<String, f32>> {
        self.lexical_bm25_with_doc_filter(query, top_k, statistics, None)
    }

    /// Prepare `query` once, with corpus-wide statistics, for every index
    /// those statistics cover.
    pub(super) fn shared_lexical_weight(
        &self,
        query: &str,
        statistics: &GlobalBm25Statistics,
    ) -> Result<Option<Arc<dyn Weight>>> {
        let Some(lex) = self.lexical.as_ref() else {
            return Ok(None);
        };
        let searcher = lex.reader.searcher();
        let scoring = EnableScoring::enabled_from_statistics_provider(statistics, &searcher);
        let weight = Self::parsed_lexical_query(lex, query)?.weight(scoring)?;
        Ok(Some(Arc::from(weight)))
    }

    /// The full lexical query for a question: its words, near misses of them,
    /// exact names and tags.
    fn parsed_lexical_query(lex: &LexicalIndex, query: &str) -> Result<Arc<dyn Query>> {
        // Parsed-query cache: check with the raw query first so cache hits
        // avoid the beKIND daemon round-trip entirely (Luyi 2026-10-10 P1).
        let parsed_cache = PARSED_LEXICAL_QUERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let cached = {
            let cache = parsed_cache
                .lock()
                .expect("parsed lexical query cache lock poisoned");
            cache.get(query).cloned()
        };
        let parsed = if let Some(parsed) = cached {
            parsed
        } else {
            // Per-query beKIND judgment (Luyi 2026-10-10): single daemon
            // round-trip for location + activity tags.
            // Luyi 2026-10-11: tags are NOT appended to the query string.
            // The category chains similar activities via the tags field —
            // it is not a query term. Appending "leisure" to "recommend a
            // show" lets the generic term match distractors' content.
            // Instead, tags are searched as a separate clause against the
            // tags field only.
            // Luyi 2026-10-11: Only LOCATION tags are used at query time.
            // Activity categories ("travel", "leisure") are too generic —
            // they dilute precise query terms ("hotel", "show", "movie").
            // Location tags are hierarchical and precise. Activity tags
            // remain on the index side (docs tagged at index time).
            // Luyi 2026-10-11 (sibling activities): beKIND now returns
            // sibling activities instead of the generic category.
            // "movie" → ["show", "concert"]. These specific terms are
            // added, not the generic "leisure".
            // Only runs on cache miss.
            let bekind_tags: Vec<String> = if crate::behood_query::is_enabled() {
                let tags = crate::behood_query::analyze_query_tags(&[query]);
                let mut all_tags = Vec::new();
                if let Some((loc, act)) = tags.first() {
                    // Location (deduplicated) + sibling activities (specific).
                    all_tags.extend(loc.iter().cloned());
                    all_tags.extend(act.iter().cloned());
                }
                all_tags
            } else {
                Vec::new()
            };
            // Main fields: exact match via QueryParser.
            // Note: tags field is included here for index-side synthetic tags
            // (docs tagged at index time). Per-query beKIND tags are handled
            // as a separate clause below, against the tags field only.
            // The extracted `important_terms` and `entities` fields are not
            // searched here. They mostly repeat words of the content, and
            // these short fields outranked the text itself. Extracted terms
            // and names still score through their own postings.
            let mut query_parser = QueryParser::for_index(
                &lex.index,
                vec![
                    lex.content_f,
                    lex.headings_f,
                    lex.temporal_f,
                    // Synthetic document tags (Luyi 2026-10-07): exact match
                    // via QueryParser. Query is Porter-stemmed below so
                    // "weekends" matches the "weekend" tag.
                    lex.tags_f,
                ],
            );
            query_parser.set_field_boost(lex.content_f, LEXICAL_CONTENT_BOOST);
            query_parser.set_field_boost(lex.headings_f, LEXICAL_HEADINGS_BOOST);
            query_parser.set_field_boost(lex.temporal_f, 1.1);
            query_parser.set_field_boost(lex.tags_f, LEXICAL_TAGS_BOOST);
            // Porter-stem the query (Luyi 2026-10-07): "weekends" -> "weekend"
            // so inflected forms match canonical tags. Preserves query
            // structure (quotes, etc.) by stemming word-by-word.
            // Luyi 2026-10-10: query includes beKIND location tags.
            let stemmed_query = stem_query_porter(query);
            // Synonym expansion DISABLED (Luyi 2026-10-10): WordNet expansion
            // adds 100+ noisy terms (clarenc shepard day jr, bivouack, etc.)
            // that hurt ranking. beKIND semantic tags provide cleaner signal.
            let final_query = stemmed_query.clone();
            let parsed_lexical = match query_parser.parse_query(&final_query) {
                Ok(parsed) => parsed,
                Err(first_err) => {
                    let fallback_query = sanitize_bm25_query(&final_query);
                    if fallback_query.is_empty() {
                        return Err(first_err.into());
                    }
                    match query_parser.parse_query(&fallback_query) {
                        Ok(parsed) => parsed,
                        Err(_) => return Err(first_err.into()),
                    }
                }
            };
            // Tags are first-class lexical terms now (see above): no side
            // SHOULD clauses, no per-query mapping. The parsed query is the
            // whole retrieval query.
            // Fuzzy matching (Luyi 2026-10-08): for each stemmed query term,
            // add FuzzyTermQueries on the tags and content fields (edit
            // distance 1). This bridges near-misses like "allergi" (query)
            // vs "allerg" (content stem). Combined via SHOULD so fuzzy
            // matches boost but don't exclude.
            let combined: Arc<dyn Query> = {
                let mut combined = SummedQuery::default();
                // Tokenize the stemmed query into terms for fuzzy matching.
                for term in stemmed_query.split_whitespace() {
                    // Skip very short terms to avoid noise.
                    if term.len() < 3 {
                        continue;
                    }
                    // Skip "its" specifically: fuzzy "its"->"is" causes false
                    // positives (breaks stateless session test). Other terms
                    // keep loose fuzzy for recall (e.g., "allergies"->"allergic").
                    if term == "its" {
                        continue;
                    }
                    // Fuzzy on tags field (for tag near-misses).
                    let fuzzy_tags = FuzzyTermQuery::new(
                        Term::from_field_text(lex.tags_f, term),
                        1,    // edit distance
                        true, // prefix: term must share prefix (performance)
                    );
                    let boosted_tags =
                        tantivy::query::BoostQuery::new(Box::new(fuzzy_tags), LEXICAL_TAGS_BOOST);
                    combined.add_in_field(lex.tags_f, boosted_tags);
                    // Fuzzy on content field (for "allergi" vs "allerg").
                    // Use lower boost than tags to avoid drowning exact matches.
                    let fuzzy_content = FuzzyTermQuery::new(
                        Term::from_field_text(lex.content_f, term),
                        1,    // edit distance
                        true, // prefix
                    );
                    let boosted_content = tantivy::query::BoostQuery::new(
                        Box::new(fuzzy_content),
                        LEXICAL_CONTENT_BOOST * 0.5, // half boost for fuzzy
                    );
                    combined.add_in_field(lex.content_f, boosted_content);
                }
                combined.add(parsed_lexical.as_ref());
                // The index splits `run_search` into two words, so the parsed
                // query matches texts that hold them far apart. A phrase also
                // rewards the texts that hold the name itself.
                for name in exact_name_phrases(&lex.index, lex.content_f, query) {
                    let boosted_name =
                        tantivy::query::BoostQuery::new(Box::new(name), LEXICAL_EXACT_NAME_BOOST);
                    combined.add_in_field(lex.content_f, boosted_name);
                }
                // Per-query beKIND tags (Luyi 2026-10-11): search as a separate
                // clause against the tags field ONLY. The category chains
                // similar activities via the index-side tags — it is not a
                // query term. This prevents generic categories ("leisure")
                // from matching distractors' content.
                if !bekind_tags.is_empty() {
                    if let Some(tags_query) =
                        bekind_tags_query(&lex.index, lex.tags_f, &bekind_tags)
                    {
                        let boosted_tags =
                            tantivy::query::BoostQuery::new(tags_query, LEXICAL_TAGS_BOOST);
                        combined.add_in_field(lex.tags_f, boosted_tags);
                    }
                }
                Arc::new(combined)
            };
            let mut cache = parsed_cache
                .lock()
                .expect("parsed lexical query cache lock poisoned");
            if cache.len() >= QUERY_TERM_CACHE_CAPACITY {
                if let Some(oldest_key) = cache.keys().next().cloned() {
                    cache.remove(&oldest_key);
                }
            }
            // Cache by the raw query: beKIND tags are deterministic for a
            // given query, so the parsed result is stable.
            cache.insert(query.to_string(), combined.clone());
            combined
        };
        Ok(parsed)
    }

    pub(crate) fn lexical_bm25_with_doc_filter(
        &self,
        query: &str,
        top_k: usize,
        statistics: Option<&GlobalBm25Statistics>,
        allowed_doc_ids: Option<&std::collections::HashSet<String>>,
    ) -> Result<HashMap<String, f32>> {
        let Some(lex) = self.lexical.as_ref() else {
            return Ok(HashMap::new());
        };
        let searcher = lex.reader.searcher();
        let shared = statistics.and_then(|statistics| statistics.shared_weight(query));
        let parsed: Arc<dyn Query> = match shared {
            Some(weight) => Arc::new(SharedWeightQuery(weight)),
            None => Self::parsed_lexical_query(lex, query)?,
        };
        let filtered_query: Box<dyn Query> = if let Some(allowed_doc_ids) = allowed_doc_ids {
            if allowed_doc_ids.is_empty() {
                return Ok(HashMap::new());
            }
            let id_filter = TermSetQuery::new(
                allowed_doc_ids
                    .iter()
                    .map(|doc_id| Term::from_field_text(lex.doc_id_f, doc_id)),
            );
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, parsed.as_ref().box_clone()),
                (Occur::Must, Box::new(id_filter)),
            ]))
        } else {
            parsed.as_ref().box_clone()
        };
        let collector = TopDocs::with_limit(top_k);
        let top_docs = match statistics {
            Some(statistics) => searcher.search_with_statistics_provider(
                filtered_query.as_ref(),
                &collector,
                statistics,
            )?,
            None => searcher.search(filtered_query.as_ref(), &collector)?,
        };

        let mut out = HashMap::new();
        for (score, addr) in top_docs {
            if let Some(doc_id) = self.doc_id_at(lex, addr)? {
                out.insert(doc_id.to_string(), score);
                continue;
            }
            let retrieved: TantivyDocument = searcher.doc(addr)?;
            if let Some(v) = retrieved.get_first(lex.doc_id_f) {
                // Scoped locally: this trait's blanket impls shadow `String::as_str`
                // if imported at file scope.
                use tantivy::schema::Value as _;
                if let Some(doc_id) = v.as_str() {
                    out.insert(doc_id.to_string(), score);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod stem_query_porter_tests {
    use super::stem_query_porter;

    #[test]
    fn hyphen_splits_into_tokens() {
        // Luyi 2026-10-10: "gardening-related" must tokenize to "gardening"
        // so it matches the indexed "gardening" tag.
        assert_eq!(stem_query_porter("gardening-related"), "gardening related");
    }

    #[test]
    fn slash_splits_into_tokens() {
        // Real case (LongMemEval 10e09553): "7/22" must tokenize to "7" "22"
        // so it matches indexed date terms.
        assert_eq!(stem_query_porter("7/22"), "7 22");
    }

    #[test]
    fn known_tag_base_uses_stemmed_form() {
        // "weekends" stems to "weekend", a known tag base.
        assert_eq!(stem_query_porter("weekends"), "weekend");
    }

    #[test]
    fn bekind_category_kept_verbatim() {
        // "gardening" stems to "garden", which is NOT a tag base —
        // keep "gardening" so it matches the indexed tag.
        assert_eq!(stem_query_porter("gardening"), "gardening");
    }

    #[test]
    fn mixed_query_tokenizes_systematically() {
        // "what" is a canonical English stopword (c26d84c) — filtered.
        // "gardening" stems to "garden", which is NOT a tag base —
        // keep "gardening" so it matches the indexed tag.
        assert_eq!(
            stem_query_porter("What gardening-related activity?"),
            "gardening related activity"
        );
    }
}

#[cfg(test)]
mod bekind_tags_query_tests {
    use super::*;
    use tantivy::collector::TopDocs;
    use tantivy::schema::{Schema, TEXT};

    #[test]
    fn multiword_bekind_tag_matches_tokenized_semantic_tag() {
        let mut schema_builder = Schema::builder();
        let tags_field = schema_builder.add_text_field("semantic_tags", TEXT);
        let schema = schema_builder.build();
        let index = Index::create_in_ram(schema);
        crate::index::cjk_tokenizer::register_cjk_tokenizer(&index);

        let mut writer = index.writer(50_000_000).expect("index writer");
        writer
            .add_document(doc!(tags_field => "live music"))
            .expect("add semantic tag");
        writer.commit().expect("commit semantic tag");

        let searcher = index.reader().expect("index reader").searcher();
        let query = bekind_tags_query(&index, tags_field, &["live music".to_string()])
            .expect("Bekind tag query");
        let hits = searcher
            .search(query.as_ref(), &TopDocs::with_limit(10))
            .expect("search semantic tags");

        assert_eq!(
            hits.len(),
            1,
            "multiword Bekind tag should match its indexed phrase"
        );
    }
}
