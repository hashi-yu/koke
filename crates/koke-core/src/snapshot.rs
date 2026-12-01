//! The immutable view of a repository that every rule reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path};

use ignore::WalkBuilder;

use crate::LoadError;
use crate::config::Config;
use crate::git::{GitPathHistory, load_git_history};
use crate::markdown::{ParsedDocument, parse_markdown};
use crate::types::{HistoryState, RepoPath};

/// Live files, parsed Markdown, and Git history, loaded once before analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySnapshot {
    /// Every non-ignored file and symlink.
    pub live_files: BTreeSet<RepoPath>,
    /// Every non-ignored directory.
    pub live_dirs: BTreeSet<RepoPath>,
    /// Parsed `.md` and `.markdown` files that are valid UTF-8.
    pub documents: BTreeMap<RepoPath, ParsedDocument>,
    pub history_state: HistoryState,
    pub git_paths: GitPathHistory,
}

/// Walks `root` (honoring `.gitignore`, skipping `.git`), parses Markdown, and reads Git history.
///
/// # Errors
///
/// Returns [`LoadError`] when `root` is not a readable directory, a file cannot be read, or a
/// Git query fails.
pub fn load_snapshot(root: &Path, _config: &Config) -> Result<RepositorySnapshot, LoadError> {
    let io_error = |source: io::Error| LoadError::Io {
        path: root.to_path_buf(),
        source,
    };
    if !fs::metadata(root).map_err(io_error)?.is_dir() {
        return Err(io_error(io::ErrorKind::NotADirectory.into()));
    }

    let mut live_files = BTreeSet::new();
    let mut live_dirs = BTreeSet::new();
    let mut documents = BTreeMap::new();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker {
        let entry = entry?;
        let Some(path) = repo_path(root, entry.path()) else {
            continue;
        };
        let file_type = entry.file_type();
        if file_type.is_some_and(|kind| kind.is_dir()) {
            live_dirs.insert(path);
            continue;
        }
        if file_type.is_some_and(|kind| kind.is_file()) && is_markdown(&path) {
            match fs::read_to_string(entry.path()) {
                Ok(source) => {
                    documents.insert(path.clone(), parse_markdown(path.clone(), &source));
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {}
                Err(source) => {
                    return Err(LoadError::Io {
                        path: entry.into_path(),
                        source,
                    });
                }
            }
        }
        live_files.insert(path);
    }

    let (history_state, git_paths) = load_git_history(root, &live_files)?;
    Ok(RepositorySnapshot {
        live_files,
        live_dirs,
        documents,
        history_state,
        git_paths,
    })
}

/// Converts a walked path to a `RepoPath`. Returns `None` for `root` itself and non-UTF-8 names.
fn repo_path(root: &Path, path: &Path) -> Option<RepoPath> {
    let segments = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    RepoPath::parse(&segments.join("/"))
}

fn is_markdown(path: &RepoPath) -> bool {
    Path::new(path.file_name())
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
        })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn write(root: &Path, relative: &str, contents: &[u8]) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn names(paths: &BTreeSet<RepoPath>) -> Vec<&str> {
        paths.iter().map(RepoPath::as_str).collect()
    }

    #[test]
    fn indexes_files_dirs_and_markdown() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write(root, "README.md", b"# Title\n");
        write(root, "docs/guide.MARKDOWN", b"[a](../README.md)\n");
        write(root, ".github/CONTRIBUTING.md", b"# Contributing\n");
        write(root, ".env.example", b"KEY=1\n");
        write(root, "src/main.rs", b"fn main() {}\n");
        write(root, "binary.md", b"\xff\xfe not utf-8");
        write(root, ".gitignore", b"target/\n*.log\n");
        write(root, "target/out.md", b"ignored\n");
        write(root, "debug.log", b"ignored\n");
        write(root, ".git/HEAD", b"not a real repository\n");

        let snapshot = load_snapshot(root, &Config::default()).unwrap();

        assert_eq!(
            names(&snapshot.live_files),
            [
                ".env.example",
                ".github/CONTRIBUTING.md",
                ".gitignore",
                "README.md",
                "binary.md",
                "docs/guide.MARKDOWN",
                "src/main.rs",
            ]
        );
        assert_eq!(names(&snapshot.live_dirs), [".github", "docs", "src"]);
        let documents: Vec<_> = snapshot.documents.keys().map(RepoPath::as_str).collect();
        assert_eq!(
            documents,
            [
                ".github/CONTRIBUTING.md",
                "README.md",
                "docs/guide.MARKDOWN"
            ]
        );
    }

    #[test]
    fn rejects_missing_root_and_files() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "file.md", b"");
        let config = Config::default();
        assert!(matches!(
            load_snapshot(&dir.path().join("missing"), &config),
            Err(LoadError::Io { .. })
        ));
        assert!(matches!(
            load_snapshot(&dir.path().join("file.md"), &config),
            Err(LoadError::Io { .. })
        ));
    }
}
