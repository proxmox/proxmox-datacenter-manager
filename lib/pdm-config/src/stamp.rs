use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

use anyhow::Error;

/// File metadata used to detect configuration file changes across atomic replacements.
///
/// Keying on device, inode, length, and modification time (or file absence) detects atomic
/// replacements even within a single coarse filesystem timestamp tick, as well as deletions and
/// size changes. Equal-length in-place edits with a preserved mtime, unobserved inode reuse, or
/// symlink re-targeting to the same target are not distinguishable from metadata alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStamp {
    Untracked,
    Missing,
    File {
        dev: u64,
        ino: u64,
        len: u64,
        modified: SystemTime,
    },
    Unavailable,
}

impl FileStamp {
    pub fn from_metadata(meta: &Metadata) -> io::Result<Self> {
        Ok(Self::File {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified()?,
        })
    }

    pub fn read(path: &Path) -> Self {
        match fs::metadata(path).and_then(|meta| Self::from_metadata(&meta)) {
            Ok(stamp) => stamp,
            Err(err) if err.kind() == ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Unavailable,
        }
    }

    pub fn cacheable(&self) -> bool {
        matches!(self, Self::Missing | Self::File { .. })
    }
}

/// UTF-8 file contents paired with the [`FileStamp`] of the opened file descriptor (or
/// [`FileStamp::Missing`] when `open` returned `ENOENT`).
pub struct StampedFile {
    pub stamp: FileStamp,
    pub content: String,
    /// True when the descriptor's metadata matched before and after reading (or the file was
    /// absent on open). Callers that require a coherent file revision must reject and retry
    /// `content` whenever this is `false`.
    pub stable: bool,
}

/// Result of reading and parsing a configuration source together with the [`FileStamp`] of the
/// data actually opened.
pub struct StampedRead<T> {
    pub stamp: FileStamp,
    pub data: Result<T, Error>,
    /// True when the read observed a consistent file revision without concurrent in-place
    /// modification. Caches retry tracked reads when this is `false`.
    pub stable: bool,
}

impl<T> StampedRead<T> {
    /// Keep parse errors tied to the file revision, but never cache an I/O failure.
    pub(crate) fn read(path: &Path, parse: impl FnOnce(&str) -> Result<T, Error>) -> Self {
        match read_stamped(path) {
            Ok(file) => Self {
                stamp: file.stamp,
                data: parse(&file.content),
                stable: file.stable,
            },
            Err(err) => Self {
                stamp: FileStamp::Unavailable,
                data: Err(anyhow::format_err!(
                    "unable to read '{}' - {err}",
                    path.display()
                )),
                stable: true,
            },
        }
    }

    /// Retry a read if the file changed in place or the path now names a different revision.
    /// After an I/O error we only have the two path checks to compare.
    pub fn changed(&self, before: &FileStamp, after: &FileStamp) -> bool {
        match self.stamp {
            FileStamp::Untracked => false,
            FileStamp::Unavailable => before != after,
            _ => !self.stable || &self.stamp != after,
        }
    }
}

/// Open `path`, bind its [`FileStamp`] to the opened file descriptor (or [`FileStamp::Missing`]
/// on `ENOENT`), and read its UTF-8 contents.
///
/// If the file was modified in place while being read, [`StampedFile::stable`] is `false` and the
/// caller should discard `content` and retry if a coherent revision is required.
pub fn read_stamped(path: &Path) -> io::Result<StampedFile> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(StampedFile {
                stamp: FileStamp::Missing,
                content: String::new(),
                stable: true,
            });
        }
        Err(err) => return Err(err),
    };
    let before = FileStamp::from_metadata(&file.metadata()?)?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    let after = FileStamp::from_metadata(&file.metadata()?)?;
    Ok(StampedFile {
        stable: before == after,
        stamp: before,
        content,
    })
}
