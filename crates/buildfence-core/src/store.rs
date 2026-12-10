//! Content-addressed object store.
//!
//! Layout below the store root (by default `<project>/.buildfence`):
//!
//! ```text
//! STORE_FORMAT                 "buildfence-store-v1"
//! objects/ab/abcdef…(64 hex)   source contents, named by their SHA-256
//! snapshots/<64 hex>.json      canonical snapshot manifests, named by their SHA-256
//! tmp/                         staging area for writes in progress
//! ```
//!
//! Writes go to a temporary file in `tmp/` (same filesystem), are made read-only, and are then
//! published under their final name with a no-clobber rename. Consequences:
//!
//! * the published bytes are exactly the bytes that were hashed;
//! * readers never see a partially written object;
//! * an object that is already present is never replaced or modified — a repeated write of the
//!   same content leaves the existing file untouched (same inode, same timestamps).
//!
//! Every read path re-hashes contents and reports a mismatch as corruption.
//!
//! Not provided yet: crash durability (no `fsync` of files or directories), garbage collection of
//! unreferenced objects, and cleanup of temporary files left behind by a crashed process.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::digest::{CountingHasher, Digest, STREAM_BUF_SIZE, SnapshotId};

/// Default name of the store directory inside a project root.
pub const STORE_DIR_NAME: &str = ".buildfence";

const FORMAT_FILE: &str = "STORE_FORMAT";
const FORMAT_V1: &str = "buildfence-store-v1\n";
const OBJECTS_DIR: &str = "objects";
const SNAPSHOTS_DIR: &str = "snapshots";
const TMP_DIR: &str = "tmp";
const SNAPSHOT_EXT: &str = ".json";
/// Shortest accepted snapshot-id prefix.
const MIN_PREFIX_LEN: usize = 4;

/// Error from the object store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The directory is not an initialized store.
    #[error("{0} is not a BuildFence store (no {FORMAT_FILE} file); create a snapshot first")]
    NotAStore(PathBuf),
    /// Refused to create a store in a directory that already holds unrelated files.
    #[error("refusing to create a store in {0}: the directory is not empty and is not a store")]
    DirectoryNotEmpty(PathBuf),
    /// The store was written by an incompatible version.
    #[error("store {path} has unsupported format {found:?}")]
    UnsupportedFormat {
        /// The store root.
        path: PathBuf,
        /// The format marker found.
        found: String,
    },
    /// A filesystem operation inside the store failed.
    #[error("store I/O error at {path}: {source}")]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// Reading a file to be ingested failed.
    #[error("cannot read {path}: {source}")]
    ReadSource {
        /// The file being ingested.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// An object is not in the store.
    #[error("object {0} is missing from the store")]
    ObjectMissing(Digest),
    /// An object's contents do not match its name.
    #[error("object {expected} is corrupted: its contents hash to {actual}")]
    ObjectCorrupted {
        /// The digest the object is stored under.
        expected: Digest,
        /// The digest of its actual contents.
        actual: Digest,
    },
    /// A snapshot manifest is not in the store.
    #[error("snapshot {0} is missing from the store")]
    SnapshotMissing(SnapshotId),
    /// A snapshot manifest's contents do not match its id.
    #[error("snapshot manifest {expected} is corrupted: its contents hash to {actual}")]
    SnapshotCorrupted {
        /// The id the manifest is stored under.
        expected: SnapshotId,
        /// The digest of its actual contents.
        actual: Digest,
    },
    /// No snapshot id starts with the given prefix.
    #[error("no snapshot matches {0:?}")]
    SnapshotNotFound(String),
    /// More than one snapshot id starts with the given prefix.
    #[error("snapshot reference {prefix:?} is ambiguous ({} matches)", matches.len())]
    AmbiguousSnapshot {
        /// The prefix given.
        prefix: String,
        /// The matching ids.
        matches: Vec<SnapshotId>,
    },
    /// The text is not a snapshot id or id prefix.
    #[error(
        "invalid snapshot reference {0:?}: expected {MIN_PREFIX_LEN} to 64 lowercase hex characters"
    )]
    InvalidSnapshotRef(String),
}

impl StoreError {
    /// Whether this error means stored data is damaged or lost (as opposed to a usage or I/O
    /// problem): a corrupted object or manifest, or a missing object.
    pub fn is_integrity_failure(&self) -> bool {
        matches!(
            self,
            Self::ObjectCorrupted { .. } | Self::SnapshotCorrupted { .. } | Self::ObjectMissing(_)
        )
    }
}

/// Result of writing content to the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PutOutcome {
    /// Digest the content is stored under.
    pub digest: Digest,
    /// Content size in bytes.
    pub size: u64,
    /// `false` if identical content was already present (and was left untouched).
    pub newly_stored: bool,
}

/// Content read into the store's staging area but not yet published.
///
/// Dropping it deletes the staging file, so content that turns out to be untrustworthy (for
/// example a file that changed while it was being read) never becomes an object.
#[derive(Debug)]
pub struct StagedObject {
    digest: Digest,
    size: u64,
    tmp: NamedTempFile,
}

impl StagedObject {
    /// Digest of the staged content.
    pub fn digest(&self) -> Digest {
        self.digest
    }

    /// Size of the staged content in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// An object whose contents do not match its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorruptObject {
    /// The digest the object is stored under.
    pub expected: Digest,
    /// The digest of its actual contents.
    pub actual: Digest,
}

/// Result of checking every object in the store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectsReport {
    /// Objects whose contents match their name, with their sizes.
    pub valid: BTreeMap<Digest, u64>,
    /// Objects whose contents do not match their name, sorted.
    pub corrupted: Vec<CorruptObject>,
    /// Files or directories in `objects/` that do not follow the store layout, sorted.
    pub unexpected: Vec<PathBuf>,
}

impl ObjectsReport {
    /// Whether every object is intact and nothing unexpected was found.
    pub fn is_clean(&self) -> bool {
        self.corrupted.is_empty() && self.unexpected.is_empty()
    }
}

/// A content-addressed store rooted at a directory.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
}

impl ObjectStore {
    /// Opens the store at `root`, creating it if it does not exist.
    ///
    /// A store is only created in a missing or empty directory (or one that holds nothing but
    /// store entries, as left by a concurrent or interrupted initialization), so a mistyped
    /// store path cannot scatter files into an unrelated directory.
    pub fn init(root: &Path) -> Result<Self, StoreError> {
        let store = Self {
            root: root.to_path_buf(),
        };
        let marker = root.join(FORMAT_FILE);
        if root.exists() && !marker.exists() {
            let known = [FORMAT_FILE, OBJECTS_DIR, SNAPSHOTS_DIR, TMP_DIR];
            let foreign = sorted_entries(root)?.into_iter().any(|entry| {
                entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_none_or(|n| !known.contains(&n))
            });
            if foreign {
                return Err(StoreError::DirectoryNotEmpty(root.to_path_buf()));
            }
        }
        for dir in [OBJECTS_DIR, SNAPSHOTS_DIR, TMP_DIR] {
            let path = root.join(dir);
            fs::create_dir_all(&path).map_err(io_err(&path))?;
        }
        if !marker.exists() {
            let tmp = store.temp_file()?;
            fs::write(tmp.path(), FORMAT_V1).map_err(io_err(tmp.path()))?;
            store.publish(tmp, &marker)?;
        }
        store.check_format()?;
        Ok(store)
    }

    /// Opens an existing store at `root`.
    pub fn open(root: &Path) -> Result<Self, StoreError> {
        let store = Self {
            root: root.to_path_buf(),
        };
        store.check_format()?;
        Ok(store)
    }

    fn check_format(&self) -> Result<(), StoreError> {
        let marker = self.root.join(FORMAT_FILE);
        let found = match fs::read_to_string(&marker) {
            Ok(found) => found,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotAStore(self.root.clone()));
            }
            Err(e) => return Err(io_err(&marker)(e)),
        };
        if found != FORMAT_V1 {
            return Err(StoreError::UnsupportedFormat {
                path: self.root.clone(),
                found,
            });
        }
        Ok(())
    }

    /// The store root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the object with this digest is (or would be) stored.
    pub fn object_path(&self, digest: &Digest) -> PathBuf {
        let hex = digest.to_hex();
        self.root.join(OBJECTS_DIR).join(&hex[..2]).join(hex)
    }

    /// Where the manifest of this snapshot is (or would be) stored.
    pub fn snapshot_path(&self, id: &SnapshotId) -> PathBuf {
        self.root
            .join(SNAPSHOTS_DIR)
            .join(format!("{id}{SNAPSHOT_EXT}"))
    }

    /// Whether an object with this digest is present. Does not verify its contents.
    pub fn contains(&self, digest: &Digest) -> bool {
        self.object_path(digest).is_file()
    }

    /// Stores in-memory content.
    pub fn put_bytes(&self, data: &[u8]) -> Result<PutOutcome, StoreError> {
        let digest = Digest::of_bytes(data);
        let size = data.len() as u64;
        let dest = self.object_path(&digest);
        if dest.exists() {
            return Ok(PutOutcome {
                digest,
                size,
                newly_stored: false,
            });
        }
        let mut tmp = self.temp_file()?;
        tmp.write_all(data).map_err(io_err(tmp.path()))?;
        let newly_stored = self.publish(tmp, &dest)?;
        Ok(PutOutcome {
            digest,
            size,
            newly_stored,
        })
    }

    /// Stores the contents of a file, with no check that it stayed unchanged while being read.
    ///
    /// The stored bytes are exactly the hashed bytes, but if the file was modified during the
    /// read they may be a mix of old and new data. Snapshot capture uses [`ObjectStore::stage`]
    /// and only commits once it has checked the file did not change.
    pub fn ingest_file(&self, path: &Path) -> Result<PutOutcome, StoreError> {
        let src = File::open(path).map_err(|source| StoreError::ReadSource {
            path: path.to_path_buf(),
            source,
        })?;
        let staged = self.stage(src, path)?;
        self.commit(staged)
    }

    /// Reads everything from `reader` into a staging file, hashing it on the way. Nothing is
    /// visible in the store until [`ObjectStore::commit`]; dropping the result discards it.
    ///
    /// `origin` is only used in error messages.
    pub fn stage(&self, mut reader: impl Read, origin: &Path) -> Result<StagedObject, StoreError> {
        let mut tmp = self.temp_file()?;
        let mut hasher = CountingHasher::new();
        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(source) => {
                    return Err(StoreError::ReadSource {
                        path: origin.to_path_buf(),
                        source,
                    });
                }
            };
            hasher.update(&buf[..n]);
            tmp.write_all(&buf[..n]).map_err(io_err(tmp.path()))?;
        }
        let (digest, size) = hasher.finish();
        Ok(StagedObject { digest, size, tmp })
    }

    /// Publishes staged content under its digest (no-clobber, like every other write).
    pub fn commit(&self, staged: StagedObject) -> Result<PutOutcome, StoreError> {
        let StagedObject { digest, size, tmp } = staged;
        let newly_stored = self.publish(tmp, &self.object_path(&digest))?;
        Ok(PutOutcome {
            digest,
            size,
            newly_stored,
        })
    }

    /// Reads an object and verifies that its contents match its digest.
    pub fn read_object(&self, digest: &Digest) -> Result<Vec<u8>, StoreError> {
        let path = self.object_path(digest);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::ObjectMissing(*digest));
            }
            Err(e) => return Err(io_err(&path)(e)),
        };
        let actual = Digest::of_bytes(&data);
        if actual != *digest {
            return Err(StoreError::ObjectCorrupted {
                expected: *digest,
                actual,
            });
        }
        Ok(data)
    }

    /// Re-hashes an object without loading it into memory; returns its size if intact.
    pub fn verify_object(&self, digest: &Digest) -> Result<u64, StoreError> {
        let path = self.object_path(digest);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::ObjectMissing(*digest));
            }
            Err(e) => return Err(io_err(&path)(e)),
        };
        let (actual, size) = Digest::of_reader(file).map_err(io_err(&path))?;
        if actual != *digest {
            return Err(StoreError::ObjectCorrupted {
                expected: *digest,
                actual,
            });
        }
        Ok(size)
    }

    /// Re-hashes every object in the store and reports anything that does not match the layout.
    pub fn verify_objects(&self) -> Result<ObjectsReport, StoreError> {
        let mut report = ObjectsReport::default();
        let objects = self.root.join(OBJECTS_DIR);
        for fanout in sorted_entries(&objects)? {
            let name = fanout.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_fanout_name =
                name.len() == 2 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !is_fanout_name || !fanout.is_dir() {
                report.unexpected.push(fanout);
                continue;
            }
            for entry in sorted_entries(&fanout)? {
                let digest = entry
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.parse::<Digest>().ok())
                    .filter(|d| d.to_hex().starts_with(name) && entry.is_file());
                let Some(digest) = digest else {
                    report.unexpected.push(entry);
                    continue;
                };
                match self.verify_object(&digest) {
                    Ok(size) => {
                        report.valid.insert(digest, size);
                    }
                    Err(StoreError::ObjectCorrupted { expected, actual }) => {
                        report.corrupted.push(CorruptObject { expected, actual });
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(report)
    }

    /// Stores canonical manifest bytes and returns the snapshot id (their digest).
    pub fn put_snapshot(&self, manifest_bytes: &[u8]) -> Result<(SnapshotId, bool), StoreError> {
        let id = SnapshotId::from_digest(Digest::of_bytes(manifest_bytes));
        let dest = self.snapshot_path(&id);
        if dest.exists() {
            return Ok((id, false));
        }
        let mut tmp = self.temp_file()?;
        tmp.write_all(manifest_bytes).map_err(io_err(tmp.path()))?;
        let newly_stored = self.publish(tmp, &dest)?;
        Ok((id, newly_stored))
    }

    /// Reads a snapshot manifest and verifies that its bytes match the snapshot id.
    pub fn read_snapshot(&self, id: &SnapshotId) -> Result<Vec<u8>, StoreError> {
        let path = self.snapshot_path(id);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::SnapshotMissing(*id));
            }
            Err(e) => return Err(io_err(&path)(e)),
        };
        let actual = Digest::of_bytes(&data);
        if actual != *id.digest() {
            return Err(StoreError::SnapshotCorrupted {
                expected: *id,
                actual,
            });
        }
        Ok(data)
    }

    /// Ids of all stored snapshots, sorted. Files that are not named like a manifest are skipped.
    pub fn list_snapshots(&self) -> Result<Vec<SnapshotId>, StoreError> {
        Ok(self.snapshot_entries()?.0)
    }

    /// Stored snapshot ids, plus entries in `snapshots/` that do not follow the layout.
    pub(crate) fn snapshot_entries(&self) -> Result<(Vec<SnapshotId>, Vec<PathBuf>), StoreError> {
        let mut ids = Vec::new();
        let mut unexpected = Vec::new();
        for entry in sorted_entries(&self.root.join(SNAPSHOTS_DIR))? {
            let id = entry
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(SNAPSHOT_EXT))
                .and_then(|hex| hex.parse::<SnapshotId>().ok())
                .filter(|_| entry.is_file());
            match id {
                Some(id) => ids.push(id),
                None => unexpected.push(entry),
            }
        }
        ids.sort();
        Ok((ids, unexpected))
    }

    /// Resolves a full snapshot id or a unique prefix of at least four hex characters.
    pub fn resolve_snapshot(&self, reference: &str) -> Result<SnapshotId, StoreError> {
        let is_hex = reference
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !is_hex || reference.len() < MIN_PREFIX_LEN || reference.len() > Digest::HEX_LEN {
            return Err(StoreError::InvalidSnapshotRef(reference.to_owned()));
        }
        let matches: Vec<SnapshotId> = self
            .list_snapshots()?
            .into_iter()
            .filter(|id| id.to_string().starts_with(reference))
            .collect();
        match matches.as_slice() {
            [] => Err(StoreError::SnapshotNotFound(reference.to_owned())),
            [id] => Ok(*id),
            _ => Err(StoreError::AmbiguousSnapshot {
                prefix: reference.to_owned(),
                matches,
            }),
        }
    }

    fn temp_file(&self) -> Result<NamedTempFile, StoreError> {
        let dir = self.root.join(TMP_DIR);
        tempfile::Builder::new()
            .prefix("write-")
            .tempfile_in(&dir)
            .map_err(io_err(&dir))
    }

    /// Makes `tmp` read-only and moves it to `dest` unless `dest` already exists.
    /// Returns whether it was published; if not, the temporary file is deleted.
    fn publish(&self, tmp: NamedTempFile, dest: &Path) -> Result<bool, StoreError> {
        let mut permissions = tmp
            .as_file()
            .metadata()
            .map_err(io_err(tmp.path()))?
            .permissions();
        permissions.set_readonly(true);
        tmp.as_file()
            .set_permissions(permissions)
            .map_err(io_err(tmp.path()))?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        match tmp.persist_noclobber(dest) {
            Ok(_) => Ok(true),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(io_err(dest)(e.error)),
        }
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> StoreError + '_ {
    move |source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        entries.push(entry.map_err(io_err(dir))?.path());
    }
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_requires_an_initialized_store() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            ObjectStore::open(dir.path()),
            Err(StoreError::NotAStore(_))
        ));
        ObjectStore::init(dir.path()).unwrap();
        ObjectStore::open(dir.path()).unwrap();
        // Re-initializing an existing store is harmless.
        ObjectStore::init(dir.path()).unwrap();
    }

    #[test]
    fn refuses_to_initialize_inside_an_unrelated_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        assert!(matches!(
            ObjectStore::init(dir.path()),
            Err(StoreError::DirectoryNotEmpty(_))
        ));
        assert!(
            !dir.path().join(OBJECTS_DIR).exists(),
            "nothing may be created"
        );

        // A partially initialized store (no marker yet) is completed, not refused.
        let partial = tempfile::tempdir().unwrap();
        fs::create_dir(partial.path().join(OBJECTS_DIR)).unwrap();
        ObjectStore::init(partial.path()).unwrap();
        // A missing directory is created.
        ObjectStore::init(&partial.path().join("nested").join("store")).unwrap();
    }

    #[test]
    fn rejects_unknown_format() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FORMAT_FILE), "buildfence-store-v999\n").unwrap();
        assert!(matches!(
            ObjectStore::open(dir.path()),
            Err(StoreError::UnsupportedFormat { .. })
        ));
    }

    #[test]
    fn put_and_read_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::init(dir.path()).unwrap();
        let first = store.put_bytes(b"hello\n").unwrap();
        assert!(first.newly_stored);
        assert_eq!(first.size, 6);
        let again = store.put_bytes(b"hello\n").unwrap();
        assert_eq!(again.digest, first.digest);
        assert!(!again.newly_stored);
        assert_eq!(store.read_object(&first.digest).unwrap(), b"hello\n");
        assert_eq!(store.verify_object(&first.digest).unwrap(), 6);
        assert!(store.contains(&first.digest));
        let path = store.object_path(&first.digest);
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        let hex = first.digest.to_hex();
        assert!(path.ends_with(Path::new(&hex[..2]).join(&hex)));
    }

    #[test]
    fn staged_content_is_invisible_until_committed() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::init(dir.path()).unwrap();
        let staged = store.stage(&b"staged"[..], Path::new("mem")).unwrap();
        let digest = staged.digest();
        assert_eq!(staged.size(), 6);
        assert!(!store.contains(&digest));
        drop(staged);
        assert!(!store.contains(&digest), "dropped staging must not publish");
        assert_eq!(fs::read_dir(dir.path().join(TMP_DIR)).unwrap().count(), 0);

        let staged = store.stage(&b"staged"[..], Path::new("mem")).unwrap();
        let outcome = store.commit(staged).unwrap();
        assert_eq!(outcome.digest, digest);
        assert!(outcome.newly_stored);
        assert_eq!(store.read_object(&digest).unwrap(), b"staged");
    }

    #[test]
    fn missing_object_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::init(dir.path()).unwrap();
        let digest = Digest::of_bytes(b"never stored");
        assert!(matches!(
            store.read_object(&digest),
            Err(StoreError::ObjectMissing(d)) if d == digest
        ));
        assert!(matches!(
            store.verify_object(&digest),
            Err(StoreError::ObjectMissing(_))
        ));
    }

    #[test]
    fn resolves_snapshot_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObjectStore::init(dir.path()).unwrap();
        let (id, newly) = store.put_snapshot(b"{}\n").unwrap();
        assert!(newly);
        let hex = id.to_string();
        assert_eq!(store.resolve_snapshot(&hex).unwrap(), id);
        assert_eq!(store.resolve_snapshot(&hex[..4]).unwrap(), id);
        assert!(matches!(
            store.resolve_snapshot(&hex[..3]),
            Err(StoreError::InvalidSnapshotRef(_))
        ));
        assert!(matches!(
            store.resolve_snapshot("XYZW"),
            Err(StoreError::InvalidSnapshotRef(_))
        ));
        let other = if hex.starts_with("0000") {
            "ffff"
        } else {
            "0000"
        };
        assert!(matches!(
            store.resolve_snapshot(other),
            Err(StoreError::SnapshotNotFound(_))
        ));
        assert_eq!(store.list_snapshots().unwrap(), [id]);
    }
}
