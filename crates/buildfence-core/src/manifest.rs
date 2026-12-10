//! The deterministic snapshot manifest.
//!
//! A manifest records the project name, every source (path, SHA-256, size) and every target
//! (name, sources, dependencies). It deliberately records nothing else — no timestamps, absolute
//! paths, user or host names — so it is a pure function of the project's declared inputs.
//!
//! The canonical encoding is pretty-printed JSON with a fixed key order, sources sorted by path,
//! targets sorted by name, and each target's sources and dependencies sorted, followed by a single
//! newline. The snapshot id is the SHA-256 of exactly these bytes. Decoding accepts only canonical
//! bytes, so one snapshot has exactly one byte representation and one id.

use serde::{Deserialize, Serialize};

use crate::digest::{Digest, SnapshotId};
use crate::graph::DependencyGraph;
use crate::path::SourcePath;
use crate::spec::{SpecError, TargetSpec, validate_spec};

/// Format tag written into every manifest.
pub const MANIFEST_FORMAT: &str = "buildfence.snapshot.v1";
/// Digest algorithm tag written into every manifest.
pub const DIGEST_ALGORITHM: &str = "sha256";

/// A source file captured by a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEntry {
    /// Project-relative path.
    pub path: SourcePath,
    /// SHA-256 of the contents; the object is stored under this digest.
    pub digest: Digest,
    /// Size of the contents in bytes.
    pub size: u64,
}

/// Error building or decoding a manifest.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The bytes are not a manifest.
    #[error("manifest is not valid: {0}")]
    Parse(#[from] serde_json::Error),
    /// The manifest has an unknown format tag.
    #[error("unsupported manifest format {0:?} (expected {MANIFEST_FORMAT:?})")]
    UnsupportedFormat(String),
    /// The manifest uses an unknown digest algorithm.
    #[error("unsupported digest algorithm {0:?} (expected {DIGEST_ALGORITHM:?})")]
    UnsupportedDigestAlgorithm(String),
    /// The manifest is internally inconsistent.
    #[error(transparent)]
    Spec(#[from] SpecError),
    /// The bytes decode to a valid manifest but are not in canonical form.
    #[error("manifest is not in canonical form")]
    NonCanonical,
}

/// A snapshot manifest. Always valid and normalized once constructed.
///
/// There is deliberately no public `Deserialize`: the only way to decode one is
/// [`SnapshotManifest::from_canonical_bytes`], which validates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotManifest {
    format: String,
    digest_algorithm: String,
    project: String,
    sources: Vec<SourceEntry>,
    targets: Vec<TargetSpec>,
}

/// Wire form used only while decoding, before validation.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    format: String,
    digest_algorithm: String,
    project: String,
    sources: Vec<SourceEntry>,
    targets: Vec<TargetSpec>,
}

impl SnapshotManifest {
    /// Builds a manifest. Input order does not matter: everything is sorted.
    pub fn new(
        project: &str,
        mut sources: Vec<SourceEntry>,
        targets: Vec<TargetSpec>,
    ) -> Result<Self, ManifestError> {
        sources.sort_by(|a, b| a.path.cmp(&b.path));
        let mut targets: Vec<TargetSpec> =
            targets.into_iter().map(TargetSpec::normalized).collect();
        targets.sort_by(|a, b| a.name.cmp(&b.name));
        let manifest = Self {
            format: MANIFEST_FORMAT.to_owned(),
            digest_algorithm: DIGEST_ALGORITHM.to_owned(),
            project: project.to_owned(),
            sources,
            targets,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    /// Decodes canonical manifest bytes, rejecting anything invalid or non-canonical.
    pub fn from_canonical_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        let raw: RawManifest = serde_json::from_slice(bytes)?;
        if raw.format != MANIFEST_FORMAT {
            return Err(ManifestError::UnsupportedFormat(raw.format));
        }
        if raw.digest_algorithm != DIGEST_ALGORITHM {
            return Err(ManifestError::UnsupportedDigestAlgorithm(
                raw.digest_algorithm,
            ));
        }
        let decoded = Self {
            format: raw.format,
            digest_algorithm: raw.digest_algorithm,
            project: raw.project,
            sources: raw.sources,
            targets: raw.targets,
        };
        decoded.validate()?;
        if decoded.to_canonical_bytes() != bytes {
            return Err(ManifestError::NonCanonical);
        }
        Ok(decoded)
    }

    fn validate(&self) -> Result<DependencyGraph, SpecError> {
        validate_spec(
            &self.project,
            self.sources.iter().map(|s| &s.path),
            &self.targets,
        )
    }

    /// The canonical encoding. The snapshot id is the SHA-256 of these bytes.
    pub fn to_canonical_bytes(&self) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec_pretty(self).expect("manifest fields always serialize to JSON");
        bytes.push(b'\n');
        bytes
    }

    /// The snapshot id: SHA-256 of the canonical encoding.
    pub fn id(&self) -> SnapshotId {
        SnapshotId::from_digest(Digest::of_bytes(&self.to_canonical_bytes()))
    }

    /// The project name.
    pub fn project(&self) -> &str {
        &self.project
    }

    /// Captured sources, sorted by path.
    pub fn sources(&self) -> &[SourceEntry] {
        &self.sources
    }

    /// Targets, sorted by name.
    pub fn targets(&self) -> &[TargetSpec] {
        &self.targets
    }

    /// The dependency graph of the targets.
    pub fn graph(&self) -> DependencyGraph {
        self.validate()
            .expect("a constructed manifest has already been validated")
    }

    /// Total size of all captured sources, in bytes.
    pub fn total_size(&self) -> u64 {
        self.sources.iter().map(|s| s.size).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::TargetName;

    fn entry(path: &str, contents: &[u8]) -> SourceEntry {
        SourceEntry {
            path: SourcePath::parse(path).unwrap(),
            digest: Digest::of_bytes(contents),
            size: contents.len() as u64,
        }
    }

    fn target(name: &str, sources: &[&str], deps: &[&str]) -> TargetSpec {
        TargetSpec {
            name: TargetName::parse(name).unwrap(),
            sources: sources
                .iter()
                .map(|s| SourcePath::parse(s).unwrap())
                .collect(),
            deps: deps.iter().map(|d| TargetName::parse(d).unwrap()).collect(),
        }
    }

    fn sample() -> SnapshotManifest {
        SnapshotManifest::new(
            "demo",
            vec![entry("src/b.c", b"b\n"), entry("a.txt", b"abc")],
            vec![
                target("app", &["src/b.c", "a.txt"], &["lib"]),
                target("lib", &["a.txt"], &[]),
            ],
        )
        .unwrap()
    }

    /// The expected bytes are written out by hand, and the expected id was computed independently
    /// (Python `hashlib.sha256` over these exact bytes). Any change to the encoding breaks this
    /// test, because it would change every snapshot id.
    #[test]
    fn golden_encoding_and_id() {
        let expected = r#"{
  "format": "buildfence.snapshot.v1",
  "digest_algorithm": "sha256",
  "project": "demo",
  "sources": [
    {
      "path": "a.txt",
      "digest": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
      "size": 3
    },
    {
      "path": "src/b.c",
      "digest": "0263829989b6fd954f72baaf2fc64bc2e2f01d692d4de72986ea808f6e99813f",
      "size": 2
    }
  ],
  "targets": [
    {
      "name": "app",
      "sources": [
        "a.txt",
        "src/b.c"
      ],
      "deps": [
        "lib"
      ]
    },
    {
      "name": "lib",
      "sources": [
        "a.txt"
      ],
      "deps": []
    }
  ]
}
"#;
        let manifest = sample();
        assert_eq!(
            String::from_utf8(manifest.to_canonical_bytes()).unwrap(),
            expected
        );
        assert_eq!(manifest.id().to_string(), GOLDEN_ID);
    }

    const GOLDEN_ID: &str = "bb0c04cfe6ea8c92b29367ee4bdca67dd48d4eb211254b73d5397b258ab76ab1";

    #[test]
    fn construction_is_order_independent() {
        let reordered = SnapshotManifest::new(
            "demo",
            vec![entry("a.txt", b"abc"), entry("src/b.c", b"b\n")],
            vec![
                target("lib", &["a.txt"], &[]),
                target("app", &["a.txt", "src/b.c"], &["lib"]),
            ],
        )
        .unwrap();
        assert_eq!(reordered, sample());
        assert_eq!(
            reordered.to_canonical_bytes(),
            sample().to_canonical_bytes()
        );
        assert_eq!(reordered.id(), sample().id());
    }

    #[test]
    fn canonical_round_trip() {
        let bytes = sample().to_canonical_bytes();
        let decoded = SnapshotManifest::from_canonical_bytes(&bytes).unwrap();
        assert_eq!(decoded, sample());
        assert_eq!(decoded.graph().len(), 2);
        assert_eq!(decoded.total_size(), 5);
    }

    #[test]
    fn any_content_change_changes_the_id() {
        let changed = SnapshotManifest::new(
            "demo",
            vec![entry("src/b.c", b"b\n"), entry("a.txt", b"abd")],
            sample().targets().to_vec(),
        )
        .unwrap();
        assert_ne!(changed.id(), sample().id());
    }

    #[test]
    fn rejects_non_canonical_bytes() {
        let canonical = String::from_utf8(sample().to_canonical_bytes()).unwrap();

        let compact = serde_json::to_vec(&sample()).unwrap();
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(&compact),
            Err(ManifestError::NonCanonical)
        ));

        let no_newline = canonical.trim_end();
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(no_newline.as_bytes()),
            Err(ManifestError::NonCanonical)
        ));

        // Same content with the two sources swapped: valid JSON, valid manifest, wrong order.
        let mut value: serde_json::Value = serde_json::from_str(&canonical).unwrap();
        value["sources"].as_array_mut().unwrap().reverse();
        let mut swapped = serde_json::to_vec_pretty(&value).unwrap();
        swapped.push(b'\n');
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(&swapped),
            Err(ManifestError::NonCanonical)
        ));
    }

    #[test]
    fn rejects_unknown_fields_versions_and_inconsistencies() {
        let canonical = String::from_utf8(sample().to_canonical_bytes()).unwrap();

        let extra = canonical.replacen(
            "\"project\": \"demo\",",
            "\"project\": \"demo\",\n  \"created_at\": \"2026-01-01\",",
            1,
        );
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(extra.as_bytes()),
            Err(ManifestError::Parse(_))
        ));

        let v2 = canonical.replace("buildfence.snapshot.v1", "buildfence.snapshot.v2");
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(v2.as_bytes()),
            Err(ManifestError::UnsupportedFormat(_))
        ));

        let md5 = canonical.replace("\"sha256\"", "\"md5\"");
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(md5.as_bytes()),
            Err(ManifestError::UnsupportedDigestAlgorithm(_))
        ));

        let bad_path = canonical.replacen("\"path\": \"a.txt\"", "\"path\": \"../a.txt\"", 1);
        assert!(matches!(
            SnapshotManifest::from_canonical_bytes(bad_path.as_bytes()),
            Err(ManifestError::Parse(_))
        ));

        let cyclic = SnapshotManifest::new(
            "demo",
            vec![entry("a.txt", b"abc")],
            vec![target("x", &[], &["y"]), target("y", &[], &["x"])],
        );
        assert!(matches!(
            cyclic,
            Err(ManifestError::Spec(SpecError::Graph(_)))
        ));
    }
}
