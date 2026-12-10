//! Validated, project-relative source paths.
//!
//! A [`SourcePath`] is checked lexically, without touching the filesystem, so that one file has
//! exactly one spelling in configs and manifests. Filesystem checks (existence, file type,
//! symlinks, staying inside the project root) happen in [`crate::scanner`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::store::STORE_DIR_NAME;

/// A relative path to a source file, in canonical form.
///
/// Canonical form: components separated by a single `/`; no leading or trailing `/`; no empty,
/// `.` or `..` components; no backslashes or control characters; not inside the reserved
/// `.buildfence` directory. Ordering is byte-wise on the UTF-8 text, which makes sorted output
/// independent of locale and platform.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourcePath(String);

/// Reason a string is not a valid [`SourcePath`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// The path is the empty string.
    #[error("path is empty")]
    Empty,
    /// The path is longer than [`SourcePath::MAX_LEN`] bytes.
    #[error("path is longer than {max} bytes")]
    TooLong {
        /// Maximum allowed length in bytes.
        max: usize,
    },
    /// The path contains a control character (including NUL and newlines).
    #[error("path contains a control character")]
    ControlCharacter,
    /// The path contains a backslash.
    #[error("path contains '\\'; use '/' as the separator")]
    Backslash,
    /// The path is absolute (leading `/` or a drive prefix such as `C:`).
    #[error("path is absolute; source paths must be relative to the project root")]
    Absolute,
    /// The path has an empty component: a trailing `/` or a repeated `//`.
    #[error("path has an empty component (trailing or repeated '/')")]
    EmptyComponent,
    /// The path has a `.` component.
    #[error("path has a '.' component; write the path without it")]
    CurrentDir,
    /// The path has a `..` component.
    #[error("path has a '..' component, which could leave the project root")]
    ParentDir,
    /// The path is inside the store directory, which BuildFence reserves for itself.
    #[error("path is inside the reserved '{STORE_DIR_NAME}' directory")]
    Reserved,
}

impl SourcePath {
    /// Maximum length of a source path, in bytes.
    pub const MAX_LEN: usize = 4096;

    /// Validates `text` and returns it as a source path.
    pub fn parse(text: &str) -> Result<Self, PathError> {
        validate(text)?;
        Ok(Self(text.to_owned()))
    }

    /// The canonical text form.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path of this source on the local filesystem, below `root`.
    pub fn to_native(&self, root: &Path) -> PathBuf {
        let mut native = root.to_path_buf();
        native.extend(self.0.split('/'));
        native
    }
}

fn validate(text: &str) -> Result<(), PathError> {
    if text.is_empty() {
        return Err(PathError::Empty);
    }
    if text.len() > SourcePath::MAX_LEN {
        return Err(PathError::TooLong {
            max: SourcePath::MAX_LEN,
        });
    }
    if text.chars().any(char::is_control) {
        return Err(PathError::ControlCharacter);
    }
    if text.contains('\\') {
        return Err(PathError::Backslash);
    }
    if text.starts_with('/') || has_drive_prefix(text) {
        return Err(PathError::Absolute);
    }
    for (index, component) in text.split('/').enumerate() {
        match component {
            "" => return Err(PathError::EmptyComponent),
            "." => return Err(PathError::CurrentDir),
            ".." => return Err(PathError::ParentDir),
            STORE_DIR_NAME if index == 0 => return Err(PathError::Reserved),
            _ => {}
        }
    }
    Ok(())
}

/// `C:`, `c:foo`, ... would be drive-relative or absolute on Windows.
fn has_drive_prefix(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

impl FromStr for SourcePath {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for SourcePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for SourcePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Serialize for SourcePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SourcePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(|e| serde::de::Error::custom(format!("{text:?}: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_relative_paths() {
        for ok in [
            "a",
            "main.c",
            "src/main.c",
            "a/b/c/d.txt",
            ".hidden",
            "dir/.hidden",
            "..foo",
            "foo..",
            "x/.buildfence/not-reserved-below-top-level",
            "with space.txt",
            "ünïcödé/文件.rs",
            "ab:c",
        ] {
            assert_eq!(SourcePath::parse(ok).unwrap().as_str(), ok, "{ok:?}");
        }
    }

    #[test]
    fn rejects_invalid_paths() {
        let cases: &[(&str, PathError)] = &[
            ("", PathError::Empty),
            ("/etc/passwd", PathError::Absolute),
            ("/", PathError::Absolute),
            ("C:/Windows/win.ini", PathError::Absolute),
            ("c:relative", PathError::Absolute),
            ("..", PathError::ParentDir),
            ("../outside.txt", PathError::ParentDir),
            ("src/../../outside.txt", PathError::ParentDir),
            ("src/..", PathError::ParentDir),
            (".", PathError::CurrentDir),
            ("./src/main.c", PathError::CurrentDir),
            ("src/./main.c", PathError::CurrentDir),
            ("src//main.c", PathError::EmptyComponent),
            ("src/", PathError::EmptyComponent),
            ("src\\main.c", PathError::Backslash),
            ("..\\outside", PathError::Backslash),
            ("bad\0name", PathError::ControlCharacter),
            ("line\nbreak", PathError::ControlCharacter),
            ("tab\there", PathError::ControlCharacter),
            (".buildfence", PathError::Reserved),
            (".buildfence/objects/ab/cd", PathError::Reserved),
        ];
        for (input, expected) in cases {
            assert_eq!(
                SourcePath::parse(input).as_ref(),
                Err(expected),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn rejects_overlong_paths() {
        let long = "a/".repeat(SourcePath::MAX_LEN / 2) + "b";
        assert_eq!(
            SourcePath::parse(&long),
            Err(PathError::TooLong {
                max: SourcePath::MAX_LEN
            })
        );
    }

    #[test]
    fn orders_bytewise() {
        let mut paths: Vec<SourcePath> = ["b", "a/z", "a.c", "A", "a/b"]
            .iter()
            .map(|p| SourcePath::parse(p).unwrap())
            .collect();
        paths.sort();
        let sorted: Vec<&str> = paths.iter().map(SourcePath::as_str).collect();
        assert_eq!(sorted, ["A", "a.c", "a/b", "a/z", "b"]);
    }

    #[test]
    fn to_native_joins_components() {
        let p = SourcePath::parse("src/lib/util.c").unwrap();
        assert_eq!(
            p.to_native(Path::new("/project")),
            Path::new("/project").join("src").join("lib").join("util.c")
        );
    }

    #[test]
    fn deserialization_validates() {
        let ok: SourcePath = serde_json::from_str("\"src/a.c\"").unwrap();
        assert_eq!(ok.as_str(), "src/a.c");
        let err = serde_json::from_str::<SourcePath>("\"../a.c\"").unwrap_err();
        assert!(err.to_string().contains(".."), "{err}");
    }
}
