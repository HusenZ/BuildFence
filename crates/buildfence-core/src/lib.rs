//! BuildFence core engine: consistent source snapshots, content-addressed store, target graph.
//!
//! This crate provides the building blocks the rest of the engine will rest on:
//!
//! * [`config`] — loads and validates `buildfence.toml` (source files and build targets).
//! * [`path`] — [`SourcePath`], a lexically validated, project-relative source path.
//! * [`scanner`] — resolves source paths inside a project root and computes SHA-256 fingerprints.
//! * [`fs`] — the filesystem seam ([`SourceFs`]) that capture goes through, and [`OsFs`].
//! * [`capture`] — point-in-time consistent capture of sources while they may be changing.
//! * [`store`] — a content-addressed object store that keeps source contents by hash.
//! * [`manifest`] — the deterministic, canonical snapshot manifest.
//! * [`graph`] — the target dependency graph: validation, cycle detection, deterministic order.
//! * [`snapshot`] — ties the above together: create, load, verify and diff snapshots.
//!
//! # Guarantees
//!
//! * **Point-in-time snapshots** (phase 1). A successful snapshot captures a state that existed
//!   on disk at one instant, even while sources are being modified; otherwise creation fails
//!   with [`SnapshotError::Unstable`]. See [`capture`] for the algorithm and its assumptions.
//! * Every stored object's bytes are exactly the bytes that were hashed: contents are streamed
//!   through the hasher and into a staging file in one pass, then published under their digest.
//! * Objects and manifests are published atomically (rename from a temporary file) and are never
//!   overwritten once present, so repeating a snapshot cannot damage existing objects.
//! * Reads verify contents against their digest; corruption is reported, never returned silently.
//! * A manifest's bytes are a pure function of the project name, the source paths and contents,
//!   and the target definitions. No timestamps, absolute paths or host details are recorded.
//!
//! # Not guaranteed yet
//!
//! Crash durability (fsync discipline), garbage collection, and the cases listed under
//! "Assumptions" in [`capture`] (writers using shared memory maps, network filesystems).
//! [`scanner::scan_sources`] reads without consistency checks; only snapshots are consistent.

#![warn(missing_docs)]

pub mod capture;
pub mod config;
pub mod digest;
pub mod fs;
pub mod graph;
pub mod manifest;
pub mod path;
pub mod scanner;
pub mod snapshot;
pub mod spec;
pub mod store;

pub use capture::{Capture, CaptureOptions, CaptureStats};
pub use config::{CONFIG_FILE_NAME, ConfigError, ProjectConfig};
pub use digest::{Digest, DigestParseError, SnapshotId};
pub use fs::{FileKind, FileStat, FileTime, OsFs, SourceFile, SourceFs};
pub use graph::{Cycle, DependencyGraph, GraphError};
pub use manifest::{ManifestError, SnapshotManifest, SourceEntry};
pub use path::{PathError, SourcePath};
pub use scanner::{ScanError, ScannedSource, SourceRoot};
pub use snapshot::{
    CreatedSnapshot, SnapshotDiff, SnapshotError, SnapshotVerifyReport, SourceProblem,
    SourceProblemKind, StoreVerifyReport,
};
pub use spec::{NameError, SpecError, TargetName, TargetSpec};
pub use store::{ObjectStore, ObjectsReport, PutOutcome, STORE_DIR_NAME, StagedObject, StoreError};
