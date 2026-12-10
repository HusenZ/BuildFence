//! Phase 1 requirement: a snapshot is point-in-time consistent even while sources change, or
//! creation fails with `Unstable`.
//!
//! These tests run the real capture code against `MemFs` (see `common/memfs.rs`): a virtual
//! clock, scripted writes at exact points between capture operations, and an oracle that checks
//! whether the captured contents all existed at one instant. Where useful, the same interleaving
//! is also run through a naive sequential read (what milestone 1 did) to show the hazard is real.
//!
//! Operation counts used in hooks, for one file in a settled tree:
//! `Lstat` #1 is the up-front resolution, #2 the round-1 capture, #3 the round-1 validation;
//! `Open`, `Fstat` (#1 before reading, #2 after) and `Read` (4-byte chunks) follow #2.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use buildfence_core::snapshot::create_snapshot_with;
use buildfence_core::{
    CaptureOptions, CaptureStats, CreatedSnapshot, Digest, ObjectStore, ProjectConfig, ScanError,
    SnapshotError, SourceRoot,
};
use common::memfs::{ALL_HOOKABLE, MemFs, Op, naive_capture};
use tempfile::TempDir;

const FINE: Duration = Duration::from_micros(1);
const COARSE: Duration = Duration::from_secs(1);
const SETTLED: Duration = Duration::from_secs(10);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

struct Scenario {
    fs: MemFs,
    config: ProjectConfig,
    root: SourceRoot,
    store: ObjectStore,
    paths: Vec<PathBuf>,
    _dir: TempDir,
}

/// Files under `/proj`, written at the start of virtual time, then the clock advanced by
/// `settle` (so they are "old" when `settle` is long).
fn scenario(granularity: Duration, files: &[(&str, &[u8])], settle: Duration) -> Scenario {
    let fs = MemFs::new(granularity);
    fs.with(|s| {
        for (name, content) in files {
            s.write(&format!("/proj/{name}"), content);
        }
        s.advance(settle);
    });
    let names: Vec<String> = files.iter().map(|(n, _)| format!("{n:?}")).collect();
    let config = ProjectConfig::from_toml_str(&format!(
        "[project]\nname = \"mem\"\nsources = [{}]\n",
        names.join(", ")
    ))
    .unwrap();
    let root = SourceRoot::new_with(&fs, Path::new("/proj")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::init(dir.path()).unwrap();
    let paths = files
        .iter()
        .map(|(n, _)| Path::new("/proj").join(n))
        .collect();
    Scenario {
        fs,
        config,
        root,
        store,
        paths,
        _dir: dir,
    }
}

fn captured(created: &CreatedSnapshot) -> BTreeMap<PathBuf, Digest> {
    created
        .manifest
        .sources()
        .iter()
        .map(|e| (e.path.to_native(Path::new("/proj")), e.digest))
        .collect()
}

impl Scenario {
    fn capture(
        &self,
        options: &CaptureOptions,
    ) -> (Result<CreatedSnapshot, SnapshotError>, Duration, Duration) {
        let from = self.fs.virtual_now();
        let result = create_snapshot_with(&self.config, &self.root, &self.store, &self.fs, options);
        (result, from, self.fs.virtual_now())
    }

    /// Captures with default options and asserts the result passes the oracle.
    fn consistent_snapshot(&self) -> CreatedSnapshot {
        let (result, from, to) = self.capture(&CaptureOptions::default());
        let created = result.expect("capture should succeed");
        assert!(
            self.fs
                .consistent_instant(&captured(&created), from, to)
                .is_some(),
            "captured state never existed at a single instant: {:?}",
            created.manifest.sources()
        );
        created
    }

    fn content_of(&self, created: &CreatedSnapshot, name: &str) -> Vec<u8> {
        let entry = created
            .manifest
            .sources()
            .iter()
            .find(|e| e.path.as_str() == name)
            .unwrap();
        self.store.read_object(&entry.digest).unwrap()
    }

    fn naive_is_consistent(&self) -> bool {
        let from = self.fs.virtual_now();
        let state = naive_capture(&self.fs, &self.paths);
        let to = self.fs.virtual_now();
        self.fs.consistent_instant(&state, from, to).is_some()
    }
}

#[test]
fn quiet_tree_is_captured_in_one_round() {
    let sc = scenario(FINE, &[("a.c", b"aaaa1111"), ("b.c", b"bbbb2222")], SETTLED);
    let created = sc.consistent_snapshot();
    assert_eq!(
        created.capture,
        CaptureStats {
            rounds: 1,
            ..CaptureStats::default()
        }
    );
    assert!(sc.fs.sleeps().is_empty());
    assert_eq!(sc.content_of(&created, "a.c"), b"aaaa1111");
}

#[test]
fn write_during_a_read_is_retried_and_torn_bytes_are_never_stored() {
    let build = || {
        let sc = scenario(FINE, &[("a.c", b"aaaaaaaa")], SETTLED);
        // Reads come in 4-byte chunks: rewrite the file between the first and second chunk.
        sc.fs.hook(Op::Read, "/proj/a.c", 2, |s| {
            s.write("/proj/a.c", b"AAAAAAAA")
        });
        sc
    };
    assert!(!build().naive_is_consistent(), "naive read must be torn");

    let sc = build();
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"AAAAAAAA");
    assert!(created.capture.changed >= 1 && created.capture.rounds >= 2);
    assert!(
        !sc.store.contains(&Digest::of_bytes(b"aaaaAAAA")),
        "torn content must not be published"
    );
}

#[test]
fn change_to_an_already_read_file_is_caught_by_validation() {
    // Both files change together, after `a.c` was read and before `b.c` is: reading `b.c` sees
    // nothing wrong, so only the validation pass can notice that `a.c` is stale.
    let files: &[(&str, &[u8])] = &[("a.c", b"a-v1"), ("b.c", b"b-v1")];
    let both = |s: &mut common::memfs::MemState| {
        s.write("/proj/a.c", b"a-v2");
        s.write("/proj/b.c", b"b-v2");
    };

    let naive = scenario(FINE, files, SETTLED);
    naive.fs.hook(Op::Open, "/proj/b.c", 1, both);
    assert!(
        !naive.naive_is_consistent(),
        "naive capture must mix versions"
    );

    let sc = scenario(FINE, files, SETTLED);
    sc.fs.hook(Op::Lstat, "/proj/b.c", 2, both);
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"a-v2");
    assert_eq!(sc.content_of(&created, "b.c"), b"b-v2");
    assert!(created.capture.changed >= 1);
}

#[test]
fn write_between_read_and_validation_is_detected() {
    let sc = scenario(FINE, &[("a.c", b"a-v1"), ("b.c", b"b-v1")], SETTLED);
    sc.fs
        .hook(Op::Lstat, "/proj/a.c", 3, |s| s.write("/proj/a.c", b"a-v2"));
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"a-v2");
    assert!(created.capture.rounds >= 2);
}

#[test]
fn replacement_by_rename_is_detected_even_with_identical_content() {
    let sc = scenario(FINE, &[("a.c", b"same"), ("b.c", b"b")], SETTLED);
    sc.fs.hook(Op::Lstat, "/proj/a.c", 3, |s| {
        s.replace("/proj/a.c", b"same")
    });
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"same");
    assert!(
        created.capture.changed >= 1,
        "a new inode must count as a change"
    );
}

#[test]
fn file_replaced_between_lstat_and_open_is_detected() {
    let sc = scenario(FINE, &[("a.c", b"a-v1")], SETTLED);
    sc.fs.hook(Op::Open, "/proj/a.c", 1, |s| {
        s.replace("/proj/a.c", b"a-v2")
    });
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"a-v2");
    assert!(created.capture.changed >= 1);
}

#[test]
fn same_size_rewrite_within_one_timestamp_tick_needs_the_racy_window() {
    // Coarse (1 s) timestamps, file written 300 ms ago: still in the current tick. A same-size
    // rewrite in this tick leaves size, mtime and ctime unchanged — invisible to stat.
    let build = || {
        let sc = scenario(COARSE, &[("a.c", b"old-old-")], ms(300));
        sc.fs.hook(Op::Read, "/proj/a.c", 2, |s| {
            s.write("/proj/a.c", b"new-new-")
        });
        sc
    };

    // Default options: the file is not read until its timestamp can be trusted.
    let sc = build();
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"new-new-");
    assert!(created.capture.racy >= 1);
    assert!(created.capture.waited >= ms(1600), "{:?}", created.capture);

    // Without a racy window the same interleaving is accepted with torn content. This is why
    // the window exists, and that it must cover the timestamp granularity.
    let sc = build();
    let no_window = CaptureOptions {
        racy_window_fine: Duration::ZERO,
        racy_window_coarse: Duration::ZERO,
        ..CaptureOptions::default()
    };
    let (result, from, to) = sc.capture(&no_window);
    let created = result.unwrap();
    assert_eq!(sc.content_of(&created, "a.c"), b"old-new-");
    assert!(
        sc.fs
            .consistent_instant(&captured(&created), from, to)
            .is_none()
    );
}

#[test]
fn freshly_saved_file_waits_one_fine_window() {
    let sc = scenario(FINE, &[("a.c", b"just saved")], Duration::ZERO);
    let created = sc.consistent_snapshot();
    assert_eq!(created.capture.racy, 1);
    assert_eq!(created.capture.rounds, 2);
    let waited = created.capture.waited;
    assert!(waited > ms(49) && waited <= ms(50), "{waited:?}");
}

#[test]
fn coarse_timestamps_use_the_coarse_window() {
    let sc = scenario(COARSE, &[("a.c", b"just saved")], Duration::ZERO);
    let created = sc.consistent_snapshot();
    assert_eq!(created.capture.racy, 1);
    // Written at x.123 s, stored as x.000 s; trusted from x + 2.1 s.
    let waited = created.capture.waited;
    assert!(waited > ms(1900) && waited <= ms(2100), "{waited:?}");
}

#[test]
fn file_that_never_stops_changing_makes_the_snapshot_unstable() {
    let sc = scenario(FINE, &[("a.c", b"v0"), ("b.c", b"stable")], SETTLED);
    let mut n = 0u32;
    sc.fs.hook_every(Op::Lstat, "/proj/a.c", move |s| {
        n += 1;
        s.write("/proj/a.c", format!("v{n}").as_bytes());
    });
    let (result, _, _) = sc.capture(&CaptureOptions::default());
    match result {
        Err(SnapshotError::Unstable { paths, rounds }) => {
            assert_eq!(rounds, 10);
            let names: Vec<&str> = paths.iter().map(|p| p.as_str()).collect();
            assert_eq!(names, ["a.c"]);
        }
        other => panic!("expected Unstable, got {other:?}"),
    }
    assert!(sc.store.list_snapshots().unwrap().is_empty(), "no manifest");
    assert_eq!(sc.fs.sleeps().len(), 9, "no wait after the last round");
}

#[test]
fn file_deleted_during_capture_is_reported_missing() {
    let sc = scenario(FINE, &[("a.c", b"a"), ("b.c", b"b")], SETTLED);
    sc.fs
        .hook(Op::Lstat, "/proj/a.c", 2, |s| s.remove("/proj/a.c"));
    match sc.capture(&CaptureOptions::default()).0 {
        Err(SnapshotError::Scan(ScanError::Missing(path))) => assert_eq!(path.as_str(), "a.c"),
        other => panic!("expected Missing, got {other:?}"),
    }
}

#[test]
fn briefly_missing_file_is_retried() {
    // An editor that saves by deleting and recreating.
    let sc = scenario(FINE, &[("a.c", b"before")], SETTLED);
    sc.fs
        .hook(Op::Lstat, "/proj/a.c", 2, |s| s.remove("/proj/a.c"));
    sc.fs
        .hook(Op::Sleep, "", 1, |s| s.write("/proj/a.c", b"after!"));
    let created = sc.consistent_snapshot();
    assert_eq!(sc.content_of(&created, "a.c"), b"after!");
    assert!(created.capture.transient >= 1);
}

#[test]
fn symlink_swapped_in_after_the_check_is_never_followed() {
    let sc = scenario(FINE, &[("a.c", b"a")], SETTLED);
    sc.fs.with(|s| s.write("/outside/secret", b"top secret"));
    sc.fs.hook(Op::Open, "/proj/a.c", 1, |s| {
        s.symlink("/proj/a.c", "/outside/secret");
    });
    match sc.capture(&CaptureOptions::default()).0 {
        Err(SnapshotError::Scan(ScanError::Symlink(path))) => assert_eq!(path.as_str(), "a.c"),
        other => panic!("expected Symlink, got {other:?}"),
    }
    assert!(!sc.store.contains(&Digest::of_bytes(b"top secret")));
}

/// Small deterministic PRNG so randomized tests need no extra dependency.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A random project and a random set of scripted writes, reproducible from `seed`.
fn random_case(seed: u64) -> Scenario {
    let mut rng = XorShift(seed | 1);
    let count = 2 + rng.below(4);
    let granularity = [FINE, ms(4), COARSE][rng.below(3)];
    let settle = [Duration::ZERO, ms(3), ms(60), Duration::from_secs(3)][rng.below(4)];
    // The version tag is spread through the content (tags are all 2 characters, so versions
    // of one file have the same size), so a read split by a write yields bytes that never
    // existed on disk — rather than a valid old or new version.
    let content = |file: usize, tag: &str, extra: usize| {
        format!("{tag}:f{file}:{tag}:{tag}{}", "+".repeat(extra)).into_bytes()
    };
    let files: Vec<(String, Vec<u8>)> = (0..count)
        .map(|i| (format!("f{i}.c"), content(i, "v0", 0)))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_slice()))
        .collect();
    let sc = scenario(granularity, &refs, settle);

    for hook in 0..1 + rng.below(4) {
        let op = ALL_HOOKABLE[rng.below(ALL_HOOKABLE.len())];
        let file = rng.below(count);
        let path = if op == Op::Sleep {
            String::new()
        } else {
            format!("/proj/f{file}.c")
        };
        let target = format!("/proj/f{file}.c");
        let nth = 1 + rng.below(6);
        let kind = rng.below(5);
        let pause = ms(rng.below(80) as u64);
        let tag = format!("h{hook}");
        let new_same_size = content(file, &tag, 0);
        let new_longer = content(file, &tag, 1 + rng.below(3));
        let original = content(file, "v0", 0);
        sc.fs.hook(op, &path, nth, move |s| match kind {
            0 => s.write(&target, &new_same_size),
            1 => s.write(&target, &new_longer),
            2 => {
                let current = s.content(&target).unwrap_or(original.clone());
                s.replace(&target, &current);
            }
            3 => s.replace(&target, &new_same_size),
            _ => {
                s.advance(pause);
                s.write(&target, &new_same_size);
            }
        });
    }
    sc
}

#[test]
fn random_interleavings_never_produce_a_mixed_snapshot() {
    const CASES: u64 = 500;
    let (mut ok, mut retried, mut unstable, mut concurrent) = (0, 0, 0, 0);
    let (mut naive_mixed, mut no_window_mixed) = (0, 0);
    let no_window = CaptureOptions {
        racy_window_fine: Duration::ZERO,
        racy_window_coarse: Duration::ZERO,
        ..CaptureOptions::default()
    };
    for case in 0..CASES {
        let seed = 0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(case + 1);

        let sc = random_case(seed);
        let (result, from, to) = sc.capture(&CaptureOptions::default());
        if sc.fs.mutations_between(from, to) > 0 {
            concurrent += 1;
        }
        match result {
            Ok(created) => {
                assert!(
                    sc.fs
                        .consistent_instant(&captured(&created), from, to)
                        .is_some(),
                    "seed {seed:#x}: inconsistent snapshot {:?}",
                    created.manifest.sources()
                );
                ok += 1;
                if created.capture.rounds > 1 {
                    retried += 1;
                }
            }
            Err(SnapshotError::Unstable { .. }) => unstable += 1,
            Err(other) => panic!("seed {seed:#x}: unexpected error {other}"),
        }

        // Ablations on the same interleaving, to show the generated cases are hazardous.
        if !random_case(seed).naive_is_consistent() {
            naive_mixed += 1;
        }
        let sc = random_case(seed);
        let (result, from, to) = sc.capture(&no_window);
        if let Ok(created) = result
            && sc
                .fs
                .consistent_instant(&captured(&created), from, to)
                .is_none()
        {
            no_window_mixed += 1;
        }
    }
    eprintln!(
        "{CASES} cases, {concurrent} with sources modified during the capture: {ok} consistent \
         ({retried} needed retries), {unstable} unstable. Ablations on the same cases: naive \
         sequential read inconsistent in {naive_mixed}, capture without racy window \
         inconsistent in {no_window_mixed}"
    );
    // The generator must actually produce hazards, or this test proves nothing.
    assert!(
        concurrent >= CASES / 2,
        "only {concurrent} cases had concurrent writes"
    );
    assert!(naive_mixed >= 1, "no case breaks a naive read");
    assert!(no_window_mixed >= 1, "no case needs the racy window");
    assert!(retried >= CASES / 10, "only {retried} retried captures");
    assert!(ok >= CASES / 2, "only {ok} successful captures");
}
