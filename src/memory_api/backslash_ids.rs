//! Moves a Windows project to document IDs that use `/`.
//!
//! Before 0.14.1 a file on Windows had the ID `docs\guide.md`. Its record holds
//! what cannot be read from the file again: notes, reviews and the time it was
//! recorded. Notes and captured memories can also name the file.

use super::enrich::ENRICHMENT_CONTRIBUTION_PREFIX;
use super::*;

/// Give each stored file its ID in `documents`, the files there are now, and
/// update what refers to the old ID. Deleted files keep the old one.
pub(super) fn move_to_forward_slashes(
    owner: &mut MemoryService,
    files: MemoryStore,
    documents: &[SourceDocument],
) -> anyhow::Result<()> {
    let present = documents
        .iter()
        .map(|document| document.doc_id.as_str())
        .collect::<HashSet<_>>();
    let store = owner.memory_store(files);
    let moved = store
        .source_documents()
        .into_iter()
        .filter(|document| document.doc_id.contains('\\') && document.source == document.doc_id)
        .filter_map(|document| {
            let id = document.doc_id.replace('\\', "/");
            let free = store.source_document_by_id(&id).is_none();
            (free && present.contains(id.as_str())).then(|| (document.doc_id.clone(), id))
        })
        .collect::<HashMap<_, _>>();
    if moved.is_empty() {
        return Ok(());
    }
    // The old IDs are read from the store of files, so it goes last: a start
    // that stops halfway does the rest next time.
    for target in [MemoryStore::Captured, MemoryStore::Workspace] {
        if target == MemoryStore::Workspace && !owner.has_workspace_store() {
            continue;
        }
        let service = owner.memory_store_mut(target);
        let changed = service
            .source_documents()
            .into_iter()
            .filter_map(|document| {
                let mut updated = document.clone();
                update_ids(&mut updated, &moved)?;
                Some((document.doc_id.clone(), updated))
            })
            .collect::<Vec<_>>();
        if changed.is_empty() {
            continue;
        }
        for (doc_id, document) in changed {
            service.store.replace_document(&doc_id, document);
        }
        service.refresh_index()?;
    }
    tracing::info!(files = moved.len(), "moved project files to IDs with forward slashes");
    Ok(())
}

/// Replace every moved ID in `document`. Returns `None` if it has none.
fn update_ids(document: &mut SourceDocument, moved: &HashMap<String, String>) -> Option<()> {
    let mut changed = false;
    let mut update = |id: &mut String| {
        if let Some(new) = moved.get(id.as_str()) {
            id.clone_from(new);
            changed = true;
        }
    };
    if document.source == document.doc_id {
        update(&mut document.source);
        update(&mut document.doc_id);
    }
    document.links.iter_mut().for_each(&mut update);
    for (key, value) in &mut document.filters {
        if key == "supersedes_id" {
            update(value);
        } else if key.starts_with(ENRICHMENT_CONTRIBUTION_PREFIX) {
            let Ok(mut note) =
                serde_json::from_str::<crate::source::SourceDocumentEnrichment>(value)
            else {
                continue;
            };
            update(&mut note.doc_id);
            note.links.iter_mut().for_each(&mut update);
            note.supersedes_document_id.iter_mut().for_each(&mut update);
            for evidence in &mut note.evidence {
                update(&mut evidence.doc_id);
            }
            if let Ok(encoded) = serde_json::to_string(&note) {
                *value = encoded;
            }
        }
    }
    changed.then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::RECORDED_AT_FILTER;
    use crate::source::{SourceDocumentEnrichment, SourceDocumentEvidence};

    fn document(doc_id: &str, content: &str) -> SourceDocument {
        let mut document = SourceDocument::with_stable_doc_id_from_source(
            doc_id.to_string(),
            content.to_string(),
            String::new(),
            None,
            vec![],
            vec![],
            None,
            None,
        );
        document.doc_id = doc_id.to_string();
        document
    }

    fn file<'a>(owner: &'a MemoryService, doc_id: &str) -> Option<&'a SourceDocument> {
        owner
            .memory_store(MemoryStore::Workspace)
            .source_document_by_id(doc_id)
    }

    #[test]
    fn moved_files_keep_their_notes_links_and_recorded_time() {
        let mut owner = MemoryService::retain_workspace_store(
            MemoryService::in_memory(PipelineOptions::default()),
            MemoryService::in_memory(PipelineOptions::default()),
        );
        let old_files = vec![
            document(r"docs\guide.md", "Requests are retried three times."),
            document(r"docs\old.md", "Requests are retried twice."),
            document(r"docs\deleted.md", "This file is gone."),
            document("README.md", "The overview."),
        ];
        let store = owner.memory_store_mut(MemoryStore::Workspace);
        for old in &old_files {
            store.upsert(old.clone());
        }
        let mut memory = document("decision", "We kept the guide.");
        memory.source = "session/turn".into();
        memory.links = vec![r"docs\guide.md".into(), r"docs\deleted.md".into()];
        owner.upsert(memory);
        let hash = |owner: &MemoryService, id: &str| {
            crate::source::source_document_hash(file(owner, id).unwrap()).unwrap()
        };
        let note = SourceDocumentEnrichment {
            doc_id: r"docs\guide.md".into(),
            expected_source_hash: hash(&owner, r"docs\guide.md"),
            key_phrases: vec![crate::source::KeyPhrase {
                text: "retry ceiling".into(),
                kind: "thing".into(),
                origin: None,
            }],
            session_conclusion: None,
            headings: vec![],
            links: vec!["README.md".into()],
            supersedes_document_id: Some(r"docs\old.md".into()),
            evidence: vec![SourceDocumentEvidence {
                doc_id: r"docs\old.md".into(),
                expected_source_hash: hash(&owner, r"docs\old.md"),
            }],
        };
        owner
            .enrich_source_documents_for_operation(vec![note], Some("note"))
            .unwrap();
        let recorded = |owner: &MemoryService, id: &str| {
            file(owner, id).unwrap().filters[RECORDED_AT_FILTER].clone()
        };
        let recorded_first = recorded(&owner, r"docs\guide.md");
        std::thread::sleep(std::time::Duration::from_millis(5));

        let files = vec![
            document("docs/guide.md", "Requests are retried three times."),
            document("docs/old.md", "Requests are retried twice."),
            document("README.md", "The overview."),
        ];
        move_to_forward_slashes(&mut owner, MemoryStore::Workspace, &files).unwrap();
        owner
            .replace_workspace_documents(MemoryStore::Workspace, files.clone())
            .unwrap();

        let mut ids = owner
            .memory_store(MemoryStore::Workspace)
            .source_documents()
            .into_iter()
            .map(|document| document.doc_id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["README.md", "docs/guide.md", "docs/old.md"]);
        let guide = file(&owner, "docs/guide.md").unwrap();
        assert_eq!(guide.source, "docs/guide.md");
        assert!(guide.key_phrases.iter().any(|phrase| phrase.text == "retry ceiling"));
        assert_eq!(guide.links, ["README.md"]);
        assert_eq!(guide.filters["supersedes_id"], "docs/old.md");
        assert_eq!(recorded(&owner, "docs/guide.md"), recorded_first);
        // A deleted file has no new ID, so what names it stays as it was.
        assert_eq!(
            owner.source_document_by_id("decision").unwrap().links,
            ["docs/guide.md", r"docs\deleted.md"]
        );

        // The next start finds nothing left to move.
        let revision = owner.memory_store(MemoryStore::Workspace).publication_revisions();
        move_to_forward_slashes(&mut owner, MemoryStore::Workspace, &files).unwrap();
        assert_eq!(
            owner.memory_store(MemoryStore::Workspace).publication_revisions(),
            revision
        );
    }
}
