//! Names, target definitions, and the validation shared by configs and manifests.

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::graph::{DependencyGraph, GraphError};
use crate::path::SourcePath;

/// Maximum length of a project or target name, in bytes.
pub const MAX_NAME_LEN: usize = 128;

/// Reason a string is not a valid project or target name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// The name is empty.
    #[error("name is empty")]
    Empty,
    /// The name is longer than [`MAX_NAME_LEN`] bytes.
    #[error("name is longer than {MAX_NAME_LEN} bytes")]
    TooLong,
    /// The first character is not an ASCII letter, digit or `_`.
    #[error("name must start with an ASCII letter, digit or '_', found {0:?}")]
    InvalidStart(char),
    /// The name contains a character outside `[A-Za-z0-9_.-]`.
    #[error("name may only contain ASCII letters, digits, '_', '.' and '-', found {0:?}")]
    InvalidChar(char),
}

/// Checks a project or target name: `[A-Za-z0-9_][A-Za-z0-9_.-]*`, at most 128 bytes.
///
/// Names are kept this narrow because later phases use them in file and directory names.
pub fn validate_name(name: &str) -> Result<(), NameError> {
    let mut chars = name.chars();
    let first = chars.next().ok_or(NameError::Empty)?;
    if name.len() > MAX_NAME_LEN {
        return Err(NameError::TooLong);
    }
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return Err(NameError::InvalidStart(first));
    }
    if let Some(bad) = chars.find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    {
        return Err(NameError::InvalidChar(bad));
    }
    Ok(())
}

/// The name of a build target.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetName(String);

impl TargetName {
    /// Validates `name` and returns it as a target name.
    pub fn parse(name: &str) -> Result<Self, NameError> {
        validate_name(name)?;
        Ok(Self(name.to_owned()))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for TargetName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for TargetName {
    type Err = NameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TargetName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for TargetName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Serialize for TargetName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for TargetName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(|e| serde::de::Error::custom(format!("{text:?}: {e}")))
    }
}

/// A build target: the sources it reads and the targets it depends on.
///
/// Targets are recorded and their graph validated; nothing executes them yet (phase 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSpec {
    /// Unique target name.
    pub name: TargetName,
    /// Declared project sources this target reads.
    pub sources: Vec<SourcePath>,
    /// Targets that must be built before this one.
    pub deps: Vec<TargetName>,
}

impl TargetSpec {
    /// Returns the target with its sources and dependencies sorted.
    pub fn normalized(mut self) -> Self {
        self.sources.sort();
        self.deps.sort();
        self
    }
}

/// A project definition that is internally inconsistent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    /// The project name is invalid.
    #[error("invalid project name {name:?}: {source}")]
    InvalidProjectName {
        /// The rejected name.
        name: String,
        /// Why it was rejected.
        source: NameError,
    },
    /// A source path is declared more than once.
    #[error("source {0} is declared more than once")]
    DuplicateSource(SourcePath),
    /// A target lists the same source more than once.
    #[error("target {target} lists source {path} more than once")]
    DuplicateTargetSource {
        /// The target.
        target: TargetName,
        /// The repeated source.
        path: SourcePath,
    },
    /// A target reads a source that is not declared in the project's source list.
    #[error("target {target} reads {path}, which is not a declared project source")]
    UndeclaredSource {
        /// The target.
        target: TargetName,
        /// The undeclared source.
        path: SourcePath,
    },
    /// The target dependency graph is invalid.
    #[error(transparent)]
    Graph(#[from] GraphError),
}

/// Validates a whole project definition and returns its dependency graph.
///
/// Checks the project name, that sources are unique, that every target only reads declared
/// sources (each at most once), and that the dependency graph is valid (see
/// [`DependencyGraph::new`]). Errors are deterministic: the first problem in sorted order wins.
pub fn validate_spec<'a>(
    project: &str,
    sources: impl IntoIterator<Item = &'a SourcePath>,
    targets: &[TargetSpec],
) -> Result<DependencyGraph, SpecError> {
    validate_name(project).map_err(|source| SpecError::InvalidProjectName {
        name: project.to_owned(),
        source,
    })?;

    let mut declared = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for path in sources {
        if !declared.insert(path) {
            duplicates.insert(path);
        }
    }
    if let Some(dup) = duplicates.first() {
        return Err(SpecError::DuplicateSource((*dup).clone()));
    }

    let mut sorted_targets: Vec<&TargetSpec> = targets.iter().collect();
    sorted_targets.sort_by(|a, b| a.name.cmp(&b.name));
    for target in sorted_targets {
        let mut seen = BTreeSet::new();
        let mut reads: Vec<&SourcePath> = target.sources.iter().collect();
        reads.sort();
        for path in reads {
            if !seen.insert(path) {
                return Err(SpecError::DuplicateTargetSource {
                    target: target.name.clone(),
                    path: path.clone(),
                });
            }
            if !declared.contains(path) {
                return Err(SpecError::UndeclaredSource {
                    target: target.name.clone(),
                    path: path.clone(),
                });
            }
        }
    }

    Ok(DependencyGraph::from_specs(targets)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> SourcePath {
        SourcePath::parse(s).unwrap()
    }

    fn t(name: &str, sources: &[&str], deps: &[&str]) -> TargetSpec {
        TargetSpec {
            name: TargetName::parse(name).unwrap(),
            sources: sources.iter().map(|s| p(s)).collect(),
            deps: deps.iter().map(|d| TargetName::parse(d).unwrap()).collect(),
        }
    }

    #[test]
    fn names() {
        for ok in ["a", "app", "util.o", "lib-core_2", "_private", "9lives"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        assert_eq!(validate_name(""), Err(NameError::Empty));
        assert_eq!(validate_name(".hidden"), Err(NameError::InvalidStart('.')));
        assert_eq!(validate_name("-flag"), Err(NameError::InvalidStart('-')));
        assert_eq!(validate_name("has space"), Err(NameError::InvalidChar(' ')));
        assert_eq!(validate_name("a/b"), Err(NameError::InvalidChar('/')));
        assert_eq!(validate_name(&"x".repeat(129)), Err(NameError::TooLong));
        assert!(validate_name(&"x".repeat(128)).is_ok());
    }

    #[test]
    fn accepts_consistent_spec() {
        let sources = [p("a.c"), p("b.c")];
        let targets = [t("a", &["a.c"], &[]), t("b", &["b.c", "a.c"], &["a"])];
        let graph = validate_spec("demo", &sources, &targets).unwrap();
        assert_eq!(graph.len(), 2);
    }

    #[test]
    fn rejects_duplicate_sources() {
        let sources = [p("a.c"), p("b.c"), p("a.c")];
        assert_eq!(
            validate_spec("demo", &sources, &[]),
            Err(SpecError::DuplicateSource(p("a.c")))
        );
    }

    #[test]
    fn rejects_undeclared_and_repeated_target_sources() {
        let sources = [p("a.c")];
        assert_eq!(
            validate_spec("demo", &sources, &[t("x", &["missing.c"], &[])]),
            Err(SpecError::UndeclaredSource {
                target: TargetName::parse("x").unwrap(),
                path: p("missing.c"),
            })
        );
        assert_eq!(
            validate_spec("demo", &sources, &[t("x", &["a.c", "a.c"], &[])]),
            Err(SpecError::DuplicateTargetSource {
                target: TargetName::parse("x").unwrap(),
                path: p("a.c"),
            })
        );
    }

    #[test]
    fn rejects_invalid_project_name() {
        assert!(matches!(
            validate_spec("bad name", &[], &[]),
            Err(SpecError::InvalidProjectName { .. })
        ));
    }
}
