//! Which memories a search may show, remembered between searches.
//!
//! Finding them means looking at every memory, while the answer only changes
//! when a memory is written, replaced or expires.

use super::*;
use std::sync::Weak;

type SupersededIds = HashSet<(String, String)>;

struct VisibleSet {
    filters: BTreeMap<String, String>,
    ids: Arc<HashSet<String>>,
    /// The tables the set was made from. Changing a table through
    /// `Arc::make_mut` leaves these without an owner, so a changed table can
    /// never match, and holding them does not make a change copy the table.
    documents: Weak<HashMap<String, Arc<SourceDocument>>>,
    superseded: Weak<SupersededIds>,
    /// The set holds from the time it was made until its first memory expires.
    made_at_ms: u64,
    expires_at_ms: u64,
}

/// The sets of the latest filters, newest last.
#[derive(Default)]
pub(super) struct VisibleDocumentsCache {
    sets: Vec<VisibleSet>,
}

impl VisibleDocumentsCache {
    fn get(
        &mut self,
        filters: &BTreeMap<String, String>,
        documents: &Arc<HashMap<String, Arc<SourceDocument>>>,
        superseded: &Arc<SupersededIds>,
        now_ms: u64,
    ) -> Option<Arc<HashSet<String>>> {
        self.sets.retain(|set| {
            std::ptr::eq(set.documents.as_ptr(), Arc::as_ptr(documents))
                && std::ptr::eq(set.superseded.as_ptr(), Arc::as_ptr(superseded))
                && (set.made_at_ms..set.expires_at_ms).contains(&now_ms)
        });
        let position = self.sets.iter().position(|set| set.filters == *filters)?;
        let set = self.sets.remove(position);
        let ids = Arc::clone(&set.ids);
        self.sets.push(set);
        Some(ids)
    }

    /// Keep a set, and drop the oldest ones while all of them together name
    /// more memories than the store has.
    fn insert(&mut self, set: VisibleSet, document_count: usize) {
        self.sets.retain(|kept| kept.filters != set.filters);
        self.sets.push(set);
        let mut total = self.sets.iter().map(|set| set.ids.len()).sum::<usize>();
        while total > document_count && self.sets.len() > 1 {
            total -= self.sets.remove(0).ids.len();
        }
    }
}

impl MemoryService {
    /// Memories that match `filters` and are not replaced, expired, rejected
    /// or kept only as evidence.
    pub(super) fn visible_doc_ids_matching(
        &self,
        filters: &BTreeMap<String, String>,
    ) -> Arc<HashSet<String>> {
        self.visible_doc_ids_matching_at(filters, unix_time_ms())
    }

    pub(super) fn visible_doc_ids_matching_at(
        &self,
        filters: &BTreeMap<String, String>,
        now_ms: u64,
    ) -> Arc<HashSet<String>> {
        use rayon::prelude::*;
        let documents = self.store.source_document_table();
        if let Some(ids) = self
            .visible_documents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(filters, documents, &self.superseded_ids, now_ms)
        {
            return ids;
        }
        // Made without the lock: searches that arrive meanwhile make their
        // own instead of waiting.
        let visible = documents
            .par_iter()
            .map(|(_, document)| document.as_ref())
            .filter(|document| {
                self.is_visible_at(document, now_ms)
                    && !is_session_observation(document)
                    && filters
                        .iter()
                        .all(|(key, value)| document.filters.get(key) == Some(value))
            })
            .map(|document| (document.doc_id.clone(), expiry_ms(document)))
            .collect::<Vec<_>>();
        let expires_at_ms = visible
            .iter()
            .filter_map(|(_, expiry)| *expiry)
            .min()
            .unwrap_or(u64::MAX);
        let ids = Arc::new(visible.into_iter().map(|(id, _)| id).collect::<HashSet<_>>());
        self.visible_documents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                VisibleSet {
                    filters: filters.clone(),
                    ids: Arc::clone(&ids),
                    documents: Arc::downgrade(documents),
                    superseded: Arc::downgrade(&self.superseded_ids),
                    made_at_ms: now_ms,
                    expires_at_ms,
                },
                documents.len(),
            );
        ids
    }

    pub(crate) fn is_visible(&self, doc: &SourceDocument) -> bool {
        self.is_visible_at(doc, unix_time_ms())
    }

    fn is_visible_at(&self, doc: &SourceDocument, now_ms: u64) -> bool {
        let not_superseded = self.superseded_ids.is_empty()
            || doc
                .filters
                .get(USER_FILTER)
                .map(|user| (user.clone(), doc.doc_id.clone()))
                .is_none_or(|key| !self.superseded_ids.contains(&key));
        not_superseded
            && expiry_ms(doc).is_none_or(|expires_at| expires_at > now_ms)
            && !crate::source::is_rejected(&doc.filters)
    }
}

fn expiry_ms(document: &SourceDocument) -> Option<u64> {
    document
        .filters
        .get("expires_at_ms")
        .and_then(|value| value.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(service: &mut MemoryService, id: &str, user: &str, expires_at_ms: Option<u64>) {
        service
            .add(AddRequest {
                request_id: id.into(),
                messages: vec![Message {
                    role: "user".into(),
                    timestamp: None,
                    content: format!("deployment decision {id}"),
                    expires_at_ms,
                    supersedes_id: None,
                }],
                user_id: user.into(),
                session_id: "session".into(),
            })
            .unwrap();
    }

    fn user(name: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(USER_FILTER.to_string(), name.to_string())])
    }

    #[test]
    fn a_visible_set_is_reused_until_a_memory_changes_or_expires() {
        let mut service = MemoryService::in_memory(crate::default_production_pipeline_options());
        let now = unix_time_ms();
        let expiry = now + 1_000_000;
        add(&mut service, "stays", "alice", None);
        add(&mut service, "expires", "alice", Some(expiry));
        add(&mut service, "other", "bob", None);
        let alice = user("alice");

        let first = service.visible_doc_ids_matching_at(&alice, now);
        assert_eq!(first.len(), 2);
        let again = service.visible_doc_ids_matching_at(&alice, expiry - 1);
        assert!(Arc::ptr_eq(&first, &again), "nothing changed");
        assert_eq!(service.visible_doc_ids_matching_at(&user("bob"), now).len(), 1);

        let expired = service.visible_doc_ids_matching_at(&alice, expiry);
        assert_eq!(expired.len(), 1, "a memory disappears when it expires");
        let earlier = service.visible_doc_ids_matching_at(&alice, now);
        assert_eq!(earlier.len(), 2, "a clock set back shows it again");

        add(&mut service, "new", "alice", None);
        let added = service.visible_doc_ids_matching_at(&alice, now);
        assert_eq!(added.len(), 3, "a new memory is visible at once");

        let replaced = first.iter().next().unwrap().clone();
        Arc::make_mut(&mut service.superseded_ids).insert(("alice".into(), replaced.clone()));
        let current = service.visible_doc_ids_matching_at(&alice, now);
        assert!(!current.contains(&replaced), "a replaced memory is hidden");
        assert_eq!(current.len(), 2);
    }

    #[test]
    fn the_kept_sets_never_name_more_memories_than_the_store_has() {
        let mut service = MemoryService::in_memory(crate::default_production_pipeline_options());
        let now = unix_time_ms();
        add(&mut service, "one", "alice", None);
        add(&mut service, "two", "bob", None);
        let by_user = service.visible_doc_ids_matching_at(&user("alice"), now);
        service.visible_doc_ids_matching_at(&user("bob"), now);
        assert!(Arc::ptr_eq(
            &by_user,
            &service.visible_doc_ids_matching_at(&user("alice"), now)
        ));

        let all = service.visible_doc_ids_matching_at(&BTreeMap::new(), now);
        assert_eq!(all.len(), 2);
        let cache = service.visible_documents.lock().unwrap();
        assert_eq!(cache.sets.len(), 1, "the set of every memory replaced the rest");
    }
}
