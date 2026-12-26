//! Builds `data/lexical/word_relations.bin` from the WordNet and ConceptNet
//! subsets. Only tests use this: Membrick ships the finished file.

use crate::query_expansion::normalize_for_index;
use crate::word_relations::{WordRelations, WordRelationsArgs};
use flatbuffers::FlatBufferBuilder;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

const CONCEPTNET_MIN_CONFIDENCE: f32 = 0.82;

#[derive(Deserialize)]
struct Entry {
    term: String,
    related: Vec<Related>,
}

#[derive(Deserialize)]
struct Related {
    term: String,
    relation: String,
    confidence: f32,
}

#[derive(Default)]
struct Builder {
    ids: HashMap<String, u32>,
    text: String,
    word_ends: Vec<u32>,
    /// By word id: related words with their confidence.
    related: Vec<Vec<(u32, f32)>>,
}

impl Builder {
    fn id(&mut self, word: String) -> u32 {
        if let Some(id) = self.ids.get(&word) {
            return *id;
        }
        let id = self.word_ends.len() as u32;
        self.text.push_str(&word);
        self.word_ends.push(self.text.len() as u32);
        self.related.push(Vec::new());
        self.ids.insert(word, id);
        id
    }

    fn add(&mut self, key: &str, rel: &Related) {
        let related_key = normalize_for_index(&rel.term);
        if related_key.is_empty() {
            return;
        }
        let key_id = self.id(key.to_string());
        let related_id = self.id(related_key);
        self.related[key_id as usize].push((related_id, rel.confidence));
        if related_id != key_id && matches!(rel.relation.as_str(), "Synonym" | "SimilarTo") {
            // Searches look for normalized words, and the stemmer can shorten
            // a word again that it has shortened before.
            let back = self.id(normalize_for_index(key));
            self.related[related_id as usize].push((back, rel.confidence));
        }
    }

    fn finish(self) -> Vec<u8> {
        let mut words = self.ids.into_iter().collect::<Vec<_>>();
        words.sort_unstable();
        let mut lists = self.related;
        let (mut keys, mut related_ends, mut related) = (Vec::new(), Vec::new(), Vec::new());
        for (_, id) in words {
            let mut list = std::mem::take(&mut lists[id as usize]);
            if list.is_empty() {
                continue;
            }
            list.sort_by(|a, b| b.1.total_cmp(&a.1));
            // A word that comes up again never adds anything to a query.
            let mut seen = HashSet::new();
            related.extend(
                list.into_iter()
                    .map(|(word, _)| word)
                    .filter(|word| seen.insert(*word)),
            );
            keys.push(id);
            related_ends.push(related.len() as u32);
        }
        let mut buffer = FlatBufferBuilder::new();
        let args = WordRelationsArgs {
            text: Some(buffer.create_string(&self.text)),
            word_ends: Some(buffer.create_vector(&self.word_ends)),
            keys: Some(buffer.create_vector(&keys)),
            related_ends: Some(buffer.create_vector(&related_ends)),
            related: Some(buffer.create_vector(&related)),
        };
        let root = WordRelations::create(&mut buffer, &args);
        buffer.finish(root, None);
        buffer.finished_data().to_vec()
    }
}

fn data_file(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("data/lexical")
        .join(name)
}

fn entries(name: &str) -> Vec<Entry> {
    let file = std::fs::File::open(data_file(name)).unwrap();
    let mut json = Vec::new();
    let mut decoder = libflate::gzip::Decoder::new(file).unwrap();
    std::io::Read::read_to_end(&mut decoder, &mut json).unwrap();
    serde_json::from_slice(&json).unwrap()
}

fn build() -> Vec<u8> {
    let mut builder = Builder::default();
    for (file, related_to) in [
        ("wordnet_subset.json.gz", false),
        ("conceptnet_subset.json.gz", true),
    ] {
        for entry in entries(file) {
            let key = normalize_for_index(&entry.term);
            if key.is_empty() {
                continue;
            }
            for rel in &entry.related {
                let used = match rel.relation.as_str() {
                    "Synonym" | "SimilarTo" => true,
                    "RelatedTo" => related_to && rel.confidence >= CONCEPTNET_MIN_CONFIDENCE,
                    _ => false,
                };
                if used {
                    builder.add(&key, rel);
                }
            }
        }
    }
    builder.finish()
}

/// Run this after changing the word lists or how words are normalized.
#[test]
#[ignore = "writes data/lexical/word_relations.bin"]
fn write_word_relations() {
    std::fs::write(data_file("word_relations.bin"), build()).unwrap();
}

#[test]
fn shipped_word_relations_match_their_sources() {
    let shipped = std::fs::read(data_file("word_relations.bin")).unwrap();
    assert!(
        shipped == build(),
        "run: cargo test --lib write_word_relations -- --ignored"
    );
}
