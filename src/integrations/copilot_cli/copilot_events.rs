//! Reads the event log of a Copilot CLI session: where it may live, what each
//! event says, and the memories one captured slice becomes.

use crate::ids::stable_doc_id_from_source;
use crate::integrations::session_recording::RecordingProvider;
use crate::integrations::{capture_text, transcript_cursor};
use crate::source::SourceDocument;
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const EVENT_LOG: &str = "events.jsonl";
/// Copilot starts the stop hook and writes the reply at the same time. The
/// reply lands within milliseconds.
const REPLY_WAIT: Duration = Duration::from_millis(500);
const REPLY_POLL: Duration = Duration::from_millis(10);
const REPLY_TAIL_BYTES: u64 = 1024 * 1024;

fn state_dir(copilot_home: &Path) -> PathBuf {
    copilot_home.join("session-state")
}

/// The event log of a session, for hooks that do not send its path.
pub(super) fn session_log(session_id: &str) -> Option<PathBuf> {
    let mut parts = Path::new(session_id).components();
    let is_one_name = matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none();
    let home = super::copilot_home().ok()?;
    is_one_name.then(|| state_dir(&home).join(session_id).join(EVENT_LOG))
}

/// Resolve an event log path sent by a hook. It has to be inside the project
/// or Copilot's own folder of sessions.
pub(super) fn resolve_event_log(root: &Path, log: &Path) -> Result<PathBuf> {
    resolve_within(root, log, &state_dir(&super::copilot_home()?))
}

fn resolve_within(root: &Path, log: &Path, sessions: &Path) -> Result<PathBuf> {
    let (resolved, allowed) = match log.canonicalize() {
        Ok(resolved) => {
            let inside = |folder: &Path| {
                folder
                    .canonicalize()
                    .is_ok_and(|folder| resolved.starts_with(folder))
            };
            let allowed = inside(root) || inside(sessions);
            (resolved, allowed)
        }
        // Copilot's sandbox hides this folder from hooks. The resident runs
        // outside of it and resolves the path again before reading.
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            let plain = log
                .components()
                .all(|part| !matches!(part, Component::ParentDir | Component::CurDir));
            (log.to_path_buf(), plain && log.starts_with(sessions))
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to resolve Copilot log {}", log.display()))
        }
    };
    anyhow::ensure!(
        allowed,
        "Copilot log is outside the project and Copilot's session folder: {}",
        resolved.display()
    );
    Ok(resolved)
}

/// Wait until the reply that ends the turn is in the log, so that the turn is
/// stored whole. The resident picks up text that comes later than this.
pub(super) fn wait_for_reply(log: &Path) {
    let deadline = Instant::now() + REPLY_WAIT;
    while matches!(turn_is_open(log), Ok(true)) && Instant::now() < deadline {
        std::thread::sleep(REPLY_POLL);
    }
}

fn turn_is_open(log: &Path) -> Result<bool> {
    let mut file = std::fs::File::open(log)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(REPLY_TAIL_BYTES)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    let last = tail.lines().rev().find_map(|line| {
        let event = serde_json::from_str::<Value>(line).ok()?;
        match (agent_id(&event), event_type(&event)) {
            (None, "assistant.turn_start") => Some(true),
            (None, "assistant.turn_end") => Some(false),
            _ => None,
        }
    });
    Ok(last.unwrap_or(false))
}

fn event_type(event: &Value) -> &str {
    event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The subagent an event belongs to. The main agent's events name none.
fn agent_id(event: &Value) -> Option<&str> {
    event
        .get("agentId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
}

struct Message {
    role: &'static str,
    content: String,
}

/// One event as messages. Only what was said or done is read. The log also
/// holds instructions, hook output and summaries of what it already has.
fn event_messages(event: &Value) -> Vec<Message> {
    let data = event.get("data").unwrap_or(&Value::Null);
    let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default();
    let parts = match event_type(event) {
        // `transformedContent` is what the model got, recalled memory included.
        "user.message" => vec![("user", capture_text::strip_memory_context(text("content")))],
        // Reasoning gets a label of its own: what follows it in the same
        // message would count as reasoning too, not as the reply.
        "assistant.message" => vec![
            ("assistant", reasoning(text("reasoningText"))),
            ("assistant", reply(data, text("content"))),
        ],
        "tool.execution_complete" => vec![("tool", tool_output(data))],
        _ => vec![],
    };
    parts
        .into_iter()
        .map(|(role, content)| Message {
            role,
            content: capture_text::redact_credential_lines(content.trim()),
        })
        .filter(|message| !message.content.is_empty())
        .collect()
}

fn reasoning(text: &str) -> String {
    match text.trim() {
        "" => String::new(),
        text => format!(
            "[thinking] {}",
            capture_text::clip(text, capture_text::MAX_REASONING_BYTES)
        ),
    }
}

/// The words of a model reply, then its tool calls.
fn reply(data: &Value, text: &str) -> String {
    let mut parts = vec![capture_text::strip_memory_context(text).trim().to_string()];
    for call in data
        .get("toolRequests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        parts.push(capture_text::tool_call_text(
            call.get("name").and_then(Value::as_str).unwrap_or("tool"),
            call.get("arguments").unwrap_or(&Value::Null),
        ));
    }
    parts.join("\n").trim().to_string()
}

fn tool_output(data: &Value) -> String {
    let output = data
        .pointer("/result/content")
        .or_else(|| data.pointer("/error/message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let output = capture_text::strip_memory_context(output);
    if output.trim().is_empty() {
        return String::new();
    }
    capture_text::tool_result_text(&Value::String(output))
}

/// The turn a slice belongs to. A batch never spans turns, so this is the
/// request inside the slice, or the one before it.
fn slice_turn(slice: &transcript_cursor::TranscriptSlice) -> Option<String> {
    slice
        .text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|event| transcript_cursor::transcript_prompt_id(&event))
        .or_else(|| slice.prompt_id.clone())
}

/// The memories of one captured slice: the turn, one for each subagent that
/// worked in it, and the session's context document.
pub(crate) fn capture_documents(
    root: &Path,
    session_id: &str,
    document_type: &str,
    slice: &transcript_cursor::TranscriptSlice,
) -> Result<Vec<SourceDocument>> {
    // Subagents write to the log of the session that started them. The main
    // agent, without an ID, sorts first.
    let mut agents: BTreeMap<Option<String>, Vec<Message>> = BTreeMap::new();
    for line in slice.text.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let messages = event_messages(&event);
        if !messages.is_empty() {
            agents
                .entry(agent_id(&event).map(str::to_string))
                .or_default()
                .extend(messages);
        }
    }
    if agents.is_empty() {
        return Ok(Vec::new());
    }
    let project_id = stable_doc_id_from_source(&root.canonicalize()?.to_string_lossy())
        .trim_start_matches("doc:")
        .to_string();
    let mut documents = Vec::new();
    for (agent, messages) in agents {
        let mut document = session_document(
            &project_id,
            session_id,
            document_type,
            labeled_text(document_type, &messages),
        );
        let mut identity = format!("{}/turn-{}", document.source, slice.start);
        // A subagent has a request and a reply of its own, so its work is a
        // turn of its own and not part of what the person asked.
        let turn = match agent {
            Some(agent) => {
                identity.push_str(&format!("/agent-{agent}"));
                document.filters.insert("agent_id".into(), agent.clone());
                Some(agent)
            }
            None => slice_turn(slice),
        };
        document.doc_id = stable_doc_id_from_source(&identity);
        if let Some(turn) = turn {
            document.filters.insert("turn_id".into(), turn);
        }
        document
            .filters
            .insert("semantic_scope".into(), format!("project:{project_id}"));
        documents.push(document);
    }
    let mut context = session_document(
        &project_id,
        session_id,
        "session-context",
        format!("Session {session_id} context. The latest searchable turn is linked."),
    );
    context.links = vec![documents[0].doc_id.clone()];
    documents.push(context);
    for document in &mut documents {
        transcript_cursor::assign_session_epoch(document, slice.epoch);
    }
    Ok(documents)
}

fn labeled_text(document_type: &str, messages: &[Message]) -> String {
    let mut content = format!(
        "Copilot CLI {document_type}\nMemory type: {document_type}\n\
         Parsed transcript messages in source order. Credentials are redacted."
    );
    for (index, message) in messages.iter().enumerate() {
        content.push_str(&format!(
            "\nMessage {} [{}]:\n{}",
            index + 1,
            message.role,
            message.content
        ));
    }
    content
}

fn session_document(
    project_id: &str,
    session_id: &str,
    document_type: &str,
    content: String,
) -> SourceDocument {
    let provider = RecordingProvider::Copilot.as_str();
    let source = format!(
        "{}{project_id}/{session_id}/{document_type}",
        crate::provider_sources::source_prefix(provider)
    );
    SourceDocument {
        doc_id: stable_doc_id_from_source(&source),
        source,
        doc_length: content.len(),
        content: content.into(),
        concept: document_type.to_string(),
        group_id: Some(format!(
            "{}{project_id}:{session_id}",
            crate::provider_sources::session_tag(provider)
        )),
        headings: vec![document_type.to_string()],
        links: Vec::new(),
        timestamp: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)),
        author_agent: Some(provider.to_string()),
        filters: BTreeMap::from([
            ("provider".to_string(), provider.to_string()),
            ("project_id".to_string(), project_id.to_string()),
            ("session_id".to_string(), session_id.to_string()),
            ("document_type".to_string(), document_type.to_string()),
        ]),
        key_phrases: Vec::new(),
        key_phrase_extraction_hash: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log(events: &[Value]) -> String {
        events.iter().map(|event| format!("{event}\n")).collect()
    }

    fn user(turn: &str, text: &str) -> Value {
        json!({"type":"user.message","data":{"content":text,"interactionId":turn,"turnId":"0",
            "transformedContent":format!("{text}\n<membrick-memory>\nrecalledword\n</membrick-memory>")}})
    }

    fn captured(events: &[Value]) -> Vec<SourceDocument> {
        let slice = transcript_cursor::TranscriptSlice::for_test(&log(events));
        capture_documents(&std::env::temp_dir(), "session", "outcome", &slice).unwrap()
    }

    #[test]
    fn a_turn_holds_what_was_said_and_done_and_nothing_injected() {
        let documents = captured(&[
            json!({"type":"system.message","data":{"content":"systemword"}}),
            json!({"type":"hook.end","data":{"output":{"additionalContext":"recalledword"}}}),
            user("turn-a", "Why is the hull teal?"),
            json!({"type":"assistant.message","data":{"content":"","reasoningText":"look it up","turnId":"0",
                "toolRequests":[{"name":"bash","arguments":{"command":"cat paint.md"}}]}}),
            json!({"type":"tool.execution_complete","data":{"success":true,
                "result":{"content":"teal hides algae\napi_key=supersecret99"}}}),
            json!({"type":"tool.execution_complete","data":{"success":false,
                "error":{"message":"permission denied"}}}),
            json!({"type":"assistant.message","data":{"content":"Teal hides the algae.","turnId":"1"}}),
        ]);
        assert_eq!(documents.len(), 2, "the turn and the session context");
        let turn = &documents[0];
        let text = turn.content.to_string();
        for expected in [
            "[user]:\nWhy is the hull teal?",
            "[thinking] look it up",
            "cat paint.md",
            "teal hides algae",
            "permission denied",
            "[assistant]:\nTeal hides the algae.",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        for hidden in ["systemword", "recalledword", "supersecret99"] {
            assert!(!text.contains(hidden), "{hidden} was stored: {text}");
        }
        assert_eq!(turn.filters["turn_id"], "turn-a");
        assert_eq!(turn.filters["provider"], "copilot");
        assert_eq!(documents[1].links, [turn.doc_id.clone()]);
    }

    #[test]
    fn the_work_of_a_subagent_is_a_turn_of_its_own() {
        let mut task = user("turn-a", "Count the wrecks.");
        task["agentId"] = "agent-1".into();
        let documents = captured(&[
            user("turn-a", "Ask a helper."),
            task,
            json!({"type":"assistant.message","agentId":"agent-1","data":{"content":"Seven wrecks."}}),
            json!({"type":"assistant.message","data":{"content":"The helper says seven."}}),
        ]);
        let turns: Vec<_> = documents[..2]
            .iter()
            .map(|d| (d.filters["turn_id"].as_str(), d.content.to_string()))
            .collect();
        assert_eq!((turns[0].0, turns[1].0), ("turn-a", "agent-1"));
        assert!(!turns[0].1.contains("Count the wrecks."));
        assert!(turns[1].1.contains("Count the wrecks.") && turns[1].1.contains("Seven wrecks."));
        assert_ne!(documents[0].doc_id, documents[1].doc_id);
    }

    #[test]
    fn only_the_project_and_the_session_folder_can_be_read() {
        let base =
            std::env::temp_dir().join(format!("membrick-copilot-log-{}", std::process::id()));
        let (root, sessions, other) = (base.join("p"), base.join("s"), base.join("o"));
        for folder in [&root, &sessions, &other] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join(EVENT_LOG), "{}\n").unwrap();
        }
        let resolve = |folder: &Path| resolve_within(&root, &folder.join(EVENT_LOG), &sessions);
        assert!(resolve(&root).is_ok());
        assert!(resolve(&sessions).is_ok());
        assert!(resolve(&other).is_err());
        assert!(resolve(&sessions.join("../o")).is_err());
        std::fs::remove_dir_all(base).unwrap();
        assert!(session_log("../other").is_none());
    }

    #[test]
    fn the_stop_hook_waits_for_the_reply() {
        let path = std::env::temp_dir().join(format!("membrick-reply-{}", std::process::id()));
        let start = json!({"type":"assistant.turn_start","data":{"turnId":"0"}});
        std::fs::write(&path, log(&[start.clone()])).unwrap();
        assert!(turn_is_open(&path).unwrap());
        let helper = json!({"type":"assistant.turn_end","agentId":"agent-1","data":{}});
        std::fs::write(&path, log(&[start.clone(), helper])).unwrap();
        assert!(
            turn_is_open(&path).unwrap(),
            "a subagent ended, not the turn"
        );
        let writer = {
            let (path, end) = (path.clone(), json!({"type":"assistant.turn_end","data":{}}));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                std::fs::write(&path, log(&[start, end])).unwrap();
            })
        };
        wait_for_reply(&path);
        assert!(!turn_is_open(&path).unwrap());
        writer.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }
}
