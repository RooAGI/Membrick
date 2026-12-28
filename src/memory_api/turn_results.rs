//! Says what was asked and answered around a search result. Search finds
//! single memories, and most memories of a turn hold only a tool call or its
//! output.
//!
//! Results of the same turn all stay in the list. Keeping only the best one
//! was tried on recorded searches and lost more helpful results than it added.

use super::*;
use crate::recorded_turns::{recorded_session, reply_in, request_in, turns_in_order, TurnKey};
use crate::semantic_relations::SemanticStatus;
use rayon::prelude::*;

const MAX_REQUEST_CHARS: usize = 600;
const MAX_REPLY_CHARS: usize = 2_000;

/// The request and reply of the turn a memory belongs to.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct TurnContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reply: Option<String>,
}

fn shorten(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}...", text[..end].trim_end()),
        None => text.to_string(),
    }
}

impl MemoryService {
    /// The memories of each of `sessions` that have a turn, in order.
    fn session_turns(&self, sessions: &HashSet<&str>) -> Vec<Vec<(&SourceDocument, TurnKey)>> {
        if sessions.is_empty() {
            return Vec::new();
        }
        // Every memory is looked at, so share the work between threads.
        let found = self
            .store
            .source_document_table()
            .par_iter()
            .filter_map(|(_, document)| {
                let group = document.group_id.as_deref()?;
                let session = crate::provider_sources::session_group(group);
                sessions
                    .contains(session)
                    .then_some((session, document.as_ref()))
            })
            .collect::<Vec<_>>();
        let mut by_session: HashMap<&str, Vec<&SourceDocument>> = HashMap::new();
        for (session, document) in found {
            by_session.entry(session).or_default().push(document);
        }
        by_session.into_values().map(turns_in_order).collect()
    }

    /// What was asked and answered in the turn of each of `doc_ids`, by ID.
    /// The reply is the next thing the agent said after the memory: a long
    /// turn can end on another subject. Text that an earlier ID already has is
    /// left out. Only memories the search itself could show are read, and none with a
    /// replaced or disputed claim.
    pub(crate) fn turn_contexts(
        &self,
        doc_ids: &[&str],
        as_of: Option<&AsOfView>,
    ) -> HashMap<String, TurnContext> {
        let sessions = doc_ids
            .iter()
            .filter_map(|id| self.source_document_by_id(id))
            .filter_map(recorded_session)
            .collect::<HashSet<_>>();
        let readable = |document: &SourceDocument| {
            let (visible, states) = match as_of {
                Some(view) => (
                    view.allowed.contains(&document.doc_id),
                    view.relations.claim_states_for_document(&document.doc_id),
                ),
                None => (
                    self.is_visible(document) && !is_session_observation(document),
                    self.semantic_claim_states(&document.doc_id),
                ),
            };
            visible
                && states
                    .iter()
                    .all(|state| state.status == SemanticStatus::Current)
        };
        let mut given = HashSet::new();
        let mut contexts = HashMap::new();
        for turns in self.session_turns(&sessions) {
            for id in doc_ids {
                let Some(at) = turns
                    .iter()
                    .position(|(document, _)| document.doc_id == *id)
                else {
                    continue;
                };
                let turn = &turns[at].1;
                let pieces = turns
                    .iter()
                    .enumerate()
                    .filter(|(_, (document, other))| other == turn && readable(document));
                let (after, before): (Vec<_>, Vec<_>) = pieces
                    .map(|(place, (document, _))| (place, *document))
                    .partition(|(place, _)| *place >= at);
                let request = before
                    .iter()
                    .chain(&after)
                    .find_map(|(_, document)| request_in(document));
                let reply = after
                    .iter()
                    .chain(before.iter().rev())
                    .find_map(|(_, document)| reply_in(document));
                let mut text = |text: Option<&str>, max_chars| {
                    let text = shorten(text?, max_chars);
                    given.insert((turn.clone(), text.clone())).then_some(text)
                };
                contexts.insert(
                    (*id).to_string(),
                    TurnContext {
                        request: text(request, MAX_REQUEST_CHARS),
                        reply: text(reply, MAX_REPLY_CHARS),
                    },
                );
            }
        }
        contexts
    }
}
