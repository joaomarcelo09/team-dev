//! File I/O beneath a root folder that never follows a symlink.
//!
//! The host uses it on paths inside a sandboxed project: the sandbox can write there, so it can
//! swap any file or folder for a symlink to a host file at any time, even after the host checked
//! the path. Every component is opened relative to the previous folder's descriptor with
//! `O_NOFOLLOW`, so a symlink anywhere below the root is refused instead of followed, and only
//! regular files with a single link are read or written.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

/// How `write` treats a file that is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    Replace,
    Append,
    CreateNew,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

/// The components of `rel`, which must stay beneath its root: no `..`, no absolute path.
fn names(rel: &Path) -> io::Result<Vec<CString>> {
    let mut out = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => {
                out.push(CString::new(name.as_bytes()).map_err(|_| invalid("the path holds a NUL byte"))?)
            }
            Component::CurDir => {}
            _ => return Err(invalid("the path must be relative and stay beneath its root")),
        }
    }
    Ok(out)
}

/// Validate a relative file path without accessing the filesystem.
pub fn validate_file_path(rel: &Path) -> io::Result<()> {
    split(rel).map(|_| ())
}

/// `openat` that never follows a symlink in the last component.
fn open_at(dir: &File, name: &CString, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and `dir` is a live descriptor for the whole call.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by `openat` and nothing else owns it.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// Opens the folder `dirs` beneath `root`, one component at a time, creating missing ones when
/// `create` is set. The root itself is trusted (the host chose it).
fn open_dir(root: &Path, dirs: &[CString], create: bool) -> io::Result<File> {
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)?;
    for name in dirs {
        if create {
            // SAFETY: as in `open_at`. An existing entry (even a symlink) is left alone and then
            // refused by the `O_NOFOLLOW` open below unless it is a real folder.
            let made = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o755) };
            if made != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
        }
        dir = open_at(&dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    }
    Ok(dir)
}

/// Splits `rel` into its folders and the file name.
fn split(rel: &Path) -> io::Result<(Vec<CString>, CString)> {
    let mut dirs = names(rel)?;
    let file = dirs.pop().ok_or_else(|| invalid("the path names no file"))?;
    Ok((dirs, file))
}

/// Refuses anything but a regular file with a single link (no FIFO, device or hard link).
fn check_regular(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid("not a regular file"));
    }
    if meta.nlink() != 1 {
        return Err(invalid("the file has more than one link"));
    }
    Ok(())
}

/// Reads the UTF-8 file `rel` beneath `root`, at most `max` bytes.
pub fn read(root: &Path, rel: &Path, max: u64) -> io::Result<String> {
    let (dirs, name) = split(rel)?;
    let dir = open_dir(root, &dirs, false)?;
    // Non-blocking, so a FIFO cannot hang the open; it is refused just after.
    let file = open_at(&dir, &name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    check_regular(&file)?;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid("the file is too large"));
    }
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the file is not UTF-8"))
}

/// Writes `bytes` to `rel` beneath `root`, creating its missing folders.
pub fn write(root: &Path, rel: &Path, bytes: &[u8], mode: WriteMode) -> io::Result<()> {
    let (dirs, name) = split(rel)?;
    let dir = open_dir(root, &dirs, true)?;
    let mut flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK;
    if mode == WriteMode::CreateNew {
        flags |= libc::O_EXCL;
    }
    if mode == WriteMode::Append {
        flags |= libc::O_APPEND;
    }
    let mut file = open_at(&dir, &name, flags, 0o644)?;
    // Checked before truncating, so a refused file is left as it was.
    check_regular(&file)?;
    if mode == WriteMode::Replace {
        file.set_len(0)?;
    }
    // One write call: appended lines from concurrent writers never interleave.
    file.write_all(bytes)
}

/// Writes a host-private file (mode 0600) at `path`, in a folder the host owns, without following a
/// symlink at its name.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    // `mode` applies only to a new file.
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jgt-confined-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_beneath_the_root_are_written_and_read() {
        let root = temp("plain");
        write(&root, Path::new("a/b/c.md"), b"one\n", WriteMode::Replace).unwrap();
        write(&root, Path::new("a/b/c.md"), b"two\n", WriteMode::Append).unwrap();
        assert_eq!(read(&root, Path::new("a/b/c.md"), 100).unwrap(), "one\ntwo\n");
        write(&root, Path::new("a/b/c.md"), b"new", WriteMode::Replace).unwrap();
        assert_eq!(read(&root, Path::new("./a/b/c.md"), 100).unwrap(), "new");
        assert!(read(&root, Path::new("a/b/c.md"), 2).is_err(), "over the size cap");
        assert!(read(&root, Path::new("a/../a/b/c.md"), 100).is_err());
        assert!(write(&root, &root.join("x"), b"x", WriteMode::Replace).is_err());
        assert_eq!(write(&root, Path::new("a/b/c.md"), b"overwrite", WriteMode::CreateNew).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&root, Path::new("a/b/c.md"), 100).unwrap(), "new");
        assert!(write(&root, Path::new("../escape"), b"x", WriteMode::CreateNew).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symlinks_and_special_files_are_refused() {
        let root = temp("links");
        let host = temp("links-host");
        std::fs::write(host.join("secret"), "secret").unwrap();
        std::fs::create_dir_all(root.join("dir")).unwrap();
        symlink(host.join("secret"), root.join("dir/file")).unwrap();
        symlink(&host, root.join("linked")).unwrap();

        assert!(read(&root, Path::new("dir/file"), 100).is_err());
        assert!(read(&root, Path::new("linked/secret"), 100).is_err());
        assert!(write(&root, Path::new("dir/file"), b"x", WriteMode::Append).is_err());
        assert!(write(&root, Path::new("dir/file"), b"x", WriteMode::Replace).is_err());
        assert!(write(&root, Path::new("linked/new"), b"x", WriteMode::Replace).is_err());
        assert!(write(&root, Path::new("dir/file"), b"x", WriteMode::CreateNew).is_err());
        assert!(write(&root, Path::new("linked/new"), b"x", WriteMode::CreateNew).is_err());
        assert_eq!(std::fs::read_to_string(host.join("secret")).unwrap(), "secret");
        assert!(!host.join("new").exists());

        std::fs::hard_link(host.join("secret"), root.join("dir/hard")).unwrap();
        assert!(read(&root, Path::new("dir/hard"), 100).is_err());
        assert!(write(&root, Path::new("dir/hard"), b"x", WriteMode::Replace).is_err());
        assert_eq!(std::fs::read_to_string(host.join("secret")).unwrap(), "secret");
        assert!(read(&root, Path::new("dir"), 100).is_err(), "a folder is not a file");
        let private = root.join("private/brief.md");
        write_private(&private, b"brief").unwrap();
        let mode = std::fs::metadata(&private).unwrap().permissions();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);
        assert!(write_private(&root.join("dir/file"), b"x").is_err(), "a symlink is not followed");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&host);
    }
}
