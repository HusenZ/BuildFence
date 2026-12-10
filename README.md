# BuildFence

BuildFence is an incremental build engine written in Rust, built around one problem:
**a build must never combine outputs produced from inconsistent source versions**, even when
source files change while the build is running.

This repository is at **milestone 1: the foundation.** It can capture a project's declared sources
into a content-addressed store, record a deterministic snapshot manifest, validate the target
dependency graph, and detect corruption in stored data. It does not build anything yet.

> [!WARNING]
> **Milestone 1 does not guarantee atomic snapshots under concurrent source modification.**
> Sources are read one at a time with no coordination with writers. If files change while
> `buildfence snapshot create` runs, the snapshot may combine contents from different moments, and
> a file rewritten while it is being read may be captured in a state that never existed on disk.
> Nothing in this milestone detects that. Fixing it is [phase 1](PLAN.md#phase-1--consistent-snapshots-under-concurrent-modification)
> of the plan.

## What works today

| Component | Module | What it does |
|---|---|---|
| Config loader | [`config.rs`](crates/buildfence-core/src/config.rs) | Loads `buildfence.toml`: explicit source list and build targets; rejects unknown fields, invalid paths and names, undeclared sources, unknown deps, cycles |
| Source paths | [`path.rs`](crates/buildfence-core/src/path.rs) | One canonical spelling per file: relative, `/`-separated, no `.`/`..`/empty components, no backslashes or control characters, `.buildfence/` reserved |
| Source scanner | [`scanner.rs`](crates/buildfence-core/src/scanner.rs) | Resolves sources (must be regular files, not symlinks, inside the root even through symlinked directories) and computes streaming SHA-256 fingerprints |
| Content-addressed store | [`store.rs`](crates/buildfence-core/src/store.rs) | Stores contents by SHA-256; single-pass hash-and-copy; atomic no-clobber publication; read-only objects; every read re-verifies |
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
  commands yet; milestone 1 records and validates the graph only.
- Names (project and targets) match `[A-Za-z0-9_][A-Za-z0-9_.-]*`, up to 128 bytes.
- Order never matters: sources, targets, a target's sources and deps can be listed in any order
  and produce the same snapshot.

## CLI

Global options: `-C, --project-dir DIR` (default `.`), `--config FILE` (default
`DIR/buildfence.toml`), `--store STORE` (default `DIR/.buildfence`).

| Command | Purpose |
|---|---|
| `buildfence check` | Validate the config and check every declared source exists |
| `buildfence scan [--json]` | SHA-256 of every source (`sha256sum` format), without storing |
| `buildfence snapshot create [--json]` | Store all sources and record a manifest; prints the snapshot id |
| `buildfence snapshot list [--json]` | List stored snapshots |
| `buildfence snapshot show ID [--json]` | Show a manifest; `--json` prints the exact stored bytes |
| `buildfence snapshot verify ID` | Re-hash every object the snapshot references |
| `buildfence snapshot diff FROM TO` | Added / removed / modified sources between two snapshots |
| `buildfence graph show [--snapshot ID] [--json]` | Targets in build order with deps and dependents, from the config or from a snapshot |
| `buildfence store verify` | Re-hash every object, check every manifest and every reference |

`ID` is a full snapshot id or a unique prefix of at least 4 hex characters.

Exit codes: `0` success, `1` error (invalid config, missing source, I/O failure, unknown
snapshot), `2` usage error, `3` integrity failure (stored data missing or not matching its hash).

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

## Guarantees in milestone 1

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

## Not guaranteed yet

- **Atomic snapshots under concurrent source modification** (see the warning above).
- **Crash durability.** No `fsync` of files or directories; after a power loss an object could be
  damaged. Damage is detected by verification, not prevented.
- **Self-healing.** `snapshot create` trusts an object that already exists; it does not re-read
  it. A damaged object stays damaged (and detectable) until a repair command exists.
- **Cleanup.** No garbage collection; temporary files from a crashed process stay in `tmp/`.
- **TOCTOU-safe resolution.** A source swapped for a symlink between the check and the read is
  not detected.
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

96 tests: unit tests inside each module, integration tests in
[`crates/buildfence-core/tests/`](crates/buildfence-core/tests), and end-to-end CLI tests in
[`crates/buildfence-cli/tests/cli.rs`](crates/buildfence-cli/tests/cli.rs).

| Required property | Main tests |
|---|---|
| Identical contents produce identical hashes | `identical_contents_produce_identical_hashes`, `digest::tests::matches_published_test_vectors`, `scan_prints_sha256sum_compatible_lines` |
| Changing a source changes its fingerprint | `changing_a_source_changes_only_its_fingerprint`, `every_kind_of_edit_changes_the_fingerprint`, `large_file_is_hashed_in_full`, `fingerprints_follow_content_not_history` |
| Snapshot manifests are deterministic | `manifest::tests::golden_encoding_and_id` (id computed independently with Python `hashlib`), `repeated_snapshots_of_unchanged_sources_are_identical`, `snapshot_is_independent_of_*`, `manifest_records_no_host_specific_data` |
| Missing files and invalid paths are rejected | `missing_source_is_rejected_before_anything_is_written`, `invalid_paths_in_config_are_rejected_even_if_the_target_exists`, `path::tests::rejects_invalid_paths`, `symlinks::*`, `directory_declared_as_source_is_rejected` |
| Dependency cycles are detected | `graph::tests::detects_*`, `graph::tests::random_dags_are_ordered_and_back_edges_are_cycles`, `config::tests::rejects_dependency_cycles`, `dependency_cycle_is_reported` |
| Corrupted stored objects are detected | `every_kind_of_object_corruption_is_detected`, `deleted_object_is_reported_missing`, `corrupted_manifest_is_detected`, `non_canonical_manifest_is_rejected_even_under_its_own_hash`, `corruption_is_reported_with_exit_code_3` |
| Repeated snapshot creation does not corrupt existing objects | `repeated_snapshot_creation_leaves_existing_objects_untouched` (bytes, mtime and inode unchanged), `new_snapshot_after_an_edit_preserves_the_old_snapshot`, `concurrent_snapshot_creation_does_not_corrupt_the_store`, `re_snapshotting_does_not_mask_existing_corruption` |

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
