mod decode;
mod path;
mod save;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::text::rope::Rope;

pub(crate) use decode::load_file_sync;
pub(crate) use path::{clean_display_path, lexical_key};
pub(crate) use save::{SaveRequest, save_file_sync};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encoding {
    Ansi,
    Utf16Le,
    Utf16Be,
    Utf8,
    Utf8Bom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineEnding {
    CrLf,
    Lf,
    Cr,
}

#[derive(Debug)]
pub(crate) struct LoadedFile {
    pub rope: Rope,
    pub resolved_path: PathBuf,
    pub canonical_key: Vec<u16>,
    pub encoding: Encoding,
    pub line_ending: LineEnding,
    pub mixed_eol: bool,
    pub lossy_decoded: bool,
}

#[derive(Debug)]
pub(crate) struct LoadError {
    pub path: PathBuf,
    pub kind: LoadErrorKind,
}

#[derive(Debug)]
pub(crate) enum LoadErrorKind {
    NotDiskFile,
    TooLarge { bytes: u64 },
    Undecodable,
    Cancelled,
    Io(io::Error),
}

impl LoadError {
    pub(super) fn new(path: &Path, kind: LoadErrorKind) -> Self {
        Self {
            path: path.to_path_buf(),
            kind,
        }
    }

    pub(super) fn io(path: &Path, err: io::Error) -> Self {
        Self::new(path, LoadErrorKind::Io(err))
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            LoadErrorKind::NotDiskFile => write!(f, "not a disk file: {}", self.path.display()),
            LoadErrorKind::TooLarge { bytes } => {
                write!(f, "file too large ({bytes} bytes): {}", self.path.display())
            }
            LoadErrorKind::Undecodable => {
                write!(f, "unsupported or invalid encoding: {}", self.path.display())
            }
            LoadErrorKind::Cancelled => write!(f, "load cancelled: {}", self.path.display()),
            LoadErrorKind::Io(err) => write!(f, "{}: {err}", self.path.display()),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            LoadErrorKind::Io(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum SaveOutcome {
    Saved {
        resolved_path: PathBuf,
        canonical_key: Vec<u16>,
        encoding: Encoding,
        line_ending: LineEnding,
    },
    NeedsLossyConfirm {
        display_path: String,
        canonical_key: Vec<u16>,
    },
}

#[derive(Debug)]
pub(crate) struct SaveError {
    pub path: PathBuf,
    pub kind: SaveErrorKind,
}

#[derive(Debug)]
pub(crate) enum SaveErrorKind {
    TargetBusy,
    IsDirectory,
    ReadOnly,
    ReplacePartial {
        err: io::Error,
        temp_path: PathBuf,
        backup_path: Option<PathBuf>,
    },
    Io(io::Error),
}

impl SaveError {
    pub(crate) fn new(path: PathBuf, kind: SaveErrorKind) -> Self {
        Self { path, kind }
    }

    pub(super) fn io(path: &Path, err: io::Error) -> Self {
        Self::new(path.to_path_buf(), SaveErrorKind::Io(err))
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            SaveErrorKind::TargetBusy => {
                write!(f, "target file is excluded: {}", self.path.display())
            }
            SaveErrorKind::IsDirectory => {
                write!(f, "target path is a directory: {}", self.path.display())
            }
            SaveErrorKind::ReadOnly => {
                write!(f, "target file is read-only: {}", self.path.display())
            }
            SaveErrorKind::ReplacePartial { err, .. } => {
                write!(f, "partial replace failure for {}: {err}", self.path.display())
            }
            SaveErrorKind::Io(err) => write!(f, "{}: {err}", self.path.display()),
        }
    }
}

impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            SaveErrorKind::ReplacePartial { err, .. } | SaveErrorKind::Io(err) => Some(err),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub(super) struct TestTempDir(pub(super) PathBuf);

    impl TestTempDir {
        pub(super) fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "memo_file_io_test_{tag}_{}_{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
