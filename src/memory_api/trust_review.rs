//! Human review of stored memories: approve, reject, or return to pending.
//!
//! The decision is kept on the document, under filters no caller can set, and
//! is written through the same journal as any other upsert. Rejecting hides
//! every copy of the text and marks it rejected again if it is written later.

use super::*;
use crate::pipeline::RECORDED_AT_FILTER;
use crate::source::{is_rejected, REVIEWED_AT_FILTER, REVIEW_FILTER};

/// What a person decided about a memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewState {
    /// Nobody has decided. The memory is live.
    Pending,
    /// Confirmed. The memory is live and search results say so.
    Approved,
    /// Wrong or unwanted. Hidden, and the same text cannot come back.
    Rejected,
}

impl ReviewState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }

    pub(crate) fn of(document: &SourceDocument) -> Self {
        match document.filters.get(REVIEW_FILTER).map(String::as_str) {
            Some("approved") => Self::Approved,
            Some("rejected") => Self::Rejected,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewMemoryRequest {
    pub memory_id: String,
    pub state: ReviewState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewMemoryResponse {
    pub state: ReviewState,
    /// Every memory with the same text and owner, which are decided together.
    pub memory_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReviewQueueRequest {
    #[serde(default)]
    pub state: Option<ReviewState>,
    /// Case-insensitive text the memory must contain.
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub page_size: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewQueueItem {
    pub id: String,
    pub state: ReviewState,
    pub source: String,
    pub author: Option<String>,
    pub content: String,
    pub truncated: bool,
    pub recorded_at: Option<String>,
    pub reviewed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewQueuePage {
    pub memories: Vec<ReviewQueueItem>,
    pub offset: usize,
    pub total: usize,
}

/// Identity of a memory's text for one owner, ignoring the stored role
/// prefix, letter case, and spacing.
fn value_key(document: &SourceDocument) -> String {
    let content: &str = &document.content;
    let text = document
        .author_agent
        .as_deref()
        .and_then(|role| content.strip_prefix(role)?.strip_prefix(": "))
        .unwrap_or(content);
    let mut hash = Sha256::new();
    hash.update(document.filters.get(USER_FILTER).map_or("", String::as_str));
    hash.update([0]);
    for word in text.split_whitespace() {
        hash.update(word.to_lowercase());
        hash.update(b" ");
    }
    format!("{:x}", hash.finalize())
}

/// Memories replaced by a live one. A rejected replacement replaces nothing.
pub(super) fn superseded_ids<'a>(
    documents: impl IntoIterator<Item = &'a SourceDocument>,
) -> HashSet<(String, String)> {
    documents
        .into_iter()
        .filter(|document| !is_rejected(&document.filters))
        .filter_map(|document| {
            Some((
                document.filters.get(USER_FILTER)?.clone(),
                document.filters.get("supersedes_id")?.clone(),
            ))
        })
        .collect()
}

pub(super) fn rejected_values<'a>(
    documents: impl IntoIterator<Item = &'a SourceDocument>,
) -> HashSet<String> {
    documents
        .into_iter()
        .filter(|document| is_rejected(&document.filters))
        .map(value_key)
        .collect()
}

/// Remove a review decision from a document that arrives from outside.
pub(crate) fn strip_review(document: &mut SourceDocument) {
    document.filters.remove(REVIEW_FILTER);
    document.filters.remove(REVIEWED_AT_FILTER);
}

fn set_review(document: &mut SourceDocument, state: ReviewState) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    document
        .filters
        .insert(REVIEW_FILTER.to_string(), state.as_str().to_string());
    document.filters.insert(REVIEWED_AT_FILTER.to_string(), now);
}

impl MemoryService {
    /// Record a person's decision about a memory and every copy of its text.
    /// Returns `None` when there is no such memory.
    pub fn review_memory(
        &mut self,
        request: ReviewMemoryRequest,
    ) -> anyhow::Result<Option<ReviewMemoryResponse>> {
        let Some(target) = self
            .store
            .source_document_by_id(&request.memory_id)
            .filter(|document| !is_session_observation(document))
        else {
            return Ok(None);
        };
        let key = value_key(target);
        let mut documents = self
            .store
            .source_documents()
            .into_iter()
            .filter(|document| value_key(document) == key)
            .cloned()
            .collect::<Vec<_>>();
        documents.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
        for document in &mut documents {
            set_review(document, request.state);
        }
        let memory_ids = documents
            .iter()
            .map(|document| document.doc_id.clone())
            .collect::<Vec<_>>();
        let owner = documents[0]
            .filters
            .get(USER_FILTER)
            .cloned()
            .unwrap_or_default();
        self.append_mutation_audit(
            &format!("review:{}", request.state.as_str()),
            &owner,
            None,
            &memory_ids,
        )?;
        self.stage_documents(documents)?;
        Ok(Some(ReviewMemoryResponse {
            state: request.state,
            memory_ids,
        }))
    }

    /// Recorded memories for a person to look through, newest first.
    pub fn review_queue(&self, request: &ReviewQueueRequest) -> ReviewQueuePage {
        const PREVIEW_CHARS: usize = 2_000;
        let query = request
            .query
            .as_deref()
            .map(|query| query.trim().to_lowercase())
            .filter(|query| !query.is_empty());
        let mut documents = self
            .store
            .source_documents()
            .into_iter()
            .filter(|document| !is_session_observation(document))
            .filter(|document| {
                document.filters.contains_key(USER_FILTER)
                    || crate::provider_sources::is_provider_source(&document.source)
            })
            .filter(|document| {
                request
                    .state
                    .is_none_or(|state| ReviewState::of(document) == state)
            })
            .filter(|document| {
                query
                    .as_deref()
                    .is_none_or(|query| document.content.to_lowercase().contains(query))
            })
            .map(|document| (document.filters.get(RECORDED_AT_FILTER), document))
            .collect::<Vec<_>>();
        documents.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.doc_id.cmp(&b.1.doc_id)));
        ReviewQueuePage {
            offset: request.offset,
            total: documents.len(),
            memories: documents
                .into_iter()
                .skip(request.offset)
                .take(request.page_size.unwrap_or(25).clamp(1, 100))
                .map(|(recorded_at, document)| ReviewQueueItem {
                    id: document.doc_id.clone(),
                    state: ReviewState::of(document),
                    source: document.source.clone(),
                    author: document.author_agent.clone(),
                    content: document.content.chars().take(PREVIEW_CHARS).collect(),
                    truncated: document.content.chars().nth(PREVIEW_CHARS).is_some(),
                    recorded_at: recorded_at.cloned(),
                    reviewed_at: document.filters.get(REVIEWED_AT_FILTER).cloned(),
                })
                .collect(),
        }
    }

    /// Mark a new document rejected when a person already rejected its text.
    pub(super) fn apply_known_rejection(&self, document: &mut SourceDocument) {
        if !self.rejected_values.is_empty()
            && !document.filters.contains_key(REVIEW_FILTER)
            && self.rejected_values.contains(&value_key(document))
        {
            set_review(document, ReviewState::Rejected);
        }
    }

    pub(super) fn is_stored_as_rejected(&self, doc_id: &str) -> bool {
        self.store
            .source_document_by_id(doc_id)
            .is_some_and(|document| is_rejected(&document.filters))
    }

    /// Recompute what rejected memories hide after one of them changed.
    pub(super) fn rebuild_lifecycle_state(&mut self) {
        self.superseded_ids = Arc::new(superseded_ids(self.store.source_documents()));
        self.rejected_values = rejected_values(self.store.source_documents());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> MemoryService {
        MemoryService::in_memory(crate::default_production_pipeline_options())
    }

    fn add(
        service: &mut MemoryService,
        id: &str,
        text: &str,
        replaces: Option<&str>,
    ) -> AddResponse {
        service
            .add(AddRequest {
                request_id: id.into(),
                user_id: "alice".into(),
                session_id: "s".into(),
                messages: vec![Message {
                    role: "user".into(),
                    timestamp: None,
                    content: text.into(),
                    expires_at_ms: None,
                    supersedes_id: replaces.map(doc),
                }],
            })
            .unwrap()
    }

    fn doc(id: &str) -> String {
        memory_document_id("alice", id, 0)
    }

    fn review(service: &mut MemoryService, id: &str, state: ReviewState) -> Vec<String> {
        let response = service
            .review_memory(ReviewMemoryRequest {
                memory_id: doc(id),
                state,
            })
            .unwrap()
            .unwrap();
        service.flush().unwrap();
        response.memory_ids
    }

    /// What an agent's search returns, by memory id.
    fn found(service: &MemoryService, query: &str) -> Vec<String> {
        let payload = service
            .search_agent_cached(
                query,
                "codex",
                None,
                10,
                &BTreeMap::new(),
                &SearchAsOf::default(),
            )
            .unwrap();
        let mut ids = payload["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["doc_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    #[test]
    fn a_rejected_memory_is_hidden_everywhere_and_can_be_restored() {
        let mut service = service();
        add(&mut service, "bad", "the quartz region is Ohio", None);
        assert_eq!(found(&service, "quartz region"), [doc("bad")]);

        review(&mut service, "bad", ReviewState::Rejected);
        assert!(found(&service, "quartz region").is_empty());
        let get = |service: &MemoryService, include_inactive| {
            service
                .get(GetRequest {
                    user_id: "alice".into(),
                    memory_id: doc("bad"),
                    include_inactive,
                })
                .unwrap()
        };
        assert!(get(&service, false).is_none());
        assert_eq!(
            get(&service, true).unwrap().review,
            Some(ReviewState::Rejected)
        );
        let as_of = SearchAsOf {
            known_at: Some("2999-01-01".into()),
            ..Default::default()
        };
        let past = service
            .search_agent_cached("quartz region", "codex", None, 10, &BTreeMap::new(), &as_of)
            .unwrap();
        assert_eq!(past["results"], serde_json::json!([]));

        review(&mut service, "bad", ReviewState::Pending);
        assert_eq!(found(&service, "quartz region"), [doc("bad")]);
    }

    #[test]
    fn rejected_text_does_not_come_back_until_restored_or_deleted() {
        let mut service = service();
        add(&mut service, "one", "the quartz region is Ohio", None);
        add(&mut service, "two", "The quartz  region is ohio", None);
        assert_eq!(review(&mut service, "one", ReviewState::Rejected).len(), 2);

        let response = add(&mut service, "again", "the quartz region is Ohio", None);
        assert!(found(&service, "quartz region").is_empty());
        assert_eq!(
            response.adjudication.unwrap().rejected_doc_ids,
            [doc("again")]
        );

        assert_eq!(review(&mut service, "again", ReviewState::Pending).len(), 3);
        // Search merges identical text, so ask the store about each copy.
        for id in ["one", "two", "again"] {
            assert!(service.is_visible(service.source_document_by_id(&doc(id)).unwrap()));
        }
        assert!(!found(&service, "quartz region").is_empty());

        review(&mut service, "one", ReviewState::Rejected);
        for id in ["one", "two", "again"] {
            assert!(service.delete("alice", &doc(id)).unwrap());
        }
        add(&mut service, "fresh", "the quartz region is Ohio", None);
        assert_eq!(found(&service, "quartz region"), [doc("fresh")]);
    }

    #[test]
    fn rejecting_a_replacement_brings_back_what_it_replaced() {
        let mut service = service();
        add(&mut service, "right", "the quartz region is Oregon", None);
        add(
            &mut service,
            "wrong",
            "the quartz region is Ohio",
            Some("right"),
        );
        assert_eq!(found(&service, "quartz region"), [doc("wrong")]);

        review(&mut service, "wrong", ReviewState::Rejected);
        assert_eq!(found(&service, "quartz region"), [doc("right")]);

        // The same wrong text cannot retire it again either.
        add(
            &mut service,
            "wrong-again",
            "the quartz region is Ohio",
            Some("right"),
        );
        assert_eq!(found(&service, "quartz region"), [doc("right")]);
    }

    #[test]
    fn approval_is_reported_and_ends_when_the_text_changes() {
        let mut service = service();
        add(&mut service, "a", "the quartz region is Oregon", None);
        review(&mut service, "a", ReviewState::Approved);
        let hit = |service: &MemoryService| {
            service
                .search_agent_cached(
                    "quartz region",
                    "codex",
                    None,
                    10,
                    &BTreeMap::new(),
                    &SearchAsOf::default(),
                )
                .unwrap()["results"][0]["review"]
                .clone()
        };
        assert_eq!(hit(&service), "approved");
        let mut update = |content: &str| {
            service
                .update(UpdateRequest {
                    user_id: "alice".into(),
                    memory_id: doc("a"),
                    content: content.into(),
                    role: None,
                    timestamp: None,
                    expires_at_ms: None,
                })
                .unwrap()
                .unwrap()
                .review
        };
        assert_eq!(
            update("the quartz region is Oregon"),
            Some(ReviewState::Approved)
        );
        assert_eq!(update("the quartz region is Utah"), None);
        assert!(hit(&service).is_null());
    }

    #[test]
    fn a_replayed_or_forged_document_cannot_change_the_decision() {
        let mut service = service();
        add(&mut service, "bad", "the quartz region is Ohio", None);
        let original = service.source_document_by_id(&doc("bad")).unwrap().clone();
        review(&mut service, "bad", ReviewState::Rejected);

        service.stage_upsert_batch(vec![original.clone()]).unwrap();
        let mut forged = original.clone();
        set_review(&mut forged, ReviewState::Approved);
        service.stage_upsert_batch(vec![forged.clone()]).unwrap();
        service.flush().unwrap();
        assert!(found(&service, "quartz region").is_empty());

        forged.doc_id = "other".into();
        forged.content = "user: the quartz city is Salem".into();
        service.stage_upsert_batch(vec![forged]).unwrap();
        let stored = service.source_document_by_id("other").unwrap();
        assert_eq!(ReviewState::of(stored), ReviewState::Pending);
    }

    #[test]
    fn decisions_survive_a_restart_before_and_after_a_checkpoint() {
        for checkpoint in [false, true] {
            let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "membrick-review-{}-{checkpoint}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let open = || {
                MemoryService::at_path(&root, crate::default_production_pipeline_options()).unwrap()
            };
            let mut service = open();
            add(&mut service, "right", "the quartz region is Oregon", None);
            add(
                &mut service,
                "wrong",
                "the quartz region is Ohio",
                Some("right"),
            );
            service
                .review_memory(ReviewMemoryRequest {
                    memory_id: doc("wrong"),
                    state: ReviewState::Rejected,
                })
                .unwrap();
            if checkpoint {
                service.flush().unwrap();
            }
            drop(service);

            let mut service = open();
            assert_eq!(
                found(&service, "quartz region"),
                [doc("right")],
                "{checkpoint}"
            );
            add(&mut service, "again", "the quartz region is Ohio", None);
            assert_eq!(
                found(&service, "quartz region"),
                [doc("right")],
                "{checkpoint}"
            );
            drop(service);
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn the_queue_filters_by_state_and_text() {
        let mut service = service();
        add(&mut service, "a", "the quartz region is Oregon", None);
        add(&mut service, "b", "the basalt region is Ohio", None);
        review(&mut service, "a", ReviewState::Approved);
        let ids = |state, query: Option<&str>| {
            service
                .review_queue(&ReviewQueueRequest {
                    state,
                    query: query.map(Into::into),
                    ..Default::default()
                })
                .memories
                .into_iter()
                .map(|memory| memory.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None, None).len(), 2);
        assert_eq!(ids(Some(ReviewState::Approved), None), [doc("a")]);
        assert_eq!(ids(Some(ReviewState::Pending), Some("BASALT")), [doc("b")]);
        assert!(ids(Some(ReviewState::Rejected), None).is_empty());
    }
}
