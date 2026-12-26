use super::helpers::*;
use super::model::*;
use super::search_tables::{SearchTableParts, SearchTables};

use crate::query_expansion::normalize_for_index;
use std::sync::Arc;

#[test]
fn text_overlap_prefers_matching_candidate() {
    let query = tokenize_query_terms(&normalize_for_index("What degree did I graduate with?"));
    let good = tokenize_query_terms(&normalize_for_index(
        "I graduated with a computer science degree.",
    ));
    let bad = tokenize_query_terms(&normalize_for_index("I cooked pasta and watched a movie."));

    assert!(token_overlap_ratio(&query, &good) > token_overlap_ratio(&query, &bad));
    assert!(ngram_overlap_ratio(&query, &good, 2) > ngram_overlap_ratio(&query, &bad, 2));
    assert!(lcs_ratio(&query, &good) > lcs_ratio(&query, &bad));
}

#[test]
fn term_chunk_documents_list_what_term_to_docs_lists() {
    let records = (0..6)
        .map(|i| {
            let mut record = lexical_test_doc(&format!("doc-{i}"), "Alpha gateway notes");
            record.edit_details(|details| {
                let chunk = &mut details.section_chunks[0];
                // A word counts more in a chunk's terms than in its heading.
                chunk.heading = if i % 2 == 0 { "Gateway" } else { "Notes" }.into();
                chunk.important_terms = vec!["alpha".into()];
                if i % 3 == 0 {
                    chunk.important_terms.push("gateway".into());
                }
            });
            record
        })
        .collect::<Vec<_>>();
    let index = MemoryIndex::from_records(records);
    assert!(!index.term_to_docs.is_empty());
    for (term, expected) in &index.term_to_docs {
        let term_u32 = index.tables.terms().find(term).unwrap();
        let documents = index
            .tables
            .term_chunk_documents(term_u32)
            .map(|document| index.doc_u32_to_id[document as usize].as_str())
            .collect::<Vec<_>>();
        let expected = expected
            .iter()
            .map(|posting| posting.doc_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(documents, expected, "{term}");
    }
}

#[test]
fn persistent_memory_index_build_waits_for_shared_tantivy_guard() {
    use crate::index::write_lock::PersistentIndexWriteLock;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "membrick-index-build-lock-{}-{suffix}",
        std::process::id()
    ));
    let lexical_dir = root.join("lexical");
    let held = PersistentIndexWriteLock::acquire(&lexical_dir).unwrap();

    let (send, receive) = mpsc::channel();
    let builder_dir = lexical_dir.clone();
    let builder = std::thread::spawn(move || {
        let index = MemoryIndex::from_records_with_lexical_dir(
            Vec::new(),
            Some(&builder_dir),
            false,
            false,
            false,
        );
        send.send(index.lexical.is_some()).unwrap();
    });

    assert!(receive.recv_timeout(Duration::from_millis(150)).is_err());
    drop(held);
    assert!(receive
        .recv_timeout(Duration::from_secs(2))
        .expect("index build should proceed after the shared guard is released"));
    builder.join().unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn lexical_test_doc(doc_id: &str, content: &str) -> DocRecord {
    crate::pipeline::PersistedDocRecord {
        doc_id: doc_id.to_string(),
        source: format!("source://{doc_id}"),
        content: content.into(),
        timestamp: None,
        doc_length: content.split_whitespace().count(),
        author_agent: None,
        group_id: None,
        filters: std::collections::BTreeMap::new(),
        probable_topic: None,
        doc_type_guess: None,
        headings: Vec::new(),
        doc_links: Vec::new(),
        temporal_terms: Vec::new(),
        key_entities: Vec::new(),
        important_terms: Vec::new(),
        key_phrases: Vec::new(),
        key_phrase_extraction_hash: String::new(),
        section_chunks: vec![SectionChunk {
            chunk_id: format!("{doc_id}::0"),
            heading: String::new(),
            content: content.into(),
            start_line: 1,
            end_line: 1,
            timestamp: None,
            key_entities: Vec::new(),
            important_terms: Vec::new(),
        }],
        embedding: None,
        top_claims: Vec::new(),
        provenance: Provenance {
            source: format!("source://{doc_id}"),
            timestamp: None,
            ner_provider: "heuristic".to_string(),
            term_ranker: "yake".to_string(),
            index_version: "v1".to_string(),
        },
        content_hash: String::new(),
        semantic_tags: Vec::new(),
    }
    .into()
}

/// Everything a search can read from the tables, as text to compare.
fn tables_as_text(index: &MemoryIndex) -> String {
    let tables = &index.tables;
    let mut out = String::new();
    for document in 0..index.doc_u32_to_id.len() + 1 {
        let words = [
            tables.text_words(document),
            tables.entities(document),
            tables.topic_words(document),
            tables.type_words(document),
        ]
        .map(|words| words.map(|words| words.collect::<Vec<_>>()));
        out += &format!(
            "{document} {:?} {:?} {words:?}\n",
            tables.text(document),
            tables.has_number(document),
        );
    }
    for term in ["alpha", "gateway", "notes"] {
        let at = tables.terms().find(term).unwrap();
        out += &format!(
            "{term} {:?} {:?}\n",
            tables.term_postings(at).collect::<Vec<_>>(),
            tables.term_chunk_documents(at).collect::<Vec<_>>(),
        );
    }
    let entity = tables.entity_terms().find(&normalize_for_index("Acme")).unwrap();
    out += &format!("{:?}\n", tables.entity_postings(entity).collect::<Vec<_>>());
    for value in ["ana", "ben", "nobody"] {
        out += &format!("{value} {:?}\n", tables.labelled("user", value));
    }
    out + &format!("{:?}", tables.labelled("group_id", "s1"))
}

fn table_test_records(count: usize) -> Vec<Arc<DocRecord>> {
    (0..count)
        .map(|i| {
            let mut record: crate::pipeline::PersistedDocRecord =
                lexical_test_doc(&format!("doc-{i}"), &format!("Alpha gateway notes {i}")).into();
            record.probable_topic = (i % 2 == 0).then(|| "Release planning".to_string());
            record.doc_type_guess = Some("meeting".to_string());
            record.group_id = Some("s1".to_string());
            let user = if i % 3 == 0 { "ana" } else { "ben" };
            record.filters = [("user".to_string(), user.to_string())].into();
            record.section_chunks[0].heading = "Notes".to_string();
            record.section_chunks[0].important_terms = vec!["alpha".into(), "gateway".into()];
            record.section_chunks[0].key_entities = vec!["Acme".into()];
            Arc::new(record.into())
        })
        .collect()
}

fn saved_tables(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name.starts_with("search-")
        })
        .collect::<Vec<_>>();
    found.sort();
    found
}

#[test]
fn a_start_reads_saved_search_tables_and_repairs_them() {
    let root = std::env::temp_dir().join(format!(
        "membrick-search-tables-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("segment");
    let answers = |index: &MemoryIndex| {
        serde_json::to_string(&index.query("alpha gateway notes at Acme", 5)).unwrap()
    };
    let records = table_test_records(7);
    let in_memory = MemoryIndex::from_shared_records_with_lexical_dir(
        records.clone(),
        None,
        false,
        false,
        false,
    );
    let expected = tables_as_text(&in_memory);
    assert!(expected.contains("ana Some(RoaringBitmap<[0, 3, 6]>)"), "{expected}");
    assert!(expected.contains("nobody None"), "{expected}");

    // The first start makes the file and already reads from it.
    let first = MemoryIndex::for_saved_segment(records.clone(), &dir);
    let file = saved_tables(&dir);
    assert_eq!(file.len(), 1);
    assert!(first.tables.is_mapped());
    assert_eq!(tables_as_text(&first), expected);
    let expected_answers = answers(&first);

    // The next one uses it as it is.
    let written = std::fs::metadata(&file[0]).unwrap().modified().unwrap();
    let second = MemoryIndex::for_saved_segment(records.clone(), &dir);
    assert!(second.tables.is_mapped());
    assert_eq!(tables_as_text(&second), expected);
    assert_eq!(answers(&second), expected_answers);
    assert_eq!(std::fs::metadata(&file[0]).unwrap().modified().unwrap(), written);
    drop((first, second));

    // A damaged or cut file is made again.
    let whole = std::fs::read(&file[0]).unwrap();
    let mut damaged = whole.clone();
    damaged[whole.len() / 2] ^= 1;
    for bad in [&damaged[..], &whole[..whole.len() - 9], &[]] {
        std::fs::write(&file[0], bad).unwrap();
        let repaired = MemoryIndex::for_saved_segment(records.clone(), &dir);
        assert_eq!(tables_as_text(&repaired), expected);
        assert_eq!(std::fs::read(&file[0]).unwrap(), whole);
    }

    // Other records get another file, and the old one goes.
    let more = MemoryIndex::for_saved_segment(table_test_records(8), &dir);
    assert_eq!(more.tables.labelled("user", "ben").unwrap().len(), 5);
    let replaced = saved_tables(&dir);
    assert_eq!(replaced.len(), 1);
    assert_ne!(replaced, file);
    drop(more);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn search_tables_fit_only_the_records_they_were_made_from() {
    let fingerprint = |change: &dyn Fn(&mut crate::pipeline::PersistedDocRecord)| {
        let root = std::env::temp_dir().join(format!(
            "membrick-tables-fit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut record: crate::pipeline::PersistedDocRecord =
            Arc::unwrap_or_clone(table_test_records(1).remove(0)).into();
        change(&mut record);
        MemoryIndex::for_saved_segment(vec![Arc::new(record.into())], &root);
        let name = saved_tables(&root).remove(0).file_name().unwrap().to_owned();
        let _ = std::fs::remove_dir_all(&root);
        name
    };
    let original = fingerprint(&|_| {});
    assert_eq!(fingerprint(&|_| {}), original);
    let changes: [&dyn Fn(&mut crate::pipeline::PersistedDocRecord); 9] = [
        &|record| record.doc_id = "other".into(),
        &|record| record.content = "Alpha gateway notes 1".into(),
        &|record| record.headings.push("More".into()),
        &|record| record.probable_topic = None,
        &|record| record.doc_type_guess = Some("report".into()),
        &|record| record.group_id = Some("s2".into()),
        &|record| record.filters = [("user".to_string(), "ben".to_string())].into(),
        &|record| record.section_chunks[0].heading = "Other".into(),
        &|record| record.temporal_terms.push("friday".into()),
    ];
    for (number, change) in changes.into_iter().enumerate() {
        assert_ne!(fingerprint(change), original, "change {number}");
    }
}

#[test]
fn packed_words_are_found_and_completed_shortest_first() {
    let words = [
        "deployment",
        "deploys",
        "deployed",
        "deployer",
        "deploying",
        "deploy-key",
        // Length counts characters, not bytes.
        "caf\u{e9}s",
        "cafeine",
        "a",
        "\u{6771}\u{4eac}",
    ];
    let lexicon = words
        .iter()
        .enumerate()
        .map(|(id, word)| (word.to_string(), id as u32))
        .collect();
    // Each word is posted under its own number, so the numbers tell them apart.
    let tables = SearchTables::pack(SearchTableParts {
        terms: Some(&lexicon),
        term_postings: (0..words.len() as u32).map(|id| vec![(id, 0.5)]).collect(),
        ..Default::default()
    });
    let numbers = |found: Vec<u32>| {
        found
            .into_iter()
            .flat_map(|at| tables.term_postings(at).map(|(id, _)| id))
            .collect::<Vec<_>>()
    };
    let sorted = tables.terms();
    for (id, word) in words.iter().enumerate() {
        assert_eq!(numbers(sorted.find(word).into_iter().collect()), [id as u32], "{word}");
    }
    for missing in ["", "deploy", "deploysz", "zzz"] {
        assert_eq!(sorted.find(missing), None, "{missing}");
    }
    assert_eq!(numbers(sorted.starting_with("deploy", 1)), [1]);
    assert_eq!(numbers(sorted.starting_with("deploy", 3)), [1, 2, 3]);
    assert_eq!(numbers(sorted.starting_with("deploy", 10)), [1, 2, 3, 4, 5, 0]);
    assert_eq!(numbers(sorted.starting_with("caf", 10)), [6, 7]);
    assert_eq!(numbers(sorted.starting_with("\u{6771}", 1)), [9]);
    assert!(sorted.starting_with("missing", 1).is_empty());
    let empty = SearchTables::pack(SearchTableParts::default());
    assert!(empty.terms().starting_with("a", 1).is_empty());
    assert!(empty.text(0).is_none() && empty.labelled("a", "b").is_none());
}

#[test]
fn doc_bitmap_for_ids_matches_for_small_and_large_id_sets() {
    let index = MemoryIndex::from_records(vec![
        lexical_test_doc("doc-a", "alpha"),
        lexical_test_doc("doc-b", "beta"),
        lexical_test_doc("doc-c", "gamma"),
    ]);
    let resolve = |ids: &std::collections::HashSet<String>| {
        let mut docs = index
            .doc_bitmap_for_ids(ids)
            .iter()
            .map(|doc_u32| index.doc_u32_to_id[doc_u32 as usize].clone())
            .collect::<Vec<_>>();
        docs.sort();
        docs
    };

    let mut ids = ["doc-a", "doc-c", "elsewhere"]
        .map(str::to_string)
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(resolve(&ids), ["doc-a", "doc-c"]);

    // More ids than documents: the index side is walked instead.
    ids.extend((0..50).map(|n| format!("other-{n}")));
    assert_eq!(resolve(&ids), ["doc-a", "doc-c"]);
    assert!(resolve(&std::collections::HashSet::new()).is_empty());
}

#[test]
fn reopened_lexical_folder_serves_stored_contents_with_a_manual_reader() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "membrick-lexical-rebuild-{}-{suffix}",
        std::process::id()
    ));
    let lexical_dir = root.join("lexical");

    let first = MemoryIndex::from_records_with_lexical_dir(
        vec![lexical_test_doc("doc-a", "pineapple harvest schedule")],
        Some(&lexical_dir),
        false,
        false,
        false,
    );
    let first_hits = first.lexical_bm25("pineapple", 5, None).unwrap();
    assert_eq!(first_hits.len(), 1);
    assert!(first_hits.contains_key("doc-a"));

    // A built folder is reused as is and never written again, so a reopened
    // index serves the stored contents and a held reader has nothing to follow.
    let reopened = MemoryIndex::from_records_with_lexical_dir(
        vec![lexical_test_doc("doc-a", "pineapple harvest schedule")],
        Some(&lexical_dir),
        false,
        false,
        false,
    );
    let reopened_hits = reopened.lexical_bm25("pineapple", 5, None).unwrap();
    assert_eq!(reopened_hits.len(), 1);
    assert!(reopened_hits.contains_key("doc-a"));

    // Different contents live in a different folder and answer on their own.
    let other = MemoryIndex::from_records_with_lexical_dir(
        vec![
            lexical_test_doc("doc-a", "pineapple harvest schedule"),
            lexical_test_doc("doc-b", "pineapple canning notes"),
        ],
        Some(&root.join("lexical-other")),
        false,
        false,
        false,
    );
    assert_eq!(other.lexical_bm25("pineapple", 5, None).unwrap().len(), 2);
    assert_eq!(first.lexical_bm25("pineapple", 5, None).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn extracted_terms_and_names_do_not_count_as_text_but_still_find_the_record() {
    let mut labelled = lexical_test_doc("labelled", "notes about the harvest");
    let term = crate::tier1::RankedTerm {
        term: "pineapple".into(),
        score: 1.0,
        source: "test".into(),
    };
    let entity = crate::tier1::Tier1Entity {
        text: "pineapple".into(),
        label: "KEY".into(),
        start: 0,
        end: 9,
        score: Some(1.0),
        source: "test".into(),
    };
    labelled.edit_details(|details| {
        details.important_terms = vec![term];
        details.key_entities = vec![entity];
        details.section_chunks[0].important_terms = vec!["pineapple".into()];
        details.section_chunks[0].key_entities = vec!["pineapple".into()];
    });
    let index = MemoryIndex::from_records(vec![
        labelled,
        lexical_test_doc("written", "pineapple canning notes"),
    ]);

    let text_hits = index.lexical_bm25("pineapple", 5, None).unwrap();
    assert_eq!(text_hits.keys().collect::<Vec<_>>(), ["written"]);
    let found = index.query("pineapple", 5);
    assert!(found.iter().any(|result| result.doc_id == "labelled"));
}

#[test]
fn only_words_written_like_code_count_as_code_names() {
    for name in [
        "run_search",
        "`run_search`",
        "_private_name",
        "Store::open",
        "query.rs",
        "(src/index/query.rs),",
        "Memory.init",
    ] {
        assert!(super::build::looks_like_code_name(name), "{name}");
    }
    for word in [
        "search",
        "opt-in",
        "non-empty",
        "and/or",
        "e.g.",
        "(i.e.",
        "0.12.0",
        "78.5%",
        "done.",
        "_",
        "...",
        "",
    ] {
        assert!(!super::build::looks_like_code_name(word), "{word}");
    }
}

/// The scattered text repeats both words of the name, but never as the name.
#[test]
fn a_text_with_the_exact_name_outranks_one_with_only_its_words() {
    let index = MemoryIndex::from_records(vec![
        lexical_test_doc(
            "scattered",
            "run the search, then run another search, and search the last run again",
        ),
        lexical_test_doc(
            "named",
            "the change moved the retry loop out of run_search and into the caller",
        ),
    ]);

    for query in ["run_search", "why does run_search fail", "`run_search`?"] {
        let hits = index.lexical_bm25(query, 5, None).unwrap();
        assert!(hits["named"] > hits["scattered"], "{query}: {hits:?}");
    }
    let hits = index.lexical_bm25("run search", 5, None).unwrap();
    assert!(hits["scattered"] > hits["named"], "{hits:?}");
}

/// The tool output repeats the words of the question; the reply answers it.
#[test]
fn an_agents_reply_outranks_tool_output_unless_it_has_the_name_asked_for() {
    let session_doc = |doc_id: &str, source: &str, content: &str| {
        let mut doc = lexical_test_doc(doc_id, content);
        doc.source = format!("{source}://project/{doc_id}/outcome");
        doc
    };
    let results = |source: &str, query: &str| {
        let index = MemoryIndex::from_records(vec![
            session_doc(
                "output",
                source,
                "Message 1 [response_item]:\n[tool result] retry loop caller retry_limit",
            ),
            session_doc(
                "reply",
                source,
                "Message 1 [assistant]:\nThe retry loop moved into the caller for safety",
            ),
        ]);
        index
            .query(query, 5)
            .into_iter()
            .map(|result| result.doc_id)
            .collect::<Vec<_>>()
    };

    assert_eq!(results("codex", "retry loop caller"), ["reply", "output"]);
    assert_eq!(
        results("claude-code", "retry loop caller"),
        ["reply", "output"]
    );
    // Same texts from a source whose format is unknown keep their order.
    assert_eq!(results("notes", "retry loop caller"), ["output", "reply"]);
    assert_eq!(
        results("codex", "retry loop retry_limit")[0],
        "output",
        "the output has the exact name"
    );
}

/// The cap keeps the same documents however the index numbered them.
#[test]
fn documents_kept_below_the_posting_cap_do_not_depend_on_index_order() {
    let kept = |doc_ids: Vec<String>| {
        let chunks = (0..doc_ids.len() as u32)
            .map(|doc_u32| super::model::ChunkMeta {
                doc_u32,
                chunk_id: format!("chunk-{doc_u32}"),
                start_line: 1,
                end_line: 1,
            })
            .collect::<Vec<_>>();
        let postings = vec![(0..doc_ids.len() as u32).map(|id| (id, 0.8)).collect()];
        super::helpers::derive_doc_postings(&postings, &chunks, &doc_ids, 3)[0]
            .iter()
            .map(|(doc_u32, _)| doc_ids[*doc_u32 as usize].clone())
            .collect::<Vec<_>>()
    };
    let ids = (0..50).map(|id| format!("doc-{id:02}")).collect::<Vec<_>>();
    let reversed = ids.iter().rev().cloned().collect::<Vec<_>>();
    assert_eq!(kept(ids), ["doc-00", "doc-01", "doc-02"]);
    assert_eq!(kept(reversed), ["doc-00", "doc-01", "doc-02"]);
}

#[test]
fn timestamped_chunk_detects_chunk_level_temporal_anchor() {
    let doc = crate::pipeline::PersistedDocRecord {
        doc_id: "doc-1".to_string(),
        source: "source://doc-1".to_string(),
        content: "content".into(),
        timestamp: None,
        doc_length: 7,
        author_agent: None,
        group_id: None,
        filters: std::collections::BTreeMap::new(),
        probable_topic: None,
        doc_type_guess: None,
        headings: vec!["Overview".to_string()],
        doc_links: vec![],
        temporal_terms: vec![],
        key_entities: vec![],
        important_terms: vec![],
        key_phrases: vec![],
        key_phrase_extraction_hash: String::new(),
        section_chunks: vec![SectionChunk {
            chunk_id: "doc-1::0".to_string(),
            heading: "Overview".to_string(),
            content: "content".into(),
            start_line: 1,
            end_line: 1,
            timestamp: Some("2024-05-10".to_string()),
            key_entities: vec![],
            important_terms: vec![],
        }],
        embedding: None,
        top_claims: vec![],
        provenance: Provenance {
            source: "source://doc-1".to_string(),
            timestamp: None,
            ner_provider: "heuristic".to_string(),
            term_ranker: "yake".to_string(),
            index_version: "v1".to_string(),
        },
        content_hash: String::new(),
        semantic_tags: Vec::new(),
    };

    assert!(doc_has_timestamped_chunk(&doc.into()));
}

#[test]
fn normalize_temporal_bounds_orders_reversed_ranges_and_preserves_same_day() {
    let (start, end) = normalize_temporal_bounds(Some("2024-05-10"), Some("2024-05-01"));
    assert_eq!(
        start,
        Some(chrono::NaiveDate::from_ymd_opt(2024, 5, 1).expect("valid date"))
    );
    assert_eq!(
        end,
        Some(chrono::NaiveDate::from_ymd_opt(2024, 5, 10).expect("valid date"))
    );

    let (same_start, same_end) = normalize_temporal_bounds(Some("2024-05-10"), Some("2024-05-10"));
    assert_eq!(same_start, same_end);
    assert_eq!(
        same_start,
        Some(chrono::NaiveDate::from_ymd_opt(2024, 5, 10).expect("valid date"))
    );
}

mod lexical_reuse {
    use super::super::model::{DocRecord, MemoryIndex};
    use super::lexical_test_doc;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(name: &str) -> Self {
            let suffix = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "membrick-lexical-reuse-{name}-{}-{suffix}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn dir(&self) -> PathBuf {
            self.0.join("lexical")
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn build(records: Vec<DocRecord>, dir: &Path) -> MemoryIndex {
        MemoryIndex::from_records_with_lexical_dir(records, Some(dir), false, false, false)
    }

    fn docs() -> Vec<DocRecord> {
        vec![
            lexical_test_doc("doc-a", "pineapple harvest schedule"),
            lexical_test_doc("doc-b", "banana shipping notes"),
        ]
    }

    /// The commit's operation stamp and segment files: unchanged exactly when
    /// the index was not written.
    fn state(dir: &Path) -> (String, BTreeMap<String, SystemTime>) {
        let meta = std::fs::read_to_string(dir.join("meta.json")).unwrap();
        let files = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    entry.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        (meta, files)
    }

    fn hits(index: &MemoryIndex, query: &str) -> Vec<(String, u32)> {
        let mut hits = index
            .lexical_bm25(query, 10, None)
            .unwrap()
            .into_iter()
            .map(|(id, score)| (id, score.to_bits()))
            .collect::<Vec<_>>();
        hits.sort();
        hits
    }

    #[test]
    fn an_unchanged_index_is_reused_without_a_write_and_scores_the_same() {
        let root = TempRoot::new("unchanged");
        let first = build(docs(), &root.dir());
        let before = state(&root.dir());
        let mut reordered = docs();
        reordered.reverse();
        let reopened = build(reordered, &root.dir());
        assert_eq!(state(&root.dir()), before, "nothing was written");
        for query in ["pineapple", "banana notes", "schedule"] {
            assert!(!hits(&first, query).is_empty());
            assert_eq!(hits(&first, query), hits(&reopened, query));
        }
    }

    #[test]
    fn any_change_to_the_indexed_texts_rebuilds() {
        type Change = (&'static str, fn(&mut Vec<DocRecord>));
        let changes: [Change; 7] = [
            ("content", |docs| {
                docs[0].edit_details(|details| {
                    details.section_chunks[0].content = "mango harvest schedule".into()
                })
            }),
            ("heading", |docs| {
                docs[0].edit_details(|details| details.section_chunks[0].heading = "Mango".into())
            }),
            ("terms", |docs| {
                docs[0].edit_details(|details| {
                    details.section_chunks[0]
                        .important_terms
                        .push("mango".into())
                })
            }),
            ("entities", |docs| {
                docs[0].edit_details(|details| {
                    details.section_chunks[0].key_entities.push("mango".into())
                })
            }),
            ("temporal", |docs| {
                docs[0].edit_details(|details| details.temporal_terms.push("mango".into()))
            }),
            ("added", |docs| {
                docs.push(lexical_test_doc("doc-c", "mango crates"))
            }),
            ("removed", |docs| {
                docs.remove(1);
            }),
        ];
        for (name, change) in changes {
            let root = TempRoot::new(name);
            build(docs(), &root.dir());
            let before = state(&root.dir());
            let mut changed = docs();
            change(&mut changed);
            let reopened = build(changed.clone(), &root.dir());
            assert_ne!(state(&root.dir()), before, "{name} rebuilds");
            let fresh =
                MemoryIndex::from_records_with_lexical_dir(changed, None, false, false, false);
            for query in ["mango", "banana", "pineapple"] {
                assert_eq!(hits(&reopened, query), hits(&fresh, query), "{name}");
            }
        }
    }

    #[test]
    fn a_changed_semantic_tag_rebuilds_although_the_content_hash_is_the_same() {
        let root = TempRoot::new("tag");
        let plain = docs();
        build(plain.clone(), &root.dir());
        let before = state(&root.dir());
        let mut tagged = plain;
        tagged[0].content_hash = "same".into();
        build(tagged.clone(), &root.dir());
        assert_eq!(
            state(&root.dir()),
            before,
            "the content hash is not indexed"
        );
        tagged[0].edit_details(|details| {
            details.key_phrases.push(crate::source::KeyPhrase {
                text: "mango".into(),
                kind: "semantic_tag".into(),
                origin: None,
            })
        });
        let reopened = build(tagged, &root.dir());
        assert_ne!(state(&root.dir()), before);
        assert_eq!(hits(&reopened, "mango").len(), 1);
    }

    #[test]
    fn an_index_without_a_fingerprint_is_rebuilt_and_then_reused() {
        let root = TempRoot::new("unstamped");
        build(docs(), &root.dir());
        // A commit by an older version, which sets no payload, of other documents.
        {
            let index = tantivy::Index::open_in_dir(root.dir()).unwrap();
            let mut writer: tantivy::IndexWriter = index.writer(15_000_000).unwrap();
            writer.delete_all_documents().unwrap();
            // As many documents as the records, so only the missing
            // fingerprint tells them apart.
            let doc_id = index.schema().get_field("doc_id").unwrap();
            for id in ["old-a", "old-b"] {
                writer.add_document(tantivy::doc!(doc_id => id)).unwrap();
            }
            writer.commit().unwrap();
        }
        let rebuilt = build(docs(), &root.dir());
        assert_eq!(hits(&rebuilt, "pineapple").len(), 1);
        let before = state(&root.dir());
        build(docs(), &root.dir());
        assert_eq!(state(&root.dir()), before);
    }

    #[test]
    fn a_damaged_or_missing_file_is_rebuilt() {
        for damage in ["flip", "truncate", "remove"] {
            let root = TempRoot::new(damage);
            build(docs(), &root.dir());
            let file = std::fs::read_dir(root.dir())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
                .unwrap();
            match damage {
                "flip" => {
                    let mut bytes = std::fs::read(&file).unwrap();
                    bytes[0] ^= 0xff;
                    std::fs::write(&file, bytes).unwrap();
                }
                "truncate" => {
                    let bytes = std::fs::read(&file).unwrap();
                    std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
                }
                _ => std::fs::remove_file(&file).unwrap(),
            }
            let damaged = std::fs::read_to_string(root.dir().join("meta.json")).unwrap();
            let reopened = build(docs(), &root.dir());
            let repaired = std::fs::read_to_string(root.dir().join("meta.json")).unwrap();
            assert_ne!(repaired, damaged, "{damage}: rebuilt");
            assert_eq!(hits(&reopened, "pineapple").len(), 1, "{damage}");
            assert_eq!(hits(&reopened, "banana").len(), 1, "{damage}");
            let before = state(&root.dir());
            build(docs(), &root.dir());
            assert_eq!(state(&root.dir()), before, "{damage}: whole again");
        }
    }
}
