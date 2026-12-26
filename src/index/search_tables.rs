//! What a search looks up in one index, packed into one block of bytes.
//!
//! The block is made from the records and is the same in memory and on disk.
//! An index that was just built keeps it in memory. A checkpoint saves it in
//! the session's folder, and the next start maps that file instead of making
//! the block again, so sessions that no longer change take next to no memory.
//!
//! The file name holds a fingerprint of the records and of how this version
//! of Membrick reads them, so a file that no longer fits is never opened. One
//! that is missing or damaged is made again: the records are the truth.
//!
//! ```text
//! MAGIC
//! `SearchTables` buffer, see `schemas/search_tables.fbs`
//! the normalized text of every document
//! footer: buffer length (u64), CRC-32 of everything before it (u32), MAGIC
//! ```

use super::model::DocRecord;
use super::record_details::VERIFIER_OPTIONS;
use crate::interned_text::InternedText;
use crate::mapped_file::MappedFile;
use crate::search_tables as format;
use anyhow::{Context, Result};
use flatbuffers::{FlatBufferBuilder, Vector, WIPOffset};
use roaring::RoaringBitmap;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, OnceLock};

const MAGIC: [u8; 8] = *b"MBTABS01";
const FOOTER_LEN: usize = 8 + 4 + MAGIC.len();
const FILE_PREFIX: &str = "search-";
const FILE_SUFFIX: &str = ".tables";

/// Words with their positions, in the order they were added.
#[derive(Default)]
pub(crate) struct WordList {
    words: Vec<InternedText>,
    positions: HashMap<InternedText, u32>,
}

impl WordList {
    pub(crate) fn add(&mut self, word: impl AsRef<str>) -> u32 {
        let word = word.as_ref();
        if let Some(&position) = self.positions.get(word) {
            return position;
        }
        let word = InternedText::from(word);
        let position = self.words.len() as u32;
        self.words.push(word.clone());
        self.positions.insert(word, position);
        position
    }

    pub(crate) fn add_all(&mut self, words: impl IntoIterator<Item = impl AsRef<str>>) -> Vec<u32> {
        words.into_iter().map(|word| self.add(word)).collect()
    }
}

/// The tables before they are packed. The lists with one entry per document
/// are in document order.
#[derive(Default)]
pub(crate) struct SearchTableParts<'a> {
    pub(crate) texts: Vec<String>,
    pub(crate) words: WordList,
    pub(crate) text_words: Vec<Vec<u32>>,
    pub(crate) entities: Vec<Vec<u32>>,
    pub(crate) topic_words: Vec<Vec<u32>>,
    pub(crate) type_words: Vec<Vec<u32>>,
    pub(crate) has_number: Vec<bool>,
    /// Each word with its position in the lists of postings.
    pub(crate) terms: Option<&'a HashMap<String, u32>>,
    pub(crate) term_postings: Vec<Vec<(u32, f32)>>,
    pub(crate) term_chunk_documents: Vec<Vec<u32>>,
    pub(crate) entity_terms: Option<&'a HashMap<String, u32>>,
    pub(crate) entity_postings: Vec<Vec<(u32, f32)>>,
    pub(crate) labels: HashMap<String, HashMap<String, RoaringBitmap>>,
}

impl SearchTableParts<'_> {
    pub(crate) fn add_label(&mut self, name: &str, value: &str, document: u32) {
        self.labels
            .entry(name.to_string())
            .or_default()
            .entry(value.to_string())
            .or_default()
            .insert(document);
    }
}

/// The length keeps a name and value from being read as another pair.
fn label_key(name: &str, value: &str) -> String {
    format!("{}:{name}{value}", name.len())
}

enum TableBytes {
    Memory(Vec<u8>),
    File(Arc<MappedFile>),
}

impl std::ops::Deref for TableBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::File(file) => file,
        }
    }
}

/// The finished block. It always holds a complete buffer and valid text:
/// `pack` wrote it, or `check` read it before it got here.
pub(crate) struct SearchTables {
    bytes: TableBytes,
    buffer: Range<usize>,
    texts: Range<usize>,
}

/// Collects lists into one, with where each of them ends.
struct Joined<T> {
    ends: Vec<u32>,
    items: Vec<T>,
}

impl<T> Joined<T> {
    fn new(lists: impl IntoIterator<Item = impl IntoIterator<Item = T>>) -> Self {
        let mut joined = Self {
            ends: Vec::new(),
            items: Vec::new(),
        };
        for list in lists {
            joined.items.extend(list);
            joined.ends.push(position(joined.items.len()));
        }
        joined
    }
}

fn position(at: usize) -> u32 {
    u32::try_from(at).expect("one session has fewer than 4 billion entries in a table")
}

fn pack_words<'b>(
    builder: &mut FlatBufferBuilder<'b>,
    words: impl IntoIterator<Item = impl AsRef<str>>,
) -> WIPOffset<format::Words<'b>> {
    let mut text = String::new();
    let mut ends = Vec::new();
    for word in words {
        text.push_str(word.as_ref());
        ends.push(position(text.len()));
    }
    let args = format::WordsArgs {
        text: Some(builder.create_string(&text)),
        ends: Some(builder.create_vector(&ends)),
    };
    format::Words::create(builder, &args)
}

fn pack_document_words<'b>(
    builder: &mut FlatBufferBuilder<'b>,
    documents: Vec<Vec<u32>>,
) -> WIPOffset<format::DocumentWords<'b>> {
    let joined = Joined::new(documents);
    let args = format::DocumentWordsArgs {
        ends: Some(builder.create_vector(&joined.ends)),
        words: Some(builder.create_vector(&joined.items)),
    };
    format::DocumentWords::create(builder, &args)
}

fn sorted_words(words: Option<&HashMap<String, u32>>) -> Vec<(&str, usize)> {
    let mut sorted = words
        .into_iter()
        .flatten()
        .map(|(word, at)| (word.as_str(), *at as usize))
        .collect::<Vec<_>>();
    sorted.sort_unstable();
    sorted
}

fn pack_postings<'b>(
    builder: &mut FlatBufferBuilder<'b>,
    sorted: &[(&str, usize)],
    postings: &[Vec<(u32, f32)>],
) -> WIPOffset<format::WordPostings<'b>> {
    let joined = Joined::new(sorted.iter().map(|(_, at)| {
        postings
            .get(*at)
            .into_iter()
            .flatten()
            .map(|(document, score)| format::Posting::new(*document, *score))
    }));
    let args = format::WordPostingsArgs {
        words: Some(pack_words(builder, sorted.iter().map(|(word, _)| *word))),
        ends: Some(builder.create_vector(&joined.ends)),
        postings: Some(builder.create_vector(&joined.items)),
    };
    format::WordPostings::create(builder, &args)
}

impl SearchTables {
    pub(crate) fn pack(parts: SearchTableParts<'_>) -> Self {
        let mut builder = FlatBufferBuilder::new();
        let mut text_end = 0u64;
        let text_ends = parts
            .texts
            .iter()
            .map(|text| {
                text_end += text.len() as u64;
                text_end
            })
            .collect::<Vec<_>>();
        let terms = sorted_words(parts.terms);
        let chunk_documents = Joined::new(terms.iter().map(|(_, at)| {
            let documents = parts.term_chunk_documents.get(*at);
            documents.into_iter().flatten().copied()
        }));
        let labels = parts
            .labels
            .iter()
            .flat_map(|(name, values)| {
                values
                    .iter()
                    .map(move |(value, documents)| (label_key(name, value), documents))
            })
            .collect::<BTreeMap<_, _>>();
        let label_documents = Joined::new(labels.values().map(|documents| {
            let mut bytes = Vec::with_capacity(documents.serialized_size());
            documents
                .serialize_into(&mut bytes)
                .expect("writing to memory does not fail");
            bytes
        }));
        let args = format::SearchTablesArgs {
            text_ends: Some(builder.create_vector(&text_ends)),
            words: Some(pack_words(&mut builder, &parts.words.words)),
            text_words: Some(pack_document_words(&mut builder, parts.text_words)),
            entities: Some(pack_document_words(&mut builder, parts.entities)),
            topic_words: Some(pack_document_words(&mut builder, parts.topic_words)),
            type_words: Some(pack_document_words(&mut builder, parts.type_words)),
            has_number: Some(builder.create_vector(&parts.has_number)),
            term_postings: Some(pack_postings(&mut builder, &terms, &parts.term_postings)),
            entity_postings: Some(pack_postings(
                &mut builder,
                &sorted_words(parts.entity_terms),
                &parts.entity_postings,
            )),
            term_chunk_ends: Some(builder.create_vector(&chunk_documents.ends)),
            term_chunk_documents: Some(builder.create_vector(&chunk_documents.items)),
            labels: Some(pack_words(&mut builder, labels.keys())),
            label_ends: Some(builder.create_vector(&label_documents.ends)),
            label_documents: Some(builder.create_vector(&label_documents.items)),
        };
        let tables = format::SearchTables::create(&mut builder, &args);
        builder.finish_minimal(tables);

        let buffer = builder.finished_data();
        let texts_len = parts.texts.iter().map(String::len).sum::<usize>();
        let mut bytes =
            Vec::with_capacity(MAGIC.len() + buffer.len() + texts_len + FOOTER_LEN);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(buffer);
        let buffer = MAGIC.len()..bytes.len();
        for text in &parts.texts {
            bytes.extend_from_slice(text.as_bytes());
        }
        let texts = buffer.end..bytes.len();
        bytes.extend_from_slice(&(buffer.len() as u64).to_le_bytes());
        let checksum = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes.extend_from_slice(&MAGIC);
        Self {
            bytes: TableBytes::Memory(bytes),
            buffer,
            texts,
        }
    }

    /// Check a saved file and return where its buffer and its text are.
    fn check(bytes: &[u8]) -> Result<(Range<usize>, Range<usize>)> {
        anyhow::ensure!(
            bytes.len() >= MAGIC.len() + FOOTER_LEN
                && bytes.starts_with(&MAGIC)
                && bytes.ends_with(&MAGIC),
            "not a complete file"
        );
        let footer = bytes.len() - FOOTER_LEN;
        let checksum = crc32fast::hash(&bytes[..footer + 8]);
        anyhow::ensure!(
            checksum.to_le_bytes() == bytes[footer + 8..footer + 12],
            "its checksum does not match"
        );
        let buffer_len = u64::from_le_bytes(bytes[footer..footer + 8].try_into()?);
        let buffer_end = MAGIC
            .len()
            .checked_add(usize::try_from(buffer_len)?)
            .filter(|end| *end <= footer)
            .context("its buffer is outside the file")?;
        let buffer = MAGIC.len()..buffer_end;
        let texts = buffer_end..footer;
        flatbuffers::root_with_opts::<format::SearchTables>(
            &VERIFIER_OPTIONS,
            &bytes[buffer.clone()],
        )?;
        std::str::from_utf8(&bytes[texts.clone()])?;
        Ok((buffer, texts))
    }

    /// The tables saved in `dir` for these records, if they are there.
    pub(crate) fn open(dir: &Path, fingerprint: &str) -> Option<Self> {
        let path = dir.join(file_name(fingerprint));
        let opened = fs::File::open(&path)
            .and_then(|file| MappedFile::map(&file))
            .map_err(anyhow::Error::from)
            .and_then(|file| Self::check(&file).map(|parts| (file, parts)));
        match opened {
            Ok((file, (buffer, texts))) => Some(Self {
                bytes: TableBytes::File(file),
                buffer,
                texts,
            }),
            Err(error) => {
                tracing::debug!(
                    file = %path.display(),
                    "making the search tables of a session again: {error:#}"
                );
                None
            }
        }
    }

    /// Save the tables in `dir` and delete the ones they replace.
    ///
    /// The file is not forced to disk: a start checks it, and one that a power
    /// cut left incomplete only has to be made again.
    pub(crate) fn save(&self, dir: &Path, fingerprint: &str) -> Result<()> {
        let name = file_name(fingerprint);
        // Not a `.tables` name until it is whole.
        let draft = dir.join(format!("{name}.{}.tmp", std::process::id()));
        fs::write(&draft, &*self.bytes)
            .and_then(|()| fs::rename(&draft, dir.join(&name)))
            .inspect_err(|_| {
                let _ = fs::remove_file(&draft);
            })
            .with_context(|| format!("could not save {name} in {}", dir.display()))?;
        for entry in fs::read_dir(dir)?.flatten() {
            let other = entry.file_name();
            let is_older = other.to_str().is_some_and(|other| {
                other != name
                    && other.starts_with(FILE_PREFIX)
                    && (other.ends_with(FILE_SUFFIX) || other.ends_with(".tmp"))
            });
            if is_older {
                // Windows keeps a file that is still mapped. The next save
                // tries again.
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.bytes, TableBytes::File(_))
    }

    fn tables(&self) -> format::SearchTables<'_> {
        // SAFETY: see the type; the buffer was written or checked by us.
        unsafe {
            flatbuffers::root_unchecked::<format::SearchTables>(&self.bytes[self.buffer.clone()])
        }
    }

    pub(crate) fn text(&self, document: usize) -> Option<&str> {
        let ends = self.tables().text_ends();
        if document >= ends.len() {
            return None;
        }
        let start = document.checked_sub(1).map_or(0, |before| ends.get(before));
        // SAFETY: see the type; the texts are whole `String`s in a row.
        let texts = unsafe { std::str::from_utf8_unchecked(&self.bytes[self.texts.clone()]) };
        texts.get(start as usize..ends.get(document) as usize)
    }

    pub(crate) fn text_words(&self, document: usize) -> Option<DocumentWords<'_>> {
        let tables = self.tables();
        DocumentWords::of(tables.words(), tables.text_words(), document)
    }

    pub(crate) fn entities(&self, document: usize) -> Option<DocumentWords<'_>> {
        let tables = self.tables();
        DocumentWords::of(tables.words(), tables.entities(), document)
    }

    pub(crate) fn topic_words(&self, document: usize) -> Option<DocumentWords<'_>> {
        let tables = self.tables();
        DocumentWords::of(tables.words(), tables.topic_words(), document)
    }

    pub(crate) fn type_words(&self, document: usize) -> Option<DocumentWords<'_>> {
        let tables = self.tables();
        DocumentWords::of(tables.words(), tables.type_words(), document)
    }

    pub(crate) fn has_number(&self, document: usize) -> Option<bool> {
        let documents = self.tables().has_number();
        (document < documents.len()).then(|| documents.get(document))
    }

    pub(crate) fn terms(&self) -> SortedWords<'_> {
        SortedWords(self.tables().term_postings().words())
    }

    pub(crate) fn entity_terms(&self) -> SortedWords<'_> {
        SortedWords(self.tables().entity_postings().words())
    }

    /// The best documents for a word of `terms`, with their scores.
    pub(crate) fn term_postings(&self, term: u32) -> impl Iterator<Item = (u32, f32)> + '_ {
        postings(self.tables().term_postings(), term)
    }

    /// The best documents for a word of `entity_terms`, with their scores.
    pub(crate) fn entity_postings(&self, term: u32) -> impl Iterator<Item = (u32, f32)> + '_ {
        postings(self.tables().entity_postings(), term)
    }

    /// The documents of the chunks that hold a word of `terms`, best chunk
    /// first. A document is listed once for every such chunk.
    pub(crate) fn term_chunk_documents(
        &self,
        term: u32,
    ) -> impl ExactSizeIterator<Item = u32> + '_ {
        let tables = self.tables();
        let documents = tables.term_chunk_documents();
        part(tables.term_chunk_ends(), term as usize).map(move |at| documents.get(at))
    }

    pub(crate) fn labelled(&self, name: &str, value: &str) -> Option<RoaringBitmap> {
        let tables = self.tables();
        let label = SortedWords(tables.labels()).find(&label_key(name, value))?;
        let bytes = &tables.label_documents().bytes()[part(tables.label_ends(), label as usize)];
        Some(RoaringBitmap::deserialize_from(bytes).expect("a bitmap that Membrick wrote"))
    }
}

/// Where part `at` is, given where every part ends.
fn part(ends: Vector<'_, u32>, at: usize) -> Range<usize> {
    let start = at.checked_sub(1).map_or(0, |before| ends.get(before));
    start as usize..ends.get(at) as usize
}

fn postings<'a>(
    table: format::WordPostings<'a>,
    word: u32,
) -> impl Iterator<Item = (u32, f32)> + 'a {
    let postings = table.postings();
    part(table.ends(), word as usize).map(move |at| {
        let posting = postings.get(at);
        (posting.document(), posting.score())
    })
}

/// The words of one document in one of the tables.
#[derive(Clone)]
pub(crate) struct DocumentWords<'a> {
    text: &'a str,
    ends: Vector<'a, u32>,
    listed: Vector<'a, u32>,
    range: Range<usize>,
}

impl<'a> DocumentWords<'a> {
    fn of(
        words: format::Words<'a>,
        table: format::DocumentWords<'a>,
        document: usize,
    ) -> Option<Self> {
        (document < table.ends().len()).then(|| Self {
            text: words.text(),
            ends: words.ends(),
            listed: table.words(),
            range: part(table.ends(), document),
        })
    }
}

impl<'a> Iterator for DocumentWords<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let word = self.listed.get(self.range.next()?);
        Some(&self.text[part(self.ends, word as usize)])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}

impl ExactSizeIterator for DocumentWords<'_> {}

/// Words in sorted order.
#[derive(Clone, Copy)]
pub(crate) struct SortedWords<'a>(format::Words<'a>);

impl<'a> SortedWords<'a> {
    fn word(self, at: usize) -> &'a str {
        &self.0.text()[part(self.0.ends(), at)]
    }

    /// Position of the first word that is not before `key`.
    fn lower_bound(self, key: &str) -> usize {
        let (mut low, mut high) = (0, self.0.ends().len());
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

    pub(crate) fn find(self, key: &str) -> Option<u32> {
        let at = self.lower_bound(key);
        (at < self.0.ends().len() && self.word(at) == key).then_some(at as u32)
    }

    /// Up to `limit` words that start with `prefix`, shortest first and
    /// alphabetical within a length.
    pub(crate) fn starting_with(self, prefix: &str, limit: usize) -> Vec<u32> {
        let mut matches = (self.lower_bound(prefix)..self.0.ends().len())
            .map(|at| (self.word(at), at as u32))
            .take_while(|(word, _)| word.starts_with(prefix))
            .map(|(word, at)| (word.chars().count(), at))
            .collect::<Vec<_>>();
        // Positions are already alphabetical.
        matches.sort_unstable();
        matches.truncate(limit);
        matches.into_iter().map(|(_, at)| at).collect()
    }
}

fn file_name(fingerprint: &str) -> String {
    format!("{FILE_PREFIX}{fingerprint}{FILE_SUFFIX}")
}

/// Identifies the tables of these records: everything they are made from, and
/// how this version makes them. `version` is the latter, see
/// `MemoryIndex::search_tables_version`.
pub(crate) fn tables_fingerprint<'a>(
    records: impl IntoIterator<Item = &'a DocRecord>,
    version: &str,
) -> String {
    let mut hasher = Sha256::new();
    let mut add = |part: &[u8]| {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    };
    add(version.as_bytes());
    for record in records {
        add(record.doc_id.as_bytes());
        add(record.content.as_bytes());
        add(record.stored.bytes());
        for optional in [
            &record.probable_topic,
            &record.doc_type_guess,
            &record.group_id,
        ] {
            add(&[u8::from(optional.is_some())]);
            add(optional.as_deref().unwrap_or_default().as_bytes());
        }
        add(&(record.headings.len() as u64).to_le_bytes());
        for heading in &record.headings {
            add(heading.as_bytes());
        }
        let mut labels = record.filters.iter().collect::<Vec<_>>();
        labels.sort_unstable();
        add(&(labels.len() as u64).to_le_bytes());
        for (name, value) in labels {
            add(name.as_bytes());
            add(value.as_bytes());
        }
    }
    let mut fingerprint = format!("{:x}", hasher.finalize());
    // Half of it is plenty, and paths stay short enough for Windows.
    fingerprint.truncate(32);
    fingerprint
}

/// Hashes the tables of a sample, so a change in how text is read or packed
/// gives another version without anyone having to remember to raise a number.
pub(crate) fn tables_version(sample: impl FnOnce() -> SearchTables) -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| format!("{:x}", Sha256::digest(&*sample().bytes)))
}
