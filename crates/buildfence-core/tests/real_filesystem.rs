//! Phase 1 on the real filesystem: the assumptions the capture relies on (change times agree
//! with the clock; a symlinked directory is re-resolved when validating), and a stress test in
//! which snapshots taken while a writer thread rewrites the sources must each be a state that
//! existed on disk.
//!
//! The writer rewrites files `f00 .. f07` in that order, generation after generation, in bursts
//! separated by quiet gaps. Every 16-byte record of a file names its generation, so any state the
//! writer can leave on disk reads, in write order (files in order, records front to back), as
//! generations that never increase and span at most two consecutive values — even mid-write.
//! A torn read or a mix of files from different moments breaks that pattern.
//!
//! Two writers: atomic replacement (`rename`, as most editors save) and same-size in-place
//! overwrites (which change only timestamps, so they rely on the racy window). The milestone 1
//! capture (ingest each source in turn, no checks) runs alongside into a separate store as an
//! ablation, to show the hazard is really present.
//!
//! The run time per writer defaults to 1.5 s; set `BUILDFENCE_STRESS_SECS` to run longer.

mod common;

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use buildfence_core::snapshot::{create_snapshot, create_snapshot_with};
use buildfence_core::{
    CaptureOptions, FileStat, ObjectStore, OsFs, SnapshotError, SourceFile, SourceFs, SourcePath,
};
use common::Project;

const FILES: usize = 8;
const RECORD: usize = 16;
/// 96 000 bytes per file: more than one 64 KiB read buffer.
const RECORDS: usize = 6000;

#[derive(Clone, Copy, Debug)]
enum Writer {
    Rename,
    InPlace,
}

fn name(file: usize) -> String {
    format!("f{file:02}.txt")
}

fn content(file: usize, generation: u64) -> Vec<u8> {
    format!("{generation:012}:{file:02}\n")
        .repeat(RECORDS)
        .into_bytes()
}

/// The generation of every record of a file, or why it is not made of whole records of `file`.
fn record_generations(file: usize, bytes: &[u8]) -> Result<Vec<u64>, String> {
    if bytes.len() != RECORD * RECORDS {
        return Err(format!("{}: {} bytes", name(file), bytes.len()));
    }
    let suffix = format!(":{file:02}\n");
    bytes
        .chunks(RECORD)
        .map(|record| {
            std::str::from_utf8(record)
                .ok()
                .and_then(|r| r.strip_suffix(&suffix))
                .and_then(|g| g.parse().ok())
                .ok_or_else(|| format!("{}: malformed record {record:?}", name(file)))
        })
        .collect()
}

/// `Ok` if the contents are a state the writer could have left on disk at one instant.
fn check_point_in_time(contents: &[Vec<u8>]) -> Result<(), String> {
    let mut all = Vec::new();
    let mut summary = Vec::new();
    for (file, bytes) in contents.iter().enumerate() {
        let generations = record_generations(file, bytes)?;
        let (lo, hi) = (generations.iter().min(), generations.iter().max());
        summary.push(format!(
            "{}={:?}..{:?}",
            name(file),
            lo.unwrap(),
            hi.unwrap()
        ));
        all.extend(generations);
    }
    let ordered = all.windows(2).all(|w| w[0] >= w[1]);
    let spread = all.iter().max().unwrap() - all.iter().min().unwrap();
    if ordered && spread <= 1 {
        Ok(())
    } else {
        Err(format!("never on disk: {}", summary.join(" ")))
    }
}

fn write_generation(root: &Path, writer: Writer, file: usize, generation: u64) {
    let path = root.join(name(file));
    let bytes = content(file, generation);
    match writer {
        Writer::Rename => {
            let tmp = root.join(format!(".tmp-{}", name(file)));
            fs::write(&tmp, &bytes).unwrap();
            fs::rename(&tmp, &path).unwrap();
        }
        Writer::InPlace => {
            let mut f = fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.write_all(&bytes).unwrap();
        }
    }
}

/// Bursts of generations separated by quiet gaps; returns the last generation written.
fn writer_loop(root: &Path, writer: Writer, stop: &AtomicBool) -> u64 {
    let mut rng = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut generation = 0;
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..1 + next() % 40 {
            generation += 1;
            for file in 0..FILES {
                write_generation(root, writer, file, generation);
            }
        }
        thread::sleep(Duration::from_millis(60 + next() % 200));
    }
    generation
}

fn stress_duration() -> Duration {
    let secs = std::env::var("BUILDFENCE_STRESS_SECS")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1.5);
    Duration::from_secs_f64(secs)
}

#[derive(Debug, Default)]
struct Tally {
    snapshots: u32,
    retried: u32,
    unstable: u32,
    violations: Vec<String>,
    naive_reads: u32,
    naive_mixed: u32,
    generations: u64,
}

fn stress(writer: Writer) {
    let initial: Vec<(String, Vec<u8>)> = (0..FILES).map(|f| (name(f), content(f, 0))).collect();
    let files: Vec<(&str, &[u8])> = initial
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_slice()))
        .collect();
    let names: Vec<String> = initial.iter().map(|(n, _)| format!("{n:?}")).collect();
    let config = format!(
        "[project]\nname = \"stress\"\nsources = [{}]\n",
        names.join(", ")
    );
    let project = Project::new(&config, &files);
    let (config, root, store) = (project.config(), project.source_root(), project.store());
    let paths: Vec<PathBuf> = (0..FILES).map(|f| project.path(&name(f))).collect();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + stress_duration();

    let mut tally = thread::scope(|scope| {
        let writer = scope.spawn(|| writer_loop(project.root(), writer, &stop));
        let naive = scope.spawn(|| {
            let dir = tempfile::tempdir().unwrap();
            let naive_store = ObjectStore::init(dir.path()).unwrap();
            let (mut reads, mut mixed) = (0, 0);
            while !stop.load(Ordering::Relaxed) {
                let contents: Vec<Vec<u8>> = paths
                    .iter()
                    .map(|p| {
                        let digest = naive_store.ingest_file(p).unwrap().digest;
                        naive_store.read_object(&digest).unwrap()
                    })
                    .collect();
                reads += 1;
                if check_point_in_time(&contents).is_err() {
                    mixed += 1;
                }
            }
            (reads, mixed)
        });

        let mut tally = Tally::default();
        while Instant::now() < deadline {
            match create_snapshot(&config, &root, &store) {
                Ok(created) => {
                    tally.snapshots += 1;
                    if created.capture.rounds > 1 {
                        tally.retried += 1;
                    }
                    let contents: Vec<Vec<u8>> = created
                        .manifest
                        .sources()
                        .iter()
                        .map(|e| store.read_object(&e.digest).unwrap())
                        .collect();
                    if let Err(why) = check_point_in_time(&contents) {
                        tally.violations.push(why);
                    }
                }
                Err(SnapshotError::Unstable { .. }) => tally.unstable += 1,
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
        stop.store(true, Ordering::Relaxed);
        tally.generations = writer.join().unwrap();
        (tally.naive_reads, tally.naive_mixed) = naive.join().unwrap();
        tally
    });
    tally.violations.truncate(5);

    eprintln!("{writer:?}: {tally:?}");
    assert!(
        tally.violations.is_empty(),
        "{writer:?}: snapshots of states that never existed: {:#?}",
        tally.violations
    );
    assert!(tally.snapshots >= 1, "{writer:?}: no snapshot succeeded");
    assert!(
        tally.retried >= 1,
        "{writer:?}: no capture had to retry, so concurrency was not exercised"
    );
    assert!(
        tally.naive_mixed >= 1,
        "{writer:?}: the naive reader never saw an inconsistent state, so the test is too weak"
    );
}

#[test]
fn snapshots_under_atomic_replacement_are_point_in_time() {
    stress(Writer::Rename);
}

#[test]
fn snapshots_under_in_place_overwrites_are_point_in_time() {
    stress(Writer::InPlace);
}

#[test]
fn freshly_written_file_is_deferred_until_its_change_time_is_old_enough() {
    // Checks on the real filesystem that file change times and the wall clock agree, which the
    // racy check depends on. The window is generous so a loaded machine cannot make it flaky.
    let window = Duration::from_millis(300);
    let options = CaptureOptions {
        racy_window_fine: window,
        racy_window_coarse: window,
        ..CaptureOptions::default()
    };
    let project = Project::new("[project]\nname = \"fresh\"\nsources = [\"a.txt\"]\n", &[]);
    let (config, root, store) = (project.config(), project.source_root(), project.store());
    project.write("a.txt", b"just written");
    let written = Instant::now();
    let created = create_snapshot_with(&config, &root, &store, &OsFs, &options).unwrap();
    let capture = created.capture;
    assert_eq!((capture.racy, capture.rounds), (1, 2), "{capture:?}");
    assert!(
        capture.waited > Duration::ZERO && capture.waited <= window,
        "{capture:?}"
    );
    assert!(written.elapsed() >= window - Duration::from_millis(5));

    // Once old enough, the same file is captured at once.
    let again = create_snapshot_with(&config, &root, &store, &OsFs, &options).unwrap();
    assert_eq!(again.capture.rounds, 1);
    assert_eq!(again.id, created.id);
}

/// The real filesystem, with an action run right before the `nth` lstat of one path, so an exact
/// interleaving of capture and writer can be reproduced on real files.
struct HookFs<F> {
    path: PathBuf,
    nth: usize,
    seen: Cell<usize>,
    action: RefCell<Option<F>>,
}

static OS: OsFs = OsFs;

impl<F: FnOnce()> SourceFs for HookFs<F> {
    fn lstat(&self, path: &Path) -> io::Result<FileStat> {
        if path == self.path {
            self.seen.set(self.seen.get() + 1);
            if self.seen.get() == self.nth
                && let Some(action) = self.action.borrow_mut().take()
            {
                action();
            }
        }
        OS.lstat(path)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        OS.canonicalize(path)
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile + '_>> {
        OS.open(path)
    }

    fn now(&self) -> SystemTime {
        OS.now()
    }

    fn sleep(&self, duration: Duration) {
        OS.sleep(duration);
    }
}

#[cfg(unix)]
#[test]
fn retargeting_a_symlinked_directory_mid_capture_does_not_mix_trees() {
    // `src` is a symlink to `src-v1`; it is atomically switched to `src-v2` (as a deploy or a
    // checkout switcher might) after `src/a.c` was read and before `src/b.c` is. Validation must
    // check `src/a.c` through the symlink, not the `src-v1/a.c` that was read.
    let project = Project::new(
        "[project]\nname = \"switch\"\nsources = [\"src/a.c\", \"src/b.c\"]\n",
        &[
            ("src-v1/a.c", b"v1 a"),
            ("src-v1/b.c", b"v1 b"),
            ("src-v2/a.c", b"v2 a"),
            ("src-v2/b.c", b"v2 b"),
        ],
    );
    std::os::unix::fs::symlink("src-v1", project.path("src")).unwrap();
    let (config, root, store) = (project.config(), project.source_root(), project.store());
    let b = root.logical_path(&SourcePath::parse("src/b.c").unwrap());
    let switch = || {
        std::os::unix::fs::symlink("src-v2", project.path("src.new")).unwrap();
        fs::rename(project.path("src.new"), project.path("src")).unwrap();
    };
    // lstat of `src/b.c`: #1 is the up-front resolution, #2 its capture.
    let fs = HookFs {
        path: b,
        nth: 2,
        seen: Cell::new(0),
        action: RefCell::new(Some(switch)),
    };
    // The files were just written; without a racy window the first round reads them at once,
    // which is the interleaving under test.
    let options = CaptureOptions {
        racy_window_fine: Duration::ZERO,
        racy_window_coarse: Duration::ZERO,
        ..CaptureOptions::default()
    };
    let created = create_snapshot_with(&config, &root, &store, &fs, &options).unwrap();
    let contents: Vec<Vec<u8>> = created
        .manifest
        .sources()
        .iter()
        .map(|e| store.read_object(&e.digest).unwrap())
        .collect();
    assert_eq!(contents, [b"v2 a".to_vec(), b"v2 b".to_vec()]);
    assert!(created.capture.changed >= 1, "{:?}", created.capture);
    assert_eq!(fs.seen.get(), 4, "hook did not run where intended");
}

#[test]
fn oracle_rejects_torn_and_mixed_states() {
    let consistent =
        |g: &[u64]| -> Vec<Vec<u8>> { g.iter().enumerate().map(|(f, &g)| content(f, g)).collect() };
    assert!(check_point_in_time(&consistent(&[5, 5, 4, 4, 4, 4, 4, 4])).is_ok());
    assert!(check_point_in_time(&consistent(&[5; FILES])).is_ok());
    // A later file newer than an earlier one: never on disk with this writer.
    assert!(check_point_in_time(&consistent(&[4, 5, 4, 4, 4, 4, 4, 4])).is_err());
    assert!(check_point_in_time(&consistent(&[6, 5, 4, 4, 4, 4, 4, 4])).is_err());

    // Mid-write state (new front, old back) is real; the reverse is a torn read.
    let mut contents = consistent(&[5, 4, 4, 4, 4, 4, 4, 4]);
    let half = RECORD * RECORDS / 2;
    contents[1][..half].copy_from_slice(&content(1, 5)[..half]);
    assert!(check_point_in_time(&contents).is_ok());
    let mut torn = consistent(&[5, 5, 4, 4, 4, 4, 4, 4]);
    torn[1][..half].copy_from_slice(&content(1, 4)[..half]);
    assert!(check_point_in_time(&torn).is_err());
    let mut short = consistent(&[4; FILES]);
    short[3].truncate(100);
    assert!(check_point_in_time(&short).is_err());
}
