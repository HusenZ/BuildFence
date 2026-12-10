//! Requirement: snapshot manifests are deterministic — a pure function of the project name,
//! source paths and contents, and target definitions.

mod common;

use std::fs::{self, File};
use std::time::{Duration, SystemTime};

use buildfence_core::snapshot::load_snapshot;
use buildfence_core::{Digest, SnapshotManifest};
use common::{CONFIG, FILES, Project};

#[test]
fn repeated_snapshots_of_unchanged_sources_are_identical() {
    let project = Project::sample();
    let first = project.snapshot();
    assert!(first.manifest_newly_stored);
    assert_eq!(first.new_objects, FILES.len());
    let first_bytes = first.manifest.to_canonical_bytes();

    for _ in 0..5 {
        let again = project.snapshot();
        assert_eq!(again.id, first.id);
        assert_eq!(again.manifest.to_canonical_bytes(), first_bytes);
        assert_eq!(again.new_objects, 0);
        assert!(!again.manifest_newly_stored);
    }
    assert_eq!(project.store().list_snapshots().unwrap(), [first.id]);
}

#[test]
fn stored_manifest_bytes_hash_to_the_snapshot_id() {
    let project = Project::sample();
    let created = project.snapshot();
    let store = project.store();
    let on_disk = fs::read(store.snapshot_path(&created.id)).unwrap();
    assert_eq!(Digest::of_bytes(&on_disk), *created.id.digest());
    assert_eq!(on_disk, created.manifest.to_canonical_bytes());
    assert_eq!(
        load_snapshot(&store, &created.id).unwrap(),
        created.manifest
    );
}

#[test]
fn snapshot_is_independent_of_project_location_and_file_creation_order() {
    let forward = Project::sample();
    let reversed_files: Vec<(&str, &[u8])> = FILES.iter().rev().copied().collect();
    let backward = Project::new(CONFIG, &reversed_files);
    assert_ne!(forward.root(), backward.root());

    let a = forward.snapshot();
    let b = backward.snapshot();
    assert_eq!(a.id, b.id);
    assert_eq!(
        a.manifest.to_canonical_bytes(),
        b.manifest.to_canonical_bytes()
    );
}

#[test]
fn snapshot_is_independent_of_declaration_order() {
    let shuffled_config = r#"
[[target]]
name = "app"
deps = ["util", "core"]
sources = ["src/main.c"]

[[target]]
name = "util"
sources = ["include/util.h", "src/util.c"]

[[target]]
name = "core"
deps = ["util"]
sources = ["src/core.c"]

[project]
sources = ["src/main.c", "src/core.c", "src/util.c", "include/util.h"]
name = "sample"
"#;
    let canonical = Project::sample().snapshot();
    let shuffled = Project::new(shuffled_config, FILES).snapshot();
    assert_eq!(shuffled.id, canonical.id);
}

#[test]
fn snapshot_is_independent_of_timestamps_and_permissions() {
    let project = Project::sample();
    let before = project.snapshot().id;
    for (i, (path, _)) in FILES.iter().enumerate() {
        let file = File::options()
            .write(true)
            .open(project.path(path))
            .unwrap();
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400 * (i as u64 + 1));
        file.set_modified(when).unwrap();
    }
    let mut permissions = fs::metadata(project.path("src/main.c"))
        .unwrap()
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(project.path("src/main.c"), permissions).unwrap();
    assert_eq!(project.snapshot().id, before);
}

#[test]
fn manifest_records_no_host_specific_data() {
    let project = Project::sample();
    let created = project.snapshot();
    let text = String::from_utf8(created.manifest.to_canonical_bytes()).unwrap();
    let root = project.source_root();
    assert!(!text.contains(root.path().to_str().unwrap()));
    assert!(!text.contains(project.root().to_str().unwrap()));
    // Exactly the expected top-level fields, nothing else (e.g. no timestamps).
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut keys: Vec<&String> = value.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "digest_algorithm",
            "format",
            "project",
            "sources",
            "targets"
        ]
    );
}

#[test]
fn target_changes_change_the_snapshot_but_not_source_fingerprints() {
    let original = Project::sample().snapshot();
    let edited_config = CONFIG.replace("deps = [\"core\", \"util\"]", "deps = [\"core\"]");
    let edited = Project::new(&edited_config, FILES).snapshot();
    assert_ne!(edited.id, original.id);
    assert_eq!(edited.manifest.sources(), original.manifest.sources());
}

#[test]
fn manifest_round_trips_through_its_canonical_encoding() {
    let created = Project::sample().snapshot();
    let bytes = created.manifest.to_canonical_bytes();
    let decoded = SnapshotManifest::from_canonical_bytes(&bytes).unwrap();
    assert_eq!(decoded, created.manifest);
    assert_eq!(decoded.id(), created.id);
    let order: Vec<String> = decoded
        .graph()
        .topological_order()
        .map(ToString::to_string)
        .collect();
    assert_eq!(order, ["util", "core", "app"]);
}
