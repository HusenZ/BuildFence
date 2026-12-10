//! Loading and validating `buildfence.toml`.
//!
//! ```toml
//! [project]
//! name = "hello"
//! sources = ["include/util.h", "src/util.c", "src/main.c"]
//!
//! [[target]]
//! name = "util"
//! sources = ["src/util.c", "include/util.h"]
//!
//! [[target]]
//! name = "app"
//! sources = ["src/main.c"]
//! deps = ["util"]
//! ```
//!
//! Sources are listed explicitly (no globs) so that the set of inputs is exact and a missing file
//! is always an error. A loaded [`ProjectConfig`] is fully validated: paths are canonical, names
//! are valid, targets only read declared sources, and the dependency graph is acyclic. Whether
//! the files exist is checked when the project is scanned, not when the config is loaded.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::graph::DependencyGraph;
use crate::path::{PathError, SourcePath};
use crate::spec::{NameError, SpecError, TargetName, TargetSpec, validate_spec};

/// Default config file name, looked up in the project root.
pub const CONFIG_FILE_NAME: &str = "buildfence.toml";

/// Error loading a project configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The config file could not be read.
    #[error("cannot read config file {path}: {source}")]
    Read {
        /// The config file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The file is not valid TOML or does not have the expected structure.
    #[error("invalid config: {0}")]
    Parse(#[from] toml::de::Error),
    /// A path in `project.sources` is invalid.
    #[error("invalid source path {path:?} in project.sources: {source}")]
    InvalidSourcePath {
        /// The rejected path text.
        path: String,
        /// Why it was rejected.
        source: PathError,
    },
    /// A path in a target's `sources` is invalid.
    #[error("invalid source path {path:?} in target {target:?}: {source}")]
    InvalidTargetSourcePath {
        /// The target, as written.
        target: String,
        /// The rejected path text.
        path: String,
        /// Why it was rejected.
        source: PathError,
    },
    /// A target name, or a name in a target's `deps`, is invalid.
    #[error("invalid target name {name:?}: {source}")]
    InvalidTargetName {
        /// The rejected name.
        name: String,
        /// Why it was rejected.
        source: NameError,
    },
    /// The configuration is internally inconsistent.
    #[error(transparent)]
    Spec(#[from] SpecError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    project: RawProject,
    #[serde(default, rename = "target")]
    targets: Vec<RawTarget>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProject {
    name: String,
    sources: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    name: String,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default)]
    deps: Vec<String>,
}

/// A validated project configuration.
#[derive(Debug, Clone)]
pub struct ProjectConfig {
    name: String,
    sources: Vec<SourcePath>,
    targets: Vec<TargetSpec>,
    graph: DependencyGraph,
}

impl ProjectConfig {
    /// Reads and validates a config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&text)
    }

    /// Parses and validates config text.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(text)?;

        let mut sources = Vec::with_capacity(raw.project.sources.len());
        for path in &raw.project.sources {
            let parsed =
                SourcePath::parse(path).map_err(|source| ConfigError::InvalidSourcePath {
                    path: path.clone(),
                    source,
                })?;
            sources.push(parsed);
        }

        let mut targets = Vec::with_capacity(raw.targets.len());
        for target in raw.targets {
            let name = parse_name(&target.name)?;
            let mut target_sources = Vec::with_capacity(target.sources.len());
            for path in &target.sources {
                let parsed = SourcePath::parse(path).map_err(|source| {
                    ConfigError::InvalidTargetSourcePath {
                        target: target.name.clone(),
                        path: path.clone(),
                        source,
                    }
                })?;
                target_sources.push(parsed);
            }
            let deps = target
                .deps
                .iter()
                .map(|d| parse_name(d))
                .collect::<Result<Vec<_>, _>>()?;
            targets.push(TargetSpec {
                name,
                sources: target_sources,
                deps,
            });
        }

        let graph = validate_spec(&raw.project.name, &sources, &targets)?;
        sources.sort();
        let mut targets: Vec<TargetSpec> =
            targets.into_iter().map(TargetSpec::normalized).collect();
        targets.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(Self {
            name: raw.project.name,
            sources,
            targets,
            graph,
        })
    }

    /// The project name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Declared project sources, sorted.
    pub fn sources(&self) -> &[SourcePath] {
        &self.sources
    }

    /// Targets, sorted by name, each with sorted sources and dependencies.
    pub fn targets(&self) -> &[TargetSpec] {
        &self.targets
    }

    /// The validated dependency graph of the targets.
    pub fn graph(&self) -> &DependencyGraph {
        &self.graph
    }
}

fn parse_name(name: &str) -> Result<TargetName, ConfigError> {
    TargetName::parse(name).map_err(|source| ConfigError::InvalidTargetName {
        name: name.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::GraphError;

    const VALID: &str = r#"
        [project]
        name = "hello"
        sources = ["src/main.c", "include/util.h", "src/util.c"]

        [[target]]
        name = "util"
        sources = ["src/util.c", "include/util.h"]

        [[target]]
        name = "app"
        sources = ["src/main.c"]
        deps = ["util"]
    "#;

    #[test]
    fn loads_valid_config() {
        let config = ProjectConfig::from_toml_str(VALID).unwrap();
        assert_eq!(config.name(), "hello");
        let sources: Vec<&str> = config.sources().iter().map(SourcePath::as_str).collect();
        assert_eq!(sources, ["include/util.h", "src/main.c", "src/util.c"]);
        let targets: Vec<&str> = config.targets().iter().map(|t| t.name.as_str()).collect();
        assert_eq!(targets, ["app", "util"]);
        assert_eq!(
            config.targets()[1].sources,
            [
                SourcePath::parse("include/util.h").unwrap(),
                SourcePath::parse("src/util.c").unwrap()
            ]
        );
        let order: Vec<&str> = config
            .graph()
            .topological_order()
            .map(|t| t.as_str())
            .collect();
        assert_eq!(order, ["util", "app"]);
    }

    #[test]
    fn targets_are_optional() {
        let config =
            ProjectConfig::from_toml_str("[project]\nname = \"p\"\nsources = [\"a.txt\"]\n")
                .unwrap();
        assert!(config.targets().is_empty());
        assert!(config.graph().is_empty());
    }

    #[test]
    fn rejects_unknown_fields_and_missing_sections() {
        let unknown = VALID.replace("name = \"hello\"", "name = \"hello\"\nglob = \"**\"");
        assert!(matches!(
            ProjectConfig::from_toml_str(&unknown),
            Err(ConfigError::Parse(_))
        ));
        assert!(matches!(
            ProjectConfig::from_toml_str("[[target]]\nname = \"a\"\n"),
            Err(ConfigError::Parse(_))
        ));
        assert!(matches!(
            ProjectConfig::from_toml_str("this is not toml"),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn rejects_invalid_source_paths() {
        for bad in [
            "/etc/passwd",
            "../secret",
            "src/../../x",
            "./src/main.c",
            "src//a",
        ] {
            let text = format!("[project]\nname = \"p\"\nsources = [{bad:?}]\n");
            match ProjectConfig::from_toml_str(&text) {
                Err(ConfigError::InvalidSourcePath { path, .. }) => assert_eq!(path, bad),
                other => panic!("{bad}: expected InvalidSourcePath, got {other:?}"),
            }
        }
        let text = "[project]\nname = \"p\"\nsources = [\"a\"]\n\
                    [[target]]\nname = \"t\"\nsources = [\"../a\"]\n";
        assert!(matches!(
            ProjectConfig::from_toml_str(text),
            Err(ConfigError::InvalidTargetSourcePath { .. })
        ));
    }

    #[test]
    fn rejects_inconsistent_targets() {
        let undeclared = VALID.replace("sources = [\"src/main.c\"]", "sources = [\"src/other.c\"]");
        assert!(matches!(
            ProjectConfig::from_toml_str(&undeclared),
            Err(ConfigError::Spec(SpecError::UndeclaredSource { .. }))
        ));

        let unknown_dep = VALID.replace("deps = [\"util\"]", "deps = [\"utils\"]");
        assert!(matches!(
            ProjectConfig::from_toml_str(&unknown_dep),
            Err(ConfigError::Spec(SpecError::Graph(
                GraphError::UnknownDependency { .. }
            )))
        ));

        let bad_name = VALID.replace("name = \"app\"", "name = \"my app\"");
        assert!(matches!(
            ProjectConfig::from_toml_str(&bad_name),
            Err(ConfigError::InvalidTargetName { .. })
        ));

        let duplicate = VALID.replace("name = \"app\"", "name = \"util\"");
        assert!(matches!(
            ProjectConfig::from_toml_str(&duplicate),
            Err(ConfigError::Spec(SpecError::Graph(
                GraphError::DuplicateTarget(_)
            )))
        ));
    }

    #[test]
    fn rejects_dependency_cycles() {
        let cyclic = format!("{VALID}\n[[target]]\nname = \"gen\"\ndeps = [\"app\"]\n").replace(
            "sources = [\"src/util.c\", \"include/util.h\"]",
            "sources = [\"src/util.c\"]\ndeps = [\"gen\"]",
        );
        match ProjectConfig::from_toml_str(&cyclic) {
            Err(ConfigError::Spec(SpecError::Graph(GraphError::Cycle(c)))) => {
                assert_eq!(c.to_string(), "app -> util -> gen -> app");
            }
            other => panic!("expected cycle, got {other:?}"),
        }
    }

    #[test]
    fn load_reports_missing_file() {
        let err =
            ProjectConfig::load(Path::new("/definitely/not/here/buildfence.toml")).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }));
    }
}
