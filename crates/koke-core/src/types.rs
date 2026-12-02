//! Core value types shared by the indexer, rules, and front ends.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Normalized repository-relative POSIX path.
///
/// Invariants: non-empty, `/`-separated, no leading `/`, and no empty, `.`, or `..` segments.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoPath(String);

impl RepoPath {
    /// Parses a repository-relative path, resolving `.` and `..` segments lexically.
    ///
    /// Returns `None` for absolute paths, paths that escape the repository root, and paths that
    /// normalize to the root itself.
    #[must_use]
    pub fn parse(path: &str) -> Option<Self> {
        if path.starts_with('/') {
            return None;
        }
        Self::normalize(Vec::new(), path)
    }

    /// Resolves `relative` against `base_dir` (`None` means the repository root).
    ///
    /// A leading `/` resolves from the repository root, matching how GitHub renders links in
    /// Markdown. Returns `None` when the result escapes the root or is the root itself.
    #[must_use]
    pub fn join_relative(base_dir: Option<&RepoPath>, relative: &str) -> Option<Self> {
        if let Some(from_root) = relative.strip_prefix('/') {
            return Self::normalize(Vec::new(), from_root);
        }
        let base = base_dir.map_or_else(Vec::new, |dir| dir.0.split('/').collect());
        Self::normalize(base, relative)
    }

    fn normalize<'a>(mut segments: Vec<&'a str>, relative: &'a str) -> Option<Self> {
        for segment in relative.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop()?;
                }
                _ => segments.push(segment),
            }
        }
        (!segments.is_empty()).then(|| Self(segments.join("/")))
    }

    /// Returns the path as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the parent directory, or `None` for a path directly under the root.
    #[must_use]
    pub fn parent(&self) -> Option<RepoPath> {
        self.0
            .rsplit_once('/')
            .map(|(parent, _)| Self(parent.to_owned()))
    }

    /// Returns every ancestor directory, nearest first.
    pub fn ancestors(&self) -> impl Iterator<Item = RepoPath> {
        std::iter::successors(self.parent(), RepoPath::parent)
    }

    /// Returns the final path segment.
    #[must_use]
    pub fn file_name(&self) -> &str {
        self.0.rsplit_once('/').map_or(&self.0, |(_, name)| name)
    }

    /// Spells this path relative to `base_dir` (`None` means the repository root).
    #[must_use]
    pub fn relative_to(&self, base_dir: Option<&RepoPath>) -> String {
        let target: Vec<&str> = self.0.split('/').collect();
        let base: Vec<&str> = base_dir.map_or_else(Vec::new, |dir| dir.0.split('/').collect());
        let shared = target
            .iter()
            .zip(&base)
            .take_while(|(left, right)| left == right)
            .count();
        let mut parts = vec![".."; base.len() - shared];
        parts.extend_from_slice(&target[shared..]);
        parts.join("/")
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One-based line and column. Columns count Unicode scalar values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LineCol {
    pub line: usize,
    pub column: usize,
}

/// A half-open byte range in a source file together with its line/column endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SourceSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub start: LineCol,
    pub end: LineCol,
}

/// How much Git history backs deletion and rename evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryState {
    Complete,
    Shallow,
    NoGit,
}

/// Identifier of a koke rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuleId {
    BrokenLink,
    StalePath,
    StaleCommand,
    StaleEnv,
    StaleSymbol,
}

impl RuleId {
    /// Every rule, in declaration order.
    pub const ALL: [RuleId; 5] = [
        RuleId::BrokenLink,
        RuleId::StalePath,
        RuleId::StaleCommand,
        RuleId::StaleEnv,
        RuleId::StaleSymbol,
    ];

    /// Returns the kebab-case identifier used in output, config, and suppression comments.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            RuleId::BrokenLink => "broken-link",
            RuleId::StalePath => "stale-path",
            RuleId::StaleCommand => "stale-command",
            RuleId::StaleEnv => "stale-env",
            RuleId::StaleSymbol => "stale-symbol",
        }
    }

    /// Parses a kebab-case rule identifier.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|rule| rule.as_str() == id)
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

/// The fact that proves a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    LinkTargetMissing {
        target: String,
    },
    HeadingMissing {
        target_file: RepoPath,
        anchor: String,
        suggestion: Option<String>,
    },
    PathRenamed {
        old_path: RepoPath,
        new_path: RepoPath,
        commit: String,
    },
    PathDeleted {
        path: RepoPath,
        commit: String,
    },
    CommandMissing {
        manifest: RepoPath,
        runner: String,
        command: String,
    },
    EnvKeyRemoved {
        key: String,
        env_file: RepoPath,
        commit: String,
    },
    SymbolRemoved {
        symbol: String,
        source_file: RepoPath,
        commit: String,
    },
}

/// Replaces the text covered by `span` with `replacement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TextEdit {
    pub span: SourceSpan,
    pub replacement: String,
}

/// A single finding in a Markdown file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub file: RepoPath,
    pub rule: RuleId,
    pub severity: Severity,
    pub span: SourceSpan,
    pub message: String,
    pub evidence: Evidence,
    pub fix: Option<TextEdit>,
}

/// A report-level caveat that does not count as a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReportWarning {
    ShallowGitHistory { message: String },
}

/// The result of checking a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    pub history_state: HistoryState,
    pub checked_files: usize,
    pub warnings: Vec<ReportWarning>,
    pub diagnostics: Vec<Diagnostic>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    #[test]
    fn parse_normalizes_dot_segments_and_separators() {
        assert_eq!(
            path("docs/./guide//intro.md").as_str(),
            "docs/guide/intro.md"
        );
        assert_eq!(path("docs/../README.md").as_str(), "README.md");
        assert_eq!(path("docs/").as_str(), "docs");
    }

    #[test]
    fn parse_rejects_absolute_escaping_and_root_paths() {
        assert_eq!(RepoPath::parse("/etc/passwd"), None);
        assert_eq!(RepoPath::parse("../outside.md"), None);
        assert_eq!(RepoPath::parse("docs/../../outside.md"), None);
        assert_eq!(RepoPath::parse(""), None);
        assert_eq!(RepoPath::parse("."), None);
        assert_eq!(RepoPath::parse("docs/.."), None);
    }

    #[test]
    fn join_relative_resolves_against_base_directory() {
        let docs = path("docs/guide");
        assert_eq!(
            RepoPath::join_relative(Some(&docs), "../api.md"),
            Some(path("docs/api.md"))
        );
        assert_eq!(
            RepoPath::join_relative(Some(&docs), "./setup.md"),
            Some(path("docs/guide/setup.md"))
        );
        assert_eq!(
            RepoPath::join_relative(None, "README.md"),
            Some(path("README.md"))
        );
    }

    #[test]
    fn join_relative_treats_leading_slash_as_repository_root() {
        let docs = path("docs");
        assert_eq!(
            RepoPath::join_relative(Some(&docs), "/src/lib.rs"),
            Some(path("src/lib.rs"))
        );
    }

    #[test]
    fn join_relative_returns_none_when_escaping_root() {
        let docs = path("docs");
        assert_eq!(RepoPath::join_relative(Some(&docs), "../../x.md"), None);
        assert_eq!(RepoPath::join_relative(None, "../x.md"), None);
        assert_eq!(RepoPath::join_relative(Some(&docs), ".."), None);
    }

    #[test]
    fn parent_ancestors_and_file_name() {
        let file = path("a/b/c.md");
        assert_eq!(file.parent(), Some(path("a/b")));
        assert_eq!(path("c.md").parent(), None);
        assert_eq!(
            file.ancestors().collect::<Vec<_>>(),
            vec![path("a/b"), path("a")]
        );
        assert_eq!(file.file_name(), "c.md");
        assert_eq!(path("c.md").file_name(), "c.md");
    }

    #[test]
    fn relative_to_walks_up_and_down() {
        let target = path("docs/new/a.md");
        assert_eq!(target.relative_to(None), "docs/new/a.md");
        assert_eq!(target.relative_to(Some(&path("docs"))), "new/a.md");
        assert_eq!(target.relative_to(Some(&path("docs/guide"))), "../new/a.md");
        assert_eq!(
            target.relative_to(Some(&path("other/deep"))),
            "../../docs/new/a.md"
        );
    }

    #[test]
    fn rule_ids_round_trip_through_kebab_case() {
        for rule in RuleId::ALL {
            assert_eq!(RuleId::parse(rule.as_str()), Some(rule));
            assert_eq!(rule.to_string(), rule.as_str());
            assert_eq!(serde_json::to_value(rule).unwrap(), json!(rule.as_str()));
        }
        assert_eq!(RuleId::BrokenLink.as_str(), "broken-link");
        assert_eq!(RuleId::parse("broken_link"), None);
    }

    #[test]
    fn diagnostic_serializes_with_tagged_evidence() {
        let at = LineCol { line: 1, column: 1 };
        let span = SourceSpan {
            byte_start: 0,
            byte_end: 4,
            start: at,
            end: LineCol { line: 1, column: 5 },
        };
        let diagnostic = Diagnostic {
            file: path("README.md"),
            rule: RuleId::BrokenLink,
            severity: Severity::Error,
            span,
            message: "renamed".to_owned(),
            evidence: Evidence::PathRenamed {
                old_path: path("a.md"),
                new_path: path("b.md"),
                commit: "abc".to_owned(),
            },
            fix: None,
        };
        let value = serde_json::to_value(&diagnostic).unwrap();
        assert_eq!(value["file"], json!("README.md"));
        assert_eq!(value["rule"], json!("broken-link"));
        assert_eq!(value["severity"], json!("error"));
        assert_eq!(
            value["evidence"],
            json!({"kind": "path_renamed", "old_path": "a.md", "new_path": "b.md", "commit": "abc"})
        );
        assert_eq!(
            serde_json::to_value(HistoryState::NoGit).unwrap(),
            json!("no_git")
        );
    }
}
