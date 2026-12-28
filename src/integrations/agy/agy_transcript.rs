//! Reads Antigravity transcripts: where they may live, what each step says,
//! and the memories one captured slice becomes.

use crate::ids::stable_doc_id_from_source;
use crate::integrations::session_recording::RecordingProvider;
use crate::integrations::{capture_text, transcript_cursor};
use crate::source::SourceDocument;
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// The folders under `~/.gemini` where the CLI, the app and the IDE keep
/// their conversations. No other part of the home folder is ever read.
const PRODUCT_DIRS: [&str; 3] = ["antigravity-cli", "antigravity", "antigravity-ide"];

/// Resolve a transcript path sent by a hook. It has to be inside the project,
/// one of Antigravity's own conversation folders, or the folder named by
/// `hooks.agy_transcript_dir` in the project settings.
pub(super) fn resolve_transcript_path(root: &Path, transcript: &Path) -> Result<PathBuf> {
    let mut allowed = super::home_dir()
        .map(|home| conversation_dirs(&home))
        .unwrap_or_default();
    allowed.extend(configured_transcript_dir(root));
    resolve_within(root, transcript, &allowed)
}

fn conversation_dirs(home: &Path) -> Vec<PathBuf> {
    PRODUCT_DIRS
        .iter()
        .map(|product| home.join(".gemini").join(product).join("brain"))
        .collect()
}

fn configured_transcript_dir(root: &Path) -> Option<PathBuf> {
    let settings = std::fs::read_to_string(root.join(".membrick/settings.toml")).ok()?;
    let settings: toml::Value = toml::from_str(&settings).ok()?;
    let configured = settings.get("hooks")?.get("agy_transcript_dir")?.as_str()?;
    // An absolute path replaces the root.
    Some(root.join(configured))
}

fn resolve_within(root: &Path, transcript: &Path, allowed: &[PathBuf]) -> Result<PathBuf> {
    let resolved = transcript.canonicalize().with_context(|| {
        format!(
            "failed to resolve AGY transcript path {}",
            transcript.display()
        )
    })?;
    let inside = |folder: &Path| {
        folder
            .canonicalize()
            .is_ok_and(|folder| resolved.starts_with(folder))
    };
    anyhow::ensure!(
        inside(root) || allowed.iter().any(|folder| inside(folder)),
        "AGY transcript path is outside the project and AGY's conversation folders: {}",
        resolved.display()
    );
    Ok(resolved)
}

/// The text the person typed, without the metadata AGY adds to it.
pub(super) fn clean_user_prompt(text: &str) -> String {
    let text = match text.split_once("<USER_REQUEST>") {
        Some((_, after)) => after.split("</USER_REQUEST>").next().unwrap_or(after),
        None => text,
    };
    let prefix = "Benchmark instruction: answer the user directly from the conversation context. Do not call tools, inspect files, inspect configuration, or access MCP servers.";
    let text = text.strip_prefix(prefix).unwrap_or(text);
    text.trim().to_string()
}

/// The last request in a transcript, for hooks that do not send it.
pub(super) fn latest_user_prompt(transcript: &Path) -> Option<String> {
    let content = std::fs::read_to_string(transcript).ok()?;
    content.lines().rev().find_map(|line| {
        let step = serde_json::from_str::<Value>(line).ok()?;
        if step.get("type")?.as_str()? != "USER_INPUT" {
            return None;
        }
        Some(clean_user_prompt(step.get("content")?.as_str()?)).filter(|text| !text.is_empty())
    })
}

struct Message {
    role: &'static str,
    content: String,
}

/// One transcript step as messages. Steps that hold nothing said or done in
/// this session give none.
fn step_messages(step: &Value) -> Vec<Message> {
    let text = step
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let kind = step.get("type").and_then(Value::as_str);
    let parts = match kind.unwrap_or_default() {
        "USER_INPUT" => vec![(
            "user",
            capture_text::strip_memory_context(&clean_user_prompt(text)),
        )],
        // Reasoning gets a label of its own: what follows it in the same
        // message would count as reasoning too, not as the reply.
        "PLANNER_RESPONSE" => vec![
            ("assistant", planner_thinking(step)),
            ("assistant", planner_reply(step, text)),
        ],
        // Injected reminders, and summaries of steps that were captured already.
        "EPHEMERAL_MESSAGE" | "CHECKPOINT" | "CONVERSATION_HISTORY" => vec![],
        "SYSTEM_MESSAGE" | "ERROR_MESSAGE" => {
            let kept = capture_text::strip_memory_context(text);
            // Recalled memory was here, and the rest is only its wrapping.
            if kept.len() < text.len() {
                return Vec::new();
            }
            let kept = capture_text::clip(kept.trim(), capture_text::MAX_TOOL_OUTPUT_BYTES);
            vec![("system", kept)]
        }
        // Every other step is the output of a tool.
        _ => vec![("tool", tool_output(step, text))],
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

fn planner_thinking(step: &Value) -> String {
    match step.get("thinking").and_then(Value::as_str).map(str::trim) {
        Some(thinking) if !thinking.is_empty() => format!(
            "[thinking] {}",
            capture_text::clip(thinking, capture_text::MAX_REASONING_BYTES)
        ),
        _ => String::new(),
    }
}

/// The words of a model reply, then its tool calls.
fn planner_reply(step: &Value, text: &str) -> String {
    let mut parts = vec![capture_text::strip_memory_context(text).trim().to_string()];
    for call in step
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        parts.push(capture_text::tool_call_text(
            call.get("name").and_then(Value::as_str).unwrap_or("tool"),
            call.get("args").unwrap_or(&Value::Null),
        ));
    }
    parts.join("\n").trim().to_string()
}

fn tool_output(step: &Value, text: &str) -> String {
    let output = text
        .lines()
        .skip_while(|line| line.starts_with("Created At:") || line.starts_with("Completed At:"))
        .collect::<Vec<_>>()
        .join("\n");
    let error = step
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|error| !error.is_empty() && !output.contains(error));
    let output = capture_text::strip_memory_context(&output);
    let output = match error {
        Some(error) => format!("{}\n{error}", output.trim()),
        None => output,
    };
    if output.trim().is_empty() {
        return String::new();
    }
    capture_text::tool_result_text(&Value::String(output))
}

/// The messages of a slice in order. AGY sometimes writes a step again when it
/// finishes; the last version replaces the first.
fn slice_messages(text: &str) -> Vec<Message> {
    let mut steps: Vec<Vec<Message>> = Vec::new();
    let mut written: HashMap<u64, usize> = HashMap::new();
    for line in text.lines() {
        let Ok(step) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let messages = step_messages(&step);
        if messages.is_empty() {
            continue;
        }
        let index = step.get("step_index").and_then(Value::as_u64);
        match index.and_then(|index| written.get(&index)) {
            Some(&position) => steps[position] = messages,
            None => {
                written.extend(index.map(|index| (index, steps.len())));
                steps.push(messages);
            }
        }
    }
    steps.into_iter().flatten().collect()
}

/// The turn a slice belongs to. A batch never spans turns, so this is the
/// request inside the slice, or the one before it.
fn slice_turn(slice: &transcript_cursor::TranscriptSlice) -> Option<String> {
    slice
        .text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|step| transcript_cursor::transcript_prompt_id(&step))
        .or_else(|| slice.prompt_id.clone())
}

/// The memories of one captured slice: the turn, and the session's context
/// document, which links to its latest turn.
pub(crate) fn capture_documents(
    root: &Path,
    session_id: &str,
    document_type: &str,
    slice: &transcript_cursor::TranscriptSlice,
) -> Result<Vec<SourceDocument>> {
    let messages = slice_messages(&slice.text);
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    let mut content = format!(
        "AGY {document_type}\nMemory type: {document_type}\n\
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
    let project_id = stable_doc_id_from_source(&root.canonicalize()?.to_string_lossy())
        .trim_start_matches("doc:")
        .to_string();
    let mut turn = session_document(&project_id, session_id, document_type, content);
    turn.doc_id = stable_doc_id_from_source(&format!("{}/turn-{}", turn.source, slice.start));
    if let Some(turn_id) = slice_turn(slice) {
        turn.filters.insert("turn_id".into(), turn_id);
    }
    transcript_cursor::assign_session_epoch(&mut turn, slice.epoch);
    turn.filters
        .insert("semantic_scope".into(), format!("project:{project_id}"));

    // Earlier versions stored the whole transcript under this ID, so the
    // first capture of such a session replaces that copy with its turns.
    let mut context = session_document(
        &project_id,
        session_id,
        "session-context",
        format!("Session {session_id} context. The latest searchable turn is linked."),
    );
    context.links = vec![turn.doc_id.clone()];
    transcript_cursor::assign_session_epoch(&mut context, slice.epoch);
    Ok(vec![turn, context])
}

fn session_document(
    project_id: &str,
    session_id: &str,
    document_type: &str,
    content: String,
) -> SourceDocument {
    let provider = RecordingProvider::Agy.as_str();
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

    /// A folder that is removed again when the test ends.
    struct TestDir(PathBuf);
    impl TestDir {
        fn new(name: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!("membrick-agy-{name}-{nanos}-{id}"));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn messages(steps: &[Value]) -> Vec<(&'static str, String)> {
        let text: String = steps.iter().map(|step| format!("{step}\n")).collect();
        slice_messages(&text)
            .into_iter()
            .map(|message| (message.role, message.content))
            .collect()
    }

    #[test]
    fn each_step_is_labeled_by_who_made_it() {
        let steps = [
            serde_json::json!({"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nMove the loop.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>"}),
            serde_json::json!({"step_index":1,"type":"CONVERSATION_HISTORY"}),
            serde_json::json!({"step_index":2,"type":"PLANNER_RESPONSE","content":"Looking.","thinking":"Where is it?","tool_calls":[{"name":"run_command","args":{"CommandLine":"ls"}}]}),
            serde_json::json!({"step_index":3,"type":"RUN_COMMAND","content":"Created At: a\nCompleted At: b\nsrc\napi_key=hidden"}),
            serde_json::json!({"step_index":4,"type":"CHECKPOINT","content":"{{ CHECKPOINT 0 }} summary"}),
            serde_json::json!({"step_index":5,"type":"EPHEMERAL_MESSAGE","content":"reminder"}),
            serde_json::json!({"step_index":6,"type":"SYSTEM_MESSAGE","content":capture_text::mark_memory_context("- Source: a\n  old")}),
        ];
        assert_eq!(
            messages(&steps),
            [
                ("user", "Move the loop.".to_string()),
                ("assistant", "[thinking] Where is it?".to_string()),
                (
                    "assistant",
                    "Looking.\n[tool call: run_command] {\"CommandLine\":\"ls\"}".to_string()
                ),
                ("tool", "[tool result] src\n[REDACTED]".to_string()),
            ]
        );
    }

    #[test]
    fn a_step_written_again_keeps_its_place_and_last_text() {
        let steps = [
            serde_json::json!({"step_index":1,"type":"RUN_COMMAND","status":"RUNNING","content":"half"}),
            serde_json::json!({"step_index":2,"type":"PLANNER_RESPONSE","content":"Done."}),
            serde_json::json!({"step_index":1,"type":"RUN_COMMAND","status":"DONE","content":"whole"}),
        ];
        assert_eq!(
            messages(&steps),
            [
                ("tool", "[tool result] whole".to_string()),
                ("assistant", "Done.".to_string()),
            ]
        );
    }

    #[test]
    fn only_the_project_and_agys_conversations_are_read() {
        let home = TestDir::new("home");
        let root = home.path().join("project");
        let write = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}").unwrap();
            path
        };
        let gemini = home.path().join(".gemini");
        let allowed = conversation_dirs(home.path());
        for product in PRODUCT_DIRS {
            let path = write(
                gemini
                    .join(product)
                    .join("brain/id/logs/transcript_full.jsonl"),
            );
            let resolved = resolve_within(&root, &path, &allowed).unwrap();
            assert_eq!(resolved, path.canonicalize().unwrap());
        }
        let own = write(root.join("transcript.jsonl"));
        assert!(resolve_within(&root, &own, &[]).is_ok());
        for outside in [
            gemini.join("oauth_creds.json"),
            gemini.join("antigravity-cli/settings.json"),
            home.path().join("notes.txt"),
        ] {
            assert!(resolve_within(&root, &write(outside), &allowed).is_err());
        }
        let escape = gemini.join("antigravity-cli/brain/../settings.json");
        assert!(resolve_within(&root, &escape, &allowed).is_err());
    }

    #[test]
    fn a_folder_named_in_the_project_settings_is_read_too() {
        let home = TestDir::new("home");
        let (root, logs) = (home.path().join("project"), home.path().join("logs"));
        std::fs::create_dir_all(root.join(".membrick")).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(configured_transcript_dir(&root), None);
        for value in [logs.to_string_lossy().into_owned(), "../logs".to_string()] {
            std::fs::write(
                root.join(".membrick/settings.toml"),
                format!("[hooks]\nagy_transcript_dir = {value:?}\n"),
            )
            .unwrap();
            let folder = configured_transcript_dir(&root).unwrap();
            assert_eq!(folder.canonicalize().unwrap(), logs.canonicalize().unwrap());
        }
    }

    #[test]
    fn the_latest_request_is_read_without_its_metadata() {
        let folder = TestDir::new("prompt");
        let path = folder.path().join("transcript.jsonl");
        let steps = [
            serde_json::json!({"type":"USER_INPUT","content":"first"}),
            serde_json::json!({"type":"USER_INPUT","content":"<USER_REQUEST>\nsecond\n</USER_REQUEST> rest"}),
            serde_json::json!({"type":"PLANNER_RESPONSE","content":"reply"}),
        ];
        let text: String = steps.iter().map(|step| format!("{step}\n")).collect();
        std::fs::write(&path, text).unwrap();
        assert_eq!(latest_user_prompt(&path).as_deref(), Some("second"));
    }
}
