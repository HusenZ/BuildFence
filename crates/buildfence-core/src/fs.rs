//! The filesystem seam used to capture sources.
//!
//! Snapshot capture never calls `std::fs` directly; it goes through [`SourceFs`]. Production code
//! uses [`OsFs`]. Tests substitute an implementation with a virtual clock that can change files
//! between any two operations, which makes every interleaving of "capture" and "writer"
//! reproducible.
//!
//! The clock is part of the seam because the capture algorithm compares file change times with
//! the current time, and in a test both must come from the same (virtual) clock.

use std::fmt;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file timestamp with nanosecond precision, as recorded by the filesystem.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct FileTime {
    /// Seconds since the Unix epoch (negative before it).
    pub secs: i64,
    /// Nanoseconds within the second, `0..1_000_000_000`.
    pub nanos: u32,
}

impl FileTime {
    /// Builds a timestamp, normalizing `nanos` into range.
    pub fn new(secs: i64, nanos: i64) -> Self {
        let carry = nanos.div_euclid(1_000_000_000);
        let nanos = nanos.rem_euclid(1_000_000_000) as u32;
        Self {
            secs: secs.saturating_add(carry),
            nanos,
        }
    }

    /// Converts a system time.
    pub fn from_system_time(time: SystemTime) -> Self {
        match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => Self::new(after.as_secs() as i64, i64::from(after.subsec_nanos())),
            Err(before) => {
                let d = before.duration();
                Self::new(-(d.as_secs() as i64), -i64::from(d.subsec_nanos()))
            }
        }
    }

    /// Nanoseconds since the epoch (saturating).
    pub fn as_nanos(self) -> i128 {
        i128::from(self.secs) * 1_000_000_000 + i128::from(self.nanos)
    }

    /// Whether the timestamp has a sub-second part. Filesystems that only store whole (or
    /// even) seconds always report zero here.
    pub fn has_subsecond_precision(self) -> bool {
        self.nanos != 0
    }
}

impl fmt::Debug for FileTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:09}", self.secs, self.nanos)
    }
}

/// Kind of a directory entry, as seen without following a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
    /// A device, FIFO, socket or anything else.
    Other,
}

/// The parts of a file's status that change whenever the file is modified or replaced.
///
/// Two equal `FileStat`s for the same path, taken at times `a < b`, mean no write, truncation,
/// rename-over or permission change happened in between — provided the file's change time was
/// already older than the filesystem's timestamp granularity at `a` (see
/// [`crate::capture`] for how that is ensured).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStat {
    /// Entry kind.
    pub kind: FileKind,
    /// Device id (0 where the platform does not provide one).
    pub dev: u64,
    /// Inode number (0 where the platform does not provide one).
    pub ino: u64,
    /// Size in bytes.
    pub size: u64,
    /// Last content modification. Can be set arbitrarily by `touch` and similar tools.
    pub mtime: FileTime,
    /// Last status change. Set by the kernel on every write, truncation, rename or permission
    /// change, and cannot be set by user programs. On platforms without it, the modification
    /// time is used instead.
    pub ctime: FileTime,
    /// Permission and type bits (0 where the platform does not provide them).
    pub mode: u32,
}

impl FileStat {
    /// Extracts the change-relevant fields from standard metadata.
    #[cfg(unix)]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            kind: kind_of(metadata),
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime: FileTime::new(metadata.mtime(), metadata.mtime_nsec()),
            ctime: FileTime::new(metadata.ctime(), metadata.ctime_nsec()),
            mode: metadata.mode(),
        }
    }

    /// Extracts the change-relevant fields from standard metadata.
    ///
    /// Without inode numbers and change times, replacement of a file by another with identical
    /// size and modification time is not detectable; the consistency guarantee is weaker here.
    #[cfg(not(unix))]
    pub fn from_metadata(metadata: &Metadata) -> Self {
        let mtime = metadata
            .modified()
            .map(FileTime::from_system_time)
            .unwrap_or_default();
        Self {
            kind: kind_of(metadata),
            dev: 0,
            ino: 0,
            size: metadata.len(),
            mtime,
            ctime: mtime,
            mode: 0,
        }
    }
}

fn kind_of(metadata: &Metadata) -> FileKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        FileKind::Symlink
    } else if file_type.is_file() {
        FileKind::File
    } else if file_type.is_dir() {
        FileKind::Dir
    } else {
        FileKind::Other
    }
}

/// An open source file: readable, and able to report the status of the open file itself
/// (not of whatever its path refers to by now).
pub trait SourceFile: Read {
    /// Status of the open file (`fstat`).
    fn stat(&self) -> io::Result<FileStat>;
}

/// Filesystem and clock operations needed to capture sources.
pub trait SourceFs {
    /// Status of the entry at `path`, without following a final symlink (`lstat`).
    /// Symlinks in earlier components are followed.
    fn lstat(&self, path: &Path) -> io::Result<FileStat>;

    /// The absolute path with every symlink resolved.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    /// Opens a file for reading.
    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile + '_>>;

    /// The current time, from the clock the filesystem uses for timestamps.
    fn now(&self) -> SystemTime;

    /// Waits for `duration`.
    fn sleep(&self, duration: Duration);
}

/// The real filesystem and system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsFs;

struct OsFile(File);

impl Read for OsFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl SourceFile for OsFile {
    fn stat(&self) -> io::Result<FileStat> {
        self.0.metadata().map(|m| FileStat::from_metadata(&m))
    }
}

impl SourceFs for OsFs {
    fn lstat(&self, path: &Path) -> io::Result<FileStat> {
        std::fs::symlink_metadata(path).map(|m| FileStat::from_metadata(&m))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        path.canonicalize()
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile + '_>> {
        Ok(Box::new(OsFile(File::open(path)?)))
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_time_normalizes_and_orders() {
        assert_eq!(
            FileTime::new(5, 1_500_000_000),
            FileTime {
                secs: 6,
                nanos: 500_000_000
            }
        );
        assert_eq!(
            FileTime::new(5, -1),
            FileTime {
                secs: 4,
                nanos: 999_999_999
            }
        );
        assert!(FileTime::new(1, 0) < FileTime::new(1, 1));
        assert_eq!(FileTime::new(2, 3).as_nanos(), 2_000_000_003);
        let t = SystemTime::UNIX_EPOCH + Duration::new(10, 7);
        assert_eq!(FileTime::from_system_time(t), FileTime::new(10, 7));
        let before = SystemTime::UNIX_EPOCH - Duration::new(1, 5);
        assert_eq!(FileTime::from_system_time(before), FileTime::new(-1, -5));
    }

    #[test]
    fn lstat_and_fstat_agree_for_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"hello").unwrap();
        let by_path = OsFs.lstat(&path).unwrap();
        let mut file = OsFs.open(&path).unwrap();
        let by_handle = file.stat().unwrap();
        assert_eq!(by_path, by_handle);
        assert_eq!(by_path.kind, FileKind::File);
        assert_eq!(by_path.size, 5);
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_changes_the_stat_and_a_rename_changes_the_inode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, b"one").unwrap();
        let first = OsFs.lstat(&path).unwrap();
        std::fs::write(&path, b"two").unwrap(); // same size, in place
        let second = OsFs.lstat(&path).unwrap();
        assert_ne!(first, second, "in-place write must change ctime/mtime");
        assert_eq!(first.ino, second.ino);

        let other = dir.path().join("g.txt");
        std::fs::write(&other, b"two").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert_ne!(OsFs.lstat(&path).unwrap().ino, second.ino);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_reported_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("target"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("link")).unwrap();
        assert_eq!(
            OsFs.lstat(&dir.path().join("link")).unwrap().kind,
            FileKind::Symlink
        );
        assert_eq!(OsFs.lstat(dir.path()).unwrap().kind, FileKind::Dir);
    }
}
