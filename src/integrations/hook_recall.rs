//! Automatic recall shared by provider hooks: one search, the filters that
//! keep unsafe memories out of a prompt, and the text the agent reads.

use crate::integrations::capture_text;
use crate::integrations::recall::relevant_excerpt;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;

const DEFAULT_TOP_K: usize = 5;
const DEFAULT_CONTEXT_BYTES: usize = 8_000;
pub(crate) const MAX_EXCERPT_BYTES: usize = 800;

/// What a new session is reminded of before the user has asked for anything.
pub(crate) const SESSION_START_QUERY: &str =
    "decisions unresolved work failures implemented changes";

/// The agent and turn a recall belongs to, for telemetry.
#[derive(Clone, Copy, Default)]
pub(crate) struct RecallIdentity<'a> {
    pub agent_id: Option<&'a str>,
    pub agent_type: Option<&'a str>,
    pub turn_id: Option<&'a str>,
}

/// Search project memory for `query` and return the marked context block, or
/// `None` when nothing is worth adding to the prompt.
pub(crate) fn recalled_context(
    root: &Path,
    provider: &str,
    event_name: &str,
    session_id: &str,
    query: &str,
    identity: RecallIdentity<'_>,
    backend: crate::integrations::mcp_tools::MemoryBackend,
) -> Result<Option<String>> {
    if query.trim().is_empty() {
        return Ok(None);
    }
    if event_name == "SessionStart" && !crate::integrations::mcp_tools::has_search_store(root) {
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let results = crate::integrations::mcp_tools::search_hook_documents_with_backend(
        root,
        provider,
        Some(session_id),
        query,
        DEFAULT_TOP_K * 3,
        backend,
    );
    let _ = crate::telemetry::record_project_query(
        root,
        started.elapsed().as_millis() as u64,
        results.is_err(),
        results.as_ref().is_ok_and(|value| {
            value
                .get("results")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        }),
    );
    let results = results?;
    let selected = results
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // A conflicted capture is a useful search hit for an agent explicitly
        // inspecting memory, but it is unsafe as automatic prompt context.
        .filter(|result| crate::integrations::mcp_tools::automatic_context_allowed(result))
        .take(DEFAULT_TOP_K);
    let mut seen = HashSet::new();
    let mut retrieved_memories = Vec::new();
    let mut context = String::new();
    for result in selected {
        let content = result
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let source = result
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Provider operational records are excluded, while captured session
        // memories with the matching provider session tag remain injectable.
        if is_operational_memory_result(result) {
            continue;
        }
        let matched_terms = result
            .get("matched_terms")
            .and_then(Value::as_array)
            .map(|terms| {
                terms
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let normalized = relevant_excerpt(content, query, &matched_terms, MAX_EXCERPT_BYTES);
        let normalized = normalized.trim();
        if normalized.is_empty() || !seen.insert(normalized.to_string()) {
            continue;
        }
        let semantic_status = crate::integrations::mcp_tools::hook_memory_status(result);
        let relation_evidence = result
            .get("relation_evidence")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        let entry = format!(
            "\n- Source: {}\n  Type: {}\n  Captured: {}\n  Memory status: {}\n  Relation evidence: {}\n  {}\n",
            source,
            result
                .get("document_type")
                .and_then(Value::as_str)
                .unwrap_or("memory"),
            result
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            semantic_status,
            if relation_evidence.is_empty() {
                "none".to_string()
            } else {
                relation_evidence.join("; ")
            },
            normalized,
        );
        if context.len() + entry.len() > DEFAULT_CONTEXT_BYTES {
            break;
        }
        context.push_str(&entry);
        retrieved_memories.push(serde_json::json!({
            "doc_id": result.get("doc_id"),
            "source": source,
            "type": result.get("document_type").and_then(Value::as_str).unwrap_or("memory"),
            "score": result.get("score"),
            "excerpt": normalized,
        }));
    }
    let _ = crate::telemetry::record_memory_retrieval_with_identity(
        root,
        provider,
        session_id,
        query,
        started.elapsed().as_millis() as u64,
        &retrieved_memories,
        identity.agent_id,
        identity.agent_type,
        identity.turn_id,
    );
    if seen.is_empty() {
        return Ok(None);
    }
    Ok(Some(capture_text::mark_memory_context(&context)))
}

pub(crate) fn is_operational_memory_result(result: &Value) -> bool {
    let source = result
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default();
    crate::provider_sources::is_operational_provider_source(
        source,
        result.get("session_id").and_then(Value::as_str),
    )
}
