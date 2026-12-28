//! The memory skill at `.agents/skills`, which Codex and AGY both read.

use anyhow::{Context, Result};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const GENERATED: &str = include_str!("agy/skill.md");

/// Write the skill and describe what happened. A file with other text may be
/// the user's own, so it is kept unless `force` is set. That is no reason to
/// stop the installation: the MCP server and the hooks work without the skill.
pub(crate) fn install(root: &Path, provider: &str, force: bool) -> Result<String> {
    let path = skill_path(root)?;
    match fs::read_to_string(&path) {
        Ok(existing) if existing != GENERATED && !force => {
            return Ok(format!(
                "Kept the existing {provider} memory skill at {} because it differs from the one \
                 Membrick installs. To replace it, delete it and install again.",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()))
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&path, GENERATED).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(format!(
        "Wrote {provider} memory skill to {}",
        path.display()
    ))
}

fn skill_path(root: &Path) -> Result<PathBuf> {
    let root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    Ok(root.join(".agents/skills/membrick-memory/SKILL.md"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_different_skill_is_kept_without_stopping_the_installation() {
        let root = std::env::temp_dir().join(format!("membrick-skill-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = skill_path(&root).unwrap();
        assert!(install(&root, "AGY", false).unwrap().starts_with("Wrote"));
        assert!(install(&root, "Codex", false).unwrap().starts_with("Wrote"));
        assert_eq!(fs::read_to_string(&path).unwrap(), GENERATED);

        fs::write(&path, "my own skill").unwrap();
        for provider in ["AGY", "Codex"] {
            assert!(install(&root, provider, false).unwrap().starts_with("Kept"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "my own skill");
        }

        assert!(install(&root, "AGY", true).unwrap().starts_with("Wrote"));
        assert_eq!(fs::read_to_string(&path).unwrap(), GENERATED);
        fs::remove_dir_all(root).unwrap();
    }
}
