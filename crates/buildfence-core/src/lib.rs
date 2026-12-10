//! BuildFence core engine — milestone 1 foundation.
//!
//! This crate provides the building blocks the rest of the engine will rest on:
//!
//! * [`config`] — loads and validates `buildfence.toml` (source files and build targets).
//! * [`path`] — [`SourcePath`], a lexically validated, project-relative source path.
//! * [`scanner`] — resolves source paths inside a project root and computes SHA-256 fingerprints.
//! * [`store`] — a content-addressed object store that keeps source contents by hash.
//! * [`manifest`] — the deterministic, canonical snapshot manifest.
//! * [`graph`] — the target dependency graph: validation, cycle detection, deterministic order.
//! * [`snapshot`] — ties the above together: create, load, verify and diff snapshots.
//!
//! # Guarantees in milestone 1
//!
//! * Every stored object's bytes are exactly the bytes that were hashed: contents are streamed
//!   through the hasher and into a temporary file in one pass, then published under their digest.
//! * Objects and manifests are published atomically (rename from a temporary file) and are never
//!   overwritten once present, so repeating a snapshot cannot damage existing objects.
//! * Reads verify contents against their digest; corruption is reported, never returned silently.
//! * A manifest's bytes are a pure function of the project name, the source paths and contents,
//!   and the target definitions. No timestamps, absolute paths or host details are recorded.
//!
//! # Not guaranteed in milestone 1
//!
//! **Snapshots are not atomic with respect to concurrent source modifications.** Source files are
//! read one after another. If files change while a snapshot is being created, the manifest can
//! combine contents from different moments, and a file rewritten while it is being read can be
//! captured in a state that never existed on disk. Nothing in this milestone detects that.
//! Snapshot consistency under concurrent modification is the subject of the next phase (see
//! `PLAN.md`). Crash durability (fsync discipline) is also not provided yet.

#![warn(missing_docs)]

pub mod config;
pub mod digest;
pub mod graph;
pub mod manifest;
pub mod path;
pub mod scanner;
pub mod snapshot;
pub mod spec;
pub mod store;

pub use config::{CONFIG_FILE_NAME, ConfigError, ProjectConfig};
pub use digest::{Digest, DigestParseError, SnapshotId};
pub use graph::{Cycle, DependencyGraph, GraphError};
pub use manifest::{ManifestError, SnapshotManifest, SourceEntry};
pub use path::{PathError, SourcePath};
pub use scanner::{ScanError, ScannedSource, SourceRoot};
pub use snapshot::{
    CreatedSnapshot, SnapshotDiff, SnapshotError, SnapshotVerifyReport, SourceProblem,
    SourceProblemKind, StoreVerifyReport,
};
pub use spec::{NameError, SpecError, TargetName, TargetSpec};
pub use store::{ObjectStore, ObjectsReport, PutOutcome, STORE_DIR_NAME, StoreError};
