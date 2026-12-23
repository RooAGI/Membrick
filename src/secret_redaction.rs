//! Removes credentials from text before it is stored or shared as memory.
//!
//! Only the secret itself is replaced, so the sentence around it stays
//! searchable: "rotate the token every 90 days" is kept, while the value in
//! `token=...` is not. Redacting twice gives the same text, which matters
//! because a write can pass here more than once (request, journal replay,
//! store). Detection is by shape and name, so an unlabelled secret with no
//! known prefix is not recognised.

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::{Captures, Regex};
use serde_json::Value;

use crate::source::SourceDocument;

pub(crate) const REDACTED: &str = "[REDACTED]";

struct Patterns {
    private_key: Regex,
    known_shape: Regex,
    authorization: Regex,
    url_password: Regex,
    assignment: Regex,
    sensitive_name: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let regex = |pattern: &str| Regex::new(pattern).expect("constant credential pattern");
        Patterns {
            // A block cut off before its end line loses only its key data, so
            // code that merely mentions the header keeps the text after it.
            private_key: regex(concat!(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
                r"(?:.*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
                r"|(?:(?:\\[nr]|\s)*[A-Za-z0-9+/=]{16,})*)",
            )),
            known_shape: regex(concat!(
                r"\b(?:",
                r"sk-[A-Za-z0-9_-]{16,}",
                r"|[sr]k_(?:live|test)_[A-Za-z0-9]{8,}",
                r"|xox[a-z]-[A-Za-z0-9-]{8,}",
                r"|gh[opusr]_[A-Za-z0-9]{16,}",
                r"|github_pat_[A-Za-z0-9_]{16,}",
                r"|glpat-[A-Za-z0-9_-]{16,}",
                r"|(?:AKIA|ASIA)[A-Z0-9]{12,}",
                r"|AIza[A-Za-z0-9_-]{20,}",
                r"|ya29\.[A-Za-z0-9._-]{16,}",
                r"|hf_[A-Za-z0-9]{16,}",
                r"|npm_[A-Za-z0-9]{20,}",
                r"|eyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}",
                r")",
            )),
            authorization: regex(r"(?i)\b(bearer|basic)([ \t]+)([A-Za-z0-9._~+/=-]{8,})"),
            url_password: regex(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s:/@]*:)([^\s@/]+)@"),
            assignment: regex(concat!(
                r"(?i)(password|passwd|passphrase|secret|token|credential",
                r"|(?:api|access|private|secret)[ _-]?key)",
                "(\\\\?[\"'`]?[ \\t]*(?:=>|:=|=|:)[ \\t]*|[ \\t]+is[ \\t]+)",
                "(\\\\?\"[^\"\\n]*\"|'[^'\\n]*'|`[^`\\n]*`|[^\\s,;&\"'`<>(){}\\[\\]\\\\]+)",
            )),
            sensitive_name: regex(
                r"(?i)(?:password|passwd|passphrase|secret|token|credentials?|authorization|cookie|(?:api|access|private|secret)[ _-]?key)$",
            ),
        }
    })
}

/// Replace every recognised credential in `text`.
pub(crate) fn redact_secrets(text: &str) -> Cow<'_, str> {
    let patterns = patterns();
    let mut current = Cow::Borrowed(text);
    replace(&mut current, &patterns.private_key, |_, _| {
        Some(REDACTED.to_string())
    });
    replace(&mut current, &patterns.known_shape, |found, _| {
        let value = &found[0];
        // `sk-` also starts ordinary hyphenated names.
        (!value.starts_with("sk-") || has_digit(value)).then(|| REDACTED.to_string())
    });
    replace(&mut current, &patterns.authorization, |found, _| {
        has_digit(&found[3]).then(|| format!("{}{}{REDACTED}", &found[1], &found[2]))
    });
    replace(&mut current, &patterns.url_password, |found, _| {
        (!is_reference(&found[2])).then(|| format!("{}{REDACTED}@", &found[1]))
    });
    replace(&mut current, &patterns.assignment, |found, rest| {
        let raw = &found[3];
        let quote = raw.trim_start_matches('\\').chars().next();
        let quoted = matches!(quote, Some('"' | '\'' | '`'));
        let value = raw.trim_matches(|c| matches!(c, '\\' | '"' | '\'' | '`'));
        if !assigned_value_is_secret(&found[1], &found[2], value, quoted, rest) {
            return None;
        }
        // Keep the quotes, and any escaping, so JSON stays valid.
        let start = raw.find(value).unwrap_or(0);
        Some(format!(
            "{}{}{}{REDACTED}{}",
            &found[1],
            &found[2],
            &raw[..start],
            &raw[start + value.len()..]
        ))
    });
    current
}

/// Apply `replacement` to each match; `None` keeps the match unchanged. The
/// closure also receives the text after the match.
fn replace(
    text: &mut Cow<'_, str>,
    pattern: &Regex,
    replacement: impl Fn(&Captures<'_>, &str) -> Option<String>,
) {
    let mut output = String::new();
    let mut copied = 0;
    for found in pattern.captures_iter(text) {
        let whole = found.get(0).expect("whole match");
        if let Some(value) = replacement(&found, &text[whole.end()..]) {
            output.push_str(&text[copied..whole.start()]);
            output.push_str(&value);
            copied = whole.end();
        }
    }
    if copied > 0 {
        output.push_str(&text[copied..]);
        *text = Cow::Owned(output);
    }
}

fn has_digit(value: &str) -> bool {
    value.bytes().any(|byte| byte.is_ascii_digit())
}

/// Names a place to find the secret, or is already redacted.
fn is_reference(value: &str) -> bool {
    value.contains(REDACTED)
        || value.starts_with(['$', '%', '{', '<', '/', '.', '*'])
        || value.contains("::")
        || value.contains("env.")
        || value.contains("environ")
}

fn is_placeholder(value: &str) -> bool {
    const WORDS: &[&str] = &[
        "required",
        "optional",
        "none",
        "null",
        "nil",
        "true",
        "false",
        "string",
        "str",
        "hidden",
        "missing",
        "unset",
        "empty",
        "undefined",
        "expired",
        "invalid",
    ];
    WORDS
        .iter()
        .any(|word| value.trim_end_matches('.').eq_ignore_ascii_case(word))
}

/// Decide whether the value after a credential name is the credential, rather
/// than a word of prose, a type, or a reference in code.
fn assigned_value_is_secret(
    name: &str,
    separator: &str,
    value: &str,
    quoted: bool,
    rest: &str,
) -> bool {
    if is_reference(value) || is_placeholder(value) || (!quoted && rest.starts_with('(')) {
        return false;
    }
    let sentence = separator.trim().eq_ignore_ascii_case("is");
    if name.to_ascii_lowercase().starts_with("pass") {
        if sentence {
            return has_digit(value) && value.len() >= 6;
        }
        let ends_line = rest.lines().next().unwrap_or("").trim().is_empty();
        return value.len() >= 4
            && (quoted || separator.contains('=') || has_digit(value) || ends_line);
    }
    let has_letter = value.bytes().any(|byte| byte.is_ascii_alphabetic());
    let mixed_case = value.bytes().any(|byte| byte.is_ascii_lowercase())
        && value.bytes().any(|byte| byte.is_ascii_uppercase());
    let minimum = if sentence { 12 } else { 8 };
    value.len() >= minimum
        && !value.contains(char::is_whitespace)
        && has_letter
        && (has_digit(value)
            || (mixed_case && value.len() >= 20)
            || (quoted && name.eq_ignore_ascii_case("secret")))
}

/// Redact one named value, such as a metadata entry or a filter.
fn redact_named(name: &str, value: &mut String) {
    if patterns().sensitive_name.is_match(name) && !value.is_empty() && !is_placeholder(value) {
        *value = REDACTED.to_string();
    } else {
        redact_in_place(value);
    }
}

pub(crate) fn redact_in_place(text: &mut String) {
    if let Cow::Owned(redacted) = redact_secrets(text) {
        *text = redacted;
    }
}

/// Redact plain string filters or attributes by name and by content.
pub(crate) fn redact_named_strings<'a>(
    values: impl IntoIterator<Item = (&'a String, &'a mut String)>,
) {
    for (name, value) in values {
        redact_named(name, value);
    }
}

/// Redact every string in a JSON value, using object keys as names.
pub(crate) fn redact_json(name: &str, value: &mut Value) {
    match value {
        Value::String(text) => redact_named(name, text),
        Value::Array(items) => items.iter_mut().for_each(|item| redact_json(name, item)),
        Value::Object(fields) => fields
            .iter_mut()
            .for_each(|(name, value)| redact_json(name, value)),
        _ => {}
    }
}

/// Redact a document's text and its caller-supplied filters. Identity fields
/// are left alone so lookups, ownership and retries keep working.
pub(crate) fn redact_document(document: &mut SourceDocument) {
    if let Cow::Owned(content) = redact_secrets(&document.content) {
        document.doc_length = content.len();
        document.content = content.into();
    }
    document.headings.iter_mut().for_each(redact_in_place);
    document.links.iter_mut().for_each(redact_in_place);
    for phrase in &mut document.key_phrases {
        redact_in_place(&mut phrase.text);
    }
    redact_named_strings(
        document
            .filters
            .iter_mut()
            .filter(|(key, _)| crate::memory_api::is_user_metadata_filter(key)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_replaced_and_the_text_around_them_is_kept() {
        for (text, expected) in [
            (
                "Deploy with api_key=abcd1234efgh5678, then restart.",
                "Deploy with api_key=[REDACTED], then restart.",
            ),
            (
                "curl -H 'Authorization: Bearer abc123def456ghi789' https://x.test",
                "curl -H 'Authorization: Bearer [REDACTED]' https://x.test",
            ),
            (
                "DATABASE_URL=postgres://app:hunter2@db.test/app",
                "DATABASE_URL=postgres://app:[REDACTED]@db.test/app",
            ),
            ("password: correcthorse", "password: [REDACTED]"),
            (
                "The password is hunter22 now",
                "The password is [REDACTED] now",
            ),
            ("DB_PASSWORD=\"two words\"", "DB_PASSWORD=\"[REDACTED]\""),
            (
                r#"{"client_secret":"abcdefghij","user":"ann"}"#,
                r#"{"client_secret":"[REDACTED]","user":"ann"}"#,
            ),
            (
                r#"{\"token\":\"abc12345xyz\"}"#,
                r#"{\"token\":\"[REDACTED]\"}"#,
            ),
            (
                "key AKIAIOSFODNN7EXAMPLE and ghp_abcdefghijklmnop1234 leaked",
                "key [REDACTED] and [REDACTED] leaked",
            ),
            (
                "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----\nb",
                "a\n[REDACTED]\nb",
            ),
            (
                "x -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0B\nand prose",
                "x [REDACTED]\nand prose",
            ),
        ] {
            let once = redact_secrets(text);
            assert_eq!(once, expected);
            assert_eq!(redact_secrets(&once), expected, "must be stable");
        }
    }

    #[test]
    fn ordinary_notes_and_code_are_unchanged() {
        for text in [
            "Rotate the token every 90 days.",
            "token: rotate it every 90 days",
            "The API key is stored in the vault, never in the repo.",
            "max_tokens: 4096, token_count = 12",
            "Password: required. Tokens expire on 2026-10-01.",
            "password = os.environ['DB_PASSWORD']",
            "token = get_token()",
            "server_token_file = \"/path/to/server-token\"",
            "export API_KEY=$VAULT_KEY",
            "Use bearer authentication for the sk-learn-style-pipeline-module.",
            "See https://example.test:8080/docs and mail ann@example.test",
        ] {
            assert_eq!(redact_secrets(text), text);
        }
    }

    #[test]
    fn json_values_are_redacted_by_name_and_by_content() {
        let mut value = serde_json::json!({
            "db": {"password": "x", "host": "db.test"},
            "notes": ["token=abcd1234efgh"],
            "token_count": 12
        });
        redact_json("metadata", &mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "db": {"password": "[REDACTED]", "host": "db.test"},
                "notes": ["token=[REDACTED]"],
                "token_count": 12
            })
        );
    }
}
