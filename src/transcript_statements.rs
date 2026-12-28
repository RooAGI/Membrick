//! Finds the parts of a recorded memory that a person or an agent stated.
//! Tool calls, tool output, reasoning and injected context are recorded too,
//! but a line such as `Total output lines: 168` is not a statement about the
//! project, so it must not connect one memory to another.

use std::ops::Range;

/// Sources whose transcripts label each message as `Message N [role]:`. Other
/// recorded sessions use formats this module cannot read.
const LABELED_TRANSCRIPT_SOURCES: [&str; 4] =
    ["codex://", "claude-code://", "agy://", "copilot://"];

/// Written above the messages of a labeled transcript.
const TRANSCRIPT_HEADER: &str = "Parsed transcript messages in source order.";

/// Tags around text that a harness added to a message. What follows the
/// closing tag is the person's own again.
const INJECTED_TAGS: [&str; 5] = [
    "system-reminder",
    "task-notification",
    "membrick-memory",
    "codex_internal_context",
    "environment_context",
];

/// Opens an automated event, which runs to the end of its message.
const AUTOMATED_EVENT: &str = "[SYSTEM NOTIFICATION - NOT USER INPUT]";

pub(crate) fn is_labeled_transcript(source: &str) -> bool {
    LABELED_TRANSCRIPT_SOURCES
        .iter()
        .any(|prefix| source.starts_with(prefix))
}

/// The role and the rest of a line such as `Message 2 [assistant]: Done.`
pub(crate) fn message_label(line: &str) -> Option<(&str, &str)> {
    let (number, rest) = line.strip_prefix("Message ")?.split_once(" [")?;
    let (role, text) = rest.split_once("]:")?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| (role, text.trim()))
}

/// Whether `text` opens a tool call, tool output or reasoning.
pub(crate) fn opens_agent_work(text: &str) -> bool {
    ["[tool", "[thinking]", "[reasoning]"]
        .iter()
        .any(|marker| text.starts_with(marker))
}

/// The tag that `text` opens around injected text, such as `system-reminder`.
fn opened_tag(text: &str) -> Option<&'static str> {
    let text = text.strip_prefix('<')?;
    INJECTED_TAGS.into_iter().find(|tag| {
        text.strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with(['>', ' ']))
    })
}

fn closes_tag(text: &str, tag: &str) -> bool {
    text.split("</").skip(1).any(|rest| {
        rest.strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with('>'))
    })
}

/// Byte ranges of `content` that hold statements, in order. This is all of it
/// unless the memory is a labeled transcript or a recorded file change. Long
/// transcripts are stored in pieces, and text before the first label of a
/// piece has no known author, so it is left out.
// One range over all of the text is meant, not a list of positions.
#[allow(clippy::single_range_in_vec_init)]
pub(crate) fn statement_ranges(source: &str, content: &str) -> Vec<Range<usize>> {
    if source.contains("://workspace/file-change/") {
        return Vec::new();
    }
    if !is_labeled_transcript(source) {
        return vec![0..content.len()];
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let (mut labeled, mut stated) = (false, false);
    let mut open_tag = None;
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let end = start + line.len();
        let mut from = start;
        let mut text = line.trim();
        if let Some((role, rest)) = message_label(text) {
            labeled = true;
            stated = matches!(role, "assistant" | "user");
            open_tag = None;
            text = rest;
            // `rest` is the end of the trimmed line.
            from = match rest {
                "" => end,
                _ => start + line.trim_end().len() - rest.len(),
            };
        }
        if opens_agent_work(text)
            || text.ends_with(" hook additional context:")
            || text.starts_with(AUTOMATED_EVENT)
        {
            stated = false;
        }
        open_tag = open_tag.or_else(|| opened_tag(text));
        let injected = open_tag.is_some();
        if open_tag.is_some_and(|tag| closes_tag(text, tag)) {
            open_tag = None;
        }
        if stated && !injected && from < end {
            match ranges.last_mut() {
                Some(last) if last.end == from => last.end = end,
                _ => ranges.push(from..end),
            }
        }
        start = end;
    }
    if !labeled && !content.contains(TRANSCRIPT_HEADER) {
        // Sessions recorded by earlier versions hold only a request and reply.
        return vec![0..content.len()];
    }
    ranges
}

/// Whether `content` is the text of a labeled transcript, not a session
/// summary or another record of the same provider.
pub(crate) fn opens_with_header(content: &str) -> bool {
    content
        .lines()
        .take(4)
        .any(|line| line.starts_with(TRANSCRIPT_HEADER))
}

/// Each run of text that `role` said in a labeled transcript, in order.
pub(crate) fn said_by<'a>(source: &str, content: &'a str, role: &str) -> Vec<&'a str> {
    statement_ranges(source, content)
        .into_iter()
        .filter(|range| {
            // The label ends right before the range or stands further up.
            content[..range.start]
                .lines()
                .rev()
                .find_map(message_label)
                .is_some_and(|(speaker, _)| speaker == role)
        })
        .map(|range| &content[range])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stated(source: &str, content: &str) -> String {
        statement_ranges(source, content)
            .into_iter()
            .map(|range| &content[range])
            .collect()
    }

    #[test]
    fn only_what_people_and_agents_said_is_kept() {
        let session = "Outcome\nParsed transcript messages in source order. Redacted.\n\
            cut off output: 5\n\
            Message 1 [user]: Use Größe for sizes.\n\
            Message 2 [response_item]:\n[tool result] a: 1\nb: 2\n\
            Message 3 [assistant]:\nMoved it.\nTests pass.\n[tool call: Bash] ls\nc: 3\n\
            Message 4 [assistant]:\n[thinking] d: 4\n\
            Message 5 [user]:\nThanks.\nUserPromptSubmit hook additional context:\ne: 5\n\
            Message 6 [system]:\nf: 6\n";
        assert_eq!(
            stated("codex://p/s/outcome", session),
            "Use Größe for sizes.\nMoved it.\nTests pass.\nThanks.\n"
        );
    }

    #[test]
    fn words_after_injected_context_are_kept() {
        let session =
            "Message 1 [user]:\n<system-reminder>\na: 1\n</system-reminder>\nUse Redis.\n\
            Message 2 [user]: <codex_internal_context source=\"goal\">\n- Tokens used: 5\n\
            </codex_internal_context>\n\
            Message 3 [user]:\n<system-reminder>b: 2</system-reminder>\nUse Rust.\n\
            Message 4 [user]:\n<system-reminder>\nc: 3\nMessage 5 [assistant]:\nDone.\n";
        assert_eq!(
            stated("codex://p/s/outcome", session),
            "Use Redis.\nUse Rust.\nDone.\n"
        );
    }

    #[test]
    fn a_piece_without_labels_has_no_known_author() {
        let piece = "Parsed transcript messages in source order. Redacted.\nlines: 5";
        assert_eq!(stated("claude-code://p/s/outcome", piece), "");
    }

    #[test]
    fn other_memories_are_kept_whole_except_file_changes() {
        let text = "Message 1 [system]:\nretries: 3";
        assert_eq!(stated("docs/a.md", text), text);
        assert_eq!(
            stated("codex://p/s/outcome", "Result: Done."),
            "Result: Done."
        );
        assert_eq!(stated("membrick://workspace/file-change/a", text), "");
        assert_eq!(stated("lint-ai://workspace/file-change/a", text), "");
    }
}
