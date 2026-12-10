//! Requirements: identical source contents produce identical hashes; changing a source file
//! changes its fingerprint (and only its fingerprint).

mod common;

use std::fs::{self, File};
use std::time::{Duration, SystemTime};

use buildfence_core::scanner::{hash_file, scan_sources};
use buildfence_core::snapshot::diff_manifests;
use buildfence_core::{Digest, ScannedSource};
use common::{FILES, Project};

fn scan(project: &Project) -> Vec<ScannedSource> {
    let config = project.config();
    scan_sources(&project.source_root(), config.sources()).unwrap()
}

fn digest_of(scanned: &[ScannedSource], path: &str) -> Digest {
    scanned
        .iter()
        .find(|s| s.path.as_str() == path)
        .unwrap_or_else(|| panic!("{path} not scanned"))
        .digest
}

#[test]
fn identical_contents_produce_identical_hashes() {
    let config = r#"
        [project]
        name = "twins"
        sources = ["a.txt", "nested/deeper/b.txt", "c.txt"]
    "#;
    let project = Project::new(
        config,
        &[
            ("a.txt", b"abc"),
            ("nested/deeper/b.txt", b"abc"),
            ("c.txt", b"abd"),
        ],
    );
    let scanned = scan(&project);
    let (a, b, c) = (
        digest_of(&scanned, "a.txt"),
        digest_of(&scanned, "nested/deeper/b.txt"),
        digest_of(&scanned, "c.txt"),
    );
    assert_eq!(a, b, "same bytes at different paths must hash the same");
    assert_ne!(a, c);
    // Published SHA-256 test vector for "abc": the fingerprint is plain SHA-256 of the contents.
    assert_eq!(
        a.to_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // The same contents in an unrelated project directory hash the same too.
    let other = Project::new(
        "[project]\nname = \"elsewhere\"\nsources = [\"x/y/z.bin\"]\n",
        &[("x/y/z.bin", b"abc")],
    );
    assert_eq!(digest_of(&scan(&other), "x/y/z.bin"), a);

    // Content addressing deduplicates: two distinct contents -> two objects.
    let created = project.snapshot();
    assert_eq!(created.new_objects, 2);
    assert_eq!(created.manifest.sources().len(), 3);
}

#[test]
fn hashing_is_repeatable_and_matches_in_memory_hash() {
    let project = Project::sample();
    let first = scan(&project);
    for _ in 0..5 {
        assert_eq!(scan(&project), first);
    }
    for (path, contents) in FILES {
        assert_eq!(digest_of(&first, path), Digest::of_bytes(contents));
        let (digest, size) = hash_file(&project.path(path)).unwrap();
        assert_eq!(
            (digest, size),
            (Digest::of_bytes(contents), contents.len() as u64)
        );
    }
}

#[test]
fn large_file_is_hashed_in_full() {
    // Larger than the streaming buffer, so chunk boundaries are exercised.
    let big: Vec<u8> = (0..1_000_003u32)
        .map(|i| (i.wrapping_mul(31) % 256) as u8)
        .collect();
    let mut changed_tail = big.clone();
    *changed_tail.last_mut().unwrap() ^= 1;
    let config = "[project]\nname = \"big\"\nsources = [\"big.bin\"]\n";
    let project = Project::new(config, &[("big.bin", &big)]);
    let before = scan(&project);
    assert_eq!(before[0].digest, Digest::of_bytes(&big));
    assert_eq!(before[0].size, big.len() as u64);
    project.write("big.bin", &changed_tail);
    assert_ne!(
        scan(&project)[0].digest,
        before[0].digest,
        "last byte must count"
    );
}

#[test]
fn changing_a_source_changes_only_its_fingerprint() {
    let project = Project::sample();
    let before = scan(&project);

    // Same length, one character different.
    project.write("src/util.c", b"int util(void) { return 2; }\n");
    let after = scan(&project);

    for (old, new) in before.iter().zip(&after) {
        assert_eq!(old.path, new.path);
        if old.path.as_str() == "src/util.c" {
            assert_ne!(
                old.digest, new.digest,
                "edited file must get a new fingerprint"
            );
            assert_eq!(old.size, new.size);
        } else {
            assert_eq!(old.digest, new.digest, "{} was not edited", old.path);
        }
    }
}

#[test]
fn every_kind_of_edit_changes_the_fingerprint() {
    let original: &[u8] = b"line one\nline two\n";
    let edits: &[(&str, &[u8])] = &[
        ("single bit flip", b"line one\nline twO\n"),
        ("appended byte", b"line one\nline two\n\n"),
        ("removed byte", b"line one\nline two"),
        ("emptied", b""),
        ("reordered lines", b"line two\nline one\n"),
        ("CRLF line endings", b"line one\r\nline two\r\n"),
    ];
    let config = "[project]\nname = \"edits\"\nsources = [\"f.txt\"]\n";
    let project = Project::new(config, &[("f.txt", original)]);
    let baseline = scan(&project)[0].digest;
    for (what, contents) in edits {
        project.write("f.txt", contents);
        assert_ne!(scan(&project)[0].digest, baseline, "{what}");
    }
}

#[test]
fn fingerprints_follow_content_not_history() {
    let project = Project::sample();
    let first = project.snapshot();

    project.write("src/main.c", b"int main(void) { return 42; }\n");
    let second = project.snapshot();
    assert_ne!(
        second.id, first.id,
        "a content change must change the snapshot id"
    );
    let diff = diff_manifests(&first.manifest, &second.manifest);
    assert_eq!(diff.modified.len(), 1);
    assert_eq!(diff.modified[0].1.path.as_str(), "src/main.c");
    assert_eq!(diff.unchanged, FILES.len() - 1);
    assert!(diff.added.is_empty() && diff.removed.is_empty() && !diff.targets_changed);

    // Restoring the original bytes restores the original fingerprints and snapshot id.
    let original = FILES.iter().find(|(p, _)| *p == "src/main.c").unwrap().1;
    project.write("src/main.c", original);
    let third = project.snapshot();
    assert_eq!(third.id, first.id);
    assert!(!third.manifest_newly_stored);
}

#[test]
fn metadata_changes_do_not_change_fingerprints() {
    let project = Project::sample();
    let before = scan(&project);
    let id_before = project.snapshot().id;

    let path = project.path("src/core.c");
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
        .unwrap();
    drop(file);
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();

    assert_eq!(scan(&project), before);
    assert_eq!(project.snapshot().id, id_before);
}
