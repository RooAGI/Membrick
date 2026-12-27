//! Reads of untrusted workspace paths that never follow a link.
use std::fs::File;
use std::io;
use std::path::{Component, Path};

/// Open a regular file without following a symlink in any path component.
/// Each directory descriptor pins the next lookup, so a directory rename or
/// symlink replacement cannot redirect a later lookup to another directory.
#[cfg(unix)]
pub(crate) fn open_regular_file(path: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let mut directory = File::open(if path.is_absolute() { "/" } else { "." })?;
    let components = path
        .components()
        .filter(|c| !matches!(c, Component::RootDir | Component::CurDir))
        .collect::<Vec<_>>();
    if components.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (index, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
        let last = index + 1 == components.len();
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | if last {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        // SAFETY: the directory descriptor is owned and live; name is a
        // nul-terminated CString. No create flag is used, so no mode is needed.
        let descriptor = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor, which this File owns once.
        let file = unsafe { File::from_raw_fd(descriptor) };
        if last {
            return if file.metadata()?.is_file() {
                Ok(file)
            } else {
                Err(io::ErrorKind::InvalidInput.into())
            };
        }
        directory = file;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

/// Open a regular file without following a link in any path component.
///
/// The drive or share is opened first. The rest of the path is then looked up
/// in one call that fails on any symlink, junction or mount point, so there is
/// no gap between checking a directory and using it.
#[cfg(windows)]
pub(crate) fn open_regular_file(path: &Path) -> io::Result<File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{PathBuf, Prefix};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, HANDLE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let mut root = PathBuf::new();
    let mut has_prefix = false;
    let mut name = Vec::<u16>::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(_)
                | Prefix::VerbatimDisk(_)
                | Prefix::UNC(..)
                | Prefix::VerbatimUNC(..) => {
                    has_prefix = true;
                    root.push(component);
                }
                // Devices and named pipes are not regular files.
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            },
            Component::RootDir => root.push(component),
            Component::CurDir => {}
            Component::ParentDir => return Err(io::ErrorKind::InvalidInput.into()),
            Component::Normal(part) => {
                if !name.is_empty() {
                    name.push(u16::from(b'\\'));
                }
                let start = name.len();
                name.extend(part.encode_wide());
                // A colon names an alternate stream of the file.
                if name[start..].contains(&u16::from(b':')) {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
            }
        }
    }
    // `C:file` depends on the current directory of that drive.
    if name.is_empty() || (has_prefix && !root.has_root()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if root.as_os_str().is_empty() {
        root.push(".");
    }
    let root = std::fs::OpenOptions::new()
        .access_mode(FILE_TRAVERSE | SYNCHRONIZE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(root)?;

    let length =
        u16::try_from(name.len() * 2).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root.as_raw_handle() as HANDLE,
        ObjectName: &object_name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: IO_STATUS_BLOCK is plain data, for which all zeros is valid.
    let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer refers to a local that outlives the call, and
    // `root` stays open during it. The open is synchronous.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_READ,
            &attributes,
            &mut status_block,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status < 0 {
        // SAFETY: converts a number and touches no memory of ours.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    // SAFETY: the call succeeded, so this is a new handle that File owns once.
    let file = unsafe { File::from_raw_handle(handle as _) };
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidInput.into())
    }
}

/// Other targets have no implementation: skip automatic content capture
/// rather than follow a mutable path.
#[cfg(not(any(unix, windows)))]
pub(crate) fn open_regular_file(_path: &Path) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn test_root(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "membrick-file-access-{name}-{}-{}",
            std::process::id(),
            crate::pipeline::watcher::workspace_now_ms()
        ));
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/file.txt"), "content").unwrap();
        root
    }

    #[test]
    fn opens_regular_files_and_reports_the_others() {
        let root = test_root("regular");
        let mut text = String::new();
        open_regular_file(&root.join("real").join("file.txt"))
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "content");
        // Callers treat a file that does not exist yet as empty.
        for missing in [root.join("real").join("none"), root.join("none").join("x")] {
            assert_eq!(
                open_regular_file(&missing).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert!(open_regular_file(&root.join("real")).is_err());
        // Joining onto a Windows `\\?\` path would resolve the `..` right away.
        let plain = root.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let parent = Path::new(&plain).join("real").join("..").join("real");
        assert!(std::fs::read(parent.join("file.txt")).is_ok());
        assert_eq!(
            open_regular_file(&parent.join("file.txt")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn refuses_windows_links_streams_and_devices() {
        let root = test_root("links");
        let real = root.join("real");
        // The usual form without the \\?\ prefix, with either separator.
        let plain = real.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        assert!(open_regular_file(Path::new(&format!(r"{plain}\file.txt"))).is_ok());
        let slashes = format!("{}/file.txt", plain.replace('\\', "/"));
        assert!(open_regular_file(Path::new(&slashes)).is_ok());

        // A junction needs no special rights, unlike a symlink.
        let junction = root.join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(junction.to_string_lossy().trim_start_matches(r"\\?\"))
            .arg(&plain)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(std::fs::read(junction.join("file.txt")).is_ok());
        assert!(open_regular_file(&junction.join("file.txt")).is_err());

        let link = root.join("link.txt");
        if std::os::windows::fs::symlink_file(real.join("file.txt"), &link).is_ok() {
            assert!(open_regular_file(&link).is_err());
        }

        std::fs::write(format!(r"{plain}\file.txt:hidden"), "stream").unwrap();
        assert!(open_regular_file(Path::new(&format!(r"{plain}\file.txt:hidden"))).is_err());
        assert!(open_regular_file(Path::new(r"\\.\pipe\membrick")).is_err());
        assert!(open_regular_file(Path::new("C:file.txt")).is_err());
        std::fs::remove_dir(junction).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
