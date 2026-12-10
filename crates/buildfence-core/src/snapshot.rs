//! Creating, loading, verifying and comparing snapshots.
//!
//! A snapshot is a stored manifest plus the stored objects it references. Creating one resolves
//! every declared source first (so a missing or invalid source fails before anything is written),
//! then streams each file into the object store and finally publishes the manifest.
//!
//! Sources are captured with [`crate::capture`], so a snapshot is point-in-time consistent even
//! while sources are being modified, or creation fails with [`SnapshotError::Unstable`].

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::capture::{CaptureOptions, CaptureStats, capture_sources};
use crate::config::ProjectConfig;
use crate::digest::{Digest, SnapshotId};
use crate::fs::{OsFs, SourceFs};
use crate::manifest::{ManifestError, SnapshotManifest, SourceEntry};
use crate::path::SourcePath;
use crate::scanner::{ScanError, SourceRoot};
use crate::store::{ObjectStore, ObjectsReport, StoreError};

/// Error creating, loading or verifying a snapshot.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// A declared source could not be resolved or read.
    #[error(transparent)]
    Scan(#[from] ScanError),
    /// The store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The manifest could not be built.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// Sources kept changing: no point-in-time consistent capture was possible.
    #[error(
        "sources kept changing during capture ({rounds} attempts): {}; retry once writers are \
         done",
        list_paths(paths)
    )]
    Unstable {
        /// Sources that were still changing in the last attempt, sorted.
        paths: Vec<SourcePath>,
        /// Attempts made.
        rounds: u32,
    },
    /// A stored manifest matches its id but is not a valid canonical manifest.
    #[error("stored snapshot {id} is invalid: {source}")]
    InvalidStoredManifest {
        /// The snapshot.
        id: SnapshotId,
        /// Why it is invalid.
        source: ManifestError,
    },
}

impl SnapshotError {
    /// Whether this error means stored data is damaged or lost; see
    /// [`StoreError::is_integrity_failure`]. An invalid stored manifest also counts.
    pub fn is_integrity_failure(&self) -> bool {
        match self {
            Self::Store(e) => e.is_integrity_failure(),
            Self::InvalidStoredManifest { .. } => true,
            Self::Scan(_) | Self::Manifest(_) | Self::Unstable { .. } => false,
        }
    }
}

fn list_paths(paths: &[SourcePath]) -> String {
    const SHOWN: usize = 5;
    let mut text: Vec<String> = paths.iter().take(SHOWN).map(ToString::to_string).collect();
    if paths.len() > SHOWN {
        text.push(format!("and {} more", paths.len() - SHOWN));
    }
    text.join(", ")
}

/// A newly created (or re-created) snapshot.
#[derive(Debug, Clone)]
pub struct CreatedSnapshot {
    /// The snapshot id.
    pub id: SnapshotId,
    /// The manifest.
    pub manifest: SnapshotManifest,
    /// How many objects were added to the store; the rest were already present.
    pub new_objects: usize,
    /// `false` if an identical manifest was already stored.
    pub manifest_newly_stored: bool,
    /// How the capture went (rounds, retries, waits).
    pub capture: CaptureStats,
}

/// Captures the declared sources of a project into the store and records a manifest, using the
/// real filesystem and default [`CaptureOptions`].
pub fn create_snapshot(
    config: &ProjectConfig,
    root: &SourceRoot,
    store: &ObjectStore,
) -> Result<CreatedSnapshot, SnapshotError> {
    create_snapshot_with(config, root, store, &OsFs, &CaptureOptions::default())
}

/// Like [`create_snapshot`], on any [`SourceFs`] and with explicit capture options.
///
/// Every source is resolved first, so a missing or invalid source fails before anything is
/// written. The manifest is only recorded after a consistent capture.
pub fn create_snapshot_with(
    config: &ProjectConfig,
    root: &SourceRoot,
    store: &ObjectStore,
    fs: &dyn SourceFs,
    options: &CaptureOptions,
) -> Result<CreatedSnapshot, SnapshotError> {
    root.resolve_all_with(fs, config.sources())?;
    let capture = capture_sources(fs, root, config.sources(), store, options)?;
    let manifest =
        SnapshotManifest::new(config.name(), capture.entries, config.targets().to_vec())?;
    let (id, manifest_newly_stored) = store.put_snapshot(&manifest.to_canonical_bytes())?;
    Ok(CreatedSnapshot {
        id,
        manifest,
        new_objects: capture.new_objects,
        manifest_newly_stored,
        capture: capture.stats,
    })
}

/// Loads a stored manifest, verifying its bytes against the id and requiring canonical form.
pub fn load_snapshot(
    store: &ObjectStore,
    id: &SnapshotId,
) -> Result<SnapshotManifest, SnapshotError> {
    let bytes = store.read_snapshot(id)?;
    SnapshotManifest::from_canonical_bytes(&bytes)
        .map_err(|source| SnapshotError::InvalidStoredManifest { id: *id, source })
}

/// What is wrong with a source referenced by a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceProblemKind {
    /// The object is not in the store.
    Missing,
    /// The object's contents hash to a different digest.
    Corrupted {
        /// The digest of the stored contents.
        actual: Digest,
    },
    /// The object is intact but its size disagrees with the manifest.
    SizeMismatch {
        /// Size recorded in the manifest.
        expected: u64,
        /// Size of the stored object.
        actual: u64,
    },
}

/// A source whose stored contents cannot be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProblem {
    /// The source path.
    pub path: SourcePath,
    /// The digest recorded in the manifest.
    pub digest: Digest,
    /// What is wrong.
    pub kind: SourceProblemKind,
}

/// Result of verifying one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotVerifyReport {
    /// The snapshot.
    pub id: SnapshotId,
    /// Number of sources checked.
    pub sources_checked: usize,
    /// Sources whose objects are missing or damaged, in path order.
    pub problems: Vec<SourceProblem>,
}

impl SnapshotVerifyReport {
    /// Whether every source is intact.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Verifies a snapshot's manifest and re-hashes every object it references.
///
/// A damaged manifest is an error; damaged or missing objects are listed in the report.
pub fn verify_snapshot(
    store: &ObjectStore,
    id: &SnapshotId,
) -> Result<SnapshotVerifyReport, SnapshotError> {
    let manifest = load_snapshot(store, id)?;
    let mut problems = Vec::new();
    for entry in manifest.sources() {
        let kind = match store.verify_object(&entry.digest) {
            Ok(size) if size == entry.size => continue,
            Ok(actual) => SourceProblemKind::SizeMismatch {
                expected: entry.size,
                actual,
            },
            Err(StoreError::ObjectMissing(_)) => SourceProblemKind::Missing,
            Err(StoreError::ObjectCorrupted { actual, .. }) => {
                SourceProblemKind::Corrupted { actual }
            }
            Err(e) => return Err(e.into()),
        };
        problems.push(SourceProblem {
            path: entry.path.clone(),
            digest: entry.digest,
            kind,
        });
    }
    Ok(SnapshotVerifyReport {
        id: *id,
        sources_checked: manifest.sources().len(),
        problems,
    })
}

/// A stored manifest that cannot be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSnapshot {
    /// The id the manifest is stored under.
    pub id: SnapshotId,
    /// Why it cannot be loaded.
    pub reason: String,
}

/// Result of verifying the whole store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreVerifyReport {
    /// Result of re-hashing every object.
    pub objects: ObjectsReport,
    /// Number of manifests checked.
    pub snapshots_checked: usize,
    /// Manifests that are corrupted or invalid.
    pub invalid_snapshots: Vec<InvalidSnapshot>,
    /// Entries in `snapshots/` that do not follow the store layout.
    pub unexpected_snapshot_entries: Vec<PathBuf>,
    /// Sources of loadable snapshots whose objects are missing or damaged.
    pub snapshot_problems: Vec<(SnapshotId, SourceProblem)>,
}

impl StoreVerifyReport {
    /// Whether the store is fully intact.
    pub fn is_clean(&self) -> bool {
        self.objects.is_clean()
            && self.invalid_snapshots.is_empty()
            && self.unexpected_snapshot_entries.is_empty()
            && self.snapshot_problems.is_empty()
    }
}

/// Re-hashes every object, checks every manifest, and checks that every object referenced by a
/// manifest is present and intact. Each object is hashed once.
pub fn verify_store(store: &ObjectStore) -> Result<StoreVerifyReport, SnapshotError> {
    let objects = store.verify_objects()?;
    let corrupted: BTreeMap<Digest, Digest> = objects
        .corrupted
        .iter()
        .map(|c| (c.expected, c.actual))
        .collect();
    let (ids, unexpected_snapshot_entries) = store.snapshot_entries()?;

    let mut report = StoreVerifyReport {
        snapshots_checked: ids.len(),
        unexpected_snapshot_entries,
        ..StoreVerifyReport::default()
    };
    for id in ids {
        let manifest = match load_snapshot(store, &id) {
            Ok(manifest) => manifest,
            Err(
                e @ (SnapshotError::InvalidStoredManifest { .. }
                | SnapshotError::Store(StoreError::SnapshotCorrupted { .. })),
            ) => {
                report.invalid_snapshots.push(InvalidSnapshot {
                    id,
                    reason: e.to_string(),
                });
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in manifest.sources() {
            let kind = if let Some(&size) = objects.valid.get(&entry.digest) {
                if size == entry.size {
                    continue;
                }
                SourceProblemKind::SizeMismatch {
                    expected: entry.size,
                    actual: size,
                }
            } else if let Some(&actual) = corrupted.get(&entry.digest) {
                SourceProblemKind::Corrupted { actual }
            } else {
                SourceProblemKind::Missing
            };
            report.snapshot_problems.push((
                id,
                SourceProblem {
                    path: entry.path.clone(),
                    digest: entry.digest,
                    kind,
                },
            ));
        }
    }
    report.objects = objects;
    Ok(report)
}

/// Differences between the sources of two snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotDiff {
    /// Sources only in the newer snapshot.
    pub added: Vec<SourceEntry>,
    /// Sources only in the older snapshot.
    pub removed: Vec<SourceEntry>,
    /// Sources in both whose contents differ, as `(old, new)`.
    pub modified: Vec<(SourceEntry, SourceEntry)>,
    /// Number of sources with identical contents in both.
    pub unchanged: usize,
    /// Whether the target definitions differ.
    pub targets_changed: bool,
}

impl SnapshotDiff {
    /// Whether the two snapshots capture the same sources and targets.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.modified.is_empty()
            && !self.targets_changed
    }
}

/// Compares the sources and targets of two manifests.
pub fn diff_manifests(from: &SnapshotManifest, to: &SnapshotManifest) -> SnapshotDiff {
    let mut diff = SnapshotDiff {
        targets_changed: from.targets() != to.targets(),
        ..SnapshotDiff::default()
    };
    let (mut old, mut new) = (
        from.sources().iter().peekable(),
        to.sources().iter().peekable(),
    );
    loop {
        match (old.peek(), new.peek()) {
            (None, None) => break,
            (Some(_), None) => diff.removed.extend(old.by_ref().cloned()),
            (None, Some(_)) => diff.added.extend(new.by_ref().cloned()),
            (Some(a), Some(b)) => match a.path.cmp(&b.path) {
                Ordering::Less => diff.removed.extend(old.next().cloned()),
                Ordering::Greater => diff.added.extend(new.next().cloned()),
                Ordering::Equal => {
                    let (a, b) = (old.next(), new.next());
                    if let (Some(a), Some(b)) = (a, b) {
                        if a.digest == b.digest {
                            diff.unchanged += 1;
                        } else {
                            diff.modified.push((a.clone(), b.clone()));
                        }
                    }
                }
            },
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, contents: &[u8]) -> SourceEntry {
        SourceEntry {
            path: SourcePath::parse(path).unwrap(),
            digest: Digest::of_bytes(contents),
            size: contents.len() as u64,
        }
    }

    #[test]
    fn diff_classifies_changes() {
        let old = SnapshotManifest::new(
            "p",
            vec![entry("a", b"1"), entry("b", b"2"), entry("c", b"3")],
            vec![],
        )
        .unwrap();
        let new = SnapshotManifest::new(
            "p",
            vec![entry("b", b"2"), entry("c", b"changed"), entry("d", b"4")],
            vec![],
        )
        .unwrap();
        let diff = diff_manifests(&old, &new);
        let paths = |v: &[SourceEntry]| v.iter().map(|e| e.path.to_string()).collect::<Vec<_>>();
        assert_eq!(paths(&diff.removed), ["a"]);
        assert_eq!(paths(&diff.added), ["d"]);
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].0.path.as_str(), "c");
        assert_eq!(diff.unchanged, 1);
        assert!(!diff.targets_changed);
        assert!(!diff.is_empty());
        assert!(diff_manifests(&old, &old).is_empty());
    }
}
