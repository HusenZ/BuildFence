//! `buildfence` command-line interface.
//!
//! Exit codes: 0 success, 1 error (invalid config, missing source, I/O failure, ...),
//! 2 usage error, 3 integrity failure (stored data does not match its hash, or is missing),
//! 4 sources kept changing during `snapshot create` (retrying later may succeed).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use buildfence_core::snapshot::{
    create_snapshot, diff_manifests, load_snapshot, verify_snapshot, verify_store,
};
use buildfence_core::{
    CONFIG_FILE_NAME, DependencyGraph, ObjectStore, ProjectConfig, STORE_DIR_NAME, SnapshotError,
    SnapshotId, SourceProblem, SourceProblemKind, SourceRoot, StoreError, TargetSpec,
    scanner::scan_sources,
};
use clap::{Parser, Subcommand};
use serde_json::json;

const EXIT_ERROR: u8 = 1;
const EXIT_INTEGRITY: u8 = 3;
const EXIT_UNSTABLE: u8 = 4;

/// BuildFence: content-addressed source snapshots and dependency graphs.
///
/// Snapshots are deterministic and point-in-time consistent, even while sources change; the
/// store detects corruption.
#[derive(Parser)]
#[command(name = "buildfence", version)]
struct Cli {
    /// Project root directory.
    #[arg(
        short = 'C',
        long = "project-dir",
        global = true,
        default_value = ".",
        value_name = "DIR"
    )]
    project_dir: PathBuf,

    /// Config file [default: DIR/buildfence.toml].
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Store directory [default: DIR/.buildfence].
    #[arg(long, global = true, value_name = "STORE")]
    store: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate the config and check that every declared source exists.
    Check,
    /// Print the SHA-256 of every declared source, in `sha256sum` format (no consistency
    /// checks; use `snapshot create` for a consistent capture).
    Scan {
        /// Print JSON instead.
        #[arg(long)]
        json: bool,
    },
    /// Create and inspect snapshots.
    #[command(subcommand)]
    Snapshot(SnapshotCommand),
    /// Inspect the target dependency graph.
    #[command(subcommand)]
    Graph(GraphCommand),
    /// Check the integrity of the store.
    #[command(subcommand)]
    Store(StoreCommand),
}

#[derive(Subcommand)]
enum SnapshotCommand {
    /// Copy the declared sources into the store and record a manifest.
    #[command(
        after_help = "The capture is point-in-time consistent: files that change while it runs \
                      are re-read, and files saved in the last few milliseconds are read once \
                      their timestamps can be trusted. If sources keep changing, it gives up \
                      with exit code 4 instead of recording a mixed snapshot."
    )]
    Create {
        /// Print JSON instead.
        #[arg(long)]
        json: bool,
    },
    /// List stored snapshots.
    List {
        /// Print JSON instead.
        #[arg(long)]
        json: bool,
    },
    /// Show a snapshot's manifest.
    Show {
        /// Snapshot id or unique prefix (at least 4 hex characters).
        id: String,
        /// Print the exact manifest bytes (canonical JSON).
        #[arg(long)]
        json: bool,
    },
    /// Re-hash every object a snapshot references.
    Verify {
        /// Snapshot id or unique prefix.
        id: String,
    },
    /// Compare the sources and targets of two snapshots.
    Diff {
        /// Older snapshot id or prefix.
        from: String,
        /// Newer snapshot id or prefix.
        to: String,
    },
}

#[derive(Subcommand)]
enum GraphCommand {
    /// Show targets in build order with their dependencies and dependents.
    Show {
        /// Show the graph recorded in a snapshot instead of the current config.
        #[arg(long, value_name = "ID")]
        snapshot: Option<String>,
        /// Print JSON instead.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum StoreCommand {
    /// Re-hash every object and check every manifest and the objects it references.
    Verify,
}

/// Outcome of a command that ran to completion.
enum Status {
    Ok,
    IntegrityFailure,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(Status::Ok) => ExitCode::SUCCESS,
        Ok(Status::IntegrityFailure) => ExitCode::from(EXIT_INTEGRITY),
        Err(error) => {
            eprintln!("error: {error:#}");
            if is_integrity_error(&error) {
                ExitCode::from(EXIT_INTEGRITY)
            } else if is_unstable_error(&error) {
                ExitCode::from(EXIT_UNSTABLE)
            } else {
                ExitCode::from(EXIT_ERROR)
            }
        }
    }
}

/// Whether any error in the chain reports damaged or lost stored data.
///
/// Each error type is asked directly: `#[error(transparent)]` wrappers forward `source()` past
/// the wrapped error, so walking the chain alone would miss e.g. `SnapshotError::Store(..)`.
fn is_integrity_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<StoreError>()
            .is_some_and(StoreError::is_integrity_failure)
            || cause
                .downcast_ref::<SnapshotError>()
                .is_some_and(SnapshotError::is_integrity_failure)
    })
}

fn is_unstable_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<SnapshotError>(),
            Some(SnapshotError::Unstable { .. })
        )
    })
}

fn run(cli: &Cli) -> Result<Status> {
    match &cli.command {
        Command::Check => check(cli),
        Command::Scan { json } => scan(cli, *json),
        Command::Snapshot(SnapshotCommand::Create { json }) => snapshot_create(cli, *json),
        Command::Snapshot(SnapshotCommand::List { json }) => snapshot_list(cli, *json),
        Command::Snapshot(SnapshotCommand::Show { id, json }) => snapshot_show(cli, id, *json),
        Command::Snapshot(SnapshotCommand::Verify { id }) => snapshot_verify(cli, id),
        Command::Snapshot(SnapshotCommand::Diff { from, to }) => snapshot_diff(cli, from, to),
        Command::Graph(GraphCommand::Show { snapshot, json }) => {
            graph_show(cli, snapshot.as_deref(), *json)
        }
        Command::Store(StoreCommand::Verify) => store_verify(cli),
    }
}

impl Cli {
    fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .unwrap_or_else(|| self.project_dir.join(CONFIG_FILE_NAME))
    }

    fn store_path(&self) -> PathBuf {
        self.store
            .clone()
            .unwrap_or_else(|| self.project_dir.join(STORE_DIR_NAME))
    }

    fn load_config(&self) -> Result<ProjectConfig> {
        let path = self.config_path();
        ProjectConfig::load(&path).with_context(|| format!("config {}", path.display()))
    }

    fn source_root(&self) -> Result<SourceRoot> {
        Ok(SourceRoot::new(&self.project_dir)?)
    }

    fn open_store(&self) -> Result<ObjectStore> {
        Ok(ObjectStore::open(&self.store_path())?)
    }
}

fn check(cli: &Cli) -> Result<Status> {
    let config = cli.load_config()?;
    let root = cli.source_root()?;
    let resolved = root.resolve_all(config.sources())?;
    let order: Vec<&str> = config
        .graph()
        .topological_order()
        .map(|t| t.as_str())
        .collect();
    println!(
        "config:  {} (project {})",
        cli.config_path().display(),
        config.name()
    );
    println!("sources: {} declared, all present", resolved.len());
    println!(
        "targets: {}, dependency graph is acyclic",
        config.graph().len()
    );
    if !order.is_empty() {
        println!("order:   {}", order.join(", "));
    }
    println!("ok");
    Ok(Status::Ok)
}

fn scan(cli: &Cli, as_json: bool) -> Result<Status> {
    let config = cli.load_config()?;
    let scanned = scan_sources(&cli.source_root()?, config.sources())?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&scanned)?);
    } else {
        for source in &scanned {
            println!("{}  {}", source.digest, source.path);
        }
    }
    Ok(Status::Ok)
}

fn snapshot_create(cli: &Cli, as_json: bool) -> Result<Status> {
    let config = cli.load_config()?;
    let root = cli.source_root()?;
    let store = ObjectStore::init(&cli.store_path())?;
    let created = create_snapshot(&config, &root, &store)?;
    let manifest = &created.manifest;
    if as_json {
        let out = json!({
            "snapshot": created.id,
            "project": manifest.project(),
            "sources": manifest.sources().len(),
            "targets": manifest.targets().len(),
            "total_bytes": manifest.total_size(),
            "new_objects": created.new_objects,
            "manifest_newly_stored": created.manifest_newly_stored,
            "capture": {
                "rounds": created.capture.rounds,
                "changed": created.capture.changed,
                "racy": created.capture.racy,
                "transient": created.capture.transient,
                "waited_ms": created.capture.waited.as_millis(),
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("snapshot {}", created.id);
        println!("  project: {}", manifest.project());
        println!(
            "  sources: {} ({} bytes, {} new objects)",
            manifest.sources().len(),
            manifest.total_size(),
            created.new_objects
        );
        println!("  targets: {}", manifest.targets().len());
        let c = &created.capture;
        println!(
            "  capture: consistent after {} round{} ({} re-read, {} deferred as just modified, \
             waited {} ms)",
            c.rounds,
            if c.rounds == 1 { "" } else { "s" },
            c.changed + c.transient,
            c.racy,
            c.waited.as_millis()
        );
        if !created.manifest_newly_stored {
            println!("  (an identical snapshot was already stored)");
        }
    }
    Ok(Status::Ok)
}

fn snapshot_list(cli: &Cli, as_json: bool) -> Result<Status> {
    let store = cli.open_store()?;
    let mut status = Status::Ok;
    let mut rows = Vec::new();
    for id in store.list_snapshots()? {
        match load_snapshot(&store, &id) {
            Ok(m) => {
                if as_json {
                    rows.push(json!({
                        "snapshot": id,
                        "project": m.project(),
                        "sources": m.sources().len(),
                        "targets": m.targets().len(),
                        "total_bytes": m.total_size(),
                    }));
                } else {
                    println!(
                        "{id}  {}  {} sources  {} targets  {} bytes",
                        m.project(),
                        m.sources().len(),
                        m.targets().len(),
                        m.total_size()
                    );
                }
            }
            Err(e) => {
                status = Status::IntegrityFailure;
                if as_json {
                    rows.push(json!({ "snapshot": id, "error": e.to_string() }));
                } else {
                    println!("{id}  INVALID: {e}");
                }
            }
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    }
    Ok(status)
}

fn resolve(store: &ObjectStore, reference: &str) -> Result<SnapshotId> {
    Ok(store.resolve_snapshot(reference)?)
}

fn snapshot_show(cli: &Cli, reference: &str, as_json: bool) -> Result<Status> {
    let store = cli.open_store()?;
    let id = resolve(&store, reference)?;
    let manifest = load_snapshot(&store, &id)?;
    if as_json {
        // Canonical bytes are exactly the stored bytes; their SHA-256 is the snapshot id.
        std::io::stdout().write_all(&manifest.to_canonical_bytes())?;
        return Ok(Status::Ok);
    }
    println!("snapshot {id}");
    println!("project  {}", manifest.project());
    println!(
        "sources  {} ({} bytes)",
        manifest.sources().len(),
        manifest.total_size()
    );
    for source in manifest.sources() {
        println!("  {}  {:>10}  {}", source.digest, source.size, source.path);
    }
    println!("targets  {}", manifest.targets().len());
    print_targets(manifest.targets(), &manifest.graph());
    Ok(Status::Ok)
}

fn snapshot_verify(cli: &Cli, reference: &str) -> Result<Status> {
    let store = cli.open_store()?;
    let id = resolve(&store, reference)?;
    let report = verify_snapshot(&store, &id)?;
    for problem in &report.problems {
        println!("{}", describe_problem(problem));
    }
    if report.is_ok() {
        println!(
            "snapshot {id}: manifest and {} sources verified, ok",
            report.sources_checked
        );
        Ok(Status::Ok)
    } else {
        println!(
            "snapshot {id}: {} of {} sources failed verification",
            report.problems.len(),
            report.sources_checked
        );
        Ok(Status::IntegrityFailure)
    }
}

fn describe_problem(problem: &SourceProblem) -> String {
    match problem.kind {
        SourceProblemKind::Missing => {
            format!("MISSING    {}  (object {})", problem.path, problem.digest)
        }
        SourceProblemKind::Corrupted { actual } => format!(
            "CORRUPTED  {}  (object {} contents hash to {})",
            problem.path, problem.digest, actual
        ),
        SourceProblemKind::SizeMismatch { expected, actual } => format!(
            "SIZE       {}  (manifest says {expected} bytes, object has {actual})",
            problem.path
        ),
    }
}

fn snapshot_diff(cli: &Cli, from: &str, to: &str) -> Result<Status> {
    let store = cli.open_store()?;
    let (from_id, to_id) = (resolve(&store, from)?, resolve(&store, to)?);
    let diff = diff_manifests(
        &load_snapshot(&store, &from_id)?,
        &load_snapshot(&store, &to_id)?,
    );
    println!("diff {} -> {}", from_id.short(), to_id.short());
    for entry in &diff.removed {
        println!("D  {}", entry.path);
    }
    for entry in &diff.added {
        println!("A  {}", entry.path);
    }
    for (old, new) in &diff.modified {
        println!(
            "M  {}  ({} -> {})",
            new.path,
            old.digest.short(),
            new.digest.short()
        );
    }
    if diff.targets_changed {
        println!("targets changed");
    }
    println!(
        "{} added, {} removed, {} modified, {} unchanged",
        diff.added.len(),
        diff.removed.len(),
        diff.modified.len(),
        diff.unchanged
    );
    Ok(Status::Ok)
}

fn graph_show(cli: &Cli, snapshot: Option<&str>, as_json: bool) -> Result<Status> {
    let (origin, targets, graph) = match snapshot {
        Some(reference) => {
            let store = cli.open_store()?;
            let id = resolve(&store, reference)?;
            let manifest = load_snapshot(&store, &id)?;
            let graph = manifest.graph();
            (format!("snapshot {id}"), manifest.targets().to_vec(), graph)
        }
        None => {
            let config = cli.load_config()?;
            let origin = format!("config {}", cli.config_path().display());
            (origin, config.targets().to_vec(), config.graph().clone())
        }
    };
    if as_json {
        let order: Vec<&str> = graph.topological_order().map(|t| t.as_str()).collect();
        let nodes: Vec<_> = graph
            .topological_order()
            .map(|name| {
                let spec = targets.iter().find(|t| &t.name == name);
                json!({
                    "name": name,
                    "deps": graph.dependencies(name.as_str()).unwrap_or_default(),
                    "dependents": graph.dependents(name.as_str()).unwrap_or_default(),
                    "sources": spec.map(|s| s.sources.clone()).unwrap_or_default(),
                })
            })
            .collect();
        let out = json!({ "origin": origin, "order": order, "targets": nodes });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{origin}");
        println!("{} targets, build order (dependencies first):", graph.len());
        print_targets(&targets, &graph);
    }
    Ok(Status::Ok)
}

fn print_targets(targets: &[TargetSpec], graph: &DependencyGraph) {
    let join = |items: Vec<String>| {
        if items.is_empty() {
            "(none)".to_owned()
        } else {
            items.join(", ")
        }
    };
    for (position, name) in graph.topological_order().enumerate() {
        let deps = graph.dependencies(name.as_str()).unwrap_or_default();
        let dependents = graph.dependents(name.as_str()).unwrap_or_default();
        let sources = targets
            .iter()
            .find(|t| &t.name == name)
            .map(|t| t.sources.iter().map(ToString::to_string).collect())
            .unwrap_or_default();
        println!("  {}. {name}", position + 1);
        println!(
            "       deps:       {}",
            join(deps.iter().map(ToString::to_string).collect())
        );
        println!(
            "       dependents: {}",
            join(dependents.iter().map(ToString::to_string).collect())
        );
        println!("       sources:    {}", join(sources));
    }
}

fn store_verify(cli: &Cli) -> Result<Status> {
    let store = cli.open_store()?;
    let report = verify_store(&store)?;
    for corrupt in &report.objects.corrupted {
        println!(
            "CORRUPTED  object {}  (contents hash to {})",
            corrupt.expected, corrupt.actual
        );
    }
    for path in report
        .objects
        .unexpected
        .iter()
        .chain(&report.unexpected_snapshot_entries)
    {
        println!("UNEXPECTED {}", path.display());
    }
    for invalid in &report.invalid_snapshots {
        println!("INVALID    snapshot {}  ({})", invalid.id, invalid.reason);
    }
    for (id, problem) in &report.snapshot_problems {
        println!("{}  [snapshot {}]", describe_problem(problem), id.short());
    }
    println!(
        "objects:   {} intact, {} corrupted, {} unexpected entries",
        report.objects.valid.len(),
        report.objects.corrupted.len(),
        report.objects.unexpected.len() + report.unexpected_snapshot_entries.len()
    );
    println!(
        "snapshots: {} checked, {} invalid, {} broken source references",
        report.snapshots_checked,
        report.invalid_snapshots.len(),
        report.snapshot_problems.len()
    );
    if report.is_clean() {
        println!("store is intact");
        Ok(Status::Ok)
    } else {
        println!("store has integrity problems");
        Ok(Status::IntegrityFailure)
    }
}
