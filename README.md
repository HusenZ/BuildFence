# BuildFence

BuildFence is an incremental build engine written in Rust, built around one problem:
**a build must never combine outputs produced from inconsistent source versions**, even when
source files change while the build is running.

Phases 0 and 1 of the [plan](PLAN.md) are complete. BuildFence captures a project's declared
sources into a content-addressed store and records a deterministic snapshot manifest. **Every
snapshot is a state that existed on disk at one instant, even while files are being edited.** If
sources keep changing, `snapshot create` fails with exit code 4 instead of recording a mix. It also
validates the target dependency graph and detects corruption in stored data. It does not build
anything yet.

> [!NOTE]
> "Consistent" means *what was on disk at one instant*, not *what you meant*. If you are half-way
> through saving a multi-file change, that half-saved state really existed and is a valid
> snapshot. Detection relies on file change times (`ctime`). Writers that modify files through
> shared memory maps, a single write that takes longer than the 50 ms racy window, network
> filesystems and large clock steps are outside the guarantee. See
> [How a snapshot stays consistent](#how-a-snapshot-stays-consistent) and
> [Not guaranteed yet](#not-guaranteed-yet).

## What works today

| Component | Module | What it does |
|---|---|---|
| Config loader | [`config.rs`](crates/buildfence-core/src/config.rs) | Loads `buildfence.toml`: explicit source list and build targets; rejects unknown fields, invalid paths and names, undeclared sources, unknown deps, cycles |
| Source paths | [`path.rs`](crates/buildfence-core/src/path.rs) | One canonical spelling per file: relative, `/`-separated, no `.`/`..`/empty components, no backslashes or control characters, `.buildfence/` reserved |
| Source scanner | [`scanner.rs`](crates/buildfence-core/src/scanner.rs) | Resolves sources (must be regular files, not symlinks, inside the root even through symlinked directories) and computes streaming SHA-256 fingerprints |
| Filesystem seam | [`fs.rs`](crates/buildfence-core/src/fs.rs) | `SourceFs` trait (`lstat`, `canonicalize`, `open` + `fstat`, clock, sleep) and the real `OsFs`; tests substitute an in-memory filesystem to script exact interleavings |
| Consistent capture | [`capture.rs`](crates/buildfence-core/src/capture.rs) | Point-in-time capture: `fstat` before and after each read, a validation pass over all files, deferral of files changed too recently to trust their timestamps, bounded retries |
| Content-addressed store | [`store.rs`](crates/buildfence-core/src/store.rs) | Stores contents by SHA-256; single-pass hash-and-copy into staging, published only after the capture checks pass; atomic no-clobber publication; read-only objects; every read re-verifies |
| Snapshot manifest | [`manifest.rs`](crates/buildfence-core/src/manifest.rs) | Canonical JSON of project, sources (path, digest, size) and targets; snapshot id = SHA-256 of the manifest bytes; only canonical bytes decode |
| Dependency graph | [`graph.rs`](crates/buildfence-core/src/graph.rs) | Validates targets, detects cycles (reported canonically, e.g. `a -> b -> a`), deterministic topological order, dependents; iterative, no recursion limits |
| Snapshots | [`snapshot.rs`](crates/buildfence-core/src/snapshot.rs) | Create, load, verify, diff; full-store verification |
| CLI | [`main.rs`](crates/buildfence-cli/src/main.rs) | `buildfence check / scan / snapshot … / graph show / store verify` |

## Requirements

- Rust stable. Developed and tested with **rustc 1.100.1 on macOS (arm64, APFS)**. Linux is
  expected to work but has not been tested; Windows is not a target yet.
- No network services, containers or cloud resources. Everything runs locally.

If Rust was installed with Homebrew's `rustup` formula (as on the development machine), its
binaries are keg-only. Put them on your `PATH` first:

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
```

## Quick start

```bash
cargo build --release
```

```bash
./target/release/buildfence -C examples/hello check
```

```bash
./target/release/buildfence -C examples/hello snapshot create
```

```bash
./target/release/buildfence -C examples/hello graph show
```

Running `snapshot create` twice prints the same snapshot id and stores nothing new. Editing a
source and snapshotting again produces a new id, and `snapshot diff <old> <new>` shows exactly
which files changed. The store lives in `examples/hello/.buildfence/` (git-ignored).

`scan` prints `sha256sum`-format lines, so fingerprints can be checked with an unrelated tool:

```bash
cd examples/hello && ../../target/release/buildfence scan | shasum -a 256 -c
```

## Configuration

`buildfence.toml` in the project root:

```toml
[project]
name = "hello"
sources = ["include/greet.h", "src/greet.c", "src/main.c", "README.txt"]

[[target]]
name = "greet"
sources = ["src/greet.c", "include/greet.h"]

[[target]]
name = "app"
sources = ["src/main.c", "include/greet.h"]
deps = ["greet"]
```

- `project.sources` lists every input file explicitly. There are no globs, so the input set is
  exact and a missing file is always an error.
- Each target lists the declared sources it reads and the targets it depends on. Targets have no
  commands yet; the graph is recorded and validated only (execution starts in phase 2).
- Names (project and targets) match `[A-Za-z0-9_][A-Za-z0-9_.-]*`, up to 128 bytes.
- Order never matters: sources, targets, a target's sources and deps can be listed in any order
  and produce the same snapshot.

## CLI

Global options: `-C, --project-dir DIR` (default `.`), `--config FILE` (default
`DIR/buildfence.toml`), `--store STORE` (default `DIR/.buildfence`).

| Command | Purpose |
|---|---|
| `buildfence check` | Validate the config and check every declared source exists |
| `buildfence scan [--json]` | SHA-256 of every source (`sha256sum` format), without storing and without consistency checks |
| `buildfence snapshot create [--json]` | Capture all sources consistently, store them and record a manifest; prints the snapshot id and how the capture went (rounds, re-reads, waits) |
| `buildfence snapshot list [--json]` | List stored snapshots |
| `buildfence snapshot show ID [--json]` | Show a manifest; `--json` prints the exact stored bytes |
| `buildfence snapshot verify ID` | Re-hash every object the snapshot references |
| `buildfence snapshot diff FROM TO` | Added / removed / modified sources between two snapshots |
| `buildfence graph show [--snapshot ID] [--json]` | Targets in build order with deps and dependents, from the config or from a snapshot |
| `buildfence store verify` | Re-hash every object, check every manifest and every reference |

`ID` is a full snapshot id or a unique prefix of at least 4 hex characters.

Exit codes: `0` success, `1` error (invalid config, missing source, I/O failure, unknown
snapshot), `2` usage error, `3` integrity failure (stored data missing or not matching its hash),
`4` sources kept changing during `snapshot create` (nothing was recorded; retrying later can
succeed).

## On-disk formats

Store layout (`.buildfence/`):

```text
STORE_FORMAT                  "buildfence-store-v1"
objects/ab/abcdef…            source contents, file name = SHA-256 of the contents
snapshots/<sha256>.json       canonical manifests, file name = SHA-256 of the manifest bytes
tmp/                          staging for in-progress writes
```

Manifest (`buildfence.snapshot.v1`), pretty-printed JSON, fixed key order, sources sorted by path,
targets sorted by name, trailing newline. It contains no timestamps, absolute paths, user or host
data:

```json
{
  "format": "buildfence.snapshot.v1",
  "digest_algorithm": "sha256",
  "project": "hello",
  "sources": [
    { "path": "README.txt", "digest": "0ccb7562…", "size": 79 }
  ],
  "targets": [
    { "name": "app", "sources": ["include/greet.h", "src/main.c"], "deps": ["greet"] }
  ]
}
```

(Shown compacted here; the stored form puts each field on its own line.)

## How a snapshot stays consistent

1. Each source is `lstat`ed. If its change time (`ctime`) is within the *racy window* of now (50 ms,
   or 2.1 s on filesystems with whole-second timestamps), the file is deferred: a same-size rewrite
   in the same timestamp tick would leave its status unchanged, so the status cannot be trusted
   yet. `ctime` is used rather than `mtime` because programs can set `mtime` but not `ctime`.
2. The file is opened and `fstat`ed; the result must equal the `lstat` (same inode, size, times,
   mode), so the path still names the file that was checked. Its contents are hashed into a
   staging file, then it is `fstat`ed again. Only if nothing changed is the object published;
   otherwise the staged bytes, possibly torn, are discarded and the file is retried.
3. After all files are read, a validation pass `lstat`s every path again (through symlinked
   directories). Each file was unchanged from its read to its validation, and every read precedes
   every validation, so there is an instant at which all files had their captured content.
4. Changed or deferred files are retried, up to 10 rounds with backoff (10–200 ms). If sources
   keep changing, creation fails with exit code 4 and records no manifest.

The full argument and its assumptions are in [`capture.rs`](crates/buildfence-core/src/capture.rs).
On an unchanged tree a snapshot takes one round; a file saved in the last 50 ms delays it by up to
50 ms.

## Guarantees

- **Snapshots are point-in-time consistent** (phase 1). A successful snapshot records, for every
  source, the content it had at one common instant during the capture; torn reads and mixes of
  files from different moments are never recorded. Otherwise creation fails with exit code 4.
- **Fingerprints depend only on content.** Path, location of the project, timestamps and
  permissions do not affect them.
- **Snapshots are deterministic.** Same declared inputs give byte-identical manifests and the
  same id, whatever the declaration order, file creation order or project location.
- **Stored bytes are the hashed bytes.** Each file is read once; every chunk is hashed and written
  to a temporary file, which is published under the resulting digest.
- **Existing objects are never modified.** Publication is an atomic no-clobber rename; if the
  object already exists the new copy is discarded. Objects are made read-only.
- **Corruption is detected, never returned.** Every read re-hashes. `snapshot verify` and
  `store verify` report missing, corrupted and size-mismatched objects, corrupted or
  non-canonical manifests, and stray files.
- **Invalid input is rejected before anything is written.** All sources are resolved before the
  first object is stored.
- **A source swapped for a symlink mid-capture is detected.** It is reported as a symlink, and the
  file it points to is never read.

## Not guaranteed yet

- **Semantic consistency.** A snapshot is a real on-disk state, which can be the middle of a
  multi-file save. (A quiescence option is planned; see PLAN, phase 1.)
- **Writers outside the capture's assumptions.** Writes through a shared memory map (`mmap`)
  update `ctime` late and are not detected. A single in-place `write` call that lasts longer than
  the racy window can be observed half done. Network filesystems (timestamps from another clock)
  are not supported. A clock stepped far backwards makes files look recently changed, so creation
  fails as unstable rather than recording a mix.
- **Consistent `scan`.** `buildfence scan` reads without any checks; only `snapshot create` is
  consistent.
- **Crash durability.** No `fsync` of files or directories; after a power loss an object could be
  damaged. Damage is detected by verification, not prevented.
- **Self-healing.** `snapshot create` trusts an object that already exists; it does not re-read
  it. A damaged object stays damaged (and detectable) until a repair command exists.
- **Cleanup.** No garbage collection; temporary files from a crashed process stay in `tmp/`. A read
  that is later found stale leaves its object in the store unreferenced (harmless: it is content
  that really existed).
- **FIFOs.** A source replaced by a named pipe between the check and the open makes
  `snapshot create` wait until something writes to the pipe.
- **Case or Unicode aliases.** `src/A.c` and `src/a.c` on a case-insensitive filesystem are
  treated as two sources.

## Testing

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

```bash
cargo fmt --all -- --check
```

123 tests: unit tests inside each module, integration tests in
[`crates/buildfence-core/tests/`](crates/buildfence-core/tests), and end-to-end CLI tests in
[`crates/buildfence-cli/tests/cli.rs`](crates/buildfence-cli/tests/cli.rs). The real-filesystem
stress tests run 1.5 s per writer; set `BUILDFENCE_STRESS_SECS` to run them longer.

| Required property | Main tests |
|---|---|
| Identical contents produce identical hashes | `identical_contents_produce_identical_hashes`, `digest::tests::matches_published_test_vectors`, `scan_prints_sha256sum_compatible_lines` |
| Changing a source changes its fingerprint | `changing_a_source_changes_only_its_fingerprint`, `every_kind_of_edit_changes_the_fingerprint`, `large_file_is_hashed_in_full`, `fingerprints_follow_content_not_history` |
| Snapshot manifests are deterministic | `manifest::tests::golden_encoding_and_id` (id computed independently with Python `hashlib`), `repeated_snapshots_of_unchanged_sources_are_identical`, `snapshot_is_independent_of_*`, `manifest_records_no_host_specific_data` |
| Missing files and invalid paths are rejected | `missing_source_is_rejected_before_anything_is_written`, `invalid_paths_in_config_are_rejected_even_if_the_target_exists`, `path::tests::rejects_invalid_paths`, `symlinks::*`, `directory_declared_as_source_is_rejected` |
| Dependency cycles are detected | `graph::tests::detects_*`, `graph::tests::random_dags_are_ordered_and_back_edges_are_cycles`, `config::tests::rejects_dependency_cycles`, `dependency_cycle_is_reported` |
| Corrupted stored objects are detected | `every_kind_of_object_corruption_is_detected`, `deleted_object_is_reported_missing`, `corrupted_manifest_is_detected`, `non_canonical_manifest_is_rejected_even_under_its_own_hash`, `corruption_is_reported_with_exit_code_3` |
| Repeated snapshot creation does not corrupt existing objects | `repeated_snapshot_creation_leaves_existing_objects_untouched` (bytes, mtime and inode unchanged), `new_snapshot_after_an_edit_preserves_the_old_snapshot`, `concurrent_snapshot_creation_does_not_corrupt_the_store`, `re_snapshotting_does_not_mask_existing_corruption` |
| Snapshots are point in time under concurrent modification (phase 1) | [`concurrent_modification.rs`](crates/buildfence-core/tests/concurrent_modification.rs): scripted interleavings on an in-memory filesystem with a virtual clock (write during a read, after a read, before validation; rename replacement; symlink swap; same-tick rewrite; deletion; endless writer), each result checked by an oracle against the write history; `random_interleavings_never_produce_a_mixed_snapshot` (500 seeded cases). [`real_filesystem.rs`](crates/buildfence-core/tests/real_filesystem.rs): stress tests with atomic-rename and in-place writers, `freshly_written_file_is_deferred_until_its_change_time_is_old_enough`, `retargeting_a_symlinked_directory_mid_capture_does_not_mix_trees`. CLI: `sources_that_keep_changing_fail_with_exit_code_4_and_record_nothing` |

## Repository layout

```text
Cargo.toml                  workspace
crates/buildfence-core/     engine library (all logic and most tests)
crates/buildfence-cli/      `buildfence` binary
examples/hello/             small example project
PLAN.md                     full project plan, all phases
HANDOFF.md                  current status and where the next stage starts
```

Python verification and benchmarking, the FastAPI backend and the React frontend are planned in
[PLAN.md](PLAN.md) and do not exist yet.
