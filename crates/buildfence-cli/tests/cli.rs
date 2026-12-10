//! End-to-end tests of the `buildfence` binary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use buildfence_core::Digest;
use tempfile::TempDir;

const CONFIG: &str = r#"
[project]
name = "hello"
sources = ["abc.txt", "include/util.h", "src/util.c", "src/main.c"]

[[target]]
name = "util"
sources = ["src/util.c", "include/util.h"]

[[target]]
name = "app"
sources = ["src/main.c", "abc.txt"]
deps = ["util"]
"#;

struct Project {
    dir: TempDir,
}

impl Project {
    fn new(config: &str) -> Self {
        let project = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        project.write("buildfence.toml", config);
        project.write("abc.txt", "abc");
        project.write("include/util.h", "int util(void);\n");
        project.write("src/util.c", "int util(void) { return 1; }\n");
        project.write("src/main.c", "int main(void) { return util(); }\n");
        project
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_buildfence"))
            .arg("-C")
            .arg(self.dir.path())
            .args(args)
            .output()
            .expect("run buildfence");
        Run(output)
    }

    fn create_snapshot(&self) -> String {
        let run = self.run(&["snapshot", "create", "--json"]).success();
        let value: serde_json::Value = serde_json::from_str(&run.stdout()).unwrap();
        value["snapshot"].as_str().unwrap().to_owned()
    }
}

struct Run(Output);

impl Run {
    fn code(&self) -> i32 {
        self.0.status.code().expect("exit code")
    }

    fn stdout(&self) -> String {
        String::from_utf8(self.0.stdout.clone()).unwrap()
    }

    fn stderr(&self) -> String {
        String::from_utf8(self.0.stderr.clone()).unwrap()
    }

    fn success(self) -> Self {
        assert_eq!(
            self.code(),
            0,
            "stdout:\n{}\nstderr:\n{}",
            self.stdout(),
            self.stderr()
        );
        self
    }

    fn fails_with(self, code: i32) -> Self {
        assert_eq!(
            self.code(),
            code,
            "stdout:\n{}\nstderr:\n{}",
            self.stdout(),
            self.stderr()
        );
        self
    }
}

fn make_writable(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

fn object_path(project: &Project, digest_hex: &str) -> PathBuf {
    project
        .path(".buildfence/objects")
        .join(&digest_hex[..2])
        .join(digest_hex)
}

#[test]
fn check_reports_a_valid_project() {
    let project = Project::new(CONFIG);
    let out = project.run(&["check"]).success().stdout();
    assert!(out.contains("project hello"), "{out}");
    assert!(out.contains("4 declared, all present"), "{out}");
    assert!(out.contains("order:   util, app"), "{out}");
    assert!(out.trim_end().ends_with("ok"), "{out}");
}

#[test]
fn scan_prints_sha256sum_compatible_lines() {
    let project = Project::new(CONFIG);
    let out = project.run(&["scan"]).success().stdout();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4);
    // Published SHA-256 test vector for "abc".
    assert_eq!(
        lines[0],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  abc.txt"
    );
    let paths: Vec<&str> = lines.iter().map(|l| &l[66..]).collect();
    assert_eq!(
        paths,
        ["abc.txt", "include/util.h", "src/main.c", "src/util.c"]
    );

    let json: serde_json::Value =
        serde_json::from_str(&project.run(&["scan", "--json"]).success().stdout()).unwrap();
    assert_eq!(json[0]["path"], "abc.txt");
    assert_eq!(json[0]["size"], 3);
}

#[test]
fn snapshot_lifecycle() {
    let project = Project::new(CONFIG);
    let id = project.create_snapshot();
    assert_eq!(id.len(), 64);

    // Deterministic: same sources, same id, nothing new stored.
    let again = project
        .run(&["snapshot", "create", "--json"])
        .success()
        .stdout();
    let again: serde_json::Value = serde_json::from_str(&again).unwrap();
    assert_eq!(again["snapshot"], id.as_str());
    assert_eq!(again["new_objects"], 0);
    assert_eq!(again["manifest_newly_stored"], false);
    // The first capture waited for the just-written sources to age past the racy window;
    // nothing has changed since, so this one needs a single round.
    assert_eq!(again["capture"]["rounds"], 1);
    let human = project.run(&["snapshot", "create"]).success().stdout();
    assert!(
        human.contains("capture: consistent after 1 round (0 re-read"),
        "{human}"
    );

    let list = project.run(&["snapshot", "list"]).success().stdout();
    assert!(list.starts_with(&id), "{list}");
    assert!(list.contains("hello  4 sources  2 targets"), "{list}");

    // `show --json` prints the exact stored bytes, whose SHA-256 is the id. Prefixes resolve.
    let shown = project
        .run(&["snapshot", "show", &id[..8], "--json"])
        .success();
    let bytes = shown.0.stdout.clone();
    assert_eq!(Digest::of_bytes(&bytes).to_hex(), id);
    let stored = fs::read(project.path(&format!(".buildfence/snapshots/{id}.json"))).unwrap();
    assert_eq!(bytes, stored);

    let human = project.run(&["snapshot", "show", &id]).success().stdout();
    assert!(human.contains("abc.txt"), "{human}");

    let verified = project.run(&["snapshot", "verify", &id]).success().stdout();
    assert!(verified.contains("4 sources verified, ok"), "{verified}");
    let store = project.run(&["store", "verify"]).success().stdout();
    assert!(store.contains("store is intact"), "{store}");
}

#[test]
fn corruption_is_reported_with_exit_code_3() {
    let project = Project::new(CONFIG);
    let id = project.create_snapshot();
    let digest = Digest::of_bytes(b"int util(void) { return 1; }\n").to_hex();
    let object = object_path(&project, &digest);
    make_writable(&object);
    fs::write(&object, "int util(void) { return 2; }\n").unwrap();

    let out = project
        .run(&["snapshot", "verify", &id])
        .fails_with(3)
        .stdout();
    assert!(out.contains("CORRUPTED  src/util.c"), "{out}");
    assert!(out.contains("1 of 4 sources failed"), "{out}");

    let out = project.run(&["store", "verify"]).fails_with(3).stdout();
    assert!(
        out.contains(&format!("CORRUPTED  object {digest}")),
        "{out}"
    );
    assert!(out.contains("store has integrity problems"), "{out}");

    fs::remove_file(&object).unwrap();
    let out = project
        .run(&["snapshot", "verify", &id])
        .fails_with(3)
        .stdout();
    assert!(out.contains("MISSING    src/util.c"), "{out}");
}

#[test]
fn corrupted_manifest_is_reported_with_exit_code_3() {
    let project = Project::new(CONFIG);
    let id = project.create_snapshot();
    let manifest = project.path(&format!(".buildfence/snapshots/{id}.json"));
    make_writable(&manifest);
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, text.replace("\"hello\"", "\"hellp\"")).unwrap();

    let err = project
        .run(&["snapshot", "show", &id])
        .fails_with(3)
        .stderr();
    assert!(err.contains("corrupted"), "{err}");
    let list = project.run(&["snapshot", "list"]).fails_with(3).stdout();
    assert!(list.contains("INVALID"), "{list}");
    project.run(&["store", "verify"]).fails_with(3);
}

#[test]
fn missing_source_fails_and_records_nothing() {
    let project = Project::new(CONFIG);
    fs::remove_file(project.path("src/main.c")).unwrap();

    let err = project.run(&["check"]).fails_with(1).stderr();
    assert!(err.contains("source src/main.c does not exist"), "{err}");
    let err = project.run(&["snapshot", "create"]).fails_with(1).stderr();
    assert!(err.contains("source src/main.c does not exist"), "{err}");
    assert_eq!(project.run(&["snapshot", "list"]).success().stdout(), "");
}

#[test]
fn sources_that_keep_changing_fail_with_exit_code_4_and_record_nothing() {
    let project = Project::new(CONFIG);
    let path = project.path("src/main.c");
    let stop = AtomicBool::new(false);
    let run = thread::scope(|scope| {
        scope.spawn(|| {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                fs::write(&path, format!("int main(void) {{ return {n}; }}\n")).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
        });
        let run = project.run(&["snapshot", "create"]);
        stop.store(true, Ordering::Relaxed);
        run
    });
    let err = run.fails_with(4).stderr();
    assert!(err.contains("sources kept changing"), "{err}");
    assert!(err.contains("src/main.c"), "{err}");
    assert_eq!(project.run(&["snapshot", "list"]).success().stdout(), "");
}

#[test]
fn invalid_path_in_config_fails() {
    let project =
        Project::new(&CONFIG.replace("\"abc.txt\", \"include", "\"../abc.txt\", \"include"));
    let err = project.run(&["check"]).fails_with(1).stderr();
    assert!(err.contains("invalid source path \"../abc.txt\""), "{err}");
    assert!(err.contains("'..'"), "{err}");
}

#[test]
fn dependency_cycle_is_reported() {
    let cyclic = CONFIG.replace(
        "sources = [\"src/util.c\", \"include/util.h\"]",
        "sources = [\"src/util.c\", \"include/util.h\"]\ndeps = [\"app\"]",
    );
    let project = Project::new(&cyclic);
    let err = project.run(&["check"]).fails_with(1).stderr();
    assert!(
        err.contains("dependency cycle: app -> util -> app"),
        "{err}"
    );
    project.run(&["graph", "show"]).fails_with(1);
    project.run(&["snapshot", "create"]).fails_with(1);
}

#[test]
fn graph_show_from_config_and_from_snapshot() {
    let project = Project::new(CONFIG);
    let out = project.run(&["graph", "show"]).success().stdout();
    assert!(out.contains("2 targets, build order"), "{out}");
    let util = out.find("1. util").expect("util first");
    let app = out.find("2. app").expect("app second");
    assert!(util < app);

    let config_json: serde_json::Value =
        serde_json::from_str(&project.run(&["graph", "show", "--json"]).success().stdout())
            .unwrap();
    assert_eq!(config_json["order"], serde_json::json!(["util", "app"]));
    assert_eq!(
        config_json["targets"][0]["dependents"],
        serde_json::json!(["app"])
    );

    let id = project.create_snapshot();
    // Change the config afterwards: the snapshot keeps the graph it captured.
    project.write("buildfence.toml", &CONFIG.replace("deps = [\"util\"]", ""));
    let snap_json: serde_json::Value = serde_json::from_str(
        &project
            .run(&["graph", "show", "--snapshot", &id, "--json"])
            .success()
            .stdout(),
    )
    .unwrap();
    assert_eq!(snap_json["order"], config_json["order"]);
    assert_eq!(snap_json["targets"], config_json["targets"]);
    let now: serde_json::Value =
        serde_json::from_str(&project.run(&["graph", "show", "--json"]).success().stdout())
            .unwrap();
    assert_eq!(now["order"], serde_json::json!(["app", "util"]));
}

#[test]
fn diff_reports_the_modified_source() {
    let project = Project::new(CONFIG);
    let first = project.create_snapshot();
    project.write("src/util.c", "int util(void) { return 3; }\n");
    let second = project.create_snapshot();
    assert_ne!(first, second);
    let out = project
        .run(&["snapshot", "diff", &first, &second])
        .success()
        .stdout();
    assert!(out.contains("M  src/util.c"), "{out}");
    assert!(
        out.contains("0 added, 0 removed, 1 modified, 3 unchanged"),
        "{out}"
    );
}

#[test]
fn bad_snapshot_references_are_rejected() {
    let project = Project::new(CONFIG);
    let err = project.run(&["snapshot", "list"]).fails_with(1).stderr();
    assert!(err.contains("not a BuildFence store"), "{err}");

    let id = project.create_snapshot();
    let other = if id.starts_with("0000") {
        "ffff"
    } else {
        "0000"
    };
    let err = project
        .run(&["snapshot", "show", other])
        .fails_with(1)
        .stderr();
    assert!(err.contains("no snapshot matches"), "{err}");
    let err = project
        .run(&["snapshot", "show", "xyz"])
        .fails_with(1)
        .stderr();
    assert!(err.contains("invalid snapshot reference"), "{err}");
}
