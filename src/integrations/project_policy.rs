//! The memory policy block in `AGENTS.md`, which Codex and Copilot CLI read.

use crate::integrations::project_registry;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// The installed agents that need the block.
const READERS: &[&str] = &["codex", "copilot"];

/// Delimiters so the block can be found and replaced without touching the rest of
/// a file the user also writes in.
const POLICY_START: &str = "<!-- membrick:memory-policy:start -->";
const POLICY_END: &str = "<!-- membrick:memory-policy:end -->";

/// Writes the memory policy into the project's `AGENTS.md`, which Codex and
/// Copilot CLI read for standing instructions, the counterpart to the skill file
/// the Claude installer writes. Without it the hooks record a project the agent is never told
/// to consult.
///
/// `AGENTS.md` belongs to the user, so the block is delimited and replaced in
/// place; everything outside it is left exactly as it was, and an existing file
/// is never clobbered.
pub(crate) fn install(root: &Path) -> Result<PathBuf> {
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let path = root.join("AGENTS.md");
    let block = include_str!("codex/agents_md.md").trim_end();

    let next = match fs::read_to_string(&path) {
        Ok(existing) => match (existing.find(POLICY_START), existing.find(POLICY_END)) {
            (Some(start), Some(end)) if end > start => {
                let mut updated = String::with_capacity(existing.len());
                updated.push_str(&existing[..start]);
                updated.push_str(block);
                updated.push_str(&existing[end + POLICY_END.len()..]);
                updated
            }
            _ => {
                let mut updated = existing.trim_end().to_string();
                if !updated.is_empty() {
                    updated.push_str("\n\n");
                }
                updated.push_str(block);
                updated.push('\n');
                updated
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => format!("{block}\n"),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    };

    fs::write(&path, &next).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

/// Remove the block, unless another agent installed in the project reads it.
pub(crate) fn remove(root: &Path, provider: &str) -> Result<()> {
    let path = &root.join("AGENTS.md");
    if !path.exists() || project_registry::shared_with(root, provider, READERS)? {
        return Ok(());
    }
    let existing =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let (Some(start), Some(end)) = (existing.find(POLICY_START), existing.find(POLICY_END)) else {
        return Ok(());
    };
    if end <= start {
        return Ok(());
    }
    let mut updated = String::with_capacity(existing.len());
    updated.push_str(&existing[..start]);
    updated.push_str(&existing[end + POLICY_END.len()..]);
    if updated.trim().is_empty() {
        fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))?;
    } else {
        fs::write(path, &updated)
            .with_context(|| format!("failed to update {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_block_is_written_once_and_removed_without_touching_user_text() {
        let dir = std::env::temp_dir().join(format!("membrick-agents-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("AGENTS.md");
        fs::write(&path, "# Mine\n\nMy own standing instructions.\n").unwrap();

        install(&dir).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        assert!(once.contains("My own standing instructions."));
        assert_eq!(once.matches(POLICY_START).count(), 1);

        install(&dir).unwrap();
        // A second install replaces the block rather than appending another.
        assert_eq!(once, fs::read_to_string(&path).unwrap());

        remove(&dir, "copilot").unwrap();
        let left = fs::read_to_string(&path).unwrap();
        assert!(left.contains("My own standing instructions."));
        assert!(!left.contains(POLICY_START));
        fs::remove_dir_all(&dir).unwrap();
    }
}
