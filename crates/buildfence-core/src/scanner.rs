//! Resolving declared sources on disk and fingerprinting their contents.
//!
//! A source is accepted only if it is a regular file, is not itself a symlink, and resolves to a
//! location inside the project root (a symlinked parent directory must not lead outside it).
//!
//! Resolution goes through the [`SourceFs`] seam so that snapshot capture ([`crate::capture`])
//! can run it against a test filesystem. [`scan_sources`] itself reads files with no consistency
//! checks: it is a quick fingerprint listing. Use a snapshot for a point-in-time capture.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::digest::Digest;
use crate::fs::{FileKind, FileStat, OsFs, SourceFs};
use crate::path::SourcePath;

/// Error resolving or reading a declared source.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// The project root cannot be resolved.
    #[error("cannot open project root {root}: {source}")]
    InvalidRoot {
        /// The root as given.
        root: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The project root is not a directory.
    #[error("project root {0} is not a directory")]
    RootNotDirectory(PathBuf),
    /// A declared source does not exist.
    #[error("source {0} does not exist")]
    Missing(SourcePath),
    /// A declared source is a directory, device, FIFO or socket rather than a regular file.
    #[error("source {0} is not a regular file")]
    NotARegularFile(SourcePath),
    /// A declared source is a symbolic link.
    #[error("source {0} is a symbolic link; symlinked sources are not supported")]
    Symlink(SourcePath),
    /// A declared source resolves to a location outside the project root.
    #[error("source {0} resolves to a location outside the project root")]
    EscapesRoot(SourcePath),
    /// Reading a declared source failed.
    #[error("cannot read source {path}: {source}")]
    Io {
        /// The source.
        path: SourcePath,
        /// The underlying error.
        source: io::Error,
    },
}

/// A project root directory against which source paths are resolved.
#[derive(Debug, Clone)]
pub struct SourceRoot {
    canonical: PathBuf,
}

impl SourceRoot {
    /// Resolves `root` to its canonical location on the real filesystem.
    pub fn new(root: &Path) -> Result<Self, ScanError> {
        Self::new_with(&OsFs, root)
    }

    /// Resolves `root` to its canonical location on `fs`.
    pub fn new_with(fs: &dyn SourceFs, root: &Path) -> Result<Self, ScanError> {
        let invalid = |source| ScanError::InvalidRoot {
            root: root.to_path_buf(),
            source,
        };
        let canonical = fs.canonicalize(root).map_err(invalid)?;
        if fs.lstat(&canonical).map_err(invalid)?.kind != FileKind::Dir {
            return Err(ScanError::RootNotDirectory(root.to_path_buf()));
        }
        Ok(Self { canonical })
    }

    /// The canonical absolute path of the root.
    pub fn path(&self) -> &Path {
        &self.canonical
    }

    /// The path through which `path` is reached: below the root, possibly via symlinked
    /// directories. Validation checks this path, so that retargeting such a directory counts as
    /// a change.
    pub fn logical_path(&self, path: &SourcePath) -> PathBuf {
        path.to_native(&self.canonical)
    }

    /// Resolves a source to an absolute path, checking that it is a regular, non-symlink file
    /// inside the root.
    pub fn resolve(&self, path: &SourcePath) -> Result<PathBuf, ScanError> {
        self.resolve_with(&OsFs, path).map(|(location, _)| location)
    }

    /// Like [`SourceRoot::resolve`] on `fs`; also returns the status seen at the logical path.
    pub fn resolve_with(
        &self,
        fs: &dyn SourceFs,
        path: &SourcePath,
    ) -> Result<(PathBuf, FileStat), ScanError> {
        let native = self.logical_path(path);
        let stat = fs.lstat(&native).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                ScanError::Missing(path.clone())
            }
            _ => ScanError::Io {
                path: path.clone(),
                source: e,
            },
        })?;
        match stat.kind {
            FileKind::File => {}
            FileKind::Symlink => return Err(ScanError::Symlink(path.clone())),
            FileKind::Dir | FileKind::Other => {
                return Err(ScanError::NotARegularFile(path.clone()));
            }
        }
        // Intermediate components may be symlinks; make sure they do not lead outside the root.
        let resolved = fs.canonicalize(&native).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                ScanError::Missing(path.clone())
            }
            _ => ScanError::Io {
                path: path.clone(),
                source: e,
            },
        })?;
        if !resolved.starts_with(&self.canonical) {
            return Err(ScanError::EscapesRoot(path.clone()));
        }
        Ok((resolved, stat))
    }

    /// Resolves every source, failing on the first problem in sorted path order.
    ///
    /// Returns `(path, absolute location)` pairs sorted by path.
    pub fn resolve_all<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a SourcePath>,
    ) -> Result<Vec<(&'a SourcePath, PathBuf)>, ScanError> {
        self.resolve_all_with(&OsFs, paths)
    }

    /// Like [`SourceRoot::resolve_all`] on `fs`.
    pub fn resolve_all_with<'a>(
        &self,
        fs: &dyn SourceFs,
        paths: impl IntoIterator<Item = &'a SourcePath>,
    ) -> Result<Vec<(&'a SourcePath, PathBuf)>, ScanError> {
        let mut sorted: Vec<&SourcePath> = paths.into_iter().collect();
        sorted.sort();
        sorted.dedup();
        sorted
            .into_iter()
            .map(|p| self.resolve_with(fs, p).map(|(abs, _)| (p, abs)))
            .collect()
    }
}

impl ScanError {
    /// Whether the error describes the shape of the tree (a source missing, replaced by a
    /// symlink or directory, or leading outside the root) rather than a failure to read it.
    /// During capture such errors can be transient (an editor saving by delete-and-recreate)
    /// and are retried before being reported.
    pub fn is_structural(&self) -> bool {
        matches!(
            self,
            Self::Missing(_) | Self::NotARegularFile(_) | Self::Symlink(_) | Self::EscapesRoot(_)
        )
    }
}

/// The fingerprint of one source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScannedSource {
    /// The source path.
    pub path: SourcePath,
    /// SHA-256 of the file contents.
    pub digest: Digest,
    /// File size in bytes.
    pub size: u64,
}

/// Computes the SHA-256 digest and size of a file's contents.
pub fn hash_file(path: &Path) -> io::Result<(Digest, u64)> {
    Digest::of_reader(File::open(path)?)
}

/// Resolves and fingerprints the given sources without storing them.
///
/// The result is sorted by path. Fingerprints depend only on file contents: timestamps,
/// permissions and the location of the project root do not affect them.
pub fn scan_sources<'a>(
    root: &SourceRoot,
    paths: impl IntoIterator<Item = &'a SourcePath>,
) -> Result<Vec<ScannedSource>, ScanError> {
    root.resolve_all(paths)?
        .into_iter()
        .map(|(path, abs)| {
            let (digest, size) = hash_file(&abs).map_err(|source| ScanError::Io {
                path: path.clone(),
                source,
            })?;
            Ok(ScannedSource {
                path: path.clone(),
                digest,
                size,
            })
        })
        .collect()
}
