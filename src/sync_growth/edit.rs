//! Changes to one file that alter what an index records, and their undo.

use std::io;
use std::path::Path;
use std::path::PathBuf;

/// None of these adds or removes code, so after the undo the project is the
/// same as before.
#[derive(Debug, Clone, Copy)]
pub(super) enum EditKind {
    /// Adds a blank first line, which moves every symbol of the file.
    Prepend,
    /// Adds a blank last line, which moves no symbol.
    Append,
    Rename,
    Delete,
}

/// One applied change.
pub(super) struct Edit {
    path: PathBuf,
    original: Vec<u8>,
    permissions: std::fs::Permissions,
    renamed: Option<PathBuf>,
}

impl EditKind {
    pub(super) const ALL: [Self; 4] = [Self::Prepend, Self::Append, Self::Rename, Self::Delete];

    pub(super) fn apply(self, path: &Path) -> io::Result<Edit> {
        let original = std::fs::read(path)?;
        let permissions = std::fs::metadata(path)?.permissions();
        let mut renamed = None;
        match self {
            Self::Prepend => std::fs::write(path, [b"\n", original.as_slice()].concat())?,
            Self::Append => std::fs::write(path, [original.as_slice(), b"\n"].concat())?,
            Self::Rename => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let target = path.with_file_name(format!("renamed_{name}"));
                if target.exists() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                std::fs::rename(path, &target)?;
                renamed = Some(target);
            }
            Self::Delete => std::fs::remove_file(path)?,
        }
        Ok(Edit {
            path: path.to_path_buf(),
            original,
            permissions,
            renamed,
        })
    }
}

impl Edit {
    pub(super) fn undo(self) -> io::Result<()> {
        if let Some(renamed) = self.renamed {
            return std::fs::rename(renamed, self.path);
        }
        std::fs::write(&self.path, self.original)?;
        // A file that was deleted comes back with the default mode.
        std::fs::set_permissions(self.path, self.permissions)
    }
}
