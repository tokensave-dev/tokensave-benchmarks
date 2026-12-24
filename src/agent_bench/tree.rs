//! Files that a session or graded code could write, as the runner may use
//! them: never through a link, and never as the source of its own state.

use std::fs;
use std::io;
use std::path::{Component, Path};

/// What a path below a directory is, without following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Entry {
    Missing,
    File,
    /// A directory, a link or a device, or a path that leads through a link or
    /// out of the directory.
    Other,
}

/// Looks at every part of `path`, so that a linked directory is found too.
pub(super) fn entry(root: &Path, path: &Path) -> io::Result<Entry> {
    let mut current = root.to_owned();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Ok(Entry::Other);
        };
        current.push(name);
        let kind = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata.file_type(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Entry::Missing),
            Err(error) => return Err(error),
        };
        if parts.peek().is_none() && kind.is_file() {
            return Ok(Entry::File);
        }
        if !kind.is_dir() {
            return Ok(Entry::Other);
        }
    }
    Ok(Entry::Other)
}

/// Copies a directory with its links and times. Cargo compares times to find
/// out what it must build again.
pub(super) fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            link(&fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
            fs::File::options()
                .write(true)
                .open(&target)
                .or_else(|_| fs::File::open(&target))?
                .set_modified(entry.metadata()?.modified()?)?;
        }
    }
    let modified = fs::metadata(from)?.modified()?;
    if cfg!(unix) {
        fs::File::open(to)?.set_modified(modified)?;
    }
    Ok(())
}

#[cfg(unix)]
fn link(to: &Path, path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, path)
}

#[cfg(not(unix))]
fn link(_: &Path, path: &Path) -> io::Result<()> {
    Err(io::Error::other(format!(
        "cannot copy the link {}",
        path.display()
    )))
}

/// Removes a directory, also if its owner made parts of it unreadable. Links
/// are removed and not followed.
pub(super) fn remove(directory: &Path) -> io::Result<()> {
    if fs::symlink_metadata(directory).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        return Ok(());
    }
    if fs::remove_dir_all(directory).is_ok() {
        return Ok(());
    }
    open_up(directory)?;
    fs::remove_dir_all(directory)
}

fn open_up(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        // The type of the entry itself, so a link to a directory is no directory.
        if entry.file_type()?.is_dir() {
            open_up(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, SystemTime};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn a_path_through_a_link_is_no_file() {
        let (work, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let root = work.path();
        fs::write(outside.path().join("file"), "").unwrap();
        fs::create_dir(root.join("directory")).unwrap();
        fs::write(root.join("directory/file"), "").unwrap();
        symlink(outside.path(), root.join("linked")).unwrap();
        symlink(outside.path().join("file"), root.join("link")).unwrap();
        let entry = |path: &str| entry(root, Path::new(path)).unwrap();
        assert_eq!(entry("directory/file"), Entry::File);
        assert_eq!(entry("directory/none"), Entry::Missing);
        assert_eq!(entry("none/file"), Entry::Missing);
        for path in [
            "directory",
            "directory/file/x",
            "link",
            "linked",
            "linked/file",
            "linked/none",
            "../file",
            "/etc/passwd",
            "",
        ] {
            assert_eq!(entry(path), Entry::Other, "{path}");
        }
    }

    #[test]
    fn a_copy_keeps_times_and_links() {
        let work = TempDir::new().unwrap();
        let (from, to) = (work.path().join("from"), work.path().join("to"));
        fs::create_dir_all(from.join("directory")).unwrap();
        fs::write(from.join("directory/file"), "text").unwrap();
        fs::set_permissions(
            from.join("directory/file"),
            fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        symlink("directory/file", from.join("link")).unwrap();
        let earlier = SystemTime::now() - Duration::from_secs(1000);
        for path in ["directory/file", "directory"] {
            let file = fs::File::open(from.join(path)).unwrap();
            file.set_modified(earlier).unwrap();
        }
        copy(&from, &to).unwrap();
        for path in ["directory/file", "directory", ""] {
            let (old, new) = (
                fs::metadata(from.join(path)).unwrap(),
                fs::metadata(to.join(path)).unwrap(),
            );
            assert_eq!(old.modified().unwrap(), new.modified().unwrap(), "{path}");
            assert_eq!(old.permissions(), new.permissions(), "{path}");
        }
        assert_eq!(
            fs::read_to_string(to.join("directory/file")).unwrap(),
            "text"
        );
        assert_eq!(
            fs::read_link(to.join("link")).unwrap(),
            Path::new("directory/file")
        );
    }

    #[test]
    fn closed_directories_are_removed_and_links_are_not_followed() {
        let (work, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let kept = outside.path().join("kept");
        fs::write(&kept, "").unwrap();
        let directory = work.path().join("directory");
        fs::create_dir_all(directory.join("closed/inner")).unwrap();
        fs::write(directory.join("closed/inner/file"), "").unwrap();
        symlink(outside.path(), directory.join("closed/link")).unwrap();
        for path in ["closed/inner", "closed"] {
            let closed = fs::Permissions::from_mode(0o000);
            fs::set_permissions(directory.join(path), closed).unwrap();
        }
        remove(&directory).unwrap();
        assert!(!directory.exists() && kept.exists());
        remove(&directory).unwrap();
    }
}
