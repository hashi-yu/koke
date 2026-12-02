//! The immutable view of a repository that every rule reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path};

use ignore::WalkBuilder;

use crate::LoadError;
use crate::config::Config;
use crate::git::{
    EnvKeyHistory, GitPathHistory, SymbolHistory, env_template_files, load_env_history,
    load_git_history, load_symbol_history,
};
use crate::manifest::ManifestIndex;
use crate::markdown::{ParsedDocument, parse_markdown};
use crate::rules::is_test_fixture;
use crate::types::{HistoryState, RepoPath, RuleId};

/// Live files, parsed Markdown, manifests, and Git history, loaded once before analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySnapshot {
    /// Every non-ignored file and symlink.
    pub live_files: BTreeSet<RepoPath>,
    /// Every non-ignored directory.
    pub live_dirs: BTreeSet<RepoPath>,
    /// Parsed `.md` and `.markdown` files that are valid UTF-8.
    pub documents: BTreeMap<RepoPath, ParsedDocument>,
    /// The source each of `documents` was parsed from, which diagnostic spans address.
    pub document_sources: BTreeMap<RepoPath, String>,
    pub manifests: ManifestIndex,
    pub history_state: HistoryState,
    pub git_paths: GitPathHistory,
    /// Keys removed from env templates such as `.env.example`, and the document lines that
    /// still name them. Empty when `stale-env` is off.
    pub git_env_keys: EnvKeyHistory,
    /// Symbols that inline code refers to and whose definition was removed from a Rust,
    /// TypeScript, or JavaScript file, with the document lines that name them and predate the
    /// removal. Empty when `stale-symbol` is off.
    pub git_symbols: SymbolHistory,
}

/// Walks `root` (honoring `.gitignore`, skipping `.git`), parses Markdown and manifests, and reads
/// Git history of paths, env templates, and code symbols.
///
/// # Errors
///
/// Returns [`LoadError`] when `root` is not a readable directory, a file cannot be read, or a
/// Git query fails.
pub fn load_snapshot(root: &Path, config: &Config) -> Result<RepositorySnapshot, LoadError> {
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
    let mut document_sources = BTreeMap::new();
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
                    document_sources.insert(path.clone(), source);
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

    // An unreadable manifest is indexed as incomplete or absent, so rules skip it.
    let manifest_sources = ManifestIndex::source_files(&live_files)
        .filter_map(|path| {
            let source = fs::read_to_string(root.join(path.as_str())).ok()?;
            Some((path.clone(), source))
        })
        .collect();
    let manifests = ManifestIndex::build(&live_files, &manifest_sources);
    let (history_state, git_paths) = load_git_history(root, &live_files)?;
    let git_env_keys = if config.is_enabled(RuleId::StaleEnv) {
        load_env_history(
            root,
            history_state,
            &env_template_files(&live_files),
            live_files.iter().filter(|path| !is_markdown(path)),
            documents.keys().filter(|path| {
                !config.is_document_excluded(path) && !config.is_stale_env_excluded(path)
            }),
        )?
    } else {
        EnvKeyHistory::default()
    };
    let git_symbols = if config.is_enabled(RuleId::StaleSymbol) {
        load_symbol_history(
            root,
            history_state,
            live_files.iter().filter(|path| !is_markdown(path)),
            documents.values().filter(|doc| {
                !config.is_document_excluded(&doc.path)
                    && !config.is_stale_symbol_excluded(&doc.path)
                    && !is_test_fixture(&doc.path)
            }),
        )?
    } else {
        SymbolHistory::default()
    };
    Ok(RepositorySnapshot {
        live_files,
        live_dirs,
        documents,
        document_sources,
        manifests,
        history_state,
        git_paths,
        git_env_keys,
        git_symbols,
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

/// Returns whether `path` names a Markdown file (`.md` or `.markdown`, ignoring case).
#[must_use]
pub fn is_markdown(path: &RepoPath) -> bool {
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
        assert_eq!(
            snapshot.document_sources[&RepoPath::parse("docs/guide.MARKDOWN").unwrap()],
            "[a](../README.md)\n"
        );
        assert!(
            snapshot
                .document_sources
                .keys()
                .eq(snapshot.documents.keys())
        );
        assert_eq!(snapshot.manifests, ManifestIndex::default());
    }

    #[test]
    fn indexes_root_manifests() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write(root, "package.json", br#"{"scripts": {"build": "tsc"}}"#);
        write(root, "Makefile", b"test:\n\tcargo test\n");
        write(root, "justfile", b"\xff not utf-8:\n");
        write(root, "Cargo.toml", b"[workspace]\nmembers = [\"cli\"]\n");
        write(root, "cli/Cargo.toml", b"[package]\nname = \"app\"\n");
        write(root, "cli/src/main.rs", b"fn main() {}\n");

        let manifests = load_snapshot(root, &Config::default()).unwrap().manifests;

        let scripts = manifests.package_json.unwrap().scripts;
        assert_eq!(scripts.into_iter().collect::<Vec<_>>(), ["build"]);
        let makefile = manifests.makefile.unwrap();
        assert_eq!(makefile.targets.into_iter().collect::<Vec<_>>(), ["test"]);
        assert!(!manifests.justfile.unwrap().is_complete);
        let cargo = manifests.cargo_toml.unwrap();
        assert_eq!(cargo.bins.into_iter().collect::<Vec<_>>(), ["app"]);
        assert!(cargo.is_complete);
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
