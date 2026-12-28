//! Antigravity lifecycle-hook adapter.

use super::agy_transcript;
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
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyHookKind {
    SessionStart,
    PreToolUse,
    PostToolUse,
    PreInvocation,
    PostInvocation,
    Stop,
}

impl AgyHookKind {
    pub fn event_name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PreInvocation => "PreInvocation",
            Self::PostInvocation => "PostInvocation",
            Self::Stop => "Stop",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AgyHookInput {
    conversation_id: String,
    workspace_paths: Vec<PathBuf>,
    #[serde(alias = "transcript_path")]
    transcript_path: Option<PathBuf>,
    /// Which model call of the turn this is, from 0.
    invocation_num: u64,
    last_user_input: Option<String>,
    tool_call: Option<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl AgyHookInput {
    /// AGY has no hook for a new prompt. It runs `PreInvocation` before every
    /// model call, and the first call of a turn is the one that follows one.
    fn starts_turn(&self, kind: AgyHookKind) -> bool {
        kind == AgyHookKind::PreInvocation && self.invocation_num == 0
    }

    fn session_id(&self) -> &str {
        match self.conversation_id.trim() {
            "" => "unknown",
            id => id,
        }
    }

    /// What the person asked for in this turn.
    fn request(&self, root: &Path) -> String {
        let sent = |key: &str| self.extra.get(key).and_then(Value::as_str);
        let request = self
            .last_user_input
            .as_deref()
            .or_else(|| sent("prompt"))
            .or_else(|| sent("userPrompt"))
            .map(agy_transcript::clean_user_prompt)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                let transcript = self.transcript_path.as_deref()?;
                let path = agy_transcript::resolve_transcript_path(root, transcript).ok()?;
                agy_transcript::latest_user_prompt(&path)
            });
        capture_text::retrieval_query(&request.unwrap_or_default())
    }
}

/// AGY parses hook output strictly: an unknown key makes all of it invalid.
#[derive(Debug, Clone, Default, Serialize)]
struct AgyHookOutput {
    #[serde(rename = "injectSteps", skip_serializing_if = "Vec::is_empty")]
    inject_steps: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<&'static str>,
}

pub fn run_hook(kind: AgyHookKind, fallback_root: &Path) -> Result<()> {
    let raw: Value =
        crate::integrations::read_bounded_json().context("failed to parse AGY hook input")?;
    let input: AgyHookInput =
        serde_json::from_value(raw.clone()).context("failed to decode AGY hook input")?;
    let root = match resolve_root(&input, fallback_root) {
        Ok(Some(root)) => root,
        // No Membrick install covers this folder: nothing to recall or capture.
        Ok(None) => return write_output(kind, AgyHookOutput::default()),
        Err(error) => {
            tracing::warn!("Membrick AGY hook skipped: {error:#}");
            return write_output(kind, AgyHookOutput::default());
        }
    };
    let started = Instant::now();
    let shows_notice = kind == AgyHookKind::SessionStart || input.starts_turn(kind);
    let mut output = run_with_budget(kind, input, raw, &root).unwrap_or_else(|error| {
        tracing::warn!("Membrick AGY hook failed open: {error:#}");
        AgyHookOutput::default()
    });
    write_timing_record(
        &root,
        kind,
        started.elapsed().as_secs_f64() * 1000.0,
        &output,
    );
    if shows_notice {
        if let Some(notice) = crate::updater::take_update_notice() {
            // Shown to the person; the model reads nothing.
            output.inject_steps.push(json!({
                "systemMessage": {"systemMessage": "", "metadata": {"user_markdown": notice}}
            }));
        }
    }
    write_output(kind, output)
}

fn write_output(kind: AgyHookKind, mut output: AgyHookOutput) -> Result<()> {
    if kind == AgyHookKind::PreToolUse {
        // Membrick never gates a tool, and says so rather than leaving the
        // decision out.
        output.decision = Some("allow");
    }
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &output)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn run_with_budget(
    kind: AgyHookKind,
    input: AgyHookInput,
    raw: Value,
    root: &Path,
) -> Result<AgyHookOutput> {
    let root = root.to_path_buf();
    hook_settings::run_with_budget(
        hook_settings::hook_timeout_ms(&root),
        kind == AgyHookKind::Stop,
        move || {
            observe(kind, &input, raw, &root);
            handle_hook_with_backend(kind, &input, &root, MemoryBackend::Resident)
        },
    )
    .with_context(|| format!("Membrick {} hook", kind.event_name()))
}

fn write_timing_record(root: &Path, kind: AgyHookKind, elapsed_ms: f64, output: &AgyHookOutput) {
    let Some(path) = hook_settings::hook_timings_path(root) else {
        return;
    };
    let operation = match kind {
        AgyHookKind::SessionStart | AgyHookKind::PreInvocation => "retrieve",
        AgyHookKind::PreToolUse | AgyHookKind::PostToolUse | AgyHookKind::PostInvocation => {
            "observe"
        }
        AgyHookKind::Stop => "capture",
    };
    let context_bytes: usize = output
        .inject_steps
        .iter()
        .filter_map(|step| step.pointer("/systemMessage/systemMessage")?.as_str())
        .map(str::len)
        .sum();
    let record = json!({
        "event_name": kind.event_name(),
        "operation": operation,
        "elapsed_ms": elapsed_ms,
        "context_bytes": context_bytes,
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
fn observe(kind: AgyHookKind, input: &AgyHookInput, raw: Value, root: &Path) {
    let provider = RecordingProvider::Agy;
    let known_session = (!input.conversation_id.trim().is_empty()).then(|| input.session_id());
    crate::integrations::provider_lifecycle::note_activity(root, provider.as_str(), known_session);
    // A search without a session ID takes this one. The session stays active
    // after `Stop`, which AGY runs at the end of every turn, not of the session.
    let memory = crate::integrations::mcp_index::shared_memory_root(root);
    if let Some(session_id) = known_session.filter(|_| memory.exists()) {
        MemoryService::note_active_session_at_path(&memory, provider.as_str(), session_id);
    }
    let (event_name, payload) = recorded_event(kind, input, raw);
    if let Err(error) =
        record_event_if_enabled(provider, root, input.session_id(), event_name, payload)
    {
        tracing::warn!("Membrick AGY session recording failed open: {error:#}");
    }
}

/// The event under the names that telemetry and session replay read for every
/// provider. The start of a turn is recorded as the prompt that it is.
fn recorded_event(
    kind: AgyHookKind,
    input: &AgyHookInput,
    mut raw: Value,
) -> (&'static str, Value) {
    let mut event_name = kind.event_name();
    if let Some(request) = input
        .last_user_input
        .as_deref()
        .filter(|_| input.starts_turn(kind))
    {
        event_name = "UserPromptSubmit";
        raw["prompt"] = agy_transcript::clean_user_prompt(request).into();
    }
    if let Some(call) = &input.tool_call {
        raw["tool_name"] = call.get("name").cloned().unwrap_or_default();
        raw["tool_input"] = call.get("args").cloned().unwrap_or_default();
    }
    (event_name, raw)
}

fn handle_hook_with_backend(
    kind: AgyHookKind,
    input: &AgyHookInput,
    root: &Path,
    backend: MemoryBackend,
) -> Result<AgyHookOutput> {
    if kind == AgyHookKind::Stop {
        record_usage(input, root);
    }
    if !membrick_enabled(RecordingProvider::Agy, root)? {
        return Ok(AgyHookOutput::default());
    }
    let (event_name, query) = match kind {
        AgyHookKind::Stop => {
            capture(input, root, backend)?;
            return Ok(AgyHookOutput::default());
        }
        _ if !automatic_retrieval_enabled(root) => return Ok(AgyHookOutput::default()),
        AgyHookKind::SessionStart => (kind.event_name(), SESSION_START_QUERY.to_string()),
        _ if input.starts_turn(kind) => ("UserPromptSubmit", input.request(root)),
        // Tool hooks and later model calls are recorded; they never retrieve.
        _ => return Ok(AgyHookOutput::default()),
    };
    let context = recalled_context(
        root,
        RecordingProvider::Agy.as_str(),
        event_name,
        input.session_id(),
        &query,
        RecallIdentity::default(),
        backend,
    )?;
    Ok(AgyHookOutput {
        inject_steps: context
            .map(|context| json!({"systemMessage": {"systemMessage": context}}))
            .into_iter()
            .collect(),
        decision: None,
    })
}

fn record_usage(input: &AgyHookInput, root: &Path) {
    let Some(transcript) = input.transcript_path.as_deref() else {
        return;
    };
    let recorded = agy_transcript::resolve_transcript_path(root, transcript).and_then(|path| {
        record_transcript_usage_if_available(
            RecordingProvider::Agy,
            root,
            input.session_id(),
            Some(&path),
            None,
            None,
            None,
            "agy-transcript",
        )
    });
    if let Err(error) = recorded {
        tracing::warn!("AGY transcript usage capture failed open: {error:#}");
    }
}

/// Hand the transcript to the resident, which stores what was added since the
/// last capture and retries on its own if that fails.
fn capture(input: &AgyHookInput, root: &Path, backend: MemoryBackend) -> Result<()> {
    let Some(transcript) = input.transcript_path.as_deref() else {
        return Ok(());
    };
    let transcript = agy_transcript::resolve_transcript_path(root, transcript)?;
    let provider = RecordingProvider::Agy;
    let session_id = input.session_id();
    if backend.is_resident() {
        return crate::integrations::mcp_tools::submit_transcript_capture(
            root,
            provider.as_str(),
            "outcome",
            json!({
                "session_id": session_id,
                "transcript_path": transcript,
                "cwd": root.canonicalize()?,
            }),
        );
    }
    let state_dir = crate::integrations::session_recording::provider_state_dir(provider, root);
    transcript_cursor::replay_batches(&state_dir, session_id, &transcript, |slice| {
        let documents = agy_transcript::capture_documents(root, session_id, "outcome", slice)?;
        if documents.is_empty() {
            return Ok(());
        }
        crate::integrations::mcp_tools::upsert_hook_documents_with_backend(
            root,
            provider.as_str(),
            session_id,
            documents,
            backend,
        )
    })?;
    Ok(())
}

fn resolve_root(input: &AgyHookInput, fallback: &Path) -> Result<Option<PathBuf>> {
    let start = input
        .workspace_paths
        .first()
        .map_or(fallback, PathBuf::as_path);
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
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!("membrick-agy-hook-{nanos}-{id}"));
            std::fs::create_dir_all(root.join(".membrick")).unwrap();
            Self(root.canonicalize().unwrap())
        }

        /// A payload with the fields AGY 1.6.4 sends.
        fn input(&self, extra: Value) -> AgyHookInput {
            let mut payload = json!({
                "conversationId": "9a4af735",
                "rootConversationId": "9a4af735",
                "cwd": self.0,
                "workspacePaths": [self.0],
                "transcriptPath": self.0.join("transcript_full.jsonl"),
                "artifactDirectoryPath": self.0,
                "modelName": "gemini",
                "lastUserInput": "Why does the zephyr module use a ring buffer?",
            });
            for (key, value) in extra.as_object().unwrap() {
                payload[key] = value.clone();
            }
            serde_json::from_value(payload).unwrap()
        }

        fn append(&self, steps: &[Value]) {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.join("transcript_full.jsonl"))
                .unwrap();
            for step in steps {
                writeln!(file, "{step}").unwrap();
            }
        }

        fn hook(&self, kind: AgyHookKind, extra: Value) -> AgyHookOutput {
            handle_hook_with_backend(kind, &self.input(extra), &self.0, MemoryBackend::InProcess)
                .unwrap()
        }

        fn search(&self, query: &str) -> Vec<Value> {
            crate::integrations::mcp_tools::search_hook_documents_with_backend(
                &self.0,
                "agy",
                Some("another-session"),
                query,
                10,
                MemoryBackend::InProcess,
            )
            .unwrap()["results"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        }
    }
    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn first_turn() -> Vec<Value> {
        vec![
            json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nWhy does the zephyr module use a ring buffer?\n</USER_REQUEST>"}),
            json!({"step_index":1,"type":"RUN_COMMAND","content":"quokkaoutput 42\napi_key=supersecret99"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","content":"The zephyr locks were slow, so a ring buffer replaced them.","input_tokens":1200,"cache_read_tokens":0,"output_tokens":40}),
        ]
    }

    #[test]
    fn a_turn_is_saved_and_recalled_once_in_the_next_one() {
        let project = Project::new();
        project.append(&first_turn());
        assert!(project
            .hook(AgyHookKind::Stop, json!({}))
            .decision
            .is_none());

        let output = project.hook(AgyHookKind::PreInvocation, json!({"invocationNum": 0}));
        let context = output.inject_steps[0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(context.contains("a ring buffer replaced them"), "{context}");
        assert!(context.contains("Memory status:"), "{context}");
        assert!(!context.contains("supersecret99"), "{context}");

        for (kind, extra) in [
            (AgyHookKind::PreInvocation, json!({"invocationNum": 1})),
            (AgyHookKind::PostInvocation, json!({"invocationNum": 0})),
            (AgyHookKind::PreToolUse, json!({"toolCall": {"name": "ls"}})),
        ] {
            assert!(project.hook(kind, extra).inject_steps.is_empty());
        }
    }

    #[test]
    fn every_turn_is_a_memory_with_its_request_and_reply() {
        let project = Project::new();
        project.append(&first_turn());
        project.hook(AgyHookKind::Stop, json!({}));
        project.append(&[
            json!({"step_index":3,"type":"USER_INPUT","content":"Name the wombat timeout."}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","content":"The wombat timeout is 30 seconds."}),
        ]);
        project.hook(AgyHookKind::Stop, json!({}));

        let results = project.search("quokkaoutput");
        let turn = results
            .iter()
            .find(|result| result["content"].as_str().unwrap().contains("quokkaoutput"))
            .unwrap();
        assert!(!turn["content"].as_str().unwrap().contains("wombat"));
        let shown = turn.to_string();
        assert!(shown.contains("a ring buffer replaced them"), "{shown}");
        assert!(turn["source"].as_str().unwrap().starts_with("agy://"));
        assert!(project
            .search("wombat timeout")
            .iter()
            .any(|result| result["content"]
                .as_str()
                .unwrap()
                .contains("wombat timeout is 30")));
    }

    #[test]
    fn a_new_session_is_reminded_of_earlier_work() {
        let project = Project::new();
        assert!(project
            .hook(AgyHookKind::SessionStart, json!({}))
            .inject_steps
            .is_empty());
        project.append(&[
            json!({"step_index":0,"type":"USER_INPUT","content":"List the decisions."}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","content":"The decisions and changes are implemented."}),
        ]);
        project.hook(AgyHookKind::Stop, json!({}));
        let output = project.hook(AgyHookKind::SessionStart, json!({"conversationId": "new"}));
        assert!(output.inject_steps[0].to_string().contains("implemented"));
    }

    #[test]
    fn the_request_falls_back_to_the_transcript() {
        let project = Project::new();
        project.append(&first_turn());
        for (extra, request) in [
            (
                json!({"lastUserInput": "<USER_REQUEST>\nsent\n</USER_REQUEST>"}),
                "sent",
            ),
            (json!({"lastUserInput": null, "prompt": "older"}), "older"),
            (
                json!({"lastUserInput": ""}),
                "Why does the zephyr module use a ring buffer?",
            ),
        ] {
            assert_eq!(project.input(extra).request(&project.0), request);
        }
    }

    #[test]
    fn events_are_recorded_under_shared_names() {
        let project = Project::new();
        let recorded = |kind, extra| recorded_event(kind, &project.input(extra), json!({}));
        let (name, payload) = recorded(AgyHookKind::PreInvocation, json!({}));
        assert_eq!(name, "UserPromptSubmit");
        assert!(payload["prompt"].as_str().unwrap().contains("ring buffer"));
        let (name, _) = recorded(AgyHookKind::PreInvocation, json!({"invocationNum": 2}));
        assert_eq!(name, "PreInvocation");
        let (name, payload) = recorded(
            AgyHookKind::PreToolUse,
            json!({"toolCall": {"id": "1", "name": "run_command", "args": {"CommandLine": "ls"}}}),
        );
        assert_eq!(name, "PreToolUse");
        assert_eq!(payload["tool_name"], "run_command");
        assert_eq!(payload["tool_input"]["CommandLine"], "ls");
    }

    #[test]
    fn stop_reads_the_token_counts_of_the_last_reply() {
        let project = Project::new();
        project.append(&first_turn());
        project.hook(AgyHookKind::Stop, json!({}));
        let status = crate::telemetry::provider_lifecycle_status(&project.0, "agy")
            .unwrap()
            .expect("AGY Stop must emit provider telemetry");
        let usage = status
            .events
            .iter()
            .find(|event| event.event == "TurnUsage")
            .expect("AGY Stop must emit TurnUsage");
        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.output_tokens, Some(40));
    }

    #[test]
    fn observe_only_captures_without_recalling() {
        let project = Project::new();
        std::fs::write(
            project.0.join(".membrick/settings.toml"),
            "[hooks]\nobserve_only = true\n",
        )
        .unwrap();
        project.append(&first_turn());
        project.hook(AgyHookKind::Stop, json!({}));
        assert!(!project.search("zephyr").is_empty());
        for kind in [AgyHookKind::SessionStart, AgyHookKind::PreInvocation] {
            assert!(project.hook(kind, json!({})).inject_steps.is_empty());
        }
    }

    #[test]
    fn the_recorded_transcript_of_the_fixture_is_captured() {
        let project = Project::new();
        let transcript = include_str!("../../../tests/fixtures/runtime_transcripts/agy.jsonl");
        std::fs::write(project.0.join("transcript_full.jsonl"), transcript).unwrap();
        project.hook(AgyHookKind::Stop, json!({}));
        let results = project.search("routing fallback default route");
        assert!(results.iter().any(|result| result["content"]
            .as_str()
            .unwrap()
            .contains("default route")));
    }
}
