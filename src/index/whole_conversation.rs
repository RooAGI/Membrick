//! Ranks conversations by how well all of their messages together match a
//! question. Keyword search scores single messages, so a conversation that
//! mentions the topic lightly in several of them ranked too low.
//!
//! Counts come from the lexical index of each segment. Nothing else is stored.

use std::collections::{HashMap, HashSet};

use tantivy::postings::Postings;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocSet, TERMINATED};

use super::model::{LexicalIndex, MemoryIndex, SearchResult};
use super::transcript_replies::names_in_query;
use crate::porter_stemmer::porter_stem;
use crate::tokenizer::{is_stopword, TokenizerMode};

/// Share of the best keyword score that the best whole conversation adds.
/// Set by measurement; values from 0.3 to 0.8 gave similar results.
const WHOLE_CONVERSATION_WEIGHT: f32 = 0.5;
const K1: f32 = 1.2;
const B: f32 = 0.75;
const MAX_QUESTION_WORDS: usize = 32;

/// Marks a Tantivy document that this index does not know.
const UNKNOWN_DOCUMENT: u32 = u32::MAX;

/// Which memory and conversation each document of a lexical index belongs to.
#[derive(Debug, Default)]
pub(crate) struct ConversationMap {
    /// Our document number, by Tantivy segment and document.
    numbers: Vec<Vec<u32>>,
    /// Place in `conversations`, by Tantivy segment and document. `None` for
    /// text that does not count.
    places: Vec<Vec<Option<u32>>>,
    /// Key and number of words of each conversation.
    conversations: Vec<(String, u32)>,
}

/// Word counts of one conversation, one per word of the question.
struct Counts {
    words: u32,
    found: Vec<u32>,
}

fn conversation_key(group_id: Option<&str>, doc_id: &str) -> String {
    match group_id {
        Some(group) => format!("g:{group}"),
        None => format!("d:{doc_id}"),
    }
}

/// An assistant's messages repeat the words of a question in long answers,
/// which says little about where the user talked about it.
fn counts_as_topic(content: &str) -> bool {
    !content.starts_with("assistant: ")
}

impl MemoryIndex {
    /// The memory behind a keyword hit. Tantivy also stores the ID, but reads
    /// it from a compressed block that all searches share one lock for.
    pub(super) fn doc_id_at(
        &self,
        lexical: &LexicalIndex,
        address: tantivy::DocAddress,
    ) -> tantivy::Result<Option<&str>> {
        let number = self
            .conversation_map(lexical)?
            .numbers
            .get(address.segment_ord as usize)
            .and_then(|numbers| numbers.get(address.doc_id as usize))
            .copied()
            .unwrap_or(UNKNOWN_DOCUMENT);
        Ok(self.doc_u32_to_id.get(number as usize).map(String::as_str))
    }

    /// Made by the first search that needs it.
    fn conversation_map<'a>(
        &self,
        lexical: &'a LexicalIndex,
    ) -> tantivy::Result<&'a ConversationMap> {
        if let Some(map) = lexical.conversations.get() {
            return Ok(map);
        }
        let built = self.build_conversation_map(lexical)?;
        Ok(lexical.conversations.get_or_init(|| built))
    }

    fn build_conversation_map(&self, lexical: &LexicalIndex) -> tantivy::Result<ConversationMap> {
        let searcher = lexical.reader.searcher();
        let mut map = ConversationMap::default();
        let mut places: HashMap<String, u32> = HashMap::new();
        for segment in searcher.segment_readers() {
            let mut numbers = vec![UNKNOWN_DOCUMENT; segment.max_doc() as usize];
            let mut documents = vec![None; segment.max_doc() as usize];
            let ids = segment.inverted_index(lexical.doc_id_f)?;
            let lengths = segment.get_fieldnorms_reader(lexical.content_f)?;
            for (number, id) in self.doc_u32_to_id.iter().enumerate() {
                let doc = self
                    .docs
                    .get(id)
                    .filter(|doc| counts_as_topic(&doc.content));
                let term = tantivy::Term::from_field_text(lexical.doc_id_f, id);
                let Some(mut found) = ids.read_postings(&term, IndexRecordOption::Basic)? else {
                    continue;
                };
                while found.doc() != TERMINATED {
                    let at = found.doc();
                    if !segment.is_deleted(at) {
                        numbers[at as usize] = number as u32;
                    }
                    if let Some(doc) = doc.filter(|_| !segment.is_deleted(at)) {
                        let key = conversation_key(doc.group_id.as_deref(), id);
                        let place = *places.entry(key).or_insert_with_key(|key| {
                            map.conversations.push((key.clone(), 0));
                            (map.conversations.len() - 1) as u32
                        });
                        map.conversations[place as usize].1 += lengths.fieldnorm(at);
                        documents[at as usize] = Some(place);
                    }
                    found.advance();
                }
            }
            map.numbers.push(numbers);
            map.places.push(documents);
        }
        Ok(map)
    }

    /// Count the words with these `stems` in every conversation of this index.
    fn count_conversations(
        &self,
        stems: &[String],
        allowed: Option<&HashSet<String>>,
    ) -> tantivy::Result<Vec<(&str, Counts)>> {
        let Some(lexical) = self.lexical.as_ref() else {
            return Ok(Vec::new());
        };
        let map = self.conversation_map(lexical)?;
        let mut counts: Vec<(&str, Counts)> = map
            .conversations
            .iter()
            .map(|(key, words)| {
                let found = Vec::new();
                (key.as_str(), Counts { words: *words, found })
            })
            .collect();
        let searcher = lexical.reader.searcher();
        let documents = map.places.iter().zip(&map.numbers);
        for (segment, (places, numbers)) in searcher.segment_readers().iter().zip(documents) {
            let index = segment.inverted_index(lexical.content_f)?;
            // A document can hold several words of the question. Look it up in
            // `allowed` once.
            let mut checked: Vec<Option<bool>> = vec![None; places.len()];
            for (word, stem) in stems.iter().enumerate() {
                // Stemming can change the last letter: "happy" and "happi".
                let mut start = stem.as_str();
                if stem.is_ascii() && stem.len() > 3 {
                    start = &stem[..stem.len() - 1];
                }
                let mut terms = index.terms().range().ge(start).into_stream()?;
                while terms.advance() {
                    if !terms.key().starts_with(start.as_bytes()) {
                        break;
                    }
                    let same = std::str::from_utf8(terms.key())
                        .is_ok_and(|text| text == stem || porter_stem(text) == *stem);
                    if !same {
                        continue;
                    }
                    let mut found = index
                        .read_postings_from_terminfo(terms.value(), IndexRecordOption::WithFreqs)?;
                    while found.doc() != TERMINATED {
                        let at = found.doc() as usize;
                        if let Some(place) = places[at] {
                            let visible = allowed.is_none_or(|allowed| {
                                *checked[at].get_or_insert_with(|| {
                                    allowed.contains(&self.doc_u32_to_id[numbers[at] as usize])
                                })
                            });
                            if visible {
                                let entry = &mut counts[place as usize].1.found;
                                entry.resize(stems.len(), 0);
                                entry[word] += found.term_freq();
                            }
                        }
                        found.advance();
                    }
                }
            }
        }
        Ok(counts)
    }
}

/// Distinct word stems of a question, without common words.
fn question_stems(index: &LexicalIndex, question: &str) -> tantivy::Result<Vec<String>> {
    let mut stems = Vec::new();
    let mut analyzer = index.index.tokenizer_for_field(index.content_f)?;
    let mut tokens = analyzer.token_stream(question);
    while let Some(token) = tokens.next() {
        let word = token.text.as_str();
        if word.chars().count() < 2 || is_stopword(word, TokenizerMode::Unstemmed) {
            continue;
        }
        let stem = porter_stem(word);
        if !stems.contains(&stem) && stems.len() < MAX_QUESTION_WORDS {
            stems.push(stem);
        }
    }
    Ok(stems)
}

/// BM25 of every conversation that has a word of the question.
fn conversation_scores(
    indexes: &[&MemoryIndex],
    question: &str,
    allowed: Option<&HashSet<String>>,
) -> tantivy::Result<HashMap<String, f32>> {
    use rayon::prelude::*;
    let Some(lexical) = indexes.iter().find_map(|index| index.lexical.as_ref()) else {
        return Ok(HashMap::new());
    };
    let stems = question_stems(lexical, question)?;
    if stems.is_empty() {
        return Ok(HashMap::new());
    }
    let parts = indexes
        .par_iter()
        .map(|index| index.count_conversations(&stems, allowed))
        .collect::<tantivy::Result<Vec<_>>>()?;
    // A conversation can be spread over several segments.
    let mut all: HashMap<&str, Counts> = HashMap::new();
    for (key, part) in parts.into_iter().flatten() {
        let total = all.entry(key).or_insert_with(|| Counts {
            words: 0,
            found: Vec::new(),
        });
        total.words += part.words;
        if !part.found.is_empty() {
            total.found.resize(stems.len(), 0);
            for (sum, count) in total.found.iter_mut().zip(part.found) {
                *sum += count;
            }
        }
    }
    let number = all.len() as f32;
    let average = all.values().map(|c| c.words as f32).sum::<f32>() / number.max(1.0);
    let rarity: Vec<f32> = (0..stems.len())
        .map(|word| {
            let with = all
                .values()
                .filter(|c| c.found.get(word).is_some_and(|count| *count > 0))
                .count() as f32;
            (1.0 + (number - with + 0.5) / (with + 0.5)).ln()
        })
        .collect();
    Ok(all
        .into_iter()
        .filter(|(_, counts)| !counts.found.is_empty())
        .map(|(key, counts)| {
            let norm = K1 * (1.0 - B + B * counts.words as f32 / average.max(1.0));
            let score = counts
                .found
                .iter()
                .zip(&rarity)
                .map(|(count, rarity)| {
                    let count = *count as f32;
                    rarity * count * (K1 + 1.0) / (count + norm)
                })
                .sum();
            (key.to_string(), score)
        })
        .collect())
}

/// Reorder keyword results by their score plus that of the whole conversation.
/// Results of one conversation share a score and keep their order. `allowed`
/// limits which memories count. On any failure the keyword order stands.
pub(crate) fn rank_whole_conversations(
    indexes: &[&MemoryIndex],
    question: &str,
    mut results: Vec<SearchResult>,
    allowed: Option<&HashSet<String>>,
    has_name: impl Fn(&str, &[&str]) -> bool,
) -> Vec<SearchResult> {
    let top = results.iter().map(|r| r.score).fold(0.0f32, f32::max);
    if results.len() < 2 || top <= 0.0 {
        return results;
    }
    let scores = match conversation_scores(indexes, question, allowed) {
        Ok(scores) => scores,
        Err(error) => {
            tracing::warn!("ranking whole conversations failed: {error}");
            return results;
        }
    };
    let keys: Vec<String> = results
        .iter()
        .map(|r| conversation_key(r.group_id.as_deref(), &r.doc_id))
        .collect();
    let best = keys
        .iter()
        .filter_map(|key| scores.get(key))
        .fold(0.0f32, |best, score| best.max(*score));
    if best <= 0.0 {
        return results;
    }
    // Text that holds the exact name asked for must not sink below a
    // conversation that only repeats the words of the name.
    let names = names_in_query(question);
    let mut named: HashSet<(&str, u32)> = HashSet::new();
    if !names.is_empty() {
        for (result, key) in results.iter().zip(&keys) {
            if has_name(&result.doc_id, &names) {
                named.insert((key, result.score.to_bits()));
            }
        }
    }
    let added: Vec<f32> = results
        .iter()
        .zip(&keys)
        .map(|(result, key)| {
            let share = if named.contains(&(key.as_str(), result.score.to_bits())) {
                1.0
            } else {
                scores.get(key).copied().unwrap_or(0.0) / best
            };
            WHOLE_CONVERSATION_WEIGHT * top * share
        })
        .collect();
    for (result, added) in results.iter_mut().zip(added) {
        result.score += added;
    }
    // Stable, so results of one conversation stay in order.
    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    results
}
