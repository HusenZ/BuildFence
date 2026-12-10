//! Shared helpers for integration tests: temporary projects on disk, and an in-memory
//! filesystem for deterministic capture tests.
#![allow(dead_code)]

pub mod memfs;

use std::fs;
use std::path::{Path, PathBuf};

use buildfence_core::snapshot::create_snapshot;
use buildfence_core::{
    CONFIG_FILE_NAME, CreatedSnapshot, ObjectStore, ProjectConfig, STORE_DIR_NAME, SourceRoot,
};
use tempfile::TempDir;

/// Config used by most tests: four sources, three targets (`app` -> `core` -> `util`).
pub const CONFIG: &str = r#"
[project]
name = "sample"
sources = ["include/util.h", "src/util.c", "src/core.c", "src/main.c"]

[[target]]
name = "util"
sources = ["src/util.c", "include/util.h"]

[[target]]
name = "core"
sources = ["src/core.c"]
deps = ["util"]

[[target]]
name = "app"
sources = ["src/main.c"]
deps = ["core", "util"]
"#;

pub const FILES: &[(&str, &[u8])] = &[
    ("include/util.h", b"int util(void);\n"),
    ("src/util.c", b"int util(void) { return 1; }\n"),
    ("src/core.c", b"int core(void) { return util() + 1; }\n"),
    ("src/main.c", b"int main(void) { return core(); }\n"),
];

/// A project in a temporary directory.
pub struct Project {
    dir: TempDir,
}

impl Project {
    pub fn new(config: &str, files: &[(&str, &[u8])]) -> Self {
        let project = Self {
            dir: tempfile::tempdir().expect("create temp dir"),
        };
        project.write(CONFIG_FILE_NAME, config.as_bytes());
        for (path, contents) in files {
            project.write(path, contents);
        }
        project
    }

    pub fn sample() -> Self {
        Self::new(CONFIG, FILES)
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    pub fn write(&self, rel: &str, contents: &[u8]) {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    pub fn config(&self) -> ProjectConfig {
        ProjectConfig::load(&self.path(CONFIG_FILE_NAME)).expect("valid config")
    }

    pub fn source_root(&self) -> SourceRoot {
        SourceRoot::new(self.root()).unwrap()
    }

    pub fn store_dir(&self) -> PathBuf {
        self.path(STORE_DIR_NAME)
    }

    pub fn store(&self) -> ObjectStore {
        ObjectStore::init(&self.store_dir()).unwrap()
    }

    pub fn snapshot(&self) -> CreatedSnapshot {
        create_snapshot(&self.config(), &self.source_root(), &self.store()).expect("snapshot")
    }
}

/// Stored objects are read-only; tests that deliberately damage them must undo that first.
pub fn make_writable(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

/// Files directly inside a directory (used to check the staging area is left empty).
pub fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default();
    found.sort();
    found
}

/// Every file below a directory, recursively, sorted.
pub fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in entries(&next) {
            if entry.is_dir() {
                pending.push(entry);
            } else {
                out.push(entry);
            }
        }
    }
    out.sort();
    out
}
