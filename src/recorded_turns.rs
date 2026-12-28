//! Says which memories of a recorded session belong to the same turn.
//!
//! A session is captured while the agent works, so one turn is stored as many
//! memories: the request, each tool call and its output, and the reply.
//!
//! Nothing is stored for this. A turn is read from the memories of its
//! session, so it can never disagree with them.

use std::collections::{HashMap, HashSet};

use crate::memory_api::USER_FILTER;
use crate::transcript_statements::{is_labeled_transcript, opens_with_header, said_by};
use crate::SourceDocument;

/// Marks a turn ID that was read from the transcript. The ID that Codex gives
/// its hooks can be that of an earlier turn.
pub(crate) const TURN_ID_FROM_TRANSCRIPT: &str = "turn_id_from_transcript";

/// User messages that a harness wrote.
const NOT_A_REQUEST: [&str; 9] = [
    "# AGENTS.md instructions",
    "<user_instructions>",
    "[Request interrupted",
    "This session is being continued from a previous conversation",
    "Another Claude session sent a message",
    "<local-command-caveat>",
    "<task-notification>",
    "Summary:\n1. Primary Request",
    "Summary:\n1. **Primary Request",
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

/// Whether the turn of a memory has to be read from the order of messages: a
/// turn then runs from one request to the next.
///
/// - Claude Code turns were not stored at first.
/// - Codex turns were once stored as the hook named them. Hooks after a tool
///   call often named an earlier turn, so an ID that belongs to a request is
///   not trusted. `asked` holds those. Other IDs are mostly of subagents,
///   which work between the messages of the session.
fn needs_message_order(document: &SourceDocument, asked: &HashSet<&str>) -> bool {
    let turn = document.filters.get("turn_id");
    let unknown = match document.source.split_once("://") {
        Some(("claude-code", _)) => turn.is_none(),
        Some(("codex", _)) => {
            !document.filters.contains_key(TURN_ID_FROM_TRANSCRIPT)
                && turn.is_some_and(|turn| asked.contains(turn.as_str()))
        }
        _ => false,
    };
    unknown && recorded_session(document).is_some()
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
    let asked = documents
        .iter()
        .filter(|document| request_in(document).is_some())
        .filter_map(|document| document.filters.get("turn_id"))
        .map(String::as_str)
        .collect::<HashSet<_>>();
    // Separate owners never share a turn.
    let mut open: HashMap<Option<&String>, &str> = HashMap::new();
    documents
        .into_iter()
        .filter_map(|document| {
            if !needs_message_order(document, &asked) {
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
