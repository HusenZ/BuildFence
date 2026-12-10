//! Point-in-time consistent capture of sources into the store.
//!
//! # Guarantee
//!
//! If [`capture_sources`] succeeds, there is an instant `t` during the capture at which every
//! captured source had exactly the content recorded for it. If no such capture can be obtained
//! within [`CaptureOptions::max_rounds`] attempts, it fails with
//! [`SnapshotError::Unstable`] instead of returning a mixed state.
//!
//! This is consistency with respect to what was on disk, not with respect to what the user
//! meant: a multi-file edit that is half saved is a real on-disk state and is a valid capture.
//!
//! # How
//!
//! For every source, in path order:
//!
//! 1. `lstat` the path (through any symlinked directories) and check it is a regular file inside
//!    the root.
//! 2. **Racy check.** If the file's change time (`ctime`) is within the *racy window* of the
//!    current time, defer the file (see below) and move on.
//! 3. Open it, `fstat` the open file, and require the result to equal step 1 — the path still
//!    names the same, unchanged file.
//! 4. Stream the contents into the store's staging area, `fstat` again, and require the status to
//!    be unchanged and the byte count to equal the size. Only then is the object published;
//!    otherwise the staged bytes are discarded and the file is retried.
//!
//! After every source has been read, a **validation pass** `lstat`s each path again and compares
//! it with the status recorded after reading. Any difference sends that file back for another
//! round; files that are still valid are kept. The capture succeeds when a validation pass finds
//! no change.
//!
//! **Why that is enough.** Each file `f` was unchanged from the moment it was read, `r_f`, until
//! its check in the final validation pass, `v_f`. All reads finish before the final validation
//! pass starts, so every interval `[r_f, v_f]` contains the instant between the last read and the
//! first validation. At that instant every file had its captured content.
//!
//! **Why the racy check.** "Unchanged status means unchanged file" needs every write to change
//! the status. The kernel sets `ctime` (which user programs cannot set) on every write, but only
//! to the precision of its timestamp clock. A same-size write in the same clock tick as the last
//! one leaves the status identical. That can only happen if the file was last changed in the
//! current tick, i.e. its `ctime` is about "now". Such a file is not read until its `ctime` is
//! older than the window; after that any write produces a newer, different `ctime`. The window
//! is [`CaptureOptions::racy_window_fine`] (default 50 ms) when the filesystem records
//! sub-second times and [`CaptureOptions::racy_window_coarse`] (default 2.1 s) when it does not
//! (FAT, HFS+). Freshly saved files therefore delay a snapshot by up to one window.
//!
//! # Assumptions (not detected if violated)
//!
//! * The kernel updates `ctime` for every modification. Writes through a shared memory mapping
//!   update it late (at page fault or `msync`), so a concurrent `mmap` writer is not detected.
//! * A single in-place `write` call that takes longer than the racy window can be observed half
//!   done (its `ctime` is set when it starts).
//! * File timestamps come from the same clock as [`SourceFs::now`]. This holds for local
//!   filesystems; network filesystems with server-side clocks are not supported. A clock stepped
//!   far backwards makes files look permanently racy, which fails safe as `Unstable`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::digest::Digest;
use crate::fs::{FileStat, FileTime, SourceFs};
use crate::manifest::SourceEntry;
use crate::path::SourcePath;
use crate::scanner::{ScanError, SourceRoot};
use crate::snapshot::SnapshotError;
use crate::store::{ObjectStore, StoreError};

/// Tuning for [`capture_sources`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOptions {
    /// Read-and-validate rounds before giving up with [`SnapshotError::Unstable`].
    pub max_rounds: u32,
    /// Racy window for filesystems with sub-second timestamps. Must be at least the timestamp
    /// clock's granularity (a few ms on Linux, finer on APFS).
    pub racy_window_fine: Duration,
    /// Racy window for filesystems that store whole (or even) seconds.
    pub racy_window_coarse: Duration,
    /// Delay before the second round; doubles each round up to `max_retry_delay`. A round that
    /// waits for a racy file waits at least until the file is no longer racy.
    pub retry_delay: Duration,
    /// Upper bound for the doubling retry delay.
    pub max_retry_delay: Duration,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_rounds: 10,
            racy_window_fine: Duration::from_millis(50),
            racy_window_coarse: Duration::from_millis(2100),
            retry_delay: Duration::from_millis(10),
            max_retry_delay: Duration::from_millis(200),
        }
    }
}

impl CaptureOptions {
    /// The racy window that applies to a file, judged by the precision of its change time.
    pub fn racy_window(&self, stat: &FileStat) -> Duration {
        if stat.ctime.has_subsecond_precision() {
            self.racy_window_fine
        } else {
            self.racy_window_coarse
        }
    }

    fn retry_delay(&self, round: u32) -> Duration {
        let factor = 1u32
            .checked_shl(round.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.retry_delay
            .saturating_mul(factor)
            .min(self.max_retry_delay)
    }
}

/// What happened during a capture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// Rounds used (1 if nothing changed and nothing was racy).
    pub rounds: u32,
    /// Reads discarded because the file changed during or after the read.
    pub changed: u32,
    /// Reads deferred because the file had changed too recently to be trusted.
    pub racy: u32,
    /// Retries caused by a source briefly missing or not a regular file.
    pub transient: u32,
    /// Total time spent waiting between rounds.
    pub waited: Duration,
}

/// The result of a successful capture.
#[derive(Debug, Clone)]
pub struct Capture {
    /// Captured sources, sorted by path.
    pub entries: Vec<SourceEntry>,
    /// Objects newly added to the store that the captured sources reference.
    pub new_objects: usize,
    /// What happened along the way.
    pub stats: CaptureStats,
}

struct Captured {
    entry: SourceEntry,
    stat: FileStat,
}

enum Attempt {
    Captured(Captured),
    Changed,
    Racy(Duration),
    Structural(ScanError),
}

/// Captures `paths` into `store` so that the result is point-in-time consistent; see the module
/// documentation.
pub fn capture_sources(
    fs: &dyn SourceFs,
    root: &SourceRoot,
    paths: &[SourcePath],
    store: &ObjectStore,
    options: &CaptureOptions,
) -> Result<Capture, SnapshotError> {
    Capturer {
        fs,
        root,
        store,
        options,
        newly_stored: BTreeSet::new(),
    }
    .run(paths)
}

struct Capturer<'a> {
    fs: &'a dyn SourceFs,
    root: &'a SourceRoot,
    store: &'a ObjectStore,
    options: &'a CaptureOptions,
    newly_stored: BTreeSet<Digest>,
}

impl Capturer<'_> {
    fn run(mut self, paths: &[SourcePath]) -> Result<Capture, SnapshotError> {
        let mut stats = CaptureStats::default();
        let mut captured: BTreeMap<SourcePath, Captured> = BTreeMap::new();
        let mut pending: BTreeSet<SourcePath> = paths.iter().cloned().collect();
        let mut structural: BTreeMap<SourcePath, ScanError> = BTreeMap::new();
        let max_rounds = self.options.max_rounds.max(1);

        for round in 1..=max_rounds {
            stats.rounds = round;
            structural.clear();
            let mut racy_wait = Duration::ZERO;
            let mut next = BTreeSet::new();

            for path in &pending {
                match self.capture_one(path)? {
                    Attempt::Captured(c) => {
                        captured.insert(path.clone(), c);
                    }
                    Attempt::Changed => {
                        stats.changed += 1;
                        next.insert(path.clone());
                    }
                    Attempt::Racy(wait) => {
                        stats.racy += 1;
                        racy_wait = racy_wait.max(wait);
                        next.insert(path.clone());
                    }
                    Attempt::Structural(error) => {
                        stats.transient += 1;
                        structural.insert(path.clone(), error);
                        next.insert(path.clone());
                    }
                }
            }

            // Validation pass: every read is finished; check that nothing changed since.
            let stale: Vec<SourcePath> = captured
                .iter()
                .filter(|(path, c)| {
                    self.fs.lstat(&self.root.logical_path(path)).ok() != Some(c.stat)
                })
                .map(|(path, _)| path.clone())
                .collect();
            for path in stale {
                captured.remove(&path);
                stats.changed += 1;
                next.insert(path);
            }

            if next.is_empty() {
                let entries: Vec<SourceEntry> = captured.into_values().map(|c| c.entry).collect();
                let referenced: BTreeSet<Digest> = entries.iter().map(|e| e.digest).collect();
                return Ok(Capture {
                    new_objects: referenced.intersection(&self.newly_stored).count(),
                    entries,
                    stats,
                });
            }
            pending = next;
            if round < max_rounds {
                let delay = racy_wait.max(self.options.retry_delay(round));
                stats.waited += delay;
                self.fs.sleep(delay);
            }
        }

        // Prefer a concrete structural problem (e.g. a file that was deleted and stayed deleted)
        // over the generic "kept changing".
        if let Some((_, error)) = structural.into_iter().next() {
            return Err(error.into());
        }
        Err(SnapshotError::Unstable {
            paths: pending.into_iter().collect(),
            rounds: stats.rounds,
        })
    }

    fn capture_one(&mut self, path: &SourcePath) -> Result<Attempt, SnapshotError> {
        let (location, seen) = match self.root.resolve_with(self.fs, path) {
            Ok(found) => found,
            Err(error) if error.is_structural() => return Ok(Attempt::Structural(error)),
            Err(error) => return Err(error.into()),
        };
        if let Some(wait) = self.racy_wait(&seen) {
            return Ok(Attempt::Racy(wait));
        }

        let io_error = |source| {
            SnapshotError::Scan(ScanError::Io {
                path: path.clone(),
                source,
            })
        };
        let mut file = match self.fs.open(&location) {
            Ok(file) => file,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(Attempt::Structural(ScanError::Missing(path.clone())));
            }
            Err(e) => return Err(io_error(e)),
        };
        let before = file.stat().map_err(io_error)?;
        if before != seen {
            // Replaced or modified between the lstat and the open.
            return Ok(Attempt::Changed);
        }
        let staged = self
            .store
            .stage(&mut file, &location)
            .map_err(|e| match e {
                StoreError::ReadSource { source, .. } => io_error(source),
                other => SnapshotError::Store(other),
            })?;
        let after = file.stat().map_err(io_error)?;
        if after != before || staged.size() != after.size {
            // Modified while being read: the staged bytes may be torn. Dropping discards them.
            return Ok(Attempt::Changed);
        }
        let outcome = self.store.commit(staged)?;
        if outcome.newly_stored {
            self.newly_stored.insert(outcome.digest);
        }
        Ok(Attempt::Captured(Captured {
            entry: SourceEntry {
                path: path.clone(),
                digest: outcome.digest,
                size: outcome.size,
            },
            stat: after,
        }))
    }

    /// `Some(wait)` if the file changed so recently that an identical status would not prove it
    /// unchanged; `wait` is how long until it can be trusted (capped at one window, so a clock
    /// that jumped backwards cannot cause an unbounded sleep).
    fn racy_wait(&self, stat: &FileStat) -> Option<Duration> {
        let window = self.options.racy_window(stat);
        let now = FileTime::from_system_time(self.fs.now()).as_nanos();
        let trusted_from = stat.ctime.as_nanos() + window.as_nanos() as i128;
        if trusted_from < now {
            return None;
        }
        let wait = u64::try_from(trusted_from - now + 1).unwrap_or(u64::MAX);
        Some(Duration::from_nanos(wait).min(window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn racy_window_depends_on_timestamp_precision() {
        let options = CaptureOptions::default();
        let mut stat = FileStat {
            kind: crate::fs::FileKind::File,
            dev: 1,
            ino: 1,
            size: 0,
            mtime: FileTime::new(100, 0),
            ctime: FileTime::new(100, 0),
            mode: 0,
        };
        assert_eq!(options.racy_window(&stat), options.racy_window_coarse);
        stat.ctime = FileTime::new(100, 1);
        assert_eq!(options.racy_window(&stat), options.racy_window_fine);
    }

    #[test]
    fn retry_delay_doubles_up_to_the_cap() {
        let options = CaptureOptions::default();
        let delays: Vec<u128> = (1..=8)
            .map(|r| options.retry_delay(r).as_millis())
            .collect();
        assert_eq!(delays, [10, 20, 40, 80, 160, 200, 200, 200]);
        assert_eq!(options.retry_delay(u32::MAX), options.max_retry_delay);
    }
}
