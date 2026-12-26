//! Ranks recorded agent sessions by how much of their text is the agent's own
//! reply. Tool output repeats the words of a question without answering it, so
//! it often outranked the reply that explains what was found or decided.

use super::build::looks_like_code_name;
use super::model::DocRecord;

/// Largest part of a memory's score taken away when none of it is a reply.
/// Set by measurement on real searches of a project; a larger value found no
/// more helpful memories.
const NO_REPLY_PENALTY: f32 = 0.25;

/// Sources whose transcripts label each message as `Message N [role]:`. Other
/// recorded sessions use formats this module cannot read, so they keep their
/// score.
const LABELED_TRANSCRIPT_SOURCES: [&str; 2] = ["codex://", "claude-code://"];

/// Factor for the score of `doc`: 1.0 for anything that is not a labeled
/// transcript, or that contains one of the `names` the question asks about.
pub(super) fn reply_score_factor(doc: &DocRecord, names: &[&str]) -> f32 {
    if !LABELED_TRANSCRIPT_SOURCES
        .iter()
        .any(|prefix| doc.source.starts_with(prefix))
        || names.iter().any(|name| doc.content.contains(name))
    {
        return 1.0;
    }
    1.0 - NO_REPLY_PENALTY * (1.0 - agent_reply_share(&doc.content))
}

/// Code, file and type names in the query, such as `run_search`, `query.rs` or
/// `TokenSets`.
pub(super) fn names_in_query(query: &str) -> Vec<&str> {
    query
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_'))
        .filter(|word| looks_like_code_name(word) || has_inner_capital(word))
        .collect()
}

fn has_inner_capital(word: &str) -> bool {
    word.chars()
        .zip(word.chars().skip(1))
        .any(|(left, right)| left.is_lowercase() && right.is_uppercase())
}

/// Share of a transcript, from 0.0 to 1.0, that the agent wrote as a reply,
/// rather than tool calls, tool output, reasoning or user messages. Long
/// transcripts are stored in pieces, and text before the first label of a
/// piece has no known author, so it does not count as a reply.
fn agent_reply_share(content: &str) -> f32 {
    let (mut reply, mut total) = (0usize, 0usize);
    let (mut in_reply, mut labeled) = (false, false);
    for line in content.lines().map(str::trim) {
        let text = match message_label(line) {
            Some((role, text)) => {
                labeled = true;
                in_reply = role == "assistant";
                text
            }
            None => line,
        };
        if ["[tool", "[thinking]", "[reasoning]"]
            .iter()
            .any(|marker| text.starts_with(marker))
        {
            in_reply = false;
        }
        total += text.len();
        if in_reply {
            reply += text.len();
        }
    }
    if !labeled {
        // Sessions recorded by earlier versions hold one reply after "Result:".
        return if content.contains("\nResult: ") {
            1.0
        } else {
            0.0
        };
    }
    reply as f32 / total.max(1) as f32
}

/// The role and the rest of a line such as `Message 2 [assistant]: Done.`
fn message_label(line: &str) -> Option<(&str, &str)> {
    let (number, rest) = line.strip_prefix("Message ")?.split_once(" [")?;
    let (role, text) = rest.split_once("]:")?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| (role, text.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_agents_own_reply_counts() {
        let share = agent_reply_share;
        assert_eq!(share("Message 1 [assistant]:\nThe retry loop moved."), 1.0);
        assert_eq!(share("Message 1 [assistant]: The retry loop moved."), 1.0);
        assert_eq!(share("Memory\nResult: The retry loop moved."), 1.0);
        for no_reply in [
            "",
            "test result: ok. 12 passed",
            "Message 1 [user]:\nplease move the retry loop",
            "Message 1 [assistant]:\n[tool call: Bash] ls\nsrc\ntests",
            "Message 1 [assistant]:\n[thinking] The loop\nshould move.",
            "Message 1 [response_item]:\n[tool result] a line\nMessage from a server",
        ] {
            assert_eq!(share(no_reply), 0.0, "{no_reply:?}");
        }
        let mixed = share("Message 1 [assistant]:\nabcd\nMessage 2 [user]:\n[tool result] 1234567");
        assert!(mixed > 0.1 && mixed < 0.2, "{mixed}");
    }

    #[test]
    fn names_are_words_written_like_code_or_types() {
        assert_eq!(
            names_in_query("Why does `run_search` in query.rs build TokenSets, and The end?"),
            ["run_search", "query.rs", "TokenSets"]
        );
    }
}
