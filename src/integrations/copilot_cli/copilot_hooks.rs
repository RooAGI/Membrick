//! Copilot CLI lifecycle-hook adapter.

use super::copilot_events;
use crate::integrations::capture_text;
use crate::integrations::hook_recall::{recalled_context, RecallIdentity, SESSION_START_QUERY};
use crate::integrations::mcp_tools::MemoryBackend;
use crate::integrations::session_recording::{
    automatic_retrieval_enabled, membrick_enabled, record_event_if_enabled,
    record_transcript_usage_if_available, RecordingProvider,
};
use crate::integrations::{hook_settings, transcript_cursor};
use crate::memory_api::MemoryService;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

const PROVIDER: RecordingProvider = RecordingProvider::Copilot;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotHookKind {
    SessionStart,
    /// Runs once for each request, when the text for the model is ready.
    /// `userPromptSubmitted` comes earlier, but its output is documented to
    /// be ignored.
    UserPromptTransformed,
    PostToolUse,
    PostToolUseFailure,
    PreCompact,
    AgentStop,
    SubagentStop,
    SessionEnd,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct CopilotHookInput {
    session_id: String,
    cwd: PathBuf,
    prompt: Option<String>,
    transformed_prompt: Option<String>,
    transcript_path: Option<PathBuf>,
    tool_name: Option<String>,
    tool_args: Option<Value>,
    tool_result: Option<Value>,
    error: Option<Value>,
    response: Option<String>,
    agent_id: Option<String>,
    agent_type: Option<String>,
    parent_agent_id: Option<String>,
    #[serde(rename = "stop_hook_active", alias = "stopHookActive")]
    stop_hook_active: bool,
}

impl CopilotHookInput {
    /// The session of the person. Inside a subagent `sessionId` names the
    /// subagent, and its parent is the session.
    fn session(&self) -> &str {
        let session = match (&self.agent_id, &self.parent_agent_id) {
            (Some(agent), Some(parent)) if *agent == self.session_id => parent,
            _ => &self.session_id,
        };
        match session.trim() {
            "" => "unknown",
            id => id,
        }
    }

    fn identity(&self) -> RecallIdentity<'_> {
        RecallIdentity {
            agent_id: self.agent_id.as_deref(),
            agent_type: self.agent_type.as_deref(),
            turn_id: None,
        }
    }

    fn event_log(&self, root: &Path) -> Result<Option<PathBuf>> {
        self.transcript_path
            .clone()
            .or_else(|| copilot_events::session_log(self.session()))
            .map(|log| copilot_events::resolve_event_log(root, &log))
            .transpose()
    }
}

impl CopilotHookKind {
    /// The name telemetry and session replay use for every provider, or `None`
    /// when another hook reports the same thing.
    fn event_name(self, input: &CopilotHookInput) -> Option<&'static str> {
        let in_subagent = input.agent_id.is_some();
        match self {
            Self::SessionStart => Some("SessionStart"),
            // The first and only request a subagent gets is its task.
            Self::UserPromptTransformed if in_subagent => Some("SubagentStart"),
            Self::UserPromptTransformed => Some("UserPromptSubmit"),
            Self::PostToolUse => Some("PostToolUse"),
            Self::PostToolUseFailure => Some("PostToolUseFailure"),
            Self::PreCompact => Some("PreCompact"),
            // Copilot runs both stop hooks for a subagent.
            Self::AgentStop if in_subagent => None,
            Self::AgentStop => Some("Stop"),
            Self::SubagentStop => Some("SubagentStop"),
            Self::SessionEnd => Some("SessionEnd"),
        }
    }

    fn capture_type(self) -> Option<&'static str> {
        match self {
            Self::PreCompact => Some("checkpoint"),
            Self::AgentStop => Some("outcome"),
            Self::SessionEnd => Some("session-summary"),
            _ => None,
        }
    }
}

pub fn run_hook(kind: CopilotHookKind, fallback_root: &Path) -> Result<()> {
    let input: CopilotHookInput =
        crate::integrations::read_bounded_json().context("failed to parse Copilot hook input")?;
    let root = match resolve_root(&input, fallback_root) {
        Ok(Some(root)) => root,
        // No Membrick install covers this folder: nothing to recall or capture.
        Ok(None) => return write_output(&json!({})),
        Err(error) => {
            tracing::warn!("Membrick Copilot hook skipped: {error:#}");
            return write_output(&json!({}));
        }
    };
    let started = Instant::now();
    let in_subagent = input.agent_id.is_some();
    let event_name = kind.event_name(&input);
    let budget_root = root.clone();
    let output = hook_settings::run_with_budget(
        hook_settings::hook_timeout_ms(&root),
        kind.capture_type().is_some(),
        move || {
            observe(kind, &input, &budget_root);
            handle_hook(kind, &input, &budget_root, MemoryBackend::Resident)
        },
    )
    .unwrap_or_else(|error| {
        tracing::warn!("Membrick Copilot hook failed open: {error:#}");
        json!({})
    });
    if let Some(event_name) = event_name {
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        write_timing_record(&root, kind, event_name, elapsed_ms, &output);
    }
    if kind == CopilotHookKind::SessionStart && !in_subagent {
        if let Some(notice) = crate::updater::take_update_notice() {
            // Copilot shows progress lines to the person, not to the model.
            write_output(&json!({"type": "progress", "message": notice}))?;
        }
    }
    write_output(&output)
}

fn write_output(output: &Value) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, output)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn write_timing_record(
    root: &Path,
    kind: CopilotHookKind,
    event_name: &str,
    elapsed_ms: f64,
    output: &Value,
) {
    let Some(path) = hook_settings::hook_timings_path(root) else {
        return;
    };
    let operation = match kind {
        CopilotHookKind::SessionStart | CopilotHookKind::UserPromptTransformed => "retrieve",
        _ if kind.capture_type().is_some() => "capture",
        _ => "observe",
    };
    let record = json!({
        "event_name": event_name,
        "operation": operation,
        "elapsed_ms": elapsed_ms,
        "has_context": output.as_object().is_some_and(|output| !output.is_empty()),
    });
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(format!("{record}\n").as_bytes());
    }
}

/// Note the session as active and record the event. Never breaks the hook.
fn observe(kind: CopilotHookKind, input: &CopilotHookInput, root: &Path) {
    let Some(event_name) = kind.event_name(input) else {
        return;
    };
    let session = input.session();
    let known_session = (session != "unknown").then_some(session);
    crate::integrations::provider_lifecycle::note_activity(root, PROVIDER.as_str(), known_session);
    let memory = crate::integrations::mcp_index::shared_memory_root(root);
    if let Some(session) = known_session.filter(|_| memory.exists()) {
        // A search without a session ID takes the active one.
        if kind == CopilotHookKind::SessionEnd {
            MemoryService::deactivate_session_at_path(&memory, PROVIDER.as_str(), session);
        } else {
            MemoryService::note_active_session_at_path(&memory, PROVIDER.as_str(), session);
        }
    }
    let payload = recorded_payload(input);
    if let Err(error) = record_event_if_enabled(PROVIDER, root, session, event_name, payload) {
        tracing::warn!("Membrick Copilot session recording failed open: {error:#}");
    }
}

/// The event under the field names that telemetry reads for every provider.
fn recorded_payload(input: &CopilotHookInput) -> Value {
    // Copilot joins server and tool with a dash. Telemetry links a search to
    // its results by the name that Claude Code and Codex give the tool.
    let tool_name = input.tool_name.as_deref().map(|name| {
        name.strip_prefix("membrick-")
            .map_or_else(|| name.to_string(), |tool| format!("mcp__membrick__{tool}"))
    });
    let tool_response = input
        .tool_result
        .as_ref()
        .map(|result| result.get("textResultForLlm").unwrap_or(result))
        .or(input.error.as_ref());
    json!({
        "prompt": input.prompt.as_deref().map(capture_text::strip_memory_context),
        "tool_name": tool_name,
        "tool_input": input.tool_args,
        "tool_response": tool_response,
        "response": input.response,
        "transcript_path": input.transcript_path,
        "agent_id": input.agent_id,
        "agent_type": input.agent_type,
        "cwd": input.cwd,
    })
}

fn handle_hook(
    kind: CopilotHookKind,
    input: &CopilotHookInput,
    root: &Path,
    backend: MemoryBackend,
) -> Result<Value> {
    let nothing = json!({});
    let Some(event_name) = kind.event_name(input) else {
        return Ok(nothing);
    };
    if let Some(document_type) = kind.capture_type() {
        if input.stop_hook_active {
            return Ok(nothing);
        }
        let Some(log) = input.event_log(root)? else {
            return Ok(nothing);
        };
        if kind == CopilotHookKind::AgentStop {
            copilot_events::wait_for_reply(&log);
            record_usage(input, root, &log);
        }
        if membrick_enabled(PROVIDER, root)? {
            capture(input, root, &log, document_type, backend)?;
        }
        return Ok(nothing);
    }
    if !membrick_enabled(PROVIDER, root)? || !automatic_retrieval_enabled(root) {
        return Ok(nothing);
    }
    let query = match kind {
        CopilotHookKind::SessionStart => SESSION_START_QUERY.to_string(),
        CopilotHookKind::UserPromptTransformed => {
            capture_text::retrieval_query(input.prompt.as_deref().unwrap_or_default())
        }
        // Tool hooks are recorded; they never retrieve.
        _ => return Ok(nothing),
    };
    let context = recalled_context(
        root,
        PROVIDER.as_str(),
        event_name,
        input.session(),
        &query,
        input.identity(),
        backend,
    )?;
    Ok(match (context, &input.transformed_prompt) {
        (None, _) => nothing,
        (Some(context), _) if kind == CopilotHookKind::SessionStart => {
            json!({"additionalContext": context})
        }
        // The answer replaces the whole text for the model, so it has to
        // start with what was there.
        (Some(context), Some(prompt)) => {
            json!({"modifiedTransformedPrompt": format!("{prompt}\n\n{context}")})
        }
        (Some(_), None) => nothing,
    })
}

fn record_usage(input: &CopilotHookInput, root: &Path, log: &Path) {
    let recorded = record_transcript_usage_if_available(
        PROVIDER,
        root,
        input.session(),
        Some(log),
        None,
        None,
        None,
        "copilot-transcript",
    );
    if let Err(error) = recorded {
        tracing::warn!("Copilot usage capture failed open: {error:#}");
    }
}

/// Hand the log to the resident, which stores what was added since the last
/// capture and retries on its own if that fails.
fn capture(
    input: &CopilotHookInput,
    root: &Path,
    log: &Path,
    document_type: &str,
    backend: MemoryBackend,
) -> Result<()> {
    let session_id = input.session();
    if backend.is_resident() {
        return crate::integrations::mcp_tools::submit_transcript_capture(
            root,
            PROVIDER.as_str(),
            document_type,
            json!({
                "session_id": session_id,
                "transcript_path": log,
                "cwd": root.canonicalize()?,
            }),
        );
    }
    let state_dir = crate::integrations::session_recording::provider_state_dir(PROVIDER, root);
    transcript_cursor::replay_batches(&state_dir, session_id, log, |slice| {
        let documents = copilot_events::capture_documents(root, session_id, document_type, slice)?;
        if documents.is_empty() {
            return Ok(());
        }
        crate::integrations::mcp_tools::upsert_hook_documents_with_backend(
            root,
            PROVIDER.as_str(),
            session_id,
            documents,
            backend,
        )
    })?;
    Ok(())
}

fn resolve_root(input: &CopilotHookInput, fallback: &Path) -> Result<Option<PathBuf>> {
    let start = match input.cwd.as_os_str().is_empty() {
        true => fallback,
        false => input.cwd.as_path(),
    };
    crate::state_paths::find_project_root(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Project(PathBuf);
    impl Project {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("membrick-copilot-hook-{}-{id}", std::process::id()));
            std::fs::create_dir_all(root.join(".membrick")).unwrap();
            Self(root.canonicalize().unwrap())
        }
        fn run(&self, kind: CopilotHookKind, input: Value) -> Value {
            let input: CopilotHookInput = serde_json::from_value(input).unwrap();
            handle_hook(kind, &input, &self.0, MemoryBackend::InProcess).unwrap()
        }
        fn write_turn(&self, turn: &str, request: &str, reply: &str) -> PathBuf {
            let path = self.0.join("events.jsonl");
            let mut text = std::fs::read_to_string(&path).unwrap_or_default();
            for event in [
                json!({"type":"user.message","data":{"content":request,"interactionId":turn}}),
                json!({"type":"assistant.message","data":{"content":reply}}),
                json!({"type":"assistant.turn_end","data":{}}),
            ] {
                text.push_str(&format!("{event}\n"));
            }
            std::fs::write(&path, text).unwrap();
            path
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_turn_is_added_to_a_later_request() {
        let project = Project::new();
        let log = project.write_turn("t1", "Which queue?", "The zephyr queue is a ring buffer.");
        let stop = json!({"sessionId":"s1","transcriptPath":log,"stop_hook_active":false});
        assert_eq!(project.run(CopilotHookKind::AgentStop, stop), json!({}));

        let prompt = json!({"sessionId":"s2","prompt":"Explain the zephyr queue",
            "transformedPrompt":"<current_datetime>now</current_datetime>\nExplain the zephyr queue"});
        let output = project.run(CopilotHookKind::UserPromptTransformed, prompt);
        let text = output["modifiedTransformedPrompt"].as_str().unwrap();
        assert!(text.starts_with("<current_datetime>now"), "{text}");
        assert!(text.contains("ring buffer"), "{text}");

        let start = project.run(CopilotHookKind::SessionStart, json!({"sessionId":"s3"}));
        assert!(start.get("modifiedTransformedPrompt").is_none());
    }

    #[test]
    fn a_request_without_memories_is_left_as_it_is() {
        let project = Project::new();
        let prompt =
            json!({"sessionId":"s","prompt":"hello there","transformedPrompt":"hello there"});
        let output = project.run(CopilotHookKind::UserPromptTransformed, prompt);
        assert_eq!(output, json!({}));
    }

    #[test]
    fn hooks_of_a_subagent_belong_to_the_session_that_started_it() {
        let input: CopilotHookInput = serde_json::from_value(
            json!({"sessionId":"agent","agentId":"agent","parentAgentId":"main"}),
        )
        .unwrap();
        assert_eq!(input.session(), "main");
        assert_eq!(CopilotHookKind::AgentStop.event_name(&input), None);
        assert_eq!(
            CopilotHookKind::UserPromptTransformed.event_name(&input),
            Some("SubagentStart")
        );
        // `subagentStop` runs in the parent and already names the session.
        let input: CopilotHookInput = serde_json::from_value(
            json!({"sessionId":"main","agentId":"agent","parentAgentId":"main"}),
        )
        .unwrap();
        assert_eq!(input.session(), "main");
    }

    #[test]
    fn tool_events_use_the_names_telemetry_reads() {
        let input: CopilotHookInput = serde_json::from_value(json!({
            "sessionId":"s","toolName":"membrick-search","toolArgs":{"query":"paint"},
            "toolResult":{"resultType":"success","textResultForLlm":"{\"search_id\":\"mcp:1\"}"},
        }))
        .unwrap();
        let payload = recorded_payload(&input);
        assert_eq!(payload["tool_name"], "mcp__membrick__search");
        assert_eq!(payload["tool_input"]["query"], "paint");
        assert_eq!(payload["tool_response"], "{\"search_id\":\"mcp:1\"}");
    }
}
