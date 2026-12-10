# BuildFence — Project Plan

## Goal

An independent, local incremental build engine whose central guarantee is **snapshot
consistency**: every output of a build, and every set of outputs published together, is derived
from one consistent version of the sources — even when sources change while builds run, builds
overlap, or the process crashes.

Stack: Rust for the engine; Python for independent verification and benchmarking; FastAPI and
React + TypeScript for a later local UI. Everything runs locally: no Docker, no cloud services.

## Status

| Phase | Title | Status |
|---|---|---|
| 0 | Foundation: config, scanner, CAS, manifest, graph, CLI | **Done** (milestone 1) |
| 1 | Consistent snapshots under concurrent modification | Next |
| 2 | Build actions and sequential execution from snapshots | Planned |
| 3 | Content-addressed artifact cache | Planned |
| 4 | Incremental dependency invalidation | Planned |
| 5 | Concurrent build scheduling | Planned |
| 6 | Transactional artifact publication | Planned |
| 7 | Failure recovery and deterministic replay | Planned |
| 8 | Independent correctness verification (Python) | Planned; can start any time after phase 0 |
| 9 | Benchmarking (Python + Rust micro-benchmarks) | Planned; can start any time after phase 0 |
| 10 | Local FastAPI backend | Planned |
| 11 | React + TypeScript frontend | Planned |

Every phase ends in the same state as phase 0: all tests, `clippy -D warnings` and `fmt --check`
pass; README, PLAN and HANDOFF are updated; one local commit.

## Core invariants

These are the properties the whole system exists to protect. Each phase states which ones it
establishes or must preserve.

- **I1 Content addressing.** Every stored object's name is the SHA-256 of its bytes; anything that
  does not match is reported as corruption and never used.
- **I2 Immutability.** Once published, an object, manifest or build record is never modified.
- **I3 Determinism.** A snapshot id is a pure function of the declared inputs. An action key is a
  pure function of the action definition and its input digests.
- **I4 Point-in-time snapshots** (from phase 1). For every snapshot S there is an instant *t*
  such that every source in S had, at *t*, exactly the content S records.
- **I5 Fenced builds** (from phase 2). Every action in a build reads inputs only from that build's
  snapshot, never from the live working tree.
- **I6 No mixing** (from phase 5). No artifact set — a build result, a cache entry, a published
  generation — combines outputs derived from different snapshots.
- **I7 Atomic publication** (from phase 6). Readers of published outputs observe a complete
  generation, old or new, never a mix, including after a crash.
- **I8 Reproducible failures** (from phase 7). A failed build can be replayed from its journal and
  fails the same way.

## Phase 0 — Foundation (done)

Config loader, canonical source paths, SHA-256 scanner, content-addressed store, canonical
snapshot manifest, dependency graph, CLI. Establishes I1, I2, I3. See README for details and
HANDOFF for the verified results.

Explicitly **not** guaranteed: I4. Sources are read sequentially with no coordination with
writers.

## Phase 1 — Consistent snapshots under concurrent modification

**Goal:** establish I4 — or fail explicitly. A snapshot either captures a state of the declared
sources that existed at one instant, or `snapshot create` fails with "sources unstable" after a
bounded number of attempts. It never silently returns a mixed snapshot.

**Definition.** For sources *f₁…fₙ*, a capture is point-in-time consistent if there is an instant
*t* with `content(fᵢ, t) = captured(fᵢ)` for every *i*. This is the strongest guarantee available
without cooperation from writers. It does not mean "semantically consistent": if a user is
half-way through a multi-file edit, the half-edited state did exist on disk and is a valid
capture. (A quiescence option, below, narrows that window.)

**Approach: optimistic capture with validation.**

1. For each source, take a *stat fingerprint* — `(dev, inode, size, mtime_ns, ctime_ns, mode,
   file type)` — before reading, stream the contents into the store (as today), and take it
   again after reading. A difference means the file changed during the read: retry that file.
2. After all files are read, re-stat every file (the validation pass). If every fingerprint still
   equals its post-read value, each file was unchanged from its read until its validation, and
   all reads finished before validation began, so every file had its captured content at any
   instant between the last read and the first validation: the capture is point-in-time
   consistent.
3. If any file changed, re-capture the changed files and validate again, up to a configurable
   attempt limit; then fail with `SnapshotError::Unstable { paths, attempts }`.
4. **Racy timestamps.** Coarse mtime granularity can hide a same-size rewrite within one tick.
   When a file's mtime is too close to the capture time to be trusted, the validation pass
   re-hashes it instead of trusting stat (the same problem git calls "racily clean").
5. Use `O_NOFOLLOW` / descriptor-based reads so a file swapped for a symlink between check and
   read is detected (closes the TOCTOU gap in phase 0).
6. Optional strategies, behind a setting: **copy-on-write clones** (APFS `clonefile`, Linux
   `FICLONE`) to capture each file atomically without long reads; a **quiescence window**
   (require no changes for N ms before accepting).
7. Filesystem watchers (FSEvents, inotify) may later accelerate change detection, but never
   replace validation: watchers drop and coalesce events.

**Design for testability.** Put filesystem access behind a `SourceFs` trait (`stat`, `open`,
`read`). The real implementation wraps `std::fs`; a scripted implementation lets tests inject a
write between any two operations, making every interleaving deterministic and reproducible.

**Acceptance tests (independently testable):**

- Scripted interleavings: a write before the read, during the read, between read and validation,
  and after validation — each either triggers a retry or is correctly excluded.
- Torn-read test: a file rewritten mid-read is never captured in the torn state.
- Stress test on the real filesystem: a mutator thread rewrites sources through a sequence of
  logged states; every successful snapshot must equal some logged whole-tree state, and every
  failure must be `Unstable`.
- Racy-timestamp test: same-size rewrite within one mtime tick is detected.
- All phase 0 tests still pass unchanged (I1–I3 preserved).

**Out of scope:** build execution, multiple concurrent snapshotting processes coordinating with
each other (they are already safe at the store level).

## Phase 2 — Build actions and sequential execution from snapshots

**Goal:** targets become executable, and builds read only from snapshots (I5).

- Config: per-target `command` (argv, no shell by default), declared `outputs`, an environment
  allowlist. Unknown/undeclared outputs are errors.
- **Action key** = SHA-256 of a canonical action record: command, environment, tool identity,
  input source digests, and the output digests of dependency targets.
- Execution: materialize the target's inputs from the store into a private work directory (no
  access to the live tree), run the command, collect declared outputs into the store. This is
  what carries snapshot consistency into builds: once captured, later edits cannot leak in.
- Sequential execution in topological order. Build record: snapshot id, per-target action key,
  output digests, exit status.
- Hermeticity limits (no OS sandbox; network and absolute paths not blocked) are documented, not
  hidden.

**Acceptance tests:** outputs depend only on the snapshot (editing the working tree during a build
changes nothing); missing or undeclared outputs fail the target; identical snapshot + definition →
identical action keys; failing command → failed build with no outputs recorded for that target.

## Phase 3 — Content-addressed artifact cache

**Goal:** never redo work whose inputs have not changed.

- Action cache: action key → output manifest (paths → digests). Outputs live in the CAS.
- Cache hits re-verify objects (I1); a damaged entry is a miss plus a reported corruption, never
  a silently used artifact. Failed actions are never cached.
- Garbage collection: mark from retained snapshots and build records, sweep unreferenced
  objects; safe against concurrent writers (grace period / generation marking); also cleans
  stale `tmp/` files.
- Store repair command: replace a corrupted object when a good copy of the same content is
  available.

**Acceptance tests:** second build of an unchanged snapshot runs zero actions; corrupting a cached
output causes a rebuild and a corruption report; GC never deletes anything reachable (property
test over random histories); concurrent GC + build leaves a consistent store.

## Phase 4 — Incremental dependency invalidation

**Goal:** rebuild exactly what is affected by a change.

- Snapshot diff (exists) → targets whose sources changed → transitive dependents via reverse
  edges (the graph already tracks dependents).
- **Early cutoff:** if a rebuilt target's outputs are byte-identical to before, its dependents are
  not invalidated by it.
- Config changes (commands, deps) invalidate through the action key.

**Acceptance tests:** for random graphs and random edits, an incremental build produces exactly
the same outputs as a clean build (differential property test); the set of executed actions equals
an oracle computed from scratch; early cutoff verified with a target whose output ignores an input.

## Phase 5 — Concurrent build scheduling

**Goal:** run independent actions in parallel without weakening any invariant.

- Worker pool with bounded parallelism; ready queue fed by dependency completion; deterministic
  tie-breaking (by name) so a schedule can be recorded and replayed.
- Every build is pinned to one snapshot id (the "fence"). Builds started while another build runs
  get their own snapshot; records, cache entries and results carry the snapshot id, and the
  engine rejects any combination of artifacts from different snapshots (I6).
- Failure policy: fail-fast (cancel in-flight work, record cancellations) or keep-going.
- Overlapping builds of the same project share the CAS and action cache safely.

**Acceptance tests:** parallel result equals sequential result for random DAGs and worker counts;
stress test with concurrent edits and overlapping builds, checked by an invariant checker that no
result mixes snapshot ids; cancellation leaves no partial records.

## Phase 6 — Transactional artifact publication

**Goal:** publish build outputs to a user-visible location atomically (I7).

- Outputs are staged from the CAS into a new generation directory; publication is an atomic swap
  of a single pointer (rename of a link or pointer file) to a complete generation from one
  snapshot. Readers resolve the pointer once and see old or new, never a mix.
- Durability discipline: fsync file data, rename, fsync the directory (and `F_FULLFSYNC` on macOS
  where required).
- Concurrent publishers: compare-and-swap on the generation pointer with a policy (e.g. never
  replace a newer snapshot's generation with an older one).
- Recovery: on start, discard incomplete staging; the pointer always names a complete generation.

**Acceptance tests:** crash injection at every step of publication (abort the process at each named
fault point), then recovery: published state is always a complete old or new generation; a reader
loop running during publication never observes a mixed generation.

## Phase 7 — Failure recovery and deterministic replay

**Goal:** interrupted builds resume correctly and failed builds can be reproduced (I8).

- Append-only, checksummed build journal: snapshot id, action keys, the schedule (start/finish
  order), outcomes, exit codes, output and log digests, environment.
- Resume: an interrupted build continues from the journal plus the action cache and reaches the
  same result as an uninterrupted run.
- Replay: re-run a failed build from its snapshot with the recorded schedule, reproducing the same
  failure; a seeded scheduler perturbs orderings to search for order-dependent failures, and any
  failing seed is replayable.
- Torn or corrupted journal tails are detected by checksums and truncated to the last valid record.

**Acceptance tests:** kill at random points, resume → same outputs as a clean run; recorded failure
replays to the same failure and action sequence; seeded fault runs are reproducible from the seed.

## Phase 8 — Independent correctness verification (Python)

**Goal:** check the engine with code that shares none of its implementation.

- A standard-library-only Python verifier that reads the on-disk formats directly: verifies every
  object and manifest hash, recomputes snapshot ids, recomputes graph order and cycles, and later
  checks build records and journals against I4–I8.
- Differential testing: generate random projects and edit histories (Hypothesis), run the CLI and
  the Python oracle, compare results (snapshot ids, invalidation sets, rebuild sets).
- Seeded-corruption tests: the verifier must find every injected fault.

Can start immediately after phase 0 (the store and manifest formats are stable), and should grow
with each phase.

**Acceptance tests:** verifier agrees with the CLI on N random projects; detects 100% of seeded
corruptions; runs in CI-style local script with one command.

## Phase 9 — Benchmarking

**Goal:** know where time goes and catch regressions, locally.

- Python harness generating synthetic projects: 1k–100k files, size distributions, graph shapes
  (chain, wide fan-out, diamond lattice, random DAG).
- Measures: snapshot time cold/warm, cost of the phase 1 validation pass, no-op build latency,
  incremental rebuild latency vs. change size, parallel speedup, store size and dedup ratio.
- Rust micro-benchmarks for hashing, path validation and graph algorithms.
- Results stored as JSON with machine and toolchain info; comparison against a saved baseline with
  variance reporting.

**Acceptance tests:** a run is reproducible within stated variance; a deliberate slowdown is
flagged by the comparison.

## Phase 10 — Local FastAPI backend

**Goal:** a local HTTP API over snapshots, graphs, builds, verification and benchmarks.

- Bound to localhost only. Read-only endpoints first; build triggering later.
- Integration via the CLI's JSON output (stable, versioned) unless profiling shows a native
  binding (PyO3) is needed — decide at the start of the phase.

**Acceptance tests:** API responses match CLI output for the same store; the API never writes to
the store except through engine commands.

## Phase 11 — React + TypeScript frontend

**Goal:** inspect the system visually: snapshot browser and diffs, dependency graph view, build
timeline from the journal, verification and benchmark dashboards.

**Acceptance tests:** component tests against recorded API fixtures; end-to-end smoke test against
a local backend with an example project.

## Cross-cutting rules

- Every phase is independently testable: it adds its own tests and keeps all earlier ones passing.
- Guarantees are stated precisely in README, including what is *not* guaranteed.
- Formats are versioned (`buildfence-store-v1`, `buildfence.snapshot.v1`); a format change bumps
  the version and includes a migration or a clear refusal.
- Error messages name the file, target or object involved.

## Open questions

1. **Inputs:** keep explicit source lists only, or add globs (which need a consistent directory
   listing — part of phase 1's problem)?
2. **File modes:** should snapshots record the executable bit (it matters for build scripts)?
3. **Snapshot source:** working tree only, or also capture from a git tree/index?
4. **Platforms:** macOS + Linux as first-class targets; Windows later or never?
5. **Phase order:** this plan puts snapshot consistency first because every later guarantee
   depends on it. Confirm before phase 1 starts.
