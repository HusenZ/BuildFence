# BuildFence — Handoff

Date: 2026-12-10. Milestone 1 (phase 0, foundation) is complete and committed locally. Phase 1
has not been started and is waiting for approval.

## What is complete

| Component | Where | Notes |
|---|---|---|
| Config loader | `crates/buildfence-core/src/config.rs` | `buildfence.toml`, explicit source list, `[[target]]` tables, `deny_unknown_fields`, full validation on load |
| Canonical source paths | `crates/buildfence-core/src/path.rs` | Lexical validation only; filesystem checks live in the scanner |
| Names and shared validation | `crates/buildfence-core/src/spec.rs` | `TargetName`, `TargetSpec`, `validate_spec` (used by both config and manifest) |
| Scanner | `crates/buildfence-core/src/scanner.rs` | `SourceRoot::resolve` (regular file, no symlink, stays inside root), streaming SHA-256 |
| Content-addressed store | `crates/buildfence-core/src/store.rs` | Single-pass hash+copy, no-clobber atomic publish, read-only objects, verified reads, full-store walk, refuses to initialize in unrelated non-empty directories |
| Manifest | `crates/buildfence-core/src/manifest.rs` | Canonical JSON, snapshot id = SHA-256 of bytes, only canonical bytes decode, golden test |
| Dependency graph | `crates/buildfence-core/src/graph.rs` | Iterative cycle detection, canonical cycle report, deterministic Kahn order, dependents |
| Snapshot operations | `crates/buildfence-core/src/snapshot.rs` | `create_snapshot`, `load_snapshot`, `verify_snapshot`, `verify_store`, `diff_manifests` |
| CLI | `crates/buildfence-cli/src/main.rs` | `check`, `scan`, `snapshot create/list/show/verify/diff`, `graph show`, `store verify`; exit code 3 for integrity failures |
| Example | `examples/hello/` | Four sources, three targets |
| Docs | `README.md`, `PLAN.md`, this file | |

## Verified results (actually run)

Toolchain: rustc 1.100.1, cargo 1.100.1, macOS arm64 (APFS). Rust was installed during this
session with Homebrew (`brew install rustup`, then `rustup toolchain install stable`). The formula
is keg-only, so shells need:

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
```

| Check | Result |
|---|---|
| `cargo test --workspace` | **96 passed, 0 failed**: core unit 48; core integration 37 (fingerprints 7, snapshot_determinism 8, source_validation 11, store_integrity 11); CLI end-to-end 11 |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `cargo fmt --all -- --check` | clean |
| `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | clean |
| Golden manifest id | Expected id computed independently with Python `hashlib` over hand-written bytes; test passes |
| `buildfence scan \| shasum -a 256 -c` on `examples/hello` | all 4 files OK |
| Independent Python check of a real store | every object hashes to its file name; manifest hashes to its id; stored bytes equal working-tree bytes |
| Manual corruption (append one byte to an object) | `store verify` and `snapshot verify` report it, exit code 3 |
| Mutation check | 10 deliberate bugs (clobbering publish, skipped hash checks ×3, skipped canonical check, no cycle detection, `..` allowed, root escape allowed, symlinks allowed, unsorted manifest) — all 10 make at least one test fail |

Bug found and fixed during testing: the CLI returned exit code 1 instead of 3 for a corrupted
manifest, because `#[error(transparent)]` forwards `source()` past the wrapped error, so walking
the error chain never saw the `StoreError`. Integrity classification now lives in the library
(`StoreError::is_integrity_failure`, `SnapshotError::is_integrity_failure`).

## Known limitations (by design for milestone 1)

1. **No atomic snapshots under concurrent modification.** Files are read sequentially; a
   snapshot taken during edits may mix versions or capture a torn file. Not detected.
2. No crash durability (no fsync); damage after power loss is detectable, not prevented.
3. `snapshot create` trusts existing objects without re-reading them (corruption stays detectable
   by `verify`, but is not repaired).
4. No garbage collection; crashed writers can leave files in `.buildfence/tmp/`.
5. Check-then-read TOCTOU in source resolution (a file swapped for a symlink in between).
6. Case-insensitive / Unicode-normalization aliases of one file are treated as different paths.
7. Only tested on macOS. Objects are created with mode `0400` (owner read-only).

## Where the next stage continues: Phase 1 — consistent snapshots

Full design and acceptance tests are in [PLAN.md](PLAN.md#phase-1--consistent-snapshots-under-concurrent-modification).
Concrete starting points in the code:

1. **Introduce a filesystem seam.** In `scanner.rs`, add a `SourceFs` trait (`symlink_metadata`,
   `canonicalize`, `open`) with an `OsFs` implementation, and make `SourceRoot` generic over it
   (or hold a `&dyn SourceFs`). Add a scripted test implementation that can run a callback
   ("mutate file X") between any two operations. Everything else depends on this.
2. **Stat fingerprints.** Add `StatFingerprint { dev, ino, size, mtime_ns, ctime_ns, mode }`
   (Unix via `std::os::unix::fs::MetadataExt`) in `scanner.rs`.
3. **Move the read loop.** `create_snapshot` in `snapshot.rs` currently calls
   `ObjectStore::ingest_file` per source. Change it to: stat → ingest from an already-open
   descriptor (add `ObjectStore::ingest_reader(impl Read)` in `store.rs`) → stat again, retrying
   the file if the two stats differ.
4. **Validation pass.** After all files are ingested, re-stat every file in `create_snapshot`;
   re-capture changed files; give up after N attempts with a new
   `SnapshotError::Unstable { paths, attempts }`. Handle racy timestamps by re-hashing files whose
   mtime is within the timestamp granularity of the capture.
5. **Tests first.** New `crates/buildfence-core/tests/concurrent_modification.rs`: scripted
   interleavings, torn-read, racy-timestamp, and a real-filesystem stress test whose oracle is a log
   of whole-tree states written by a mutator thread.
6. **Docs.** Replace the warning in README and the "Not guaranteed" list once I4 holds; keep
   whatever remains unguaranteed (e.g. semantic consistency of multi-file edits) explicit.

Objects written by a capture that is later abandoned are harmless (content-addressed, unreferenced)
and will be reclaimed by phase 3 GC.

## Decisions needed before phase 1

See "Open questions" at the end of PLAN.md — especially whether to record the executable bit
(it changes the manifest format, so it is cheaper to decide before more snapshots exist) and
which platforms are first-class.

## How to resume

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
```

```bash
cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings
```

```bash
./target/debug/buildfence -C examples/hello check
```
