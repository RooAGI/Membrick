//! Says which memories of a recorded session belong to the same turn.
//!
//! A session is captured while the agent works, so one turn is stored as many
//! memories: the request, each tool call and its output, and the reply.
//!
//! Nothing is stored for this. A turn is read from the memories of its
//! session, so it can never disagree with them.

use std::collections::HashMap;

use crate::memory_api::USER_FILTER;
use crate::transcript_statements::{is_labeled_transcript, opens_with_header, said_by};
use crate::SourceDocument;

/// User messages that a harness wrote.
const NOT_A_REQUEST: [&str; 3] = [
    "# AGENTS.md instructions",
    "<user_instructions>",
    "[Request interrupted",
];

/// One turn of one session of one owner.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct TurnKey {
    session: String,
    owner: Option<String>,
    turn: String,
}

/// The session of a memory that holds a piece of a recorded turn.
pub(crate) fn recorded_session(document: &SourceDocument) -> Option<&str> {
    document
        .group_id
        .as_deref()
        .filter(|_| is_labeled_transcript(&document.source) && opens_with_header(&document.content))
        .map(crate::provider_sources::session_group)
}

fn turn_key(document: &SourceDocument, session: &str, turn: String) -> TurnKey {
    TurnKey {
        session: session.to_string(),
        owner: document.filters.get(USER_FILTER).cloned(),
        turn,
    }
}

/// The turn that was stored with a memory.
fn stored_turn(document: &SourceDocument) -> Option<TurnKey> {
    let turn = document.filters.get("turn_id")?;
    let session = recorded_session(document)?;
    Some(turn_key(document, session, format!("id:{turn}")))
}

/// Claude Code turns were not stored at first. Its memories hold their
/// messages in order, so a turn runs from one request to the next.
fn needs_message_order(document: &SourceDocument) -> bool {
    document.source.starts_with("claude-code://")
        && !document.filters.contains_key("turn_id")
        && recorded_session(document).is_some()
}

/// What the person asked for in a memory.
pub(crate) fn request_in(document: &SourceDocument) -> Option<&str> {
    said_by(&document.source, &document.content, "user")
        .into_iter()
        .map(str::trim)
        .find(|text| !text.is_empty() && !NOT_A_REQUEST.iter().any(|start| text.starts_with(start)))
}

/// The last thing the agent said in a memory.
pub(crate) fn reply_in(document: &SourceDocument) -> Option<&str> {
    said_by(&document.source, &document.content, "assistant")
        .into_iter()
        .map(str::trim)
        .rfind(|text| !text.is_empty())
}

/// The memories of one session that have a turn, in the order they were
/// recorded. `documents` are all memories of that session.
pub(crate) fn turns_in_order(
    mut documents: Vec<&SourceDocument>,
) -> Vec<(&SourceDocument, TurnKey)> {
    documents.sort_by_key(|document| {
        (
            document.filters.get("membrick_recorded_at"),
            document.timestamp.as_deref(),
            &document.doc_id,
        )
    });
    // Separate owners never share a turn.
    let mut open: HashMap<Option<&String>, &str> = HashMap::new();
    documents
        .into_iter()
        .filter_map(|document| {
            if !needs_message_order(document) {
                return Some((document, stored_turn(document)?));
            }
            let owner = document.filters.get(USER_FILTER);
            if request_in(document).is_some() {
                open.insert(owner, &document.doc_id);
            }
            let turn = format!("from:{}", open.get(&owner)?);
            Some((
                document,
                turn_key(document, recorded_session(document)?, turn),
            ))
        })
        .collect()
}
