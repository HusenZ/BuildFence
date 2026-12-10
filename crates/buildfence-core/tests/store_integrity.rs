//! Requirements: corrupted stored objects are detected; repeated snapshot creation does not
//! corrupt existing objects.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use buildfence_core::snapshot::{load_snapshot, verify_snapshot, verify_store};
use buildfence_core::{
    Digest, ManifestError, ObjectStore, SnapshotError, SnapshotManifest, SourceProblemKind,
    StoreError,
};
use common::{FILES, Project, entries, files_below, make_writable};

/// The digest and stored object path of one source in a snapshot.
fn object_of(project: &Project, path: &str) -> (Digest, PathBuf) {
    let created = project.snapshot();
    let entry = created
        .manifest
        .sources()
        .iter()
        .find(|s| s.path.as_str() == path)
        .unwrap()
        .clone();
    (entry.digest, project.store().object_path(&entry.digest))
}

fn damage(path: &Path, f: impl FnOnce(&mut Vec<u8>)) {
    make_writable(path);
    let mut bytes = fs::read(path).unwrap();
    f(&mut bytes);
    fs::write(path, bytes).unwrap();
}

#[test]
fn stored_objects_are_read_only() {
    let project = Project::sample();
    project.snapshot();
    let objects = files_below(&project.store_dir().join("objects"));
    assert_eq!(objects.len(), FILES.len());
    for object in objects {
        assert!(
            fs::metadata(&object).unwrap().permissions().readonly(),
            "{object:?}"
        );
    }
}

#[test]
fn every_kind_of_object_corruption_is_detected() {
    type Damage = fn(&mut Vec<u8>);
    let kinds: &[(&str, Damage)] = &[
        ("flipped bit", |b| b[3] ^= 0x01),
        ("truncated", |b| b.truncate(b.len() / 2)),
        ("emptied", |b| b.clear()),
        ("appended", |b| b.extend_from_slice(b"\n")),
        ("replaced", |b| *b = b"int util(void);\n".to_vec()), // another object's contents
    ];
    for (what, f) in kinds {
        let project = Project::sample();
        let created = project.snapshot();
        let (digest, path) = object_of(&project, "src/core.c");
        damage(&path, *f);
        let store = project.store();

        // Direct reads refuse to return the damaged contents.
        match store.read_object(&digest) {
            Err(StoreError::ObjectCorrupted { expected, actual }) => {
                assert_eq!(expected, digest, "{what}");
                assert_eq!(
                    actual,
                    Digest::of_bytes(&fs::read(&path).unwrap()),
                    "{what}"
                );
            }
            other => panic!("{what}: expected ObjectCorrupted, got {other:?}"),
        }
        assert!(
            matches!(
                store.verify_object(&digest),
                Err(StoreError::ObjectCorrupted { .. })
            ),
            "{what}"
        );

        // Snapshot verification pinpoints exactly the damaged source.
        let report = verify_snapshot(&store, &created.id).unwrap();
        assert!(!report.is_ok(), "{what}");
        assert_eq!(report.sources_checked, FILES.len());
        assert_eq!(report.problems.len(), 1, "{what}");
        assert_eq!(report.problems[0].path.as_str(), "src/core.c");
        assert!(matches!(
            report.problems[0].kind,
            SourceProblemKind::Corrupted { .. }
        ));

        // A full store check finds it without being told where to look.
        let full = verify_store(&store).unwrap();
        assert!(!full.is_clean(), "{what}");
        assert_eq!(full.objects.corrupted.len(), 1);
        assert_eq!(full.objects.corrupted[0].expected, digest);
        assert_eq!(full.objects.valid.len(), FILES.len() - 1);
        assert_eq!(full.snapshot_problems.len(), 1);
    }
}

#[test]
fn deleted_object_is_reported_missing() {
    let project = Project::sample();
    let created = project.snapshot();
    let (digest, path) = object_of(&project, "include/util.h");
    fs::remove_file(&path).unwrap();
    let store = project.store();
    assert!(matches!(
        store.read_object(&digest),
        Err(StoreError::ObjectMissing(d)) if d == digest
    ));
    let report = verify_snapshot(&store, &created.id).unwrap();
    assert_eq!(report.problems.len(), 1);
    assert_eq!(report.problems[0].kind, SourceProblemKind::Missing);
    let full = verify_store(&store).unwrap();
    assert_eq!(full.snapshot_problems.len(), 1);
    assert_eq!(full.snapshot_problems[0].1.kind, SourceProblemKind::Missing);
}

#[test]
fn corrupted_manifest_is_detected() {
    let project = Project::sample();
    let created = project.snapshot();
    let store = project.store();
    let path = store.snapshot_path(&created.id);
    // Change one digit of a size field: still valid JSON, but no longer this snapshot.
    damage(&path, |b| {
        let text = String::from_utf8(b.clone()).unwrap();
        *b = text.replacen("\"size\": 1", "\"size\": 2", 1).into_bytes();
    });
    assert!(matches!(
        load_snapshot(&store, &created.id),
        Err(SnapshotError::Store(StoreError::SnapshotCorrupted { .. }))
    ));
    assert!(matches!(
        verify_snapshot(&store, &created.id),
        Err(SnapshotError::Store(StoreError::SnapshotCorrupted { .. }))
    ));
    let full = verify_store(&store).unwrap();
    assert_eq!(full.invalid_snapshots.len(), 1);
    assert_eq!(full.invalid_snapshots[0].id, created.id);
    assert!(!full.is_clean());
}

#[test]
fn non_canonical_manifest_is_rejected_even_under_its_own_hash() {
    let project = Project::sample();
    let created = project.snapshot();
    let store = project.store();

    // Re-encode the same manifest compactly and store it under the hash of those bytes, as a
    // hand-edited or foreign-tool manifest would be. The hash matches; the form does not.
    let compact = serde_json::to_vec(&created.manifest).unwrap();
    let (id, newly) = store.put_snapshot(&compact).unwrap();
    assert!(newly);
    assert_ne!(id, created.id);
    match load_snapshot(&store, &id) {
        Err(SnapshotError::InvalidStoredManifest {
            source: ManifestError::NonCanonical,
            ..
        }) => {}
        other => panic!("expected NonCanonical, got {other:?}"),
    }
    assert!(SnapshotManifest::from_canonical_bytes(&compact).is_err());
    let full = verify_store(&store).unwrap();
    assert_eq!(full.invalid_snapshots.len(), 1);
}

#[test]
fn unexpected_entries_in_the_store_are_reported() {
    let project = Project::sample();
    project.snapshot();
    let objects = project.store_dir().join("objects");
    fs::create_dir_all(objects.join("zz")).unwrap();
    fs::write(objects.join("zz").join("junk"), b"x").unwrap();
    let some_fanout = entries(&objects)[0].clone();
    fs::write(some_fanout.join("not-a-digest"), b"x").unwrap();
    fs::write(
        project.store_dir().join("snapshots").join("notes.txt"),
        b"x",
    )
    .unwrap();

    let full = verify_store(&project.store()).unwrap();
    assert_eq!(
        full.objects.unexpected.len(),
        2,
        "{:?}",
        full.objects.unexpected
    );
    assert_eq!(full.unexpected_snapshot_entries.len(), 1);
    assert!(full.objects.corrupted.is_empty());
    assert!(!full.is_clean());
}

#[test]
fn clean_store_verifies_clean() {
    let project = Project::sample();
    let created = project.snapshot();
    let store = project.store();
    assert!(verify_snapshot(&store, &created.id).unwrap().is_ok());
    let full = verify_store(&store).unwrap();
    assert!(full.is_clean(), "{full:?}");
    assert_eq!(full.objects.valid.len(), FILES.len());
    assert_eq!(full.snapshots_checked, 1);
}

/// Per-object fingerprint of the on-disk file itself, to show it was not rewritten.
#[derive(Debug, PartialEq, Eq)]
struct OnDisk {
    bytes: Vec<u8>,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
}

fn on_disk(store_dir: &Path) -> BTreeMap<PathBuf, OnDisk> {
    files_below(&store_dir.join("objects"))
        .into_iter()
        .chain(files_below(&store_dir.join("snapshots")))
        .map(|path| {
            let metadata = fs::metadata(&path).unwrap();
            let state = OnDisk {
                bytes: fs::read(&path).unwrap(),
                modified: metadata.modified().unwrap(),
                #[cfg(unix)]
                inode: std::os::unix::fs::MetadataExt::ino(&metadata),
            };
            (path, state)
        })
        .collect()
}

#[test]
fn repeated_snapshot_creation_leaves_existing_objects_untouched() {
    let project = Project::sample();
    let first = project.snapshot();
    let before = on_disk(&project.store_dir());
    assert_eq!(before.len(), FILES.len() + 1); // objects + one manifest

    for _ in 0..10 {
        let again = project.snapshot();
        assert_eq!(again.id, first.id);
        assert_eq!(again.new_objects, 0);
    }
    assert_eq!(
        on_disk(&project.store_dir()),
        before,
        "existing objects and manifests must not be rewritten"
    );
    assert!(
        entries(&project.store_dir().join("tmp")).is_empty(),
        "no temp files left"
    );
    assert!(verify_store(&project.store()).unwrap().is_clean());
}

#[test]
fn new_snapshot_after_an_edit_preserves_the_old_snapshot() {
    let project = Project::sample();
    let first = project.snapshot();
    let before = on_disk(&project.store_dir());

    project.write("src/util.c", b"int util(void) { return 7; }\n");
    let second = project.snapshot();
    assert_ne!(second.id, first.id);
    assert_eq!(second.new_objects, 1);

    // Everything that existed is byte-for-byte unchanged; exactly two files were added.
    let after = on_disk(&project.store_dir());
    for (path, state) in &before {
        assert_eq!(after.get(path), Some(state), "{path:?} changed");
    }
    assert_eq!(after.len(), before.len() + 2); // one new object + one new manifest

    let store = project.store();
    assert_eq!(load_snapshot(&store, &first.id).unwrap(), first.manifest);
    assert!(verify_snapshot(&store, &first.id).unwrap().is_ok());
    assert!(verify_snapshot(&store, &second.id).unwrap().is_ok());
    let mut ids = vec![first.id, second.id];
    ids.sort();
    assert_eq!(store.list_snapshots().unwrap(), ids);
}

#[test]
fn concurrent_snapshot_creation_does_not_corrupt_the_store() {
    let project = Project::sample();
    let expected = project.snapshot().id;
    // Start from an empty store so the writers race on creating the same objects.
    remove_store(&project);

    let ids: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| (0..5).map(|_| project.snapshot().id).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("writer thread panicked"))
            .collect()
    });
    assert_eq!(ids.len(), 40);
    assert!(ids.iter().all(|id| *id == expected));

    let report = verify_store(&ObjectStore::open(&project.store_dir()).unwrap()).unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.objects.valid.len(), FILES.len());
    assert_eq!(report.snapshots_checked, 1);
    assert!(
        entries(&project.store_dir().join("tmp")).is_empty(),
        "no temp files left"
    );
}

/// `remove_dir_all` cannot delete read-only files on every platform; make them writable first.
fn remove_store(project: &Project) {
    if project.store_dir().exists() {
        for file in files_below(&project.store_dir()) {
            make_writable(&file);
        }
        fs::remove_dir_all(project.store_dir()).unwrap();
    }
    assert!(!project.store_dir().exists());
}

#[test]
fn re_snapshotting_does_not_mask_existing_corruption() {
    let project = Project::sample();
    project.snapshot();
    let (digest, path) = object_of(&project, "src/main.c");
    damage(&path, |b| b[0] ^= 0xff);

    // Creating the snapshot again trusts the existing object (it is not re-read) ...
    let again = project.snapshot();
    assert_eq!(again.new_objects, 0);
    // ... so the damage stays visible to verification rather than being silently hidden.
    let store = project.store();
    assert!(matches!(
        store.read_object(&digest),
        Err(StoreError::ObjectCorrupted { .. })
    ));
    let report = verify_snapshot(&store, &again.id).unwrap();
    assert_eq!(report.problems.len(), 1);
    assert_eq!(report.problems[0].path.as_str(), "src/main.c");
}
