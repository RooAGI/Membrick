//! Folders where clients and the project resident meet without a socket.
//!
//! Each folder holds the request queue (`requests/`), the provider leases
//! (`provider-leases/`) and the provider lifecycle lock. A client uses the
//! first folder it can write; the resident serves every folder it can
//! prepare. The order is the same for every provider:
//!
//! 1. `<project>/.membrick/runtime`
//! 2. `/tmp/membrick-<uid>/<project key>` (Unix)
//! 3. `<client_runtime_dir>/<project key>`, when `server.toml` sets it (Unix)
//!
//! Folders outside the project are shared places, so each must be a real
//! folder owned by this user with mode `0700`. Anyone who could write one
//! could add memories, and anyone who could read one could read results.

use super::*;

/// The candidate meeting folders for `root`, in the order clients try them.
pub(crate) fn rendezvous_dirs(root: &Path) -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut dirs = vec![project_rendezvous_dir(root)];
    #[cfg(unix)]
    {
        let key = project_key(root);
        dirs.push(shared_tmp_parent().join(&key));
        if let Some(configured) = configured_client_runtime_dir(root) {
            dirs.push(configured.join(&key));
        }
    }
    dirs
}

pub(crate) fn project_rendezvous_dir(root: &Path) -> PathBuf {
    root.join(".membrick").join("runtime")
}

/// A stable name for the project inside a shared folder. It depends only on
/// the canonical project root, never on environment variables, which some
/// sandboxes change; the shared parent already separates users by uid.
pub(crate) fn project_key(root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    let hex = digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("p-{hex}")
}

#[cfg(unix)]
fn shared_tmp_parent() -> PathBuf {
    PathBuf::from("/tmp").join(format!("membrick-{}", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
fn configured_client_runtime_dir(root: &Path) -> Option<PathBuf> {
    let configured = crate::server_configuration::ServerConfiguration::for_project(root)
        .ok()?
        .client_runtime_dir?;
    if configured.is_absolute() {
        Some(configured)
    } else {
        tracing::warn!(
            "ignoring client_runtime_dir {}: it must be an absolute path",
            configured.display()
        );
        None
    }
}

/// Create `dir` if needed and confirm it is safe to exchange requests in.
/// The project folder is private by construction; any other folder and its
/// parent must be real folders owned by this user with mode `0700`.
pub(crate) fn prepare_rendezvous_dir(root: &Path, dir: &Path) -> Result<PathBuf> {
    if dir == project_rendezvous_dir(root) {
        return runtime_dir(root);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let parent = dir
            .parent()
            .ok_or_else(|| anyhow::anyhow!("{} has no parent folder", dir.display()))?;
        for folder in [parent, dir] {
            match fs::DirBuilder::new().mode(0o700).create(folder) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot create {}", folder.display()))
                }
            }
            verify_private_dir(folder)?;
        }
        Ok(dir.to_path_buf())
    }
    #[cfg(windows)]
    {
        anyhow::bail!("{} is not a supported meeting folder", dir.display())
    }
}

/// Refuse a folder another user could have made or can reach.
#[cfg(unix)]
pub(crate) fn verify_private_dir(folder: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = fs::symlink_metadata(folder)
        .with_context(|| format!("cannot inspect {}", folder.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_dir(),
        "{} is not a real folder (a symlink or a file is never used)",
        folder.display()
    );
    let uid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        metadata.uid() == uid,
        "{} is owned by uid {}, not by this user (uid {uid})",
        folder.display(),
        metadata.uid()
    );
    let mode = metadata.permissions().mode() & 0o777;
    anyhow::ensure!(
        mode == 0o700,
        "{} has mode {mode:o}; it must be 700",
        folder.display()
    );
    Ok(())
}

/// Run `attempt` in each meeting folder in order and return the first
/// success, preparing a folder only when it is reached. Clients use this, so
/// a folder outside the project is created only when an earlier one failed.
pub(crate) fn first_rendezvous_dir<T>(
    root: &Path,
    mut attempt: impl FnMut(&Path) -> Result<T>,
) -> std::result::Result<T, Vec<String>> {
    let mut skipped = Vec::new();
    for dir in rendezvous_dirs(root) {
        match prepare_rendezvous_dir(root, &dir).and_then(|dir| attempt(&dir)) {
            Ok(value) => return Ok(value),
            Err(error) => skipped.push(format!("{}: {error:#}", dir.display())),
        }
    }
    Err(skipped)
}

/// Remove a test project's folders outside its own temporary folder. Call
/// it before the project folder itself is removed.
#[cfg(test)]
pub(crate) fn remove_shared_meetings_for_test(root: &Path) {
    for dir in rendezvous_dirs(root).into_iter().skip(1) {
        let _ = fs::remove_dir_all(dir);
    }
}

/// The meeting folders that can be used now, with the reason each other
/// candidate was skipped. The resident uses this to serve every folder.
pub(crate) fn usable_rendezvous_dirs(root: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut usable = Vec::new();
    let mut skipped = Vec::new();
    for dir in rendezvous_dirs(root) {
        match prepare_rendezvous_dir(root, &dir) {
            Ok(dir) => usable.push(dir),
            Err(error) => skipped.push(format!("{}: {error:#}", dir.display())),
        }
    }
    (usable, skipped)
}
