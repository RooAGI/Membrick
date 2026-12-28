//! Discovery for the CLI process that can host a project resident.

use anyhow::Result;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

static RUNNING_CLI: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record that this process is the Membrick CLI, not a program that uses the
/// library.
pub(crate) fn note_running_cli() {
    RUNNING_CLI.store(true, std::sync::atomic::Ordering::Release);
}

/// The path of the Membrick CLI, when this process is one.
pub(crate) fn running_cli() -> Option<PathBuf> {
    RUNNING_CLI
        .load(std::sync::atomic::Ordering::Acquire)
        .then(own_executable)?
        .ok()
}

/// The path this program was started from. After an upgrade replaced the file,
/// this is the new program.
pub(crate) fn own_executable() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(replaced_program)
}

/// Linux marks the path of a program whose file was replaced.
fn replaced_program(path: PathBuf) -> PathBuf {
    path.to_str()
        .filter(|_| !path.exists())
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .unwrap_or(path)
}

/// Resolve the CLI selected by a caller or binding, then this process when it
/// is the CLI, then look for `membrick` on PATH. Another program's executable
/// is never assumed to be the Membrick CLI.
pub(crate) fn resolve_resident_executable(candidate: Option<&Path>) -> Result<PathBuf> {
    let running_cli = candidate.is_none().then(running_cli).flatten();
    resolve_from(
        candidate.or(running_cli.as_deref()),
        std::env::var_os("PATH").as_deref(),
    )
}

fn resolve_from(candidate: Option<&Path>, search_path: Option<&OsStr>) -> Result<PathBuf> {
    if let Some(candidate) = candidate {
        anyhow::ensure!(
            is_executable_file(candidate),
            "configured resident executable is missing or not executable: {}",
            candidate.display()
        );
        return Ok(candidate.to_owned());
    }

    let executable_name = if cfg!(windows) {
        "membrick.exe"
    } else {
        "membrick"
    };
    if let Some(search_path) = search_path {
        for directory in std::env::split_paths(search_path) {
            let candidate = directory.join(executable_name);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    anyhow::bail!(
        "could not find the Membrick CLI; set resident_executable or install `membrick` on PATH"
    )
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "membrick-resident-executable-{}-{}-{id}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_program_replaced_by_an_upgrade_is_found_again() {
        let directory = TempDir::new();
        let cli = directory.0.join("membrick");
        let marked = directory.0.join("membrick (deleted)");
        // Without a new program the path stays as it is.
        assert_eq!(replaced_program(marked.clone()), marked);
        write_cli(&cli);
        assert_eq!(replaced_program(marked), cli);
        assert_eq!(replaced_program(cli.clone()), cli);
    }

    fn write_cli(path: &Path) {
        std::fs::write(path, b"test cli").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn explicit_candidate_takes_precedence_over_path() {
        let root = TempDir::new();
        let explicit = root.0.join("explicit");
        let on_path = root.0.join(if cfg!(windows) {
            "membrick.exe"
        } else {
            "membrick"
        });
        write_cli(&explicit);
        write_cli(&on_path);

        let resolved = resolve_from(Some(&explicit), Some(root.0.as_os_str())).unwrap();
        assert_eq!(resolved, explicit);
    }

    #[test]
    fn path_lookup_finds_only_the_membrick_cli_name() {
        let root = TempDir::new();
        let cli = root.0.join(if cfg!(windows) {
            "membrick.exe"
        } else {
            "membrick"
        });
        write_cli(&cli);

        let resolved = resolve_from(None, Some(root.0.as_os_str())).unwrap();
        assert_eq!(resolved, cli);
    }

    #[test]
    fn missing_or_invalid_candidate_does_not_fall_back_to_another_executable() {
        let root = TempDir::new();
        let path_cli = root.0.join(if cfg!(windows) {
            "membrick.exe"
        } else {
            "membrick"
        });
        write_cli(&path_cli);
        let missing = root.0.join("missing-membrick");

        assert!(resolve_from(Some(&missing), Some(root.0.as_os_str())).is_err());
        assert!(resolve_from(None, None).is_err());
    }
}
