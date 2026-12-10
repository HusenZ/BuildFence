//! Requirement: missing files and invalid paths are rejected — and rejected before anything is
//! written to the store.

mod common;

use std::path::Path;

use buildfence_core::scanner::scan_sources;
use buildfence_core::snapshot::create_snapshot;
use buildfence_core::{
    CONFIG_FILE_NAME, ConfigError, PathError, ProjectConfig, ScanError, SnapshotError, SourceRoot,
};
use common::{CONFIG, FILES, Project, files_below};

fn snapshot_error(project: &Project) -> SnapshotError {
    create_snapshot(&project.config(), &project.source_root(), &project.store())
        .expect_err("snapshot must be rejected")
}

fn assert_store_untouched(project: &Project) {
    let store = project.store();
    assert!(
        store.list_snapshots().unwrap().is_empty(),
        "no snapshot may be recorded"
    );
    assert!(
        files_below(&project.store_dir().join("objects")).is_empty(),
        "no object may be written"
    );
    assert!(files_below(&project.store_dir().join("tmp")).is_empty());
}

#[test]
fn missing_source_is_rejected_before_anything_is_written() {
    // Every other source exists; the missing one sorts last, so ingestion would otherwise
    // already have written the others.
    let config = CONFIG.replace("\"src/main.c\"]", "\"src/main.c\", \"src/zz_missing.c\"]");
    let project = Project::new(&config, FILES);
    match snapshot_error(&project) {
        SnapshotError::Scan(ScanError::Missing(path)) => {
            assert_eq!(path.as_str(), "src/zz_missing.c")
        }
        other => panic!("expected Missing, got {other:?}"),
    }
    assert_store_untouched(&project);

    let config = project.config();
    assert!(matches!(
        scan_sources(&project.source_root(), config.sources()),
        Err(ScanError::Missing(_))
    ));
}

#[test]
fn deleted_source_is_rejected() {
    let project = Project::sample();
    std::fs::remove_file(project.path("src/core.c")).unwrap();
    match snapshot_error(&project) {
        SnapshotError::Scan(ScanError::Missing(path)) => assert_eq!(path.as_str(), "src/core.c"),
        other => panic!("expected Missing, got {other:?}"),
    }
    assert_store_untouched(&project);
}

#[test]
fn first_problem_is_reported_in_sorted_order() {
    let config = "[project]\nname = \"p\"\nsources = [\"z.txt\", \"m.txt\", \"a.txt\"]\n";
    let project = Project::new(config, &[("a.txt", b"a")]);
    match snapshot_error(&project) {
        SnapshotError::Scan(ScanError::Missing(path)) => assert_eq!(path.as_str(), "m.txt"),
        other => panic!("expected Missing(m.txt), got {other:?}"),
    }
}

#[test]
fn path_through_a_file_is_reported_missing() {
    let config = "[project]\nname = \"p\"\nsources = [\"a.txt/inner\"]\n";
    let project = Project::new(config, &[("a.txt", b"a file, not a directory")]);
    assert!(matches!(
        snapshot_error(&project),
        SnapshotError::Scan(ScanError::Missing(_))
    ));
}

#[test]
fn directory_declared_as_source_is_rejected() {
    let config = "[project]\nname = \"p\"\nsources = [\"src\"]\n";
    let project = Project::new(config, &[("src/a.c", b"a")]);
    assert!(matches!(
        snapshot_error(&project),
        SnapshotError::Scan(ScanError::NotARegularFile(_))
    ));
    assert_store_untouched(&project);
}

#[test]
fn invalid_paths_in_config_are_rejected_even_if_the_target_exists() {
    let project = Project::sample();
    // A real file just outside the project root, named after the (unique) temp directory.
    let name = format!(
        "{}-outside.txt",
        project.root().file_name().unwrap().to_str().unwrap()
    );
    let outside = project.root().parent().unwrap().join(&name);
    std::fs::write(&outside, b"secret").unwrap();
    let outside_abs = outside.to_str().unwrap().to_owned();

    let cases: Vec<(String, PathError)> = vec![
        (format!("../{name}"), PathError::ParentDir),
        (format!("src/../../{name}"), PathError::ParentDir),
        (outside_abs, PathError::Absolute),
        ("./src/main.c".into(), PathError::CurrentDir),
        ("src//main.c".into(), PathError::EmptyComponent),
        ("src/".into(), PathError::EmptyComponent),
        ("src\\main.c".into(), PathError::Backslash),
        ("".into(), PathError::Empty),
        (".buildfence/STORE_FORMAT".into(), PathError::Reserved),
    ];
    for (bad, expected) in cases {
        let config = format!("[project]\nname = \"p\"\nsources = [{bad:?}]\n");
        project.write(CONFIG_FILE_NAME, config.as_bytes());
        match ProjectConfig::load(&project.path(CONFIG_FILE_NAME)) {
            Err(ConfigError::InvalidSourcePath { path, source }) => {
                assert_eq!(path, bad);
                assert_eq!(source, expected, "{bad:?}");
            }
            other => panic!("{bad:?}: expected InvalidSourcePath, got {other:?}"),
        }
    }
    std::fs::remove_file(outside).unwrap();
}

#[test]
fn nonexistent_project_root_is_rejected() {
    assert!(matches!(
        SourceRoot::new(Path::new("/definitely/not/a/buildfence/root")),
        Err(ScanError::InvalidRoot { .. })
    ));
    let project = Project::sample();
    assert!(matches!(
        SourceRoot::new(&project.path("src/main.c")),
        Err(ScanError::RootNotDirectory(_))
    ));
}

#[cfg(unix)]
mod symlinks {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn symlinked_source_is_rejected() {
        let config = "[project]\nname = \"p\"\nsources = [\"link.c\"]\n";
        let project = Project::new(config, &[("real.c", b"int x;\n")]);
        symlink(project.path("real.c"), project.path("link.c")).unwrap();
        assert!(matches!(
            snapshot_error(&project),
            SnapshotError::Scan(ScanError::Symlink(_))
        ));
        assert_store_untouched(&project);
    }

    #[test]
    fn dangling_symlink_is_rejected() {
        let config = "[project]\nname = \"p\"\nsources = [\"dangling.c\"]\n";
        let project = Project::new(config, &[]);
        symlink(project.path("nowhere.c"), project.path("dangling.c")).unwrap();
        assert!(matches!(
            snapshot_error(&project),
            SnapshotError::Scan(ScanError::Symlink(_))
        ));
    }

    #[test]
    fn symlinked_directory_leading_outside_the_root_is_rejected() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        let config = "[project]\nname = \"p\"\nsources = [\"escape/secret.txt\"]\n";
        let project = Project::new(config, &[]);
        symlink(outside.path(), project.path("escape")).unwrap();
        assert!(matches!(
            snapshot_error(&project),
            SnapshotError::Scan(ScanError::EscapesRoot(_))
        ));
        assert_store_untouched(&project);
    }

    #[test]
    fn symlinked_directory_inside_the_root_is_allowed() {
        let config = "[project]\nname = \"p\"\nsources = [\"alias/a.c\"]\n";
        let project = Project::new(config, &[("real/a.c", b"int a;\n")]);
        symlink(project.path("real"), project.path("alias")).unwrap();
        let created = project.snapshot();
        assert_eq!(created.manifest.sources()[0].path.as_str(), "alias/a.c");
    }
}
