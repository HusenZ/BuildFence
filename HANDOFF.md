# BuildFence — Handoff

Date: 2026-12-10. Phase 0 (foundation, milestone 1) and phase 1 (consistent snapshots under
concurrent modification) are complete. Phase 0 is on `main` (also pushed to
`github.com/HusenZ/BuildFence`). Phase 1 is committed locally on the branch
`phase-1-consistent-snapshots` only: not merged, not pushed. Phase 2 has not been started and is
waiting for approval.

## What phase 1 added

| Piece | Where | Notes |
|---|---|---|
| Filesystem seam | `crates/buildfence-core/src/fs.rs` | `SourceFs` (`lstat`, `canonicalize`, `open` → `SourceFile` with `fstat`, `now`, `sleep`), `FileStat` (kind, dev, ino, size, mtime, ctime, mode), `OsFs` |
| Capture algorithm | `crates/buildfence-core/src/capture.rs` | `capture_sources`, `CaptureOptions` (10 rounds, racy window 50 ms / 2.1 s, backoff 10–200 ms), `CaptureStats`; module docs hold the correctness argument and the assumptions |
| Staged store writes | `crates/buildfence-core/src/store.rs` | `ObjectStore::stage(reader, origin)` → `StagedObject`; `commit(staged)` publishes; dropping discards. `ingest_file` is now stage + commit |
| Scanner seam | `crates/buildfence-core/src/scanner.rs` | `SourceRoot::new_with`, `resolve_with` (returns location and `lstat`), `resolve_all_with`, `logical_path`, `ScanError::is_structural` |
| Snapshot creation | `crates/buildfence-core/src/snapshot.rs` | `create_snapshot` → `create_snapshot_with(config, root, store, fs, options)`; `SnapshotError::Unstable { paths, rounds }`; `CreatedSnapshot::capture` |
| CLI | `crates/buildfence-cli/src/main.rs` | Exit code 4 for `Unstable`; capture line in `snapshot create` output and a `capture` object in `--json` |
| Tests | `crates/buildfence-core/tests/concurrent_modification.rs`, `tests/real_filesystem.rs`, `tests/common/memfs.rs`, `crates/buildfence-cli/tests/cli.rs` | See below |
| Docs | `README.md`, `PLAN.md` ("As built" in phase 1), this file | |

## Verified results (actually run)

Toolchain: rustc 1.100.1, macOS arm64, APFS. Rust is Homebrew's keg-only `rustup`, so shells need
`export PATH="/opt/homebrew/opt/rustup/bin:$PATH"`.

| Check | Result |
|---|---|
| `cargo test --workspace` | **123 passed, 0 failed**: core unit 55; core integration 56 (concurrent_modification 14, fingerprints 7, real_filesystem 5, snapshot_determinism 8, source_validation 11, store_integrity 11); CLI 12. All 96 phase 0 tests pass; none was changed (one CLI test gained extra assertions) |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `cargo fmt --all -- --check` | clean |
| `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | clean |
| Scripted interleavings (in-memory filesystem, virtual clock, oracle over the write history) | 13 scenarios pass, including torn reads (torn bytes never reach the store) and same-tick same-size rewrites |
| Randomized interleavings, 500 seeded cases | 324 cases had writes during the capture; **500 consistent**, 0 unstable. Ablations on the same cases: a naive sequential read was inconsistent in 54; the capture with the racy window disabled was inconsistent in 9 |
| Real-filesystem stress, default 1.5 s per writer, 5 repeated runs | 0 inconsistent snapshots in every run (18–43 snapshots per writer per run); the milestone 1 algorithm, run alongside, captured never-existing states in 6–9 (in-place writer) and 16–19 (rename writer) of about 65 captures per run |
| Real-filesystem stress, `BUILDFENCE_STRESS_SECS=10` | 433 snapshots, **0 inconsistent**; milestone 1 algorithm inconsistent in 174 of 872 captures |
| Racy window on the real filesystem | A just-written file is deferred and read after its change time ages past the window (`freshly_written_file_is_deferred_until_its_change_time_is_old_enough`) |
| Mutation check, phase 1 | 12 deliberate bugs, **all 12 caught**: no validation pass; no racy check; fine window for coarse timestamps; racy window not applied; no `lstat`/`fstat` identity check; no post-read check; post-read check on size only; validating the location read instead of the logical path; structural errors reported as `Unstable`; stat ignoring the inode; symlinks allowed; root escape allowed |
| Mutation check, phase 0 (re-run on the refactored code) | 8 of 8 caught (the unsorted-manifest mutation by the manifest unit tests) |
| CLI by hand | Unchanged tree: `capture: consistent after 1 round`; a shell loop rewriting `src/main.c` every millisecond: `error: sources kept changing during capture (10 attempts): src/main.c; ...`, exit code 4, no manifest recorded |

No defect in the capture code was found by these tests. Three weaknesses were found and fixed in
the *tests* while building them:
1. The random generator first used versions that differed only in their last bytes, so a split
   read always produced a valid version. The ablation showed this (0 inconsistent captures without
   the racy window). Version tags are now spread through each file.
2. A bare `fs::read` ablation was too fast to be overtaken by the writer, so it never mixed. The
   stress ablation now runs the actual milestone 1 algorithm.
3. One mutation (re-resolving the path at validation time) turned out to be equivalent to the
   original. The meaningful alternative (validating the location that was read) was not covered by
   any test, so `retargeting_a_symlinked_directory_mid_capture_does_not_mix_trees` was added.

## Known limitations

1. **Point in time is not intent.** A half-saved multi-file edit is a real state and a valid
   snapshot.
2. **Capture assumptions** (documented in `capture.rs`): `mmap` writers, single `write` calls longer
   than the racy window, network filesystems and large clock steps are outside the guarantee.
   Linux is untested; its timestamp granularity (a few ms) is within the 50 ms window, but this has
   not been measured there.
3. `buildfence scan` and `scanner::scan_sources` have no consistency checks.
4. No crash durability (no `fsync`). Damage after a power loss is detected, not prevented.
5. `snapshot create` trusts existing objects without re-reading them (corruption stays detectable
   by `verify`, but is not repaired).
6. No garbage collection: `.buildfence/tmp/` leftovers from crashed processes, and unreferenced
   objects from reads later found stale.
7. A source replaced by a FIFO between the check and the open blocks `snapshot create`.
8. The config file is read once, before the capture, and is not part of the consistent capture.
   It defines the source list and targets, so phase 2 should capture it (see below).
9. Case-insensitive and Unicode-normalization aliases of one file are treated as different paths.

## Where the next stage continues: phase 2 — build actions from snapshots

Design and acceptance tests: [PLAN.md, phase 2](PLAN.md#phase-2--build-actions-and-sequential-execution-from-snapshots).
Concrete starting points:

1. **Decide the format question first** (below). Then extend `RawTarget` in `config.rs` and
   `TargetSpec` in `spec.rs` with `command` (argv list), `outputs` (paths relative to the target's
   work directory, validated with `SourcePath`) and `env` (allowlist).
2. **Action key.** New `action.rs`: a canonical action record (command, env, the target's input
   source digests from the manifest, dependency targets' output digests), serialized like the
   manifest (fixed key order, canonical JSON); key = SHA-256 of those bytes. Golden test with
   Python, as for the manifest.
3. **Materialize.** New `materialize.rs`: write a target's inputs from the store
   (`ObjectStore::read_object` verifies every byte) into a fresh private directory, never touching
   the working tree. Dependency outputs go in the same way.
4. **Execute and collect.** Run the command with `std::process::Command` (cleared environment plus
   allowlist, work directory as cwd). Collect each declared output with `ObjectStore::stage` and
   `commit`, from the private directory after the process exits. A missing or undeclared output
   fails the target.
5. **Build record.** `builds/<sha256>.json` in the store (`buildfence.build.v1`): snapshot id, and
   per target the action key, output digests and exit status. Same canonical-encoding rules as
   manifests.
6. **CLI.** `buildfence build [--snapshot ID]`. Without `--snapshot` it creates one first, so a
   build always runs against a consistent capture (exit code 4 if sources keep changing).
7. **Tests.** Editing the working tree during a build changes nothing (run a command that sleeps
   while a test thread edits sources); identical snapshot and definitions give identical action
   keys; a failing command records no outputs.

## Decisions needed before phase 2

1. **Where target definitions live.** Commands and outputs in the snapshot manifest (format
   `buildfence.snapshot.v2`: a snapshot then pins sources *and* build definitions), or in the
   build record only. The recommendation is the manifest, and also recording the config file's
   digest, which closes limitation 8.
2. **Executable bit** (PLAN open question 2). It matters once build scripts are materialized from
   the store. Recording it also changes the manifest format, so it is cheapest to decide together
   with decision 1.
3. **Platforms** (open question 4): phase 1 is tested on macOS only.

## How to resume

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
```

```bash
git switch phase-1-consistent-snapshots
```

```bash
cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings
```

```bash
BUILDFENCE_STRESS_SECS=10 cargo test -p buildfence-core --test real_filesystem -- --nocapture
```
