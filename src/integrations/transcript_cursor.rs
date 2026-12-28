//! Per-session transcript position for capture hooks.
//!
//! Claude Code and Codex append to their JSONL transcripts. Each capture hook
//! stores only the lines written since the previous capture of the same
//! session, so capture cost follows the size of the turn rather than the
//! size of the whole session.

use anyhow::{Context, Result};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAX_TRANSCRIPT_BATCH_BYTES: usize = 1024 * 1024;
/// No model's context is full after this little transcript text.
const MIN_COMPACTED_BYTES: u64 = 64 * 1024;

/// Keep the provider turn available for lookup and include it in the existing
/// document identity. The original event identity distinguishes messages and
/// capture fragments within the same turn, so partial captures cannot overwrite
/// each other's text.
pub(crate) fn link_provider_turn(document: &mut crate::SourceDocument, turn_id: Option<&str>) {
    let Some(turn_id) = turn_id.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    // Hex preserves case and separators despite source ID normalization.
    let encoded = turn_id
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    document.doc_id = crate::ids::stable_doc_id_from_source(&format!(
        "{}::provider-turn:{encoded}",
        document.doc_id
    ));
    document.filters.insert("turn_id".into(), turn_id.into());
}

pub(crate) fn transcript_turn_id(value: &serde_json::Value) -> Option<&str> {
    value
        .get("turn_id")
        .or_else(|| value.get("turnId"))
        .or_else(|| {
            value
                .get("message")
                .and_then(|message| message.get("turn_id"))
        })
        .or_else(|| {
            value
                .get("payload")
                .and_then(|payload| payload.get("turn_id"))
        })
        // Where Codex writes the turn of a single message or tool call.
        .or_else(|| value.pointer("/payload/internal_chat_message_metadata_passthrough/turn_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.trim().is_empty())
}

/// The name of the turn that a user record starts. Claude Code writes a
/// `promptId`; Antigravity numbers its steps, so its turns are named after the
/// step of the request. Copilot gives every event of a turn the same
/// `interactionId`; a request to a subagent carries it too but starts no turn.
/// Every other record belongs to the last prompt before it.
pub(crate) fn transcript_prompt_id(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(serde_json::Value::as_str) == Some("USER_INPUT") {
        return value
            .get("step_index")
            .and_then(serde_json::Value::as_u64)
            .map(|step| format!("step-{step}"));
    }
    if value.get("type").and_then(serde_json::Value::as_str) == Some("user.message") {
        return value
            .pointer("/data/interactionId")
            .filter(|_| value.get("agentId").is_none())
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned);
    }
    value
        .get("promptId")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
}

fn line_prompt_id(line: &[u8]) -> Option<String> {
    let candidate = contains_bytes(line, b"\"promptId\"")
        || contains_bytes(line, b"\"USER_INPUT\"")
        || contains_bytes(line, b"\"user.message\"");
    if !candidate {
        return None;
    }
    let value = serde_json::from_slice::<serde_json::Value>(line).ok()?;
    transcript_prompt_id(&value)
}

/// The last prompt recorded before `end`. Used once for a cursor written
/// before prompts were tracked; later cursors store the prompt.
fn last_prompt_id(file: &mut fs::File, end: u64) -> Result<Option<String>> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file.take(end));
    let mut line = Vec::new();
    let mut last = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(last);
        }
        last = line_prompt_id(&line).or(last);
    }
}

/// Transcript text appended since the previous capture.
pub(crate) struct TranscriptSlice {
    /// Complete JSONL lines starting at `start`.
    pub text: String,
    /// Byte offset where this slice starts.
    pub start: u64,
    /// Byte offset just past the last complete line in this slice.
    pub end: u64,
    /// Invalid cursor metadata was reset before this replay.
    pub restarted: bool,
    /// Compaction epoch of every line in this slice: the number of
    /// compactions recorded before it. A batch never spans a compaction.
    pub epoch: u64,
    /// Prompt in effect before `start`; `None` for Codex.
    pub prompt_id: Option<String>,
    checkpoint: serde_json::Value,
}

#[cfg(test)]
impl TranscriptSlice {
    /// A first capture holding `text`.
    pub(crate) fn for_test(text: &str) -> Self {
        Self {
            text: text.to_string(),
            start: 0,
            end: text.len() as u64,
            restarted: false,
            epoch: 0,
            prompt_id: None,
            checkpoint: serde_json::Value::Null,
        }
    }
}

/// Whether a transcript line records a context compaction. Codex writes a
/// top-level `compacted` record; Claude Code writes a `compact_boundary`
/// system record; Antigravity writes a `CHECKPOINT` step; Copilot writes a
/// `session.compaction_complete` event, also when the compaction failed.
///
/// Antigravity also writes a checkpoint near the start of most sessions, when
/// nothing has been cut off yet. `offset`, the position of the line in the
/// transcript, tells the two apart.
fn is_compaction_marker(line: &[u8], offset: u64) -> bool {
    let candidate = contains_bytes(line, b"\"compacted\"")
        || contains_bytes(line, b"compact_boundary")
        || contains_bytes(line, b"\"CHECKPOINT\"")
        || contains_bytes(line, b"\"session.compaction_complete\"");
    if !candidate {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    let kind = value.get("type").and_then(serde_json::Value::as_str);
    kind == Some("compacted")
        || (kind == Some("session.compaction_complete")
            && value.get("agentId").is_none()
            && value.pointer("/data/success") == Some(&true.into()))
        || (kind == Some("CHECKPOINT") && offset >= MIN_COMPACTED_BYTES)
        || (kind == Some("system")
            && value.get("subtype").and_then(serde_json::Value::as_str) == Some("compact_boundary"))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Place a captured document in the segment of its compaction epoch. The
/// `session_id` filter is unchanged, so session-scoped lookups still see the
/// whole session.
pub(crate) fn assign_session_epoch(document: &mut crate::SourceDocument, epoch: u64) {
    if epoch == 0 {
        return;
    }
    if let Some(group) = document.group_id.as_deref() {
        document.group_id = Some(crate::provider_sources::session_epoch_group(group, epoch));
    }
    document
        .filters
        .insert("session_epoch".into(), epoch.to_string());
}

/// Count compactions recorded before `end`. Used once for a cursor written
/// before epochs were tracked; later cursors store the epoch.
fn count_compactions(file: &mut fs::File, end: u64) -> Result<u64> {
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::new(file.take(end));
    let mut line = Vec::new();
    let mut count = 0;
    let mut offset = 0;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if is_compaction_marker(&line, offset) {
            count += 1;
        }
        offset += read as u64;
    }
    Ok(count)
}

/// Read one bounded batch of complete lines after the stored position. A
/// trailing line without a newline is left for the next capture. The first
/// cursor is written at offset zero before transcript data is read.
pub(crate) fn read_since_last_capture(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
) -> Result<TranscriptSlice> {
    read_next_batch(
        state_dir,
        session_id,
        transcript,
        MAX_TRANSCRIPT_BATCH_BYTES,
    )
}

fn read_next_batch(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    max_batch_bytes: usize,
) -> Result<TranscriptSlice> {
    read_next_batch_until(state_dir, session_id, transcript, max_batch_bytes, None)
}

pub(crate) fn read_capture_batch(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    target_bytes: u64,
) -> Result<TranscriptSlice> {
    read_next_batch_until(
        state_dir,
        session_id,
        transcript,
        MAX_TRANSCRIPT_BATCH_BYTES,
        Some(target_bytes),
    )
}

fn read_next_batch_until(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    max_batch_bytes: usize,
    target_bytes: Option<u64>,
) -> Result<TranscriptSlice> {
    initialize_cursor(state_dir, session_id)?;
    let mut file = fs::File::open(transcript)
        .with_context(|| format!("failed to open transcript {}", transcript.display()))?;
    let length = file.metadata()?.len();
    let path = cursor_path(state_dir, session_id);
    // Read errors are not corruption. Preserve permission/I/O failures for the
    // worker's retry path rather than silently replaying from a false zero.
    let raw = fs::read(&path)
        .with_context(|| format!("failed to read transcript cursor {}", path.display()))?;
    let saved = serde_json::from_slice::<serde_json::Value>(&raw).ok();
    let stored = saved
        .as_ref()
        .and_then(|v| v.get("offset"))
        .and_then(|v| v.as_u64());
    let mut reason = match stored {
        None => Some("malformed cursor or invalid offset"),
        Some(offset) if offset > length => Some("cursor beyond transcript EOF"),
        Some(offset) if offset > 0 => {
            file.seek(SeekFrom::Start(offset - 1))?;
            let mut boundary = [0u8; 1];
            file.read_exact(&mut boundary)?;
            (boundary[0] != b'\n').then_some("cursor inside a transcript line")
        }
        _ => None,
    };
    if reason.is_none() {
        if let Some(anchor) = saved.as_ref().and_then(|v| v.get("transcript_anchor")) {
            if *anchor != transcript_anchor(&mut file, stored.unwrap())? {
                reason = Some("transcript identity or checkpoint bytes changed");
            }
        }
    }
    let restarted = reason.is_some();
    let start = if let Some(reason) = reason {
        // Preserve the exact original bytes and reason before replacing the
        // unusable checkpoint. No transcript or memory document is deleted.
        // Content-address the archive so repeated failures retain evidence.
        use sha2::{Digest, Sha256};
        let archive = path.with_extension("json.recovery");
        let original_hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let recovery = serde_json::json!({"reason":reason,"original_hex":original_hex});
        let versioned = path.with_extension(format!("json.recovery-{:x}", Sha256::digest(&raw)));
        crate::pipeline::persistence::write_private_text_file_atomic(
            &versioned,
            &recovery.to_string(),
        )?;
        crate::pipeline::persistence::write_private_text_file_atomic(
            &archive,
            &recovery.to_string(),
        )?;
        mark_captured(state_dir, session_id, 0)?;
        tracing::info!(
            "Recovered transcript cursor {}: {reason}; replaying from zero",
            path.display()
        );
        0
    } else {
        stored.expect("validated cursor offset")
    };
    let epoch = match saved
        .as_ref()
        .and_then(|v| v.get("epoch"))
        .and_then(|v| v.as_u64())
    {
        _ if start == 0 => 0,
        Some(epoch) => epoch,
        None => count_compactions(&mut file, start)?,
    };
    file.seek(SeekFrom::Start(start))?;
    let end = target_bytes.unwrap_or(length).min(length);
    let mut reader = BufReader::new(file.take(end.saturating_sub(start)));
    let mut bytes = Vec::with_capacity(max_batch_bytes.min(64 * 1024));
    let mut compacted = false;
    let saved_prompt = saved
        .as_ref()
        .and_then(|v| v.get("prompt_id"))
        .filter(|_| start > 0);
    let mut last_prompt = None;
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("failed to read transcript {}", transcript.display()))?;
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        if !bytes.is_empty() && bytes.len().saturating_add(line.len()) > max_batch_bytes {
            break;
        }
        // A new prompt starts a new turn, and a batch never spans turns.
        let prompt = line_prompt_id(&line);
        let current = last_prompt
            .as_deref()
            .or_else(|| saved_prompt.and_then(|id| id.as_str()));
        if !bytes.is_empty() && prompt.is_some() && prompt.as_deref() != current {
            break;
        }
        let line_offset = start + bytes.len() as u64;
        bytes.extend_from_slice(&line);
        last_prompt = prompt.or(last_prompt);
        // The marker closes its epoch; the next batch starts the new one.
        if is_compaction_marker(&line, line_offset) {
            compacted = true;
            break;
        }
        if bytes.len() >= max_batch_bytes {
            break;
        }
    }
    let complete = bytes.len();
    let mut file = reader.into_inner().into_inner();
    let prompt_id = match saved_prompt {
        Some(id) => id.as_str().map(str::to_owned),
        // The resident rechecks caught-up sessions every second, so look back
        // through the transcript only when there is text to store.
        None if start == 0 || complete == 0 => None,
        None => last_prompt_id(&mut file, start)?,
    };
    let checkpoint = serde_json::json!({
        "offset": start + complete as u64,
        "epoch": epoch + u64::from(compacted),
        "prompt_id": last_prompt.or_else(|| prompt_id.clone()),
        "transcript_anchor": transcript_anchor(&mut file, start + complete as u64)?,
    });
    Ok(TranscriptSlice {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        start,
        end: start + complete as u64,
        restarted,
        epoch,
        prompt_id,
        checkpoint,
    })
}

/// Process transcript batches in order. The cursor advances only after the
/// callback confirms that a batch is durable. A failed batch is retried on the
/// next call, while prior batches remain checkpointed.
pub(crate) fn replay_batches(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    persist: impl FnMut(&TranscriptSlice) -> Result<()>,
) -> Result<usize> {
    replay_batches_with_limit(
        state_dir,
        session_id,
        transcript,
        MAX_TRANSCRIPT_BATCH_BYTES,
        persist,
    )
}

pub(crate) fn replay_batches_with_limit(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    max_batch_bytes: usize,
    mut persist: impl FnMut(&TranscriptSlice) -> Result<()>,
) -> Result<usize> {
    initialize_cursor(state_dir, session_id)?;
    let mut batches = 0;
    loop {
        let slice = read_next_batch(state_dir, session_id, transcript, max_batch_bytes)?;
        if slice.end == slice.start {
            break;
        }
        persist(&slice)?;
        commit_capture(state_dir, session_id, transcript, &slice)?;
        batches += 1;
    }
    Ok(batches)
}

pub(crate) fn initialize_cursor(state_dir: &Path, session_id: &str) -> Result<()> {
    let path = cursor_path(state_dir, session_id);
    let parent = path.parent().expect("cursor path has a parent");
    fs::create_dir_all(parent)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => file
            .write_all(b"{\"offset\":0}")
            .with_context(|| format!("failed to initialize transcript cursor {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to initialize transcript cursor {}", path.display())),
    }
}

/// Record that everything before `end` has been captured. Call only after
/// the slice was stored, so a failed capture is retried on the next hook.
pub(crate) fn mark_captured(state_dir: &Path, session_id: &str, end: u64) -> Result<()> {
    let path = cursor_path(state_dir, session_id);
    let parent = path.parent().expect("cursor path has a parent");
    fs::create_dir_all(parent)?;
    crate::pipeline::persistence::write_private_text_file_atomic(
        &path,
        &serde_json::json!({ "offset": end }).to_string(),
    )
}

// Fingerprints are bounded to the first and preceding 64 bytes of the
// captured prefix. Appends do not change them. Unix identity also detects
// replacement with identical text. This is not a whole-file integrity hash.
fn transcript_anchor(file: &mut fs::File, offset: u64) -> Result<serde_json::Value> {
    use sha2::{Digest, Sha256};
    let length = file.metadata()?.len();
    anyhow::ensure!(offset <= length, "transcript shortened during capture");
    let mut prefix = vec![0; offset.min(64) as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut prefix)?;
    let mut boundary = vec![0; offset.min(64) as usize];
    file.seek(SeekFrom::Start(offset.saturating_sub(64)))?;
    file.read_exact(&mut boundary)?;
    let mut anchor = serde_json::json!({
        "prefix_sha256": format!("{:x}", Sha256::digest(prefix)),
        "boundary_sha256": format!("{:x}", Sha256::digest(boundary)),
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let stat = file.metadata()?;
        anchor["device"] = stat.dev().into();
        anchor["inode"] = stat.ino().into();
    }
    Ok(anchor)
}

/// Publish the read snapshot only after MemoryService acknowledges persistence.
/// If the transcript was replaced during the write, leave the old checkpoint
/// intact. The worker can safely retry and recover on its next pass.
pub(crate) fn commit_capture(
    state_dir: &Path,
    session_id: &str,
    transcript: &Path,
    slice: &TranscriptSlice,
) -> Result<()> {
    let mut file = fs::File::open(transcript)?;
    anyhow::ensure!(
        slice.checkpoint["transcript_anchor"] == transcript_anchor(&mut file, slice.end)?,
        "transcript changed during capture; cursor was not advanced"
    );
    crate::pipeline::persistence::write_private_text_file_atomic(
        &cursor_path(state_dir, session_id),
        &slice.checkpoint.to_string(),
    )
}

pub(crate) fn load_offset(state_dir: &Path, session_id: &str) -> u64 {
    fs::read_to_string(cursor_path(state_dir, session_id))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("offset")?.as_u64())
        .unwrap_or(0)
}

fn cursor_path(state_dir: &Path, session_id: &str) -> PathBuf {
    // Session IDs come from the host; hash them so they never form a path.
    let name = crate::ids::stable_doc_id_from_source(session_id)
        .trim_start_matches("doc:")
        .to_string();
    state_dir
        .join("capture-cursors")
        .join(format!("{name}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "membrick-cursor-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path.canonicalize().unwrap()
    }

    #[test]
    fn reads_only_lines_appended_since_the_last_capture() {
        let root = temp_dir("append");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\ntwo\n").unwrap();

        let first = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(first.text, "one\ntwo\n");
        assert_eq!(first.start, 0);
        mark_captured(&root, "s", first.end).unwrap();

        fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(b"three\n")
            .unwrap();
        let second = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(second.text, "three\n");
        assert_eq!(second.start, first.end);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn leaves_a_partial_trailing_line_for_the_next_capture() {
        let root = temp_dir("partial");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\ntw").unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.text, "one\n");
        assert_eq!(slice.end, 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn first_read_initializes_cursor_before_capture_can_fail() {
        let root = temp_dir("initial-cursor");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "first turn\n").unwrap();

        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        let path = cursor_path(&root, "s");

        assert!(
            path.exists(),
            "first capture must durably establish offset zero"
        );
        assert_eq!(load_offset(&root, "s"), 0);
        assert_eq!(slice.start, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcript_reads_are_bounded_to_complete_line_batches() {
        let root = temp_dir("bounded-batches");
        let transcript = root.join("t.jsonl");
        let line = format!("{}\n", "x".repeat(MAX_TRANSCRIPT_BATCH_BYTES / 3));
        fs::write(&transcript, format!("{line}{line}{line}{line}")).unwrap();

        let first = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert!(
            first.text.len() <= MAX_TRANSCRIPT_BATCH_BYTES,
            "one read must stay within the configured batch size"
        );
        assert!(!first.text.is_empty());
        assert!(first.text.ends_with('\n'));
        assert_eq!(first.end - first.start, first.text.len() as u64);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_batch_replay_keeps_only_durable_batches_checkpointed() {
        let root = temp_dir("batch-retry");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\ntwo\nthree\n").unwrap();
        let mut durable = Vec::new();

        let result = replay_batches_with_limit(&root, "s", &transcript, 4, |slice| {
            if slice.start == 4 {
                anyhow::bail!("simulated MemoryService write failure");
            }
            durable.push(slice.text.clone());
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(load_offset(&root, "s"), 4);
        assert_eq!(durable, ["one\n"]);

        let mut retried = Vec::new();
        let count = replay_batches_with_limit(&root, "s", &transcript, 4, |slice| {
            retried.push(slice.text.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(retried, ["two\n", "three\n"]);
        assert_eq!(load_offset(&root, "s"), 14);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restarts_from_the_beginning_when_the_transcript_shrinks() {
        let root = temp_dir("shrink");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\ntwo\nthree\n").unwrap();
        mark_captured(&root, "s", 14).unwrap();
        fs::write(&transcript, "new\n").unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.start, 0);
        assert_eq!(slice.text, "new\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_replays_whole_lines_instead_of_midline_fragments() {
        let root = temp_dir("recovery-midline");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\ntwo\n").unwrap();
        mark_captured(&root, "s", 2).unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(
            slice.text, "one\ntwo\n",
            "must never skip a damaged line prefix"
        );
        assert_eq!(load_offset(&root, "s"), 0);
        assert!(slice.restarted);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_repairs_corrupt_cursor_before_a_failed_write() {
        let root = temp_dir("recovery-corrupt");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\n").unwrap();
        initialize_cursor(&root, "s").unwrap();
        fs::write(cursor_path(&root, "s"), "{broken").unwrap();
        let result = replay_batches_with_limit(&root, "s", &transcript, 4, |_| {
            anyhow::bail!("write rejected")
        });
        assert!(result.is_err());
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(cursor_path(&root, "s")).unwrap()).unwrap();
        assert_eq!(value["offset"], 0);
        assert!(cursor_path(&root, "s")
            .with_extension("json.recovery")
            .exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_resets_out_of_range_cursor_even_for_empty_transcript() {
        let root = temp_dir("recovery-empty");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "").unwrap();
        mark_captured(&root, "s", 100).unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.start, 0);
        assert_eq!(
            load_offset(&root, "s"),
            0,
            "empty replay must repair saved position"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_replays_same_length_rewritten_transcript() {
        let root = temp_dir("recovery-rewrite");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "old\n").unwrap();
        replay_batches(&root, "s", &transcript, |_| Ok(())).unwrap();
        fs::write(&transcript, "new\n").unwrap();
        let mut stored = String::new();
        replay_batches(&root, "s", &transcript, |slice| {
            stored.push_str(&slice.text);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            stored, "new\n",
            "same-size rewrite must not be treated as captured"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcript_rewrite_during_persist_does_not_advance_cursor() {
        let root = temp_dir("recovery-in-flight-rewrite");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "old\n").unwrap();
        let result = replay_batches(&root, "s", &transcript, |_| {
            fs::write(&transcript, "new\n")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(load_offset(&root, "s"), 0);
        let mut retried = String::new();
        replay_batches(&root, "s", &transcript, |slice| {
            retried.push_str(&slice.text);
            Ok(())
        })
        .unwrap();
        assert_eq!(retried, "new\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unavailable_transcript_does_not_reset_or_archive_cursor() {
        let root = temp_dir("recovery-unavailable");
        mark_captured(&root, "s", 123).unwrap();
        assert!(read_since_last_capture(&root, "s", &root.join("missing")).is_err());
        assert_eq!(load_offset(&root, "s"), 123);
        assert!(!cursor_path(&root, "s")
            .with_extension("json.recovery")
            .exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn compaction_transcript() -> String {
        concat!(
            "{\"type\":\"response_item\",\"payload\":{\"text\":\"before\"}}\n",
            "{\"type\":\"compacted\",\"payload\":{\"window_number\":1}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"text\":\"middle\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n",
            "{\"type\":\"response_item\",\"payload\":{\"text\":\"after\"}}\n",
        )
        .to_string()
    }

    #[test]
    fn batches_end_at_compaction_markers_and_carry_their_epoch() {
        let root = temp_dir("epochs");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, compaction_transcript()).unwrap();
        let mut slices = Vec::new();
        replay_batches(&root, "s", &transcript, |slice| {
            slices.push((slice.epoch, slice.text.clone()));
            Ok(())
        })
        .unwrap();
        let epochs = slices.iter().map(|(epoch, _)| *epoch).collect::<Vec<_>>();
        assert_eq!(epochs, [0, 1, 2]);
        assert!(slices[0].1.contains("before") && slices[0].1.contains("\"compacted\""));
        assert!(slices[1].1.contains("middle") && slices[1].1.contains("compact_boundary"));
        assert!(slices[2].1.contains("after"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn appended_lines_keep_the_epoch_saved_in_the_cursor() {
        let root = temp_dir("epoch-resume");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, compaction_transcript()).unwrap();
        replay_batches(&root, "s", &transcript, |_| Ok(())).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(b"{\"type\":\"response_item\",\"payload\":{\"text\":\"later\"}}\n")
            .unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.epoch, 2);
        assert!(slice.text.contains("later"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cursor_without_a_saved_epoch_counts_earlier_compactions() {
        let root = temp_dir("epoch-legacy-cursor");
        let transcript = root.join("t.jsonl");
        let contents = compaction_transcript();
        fs::write(&transcript, &contents).unwrap();
        // A cursor written before epochs were tracked: an offset only.
        let after_both_markers = contents.rfind("{\"type\":\"response_item\"").unwrap();
        mark_captured(&root, "s", after_both_markers as u64).unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.epoch, 2);
        assert!(slice.text.contains("after"));
        fs::remove_dir_all(root).unwrap();
    }

    const PROMPT_LINES: [&str; 4] = [
        "{\"type\":\"user\",\"promptId\":\"p1\"}\n",
        "{\"type\":\"assistant\",\"text\":\"reply\"}\n",
        "{\"type\":\"user\",\"promptId\":\"p2\"}\n",
        // Text that quotes a transcript names no prompt of its own.
        "{\"type\":\"assistant\",\"input\":{\"promptId\":\"quoted\"}}\n",
    ];

    #[test]
    fn each_batch_starts_with_the_prompt_the_previous_one_ended_with() {
        let root = temp_dir("prompt-carry");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, PROMPT_LINES.concat()).unwrap();
        let mut prompts = Vec::new();
        replay_batches_with_limit(&root, "s", &transcript, 1, |slice| {
            prompts.push(slice.prompt_id.clone());
            Ok(())
        })
        .unwrap();
        let prompts = prompts.iter().map(Option::as_deref).collect::<Vec<_>>();
        assert_eq!(prompts, [None, Some("p1"), Some("p1"), Some("p2")]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_batch_ends_where_the_next_prompt_starts() {
        let root = temp_dir("prompt-split");
        let transcript = root.join("t.jsonl");
        let same_prompt = "{\"type\":\"user\",\"promptId\":\"p2\",\"tool\":true}\n";
        fs::write(&transcript, PROMPT_LINES.concat() + same_prompt).unwrap();
        let mut batches = Vec::new();
        replay_batches(&root, "s", &transcript, |slice| {
            batches.push(slice.text.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            batches,
            [
                PROMPT_LINES[..2].concat(),
                PROMPT_LINES[2..].concat() + same_prompt,
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cursor_without_a_saved_prompt_finds_the_last_one_before_it() {
        let root = temp_dir("prompt-legacy-cursor");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, PROMPT_LINES.concat()).unwrap();
        // A cursor written before prompts were tracked: an offset only.
        let captured = PROMPT_LINES[..3].concat().len() as u64;
        mark_captured(&root, "s", captured).unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert_eq!(slice.text, PROMPT_LINES[3]);
        assert_eq!(slice.prompt_id.as_deref(), Some("p2"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_replay_from_the_start_forgets_the_saved_prompt() {
        let root = temp_dir("prompt-replay");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, PROMPT_LINES.concat()).unwrap();
        replay_batches(&root, "s", &transcript, |_| Ok(())).unwrap();
        fs::write(&transcript, PROMPT_LINES[1]).unwrap();
        let slice = read_since_last_capture(&root, "s", &transcript).unwrap();
        assert!(slice.restarted);
        assert_eq!(slice.prompt_id, None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn text_mentioning_compaction_is_not_a_marker() {
        assert!(!is_compaction_marker(
            b"{\"type\":\"response_item\",\"payload\":{\"text\":\"the \\\"compacted\\\" record\"}}\n",
            0
        ));
        assert!(!is_compaction_marker(b"not json compact_boundary\n", 0));
        assert!(is_compaction_marker(
            b"{\"type\":\"compacted\",\"payload\":{}}\n",
            0
        ));
        let checkpoint = b"{\"type\":\"CHECKPOINT\",\"content\":\"{{ CHECKPOINT 0 }}\"}\n";
        assert!(!is_compaction_marker(checkpoint, 425));
        assert!(is_compaction_marker(checkpoint, MIN_COMPACTED_BYTES));
    }

    #[test]
    fn copilot_requests_start_turns_and_only_finished_compactions_count() {
        let prompt = |line: &str| line_prompt_id(line.as_bytes());
        assert_eq!(
            prompt(r#"{"type":"user.message","data":{"interactionId":"t1","turnId":"0"}}"#),
            Some("t1".to_string())
        );
        // The task given to a subagent is part of the turn that started it.
        assert_eq!(
            prompt(r#"{"type":"user.message","agentId":"a","data":{"interactionId":"t1"}}"#),
            None
        );
        let compacted = |line: &str| is_compaction_marker(line.as_bytes(), 0);
        assert!(compacted(
            r#"{"type":"session.compaction_complete","data":{"success":true}}"#
        ));
        assert!(!compacted(
            r#"{"type":"session.compaction_complete","data":{"success":false}}"#
        ));
        assert!(!compacted(
            r#"{"type":"session.compaction_complete","agentId":"a","data":{"success":true}}"#
        ));
    }

    #[test]
    fn sessions_keep_separate_positions() {
        let root = temp_dir("sessions");
        let transcript = root.join("t.jsonl");
        fs::write(&transcript, "one\n").unwrap();
        mark_captured(&root, "a", 4).unwrap();
        let other = read_since_last_capture(&root, "b", &transcript).unwrap();
        assert_eq!(other.text, "one\n");
        fs::remove_dir_all(root).unwrap();
    }
}
