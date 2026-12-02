//! Analysis configuration, read from `koke.toml` at the loader boundary.
//!
//! Path patterns in `exclude` lists follow `.gitignore` conventions, matched case-insensitively
//! against repository-relative paths:
//!
//! - `*` and `?` match within one path segment, and `**` matches across segments.
//! - A pattern without a `/` matches a name at any depth: `CHANGELOG.md` matches
//!   `CHANGELOG.md` and `crates/core/CHANGELOG.md`.
//! - A pattern with a `/` at the start or in the middle is anchored at the repository root.
//! - A pattern that matches a directory matches every path below it: `docs/archive` and
//!   `docs/archive/**` both exclude `docs/archive/2023/notes.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;

use crate::LoadError;
use crate::types::{RepoPath, RuleId};

/// The file `load_config` looks for in the repository root.
pub const CONFIG_FILE: &str = "koke.toml";

/// Documents that `stale-path`, `stale-command`, `stale-env`, and `stale-symbol` skip unless
/// their `exclude` list says otherwise. Changelogs name removed files, commands, variables, and
/// symbols on purpose, including versioned ones such as `CHANGELOG-2024.md`.
pub const DEFAULT_RULE_EXCLUDE: [&str; 4] = [
    "CHANGELOG*.md",
    "CHANGES.md",
    "HISTORY.md",
    "RELEASE_NOTES.md",
];

/// Settings that shape an analysis run. `Default` enables every rule and excludes no document.
#[derive(Debug, Clone)]
pub struct Config {
    enabled_rules: BTreeSet<RuleId>,
    exclude: PathGlobs,
    stale_path_exclude: PathGlobs,
    stale_command_exclude: PathGlobs,
    stale_env_exclude: PathGlobs,
    stale_symbol_exclude: PathGlobs,
}

impl Config {
    /// Returns whether `rule` runs.
    #[must_use]
    pub fn is_enabled(&self, rule: RuleId) -> bool {
        self.enabled_rules.contains(&rule)
    }

    /// Returns whether the top-level `exclude` list keeps the Markdown file at `path` from being
    /// checked. Excluded files still count as live link targets.
    #[must_use]
    pub fn is_document_excluded(&self, path: &RepoPath) -> bool {
        self.exclude.matches(path)
    }

    /// Returns whether `stale-path` skips the Markdown file at `path`.
    #[must_use]
    pub fn is_stale_path_excluded(&self, path: &RepoPath) -> bool {
        self.stale_path_exclude.matches(path)
    }

    /// Returns whether `stale-command` skips the Markdown file at `path`.
    #[must_use]
    pub fn is_stale_command_excluded(&self, path: &RepoPath) -> bool {
        self.stale_command_exclude.matches(path)
    }

    /// Returns whether `stale-env` skips the Markdown file at `path`.
    #[must_use]
    pub fn is_stale_env_excluded(&self, path: &RepoPath) -> bool {
        self.stale_env_exclude.matches(path)
    }

    /// Returns whether `stale-symbol` skips the Markdown file at `path`.
    #[must_use]
    pub fn is_stale_symbol_excluded(&self, path: &RepoPath) -> bool {
        self.stale_symbol_exclude.matches(path)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled_rules: RuleId::ALL.into_iter().collect(),
            exclude: PathGlobs::default(),
            stale_path_exclude: PathGlobs::rule_default(),
            stale_command_exclude: PathGlobs::rule_default(),
            stale_env_exclude: PathGlobs::rule_default(),
            stale_symbol_exclude: PathGlobs::rule_default(),
        }
    }
}

/// Why `koke.toml` was rejected.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid pattern `{pattern}`: {source}")]
    Glob {
        pattern: String,
        source: globset::Error,
    },
    /// An empty pattern would match every path.
    #[error("empty pattern in an `exclude` list")]
    EmptyPattern,
}

/// Parses the contents of a `koke.toml` file. Unknown keys and rule ids are errors.
///
/// # Errors
///
/// Returns [`ConfigError`] when `source` is not valid TOML, does not match the schema, or
/// contains an invalid glob pattern.
pub fn parse_config(source: &str) -> Result<Config, ConfigError> {
    let raw: RawConfig = toml::from_str(source)?;
    Ok(Config {
        enabled_rules: RuleId::ALL
            .into_iter()
            .filter(|rule| raw.rules.get(rule).copied().unwrap_or(true))
            .collect(),
        exclude: PathGlobs::new(&raw.exclude)?,
        stale_path_exclude: raw.stale_path.exclude()?,
        stale_command_exclude: raw.stale_command.exclude()?,
        stale_env_exclude: raw.stale_env.exclude()?,
        stale_symbol_exclude: raw.stale_symbol.exclude()?,
    })
}

/// Reads `explicit` when given, otherwise `root/koke.toml` when it exists, otherwise returns
/// [`Config::default`].
///
/// # Errors
///
/// Returns [`LoadError::Io`] when the file cannot be read (including a missing `explicit` file)
/// and [`LoadError::Config`] when it is invalid.
pub fn load_config(root: &Path, explicit: Option<&Path>) -> Result<Config, LoadError> {
    let path = explicit.map_or_else(|| root.join(CONFIG_FILE), Path::to_path_buf);
    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if explicit.is_none() && error.kind() == io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(source) => return Err(LoadError::Io { path, source }),
    };
    parse_config(&source).map_err(|source| LoadError::Config { path, source })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    rules: BTreeMap<RuleId, bool>,
    #[serde(default, rename = "stale-path")]
    stale_path: RawRuleSection,
    #[serde(default, rename = "stale-command")]
    stale_command: RawRuleSection,
    #[serde(default, rename = "stale-env")]
    stale_env: RawRuleSection,
    #[serde(default, rename = "stale-symbol")]
    stale_symbol: RawRuleSection,
}

/// A rule's own table, such as `[stale-path]`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRuleSection {
    /// `None` keeps [`DEFAULT_RULE_EXCLUDE`]; an explicit `[]` excludes nothing.
    exclude: Option<Vec<String>>,
}

impl RawRuleSection {
    fn exclude(&self) -> Result<PathGlobs, ConfigError> {
        match &self.exclude {
            Some(patterns) => PathGlobs::new(patterns),
            None => Ok(PathGlobs::rule_default()),
        }
    }
}

/// Compiled `exclude` patterns, with the semantics described in the module docs.
#[derive(Debug, Clone, Default)]
struct PathGlobs(GlobSet);

impl PathGlobs {
    fn new(patterns: &[impl AsRef<str>]) -> Result<Self, ConfigError> {
        let mut set = GlobSetBuilder::new();
        for pattern in patterns {
            let pattern = pattern.as_ref();
            let trimmed = pattern.trim_end_matches('/');
            if trimmed.trim_start_matches('/').is_empty() {
                return Err(ConfigError::EmptyPattern);
            }
            let base = match trimmed.strip_prefix('/') {
                Some(anchored) => anchored.to_owned(),
                None if trimmed.contains('/') => trimmed.to_owned(),
                None => format!("**/{trimmed}"),
            };
            for glob in [base.clone(), format!("{base}/**")] {
                let glob = GlobBuilder::new(&glob)
                    .literal_separator(true)
                    .case_insensitive(true)
                    .build()
                    .map_err(|source| ConfigError::Glob {
                        pattern: pattern.to_owned(),
                        source,
                    })?;
                set.add(glob);
            }
        }
        let set = set.build().map_err(|source| ConfigError::Glob {
            pattern: patterns
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", "),
            source,
        })?;
        Ok(Self(set))
    }

    fn rule_default() -> Self {
        Self::new(&DEFAULT_RULE_EXCLUDE).expect("default patterns are valid globs")
    }

    fn matches(&self, path: &RepoPath) -> bool {
        self.0.is_match(path.as_str())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    fn excluded(config: &Config, paths: &[&str]) -> Vec<bool> {
        paths
            .iter()
            .map(|p| config.is_document_excluded(&path(p)))
            .collect()
    }

    fn stale_path_excluded(config: &Config, paths: &[&str]) -> Vec<bool> {
        paths
            .iter()
            .map(|p| config.is_stale_path_excluded(&path(p)))
            .collect()
    }

    fn stale_command_excluded(config: &Config, paths: &[&str]) -> Vec<bool> {
        paths
            .iter()
            .map(|p| config.is_stale_command_excluded(&path(p)))
            .collect()
    }

    #[test]
    fn empty_file_matches_defaults() {
        for config in [parse_config("").unwrap(), Config::default()] {
            assert!(RuleId::ALL.into_iter().all(|rule| config.is_enabled(rule)));
            assert_eq!(
                excluded(&config, &["README.md", "docs/a.md"]),
                [false, false]
            );
            assert_eq!(
                stale_path_excluded(
                    &config,
                    &[
                        "CHANGELOG.md",
                        "crates/core/CHANGELOG.md",
                        "changelog.md",
                        "docs/History.md",
                        "RELEASE_NOTES.md",
                        "CHANGES.md",
                        "CHANGELOG-2024.md",
                        "pkg/changelog_v1.md",
                        "README.md",
                        "docs/CHANGES-guide.md",
                    ]
                ),
                [true, true, true, true, true, true, true, true, false, false]
            );
            assert_eq!(
                stale_command_excluded(&config, &["CHANGELOG.md", "pkg/HISTORY.md", "README.md"]),
                [true, true, false]
            );
        }
    }

    #[test]
    fn parses_the_documented_schema() {
        let config = parse_config(
            "exclude = [\"docs/archive/**\", \"*.draft.md\", \"vendor\"]\n\n\
             [rules]\nbroken-link = true\nstale-path = false\n\n\
             [stale-path]\nexclude = [\"/NOTES.md\", \"docs/adr/\"]\n",
        )
        .unwrap();
        assert!(config.is_enabled(RuleId::BrokenLink));
        assert!(!config.is_enabled(RuleId::StalePath));
        assert!(config.is_enabled(RuleId::StaleCommand));
        assert_eq!(
            excluded(
                &config,
                &[
                    "docs/archive/a.md",
                    "docs/archive/2023/b.md",
                    "docs/archived.md",
                    "other/docs/archive/a.md",
                    "x.draft.md",
                    "docs/y.DRAFT.md",
                    "vendor/lib/README.md",
                    "README.md",
                ]
            ),
            [true, true, false, false, true, true, true, false]
        );
        assert_eq!(
            stale_path_excluded(
                &config,
                &[
                    "NOTES.md",
                    "docs/NOTES.md",
                    "docs/adr/0001.md",
                    "CHANGELOG.md"
                ]
            ),
            [true, false, true, false]
        );
    }

    #[test]
    fn star_stays_within_one_segment() {
        let config = parse_config("exclude = [\"docs/*.md\"]\n").unwrap();
        assert_eq!(
            excluded(&config, &["docs/a.md", "docs/sub/a.md"]),
            [true, false]
        );
    }

    #[test]
    fn empty_stale_path_exclude_overrides_defaults() {
        let config = parse_config("[stale-path]\nexclude = []\n").unwrap();
        assert_eq!(stale_path_excluded(&config, &["CHANGELOG.md"]), [false]);
        assert_eq!(stale_command_excluded(&config, &["CHANGELOG.md"]), [true]);
    }

    #[test]
    fn stale_command_exclude_is_independent_of_stale_path() {
        let config =
            parse_config("[stale-command]\nexclude = [\"docs/upstream\", \"/NOTES.md\"]\n")
                .unwrap();
        assert_eq!(
            stale_command_excluded(
                &config,
                &[
                    "docs/upstream/build.md",
                    "NOTES.md",
                    "docs/NOTES.md",
                    "CHANGELOG.md"
                ]
            ),
            [true, true, false, false]
        );
        assert_eq!(
            stale_path_excluded(&config, &["docs/upstream/build.md", "CHANGELOG.md"]),
            [false, true]
        );
        let config = parse_config("[stale-command]\nexclude = []\n").unwrap();
        assert_eq!(stale_command_excluded(&config, &["CHANGELOG.md"]), [false]);
    }

    #[test]
    fn stale_env_exclude_defaults_to_changelogs_and_is_independent() {
        let excluded = |config: &Config, paths: &[&str]| -> Vec<bool> {
            paths
                .iter()
                .map(|p| config.is_stale_env_excluded(&path(p)))
                .collect()
        };
        let defaults = ["CHANGELOG.md", "docs/RELEASE_NOTES.md", "README.md"];
        assert_eq!(excluded(&Config::default(), &defaults), [true, true, false]);
        assert_eq!(
            excluded(&parse_config("").unwrap(), &defaults),
            [true, true, false]
        );

        let config = parse_config("[stale-env]\nexclude = [\"docs/migrations\"]\n").unwrap();
        assert_eq!(
            excluded(
                &config,
                &["docs/migrations/v2.md", "CHANGELOG.md", "README.md"]
            ),
            [true, false, false]
        );
        assert_eq!(stale_command_excluded(&config, &["CHANGELOG.md"]), [true]);
        assert_eq!(
            stale_path_excluded(&config, &["docs/migrations/v2.md"]),
            [false]
        );

        let config = parse_config("[stale-env]\nexclude = []\n").unwrap();
        assert_eq!(excluded(&config, &["CHANGELOG.md"]), [false]);
    }

    #[test]
    fn stale_symbol_exclude_defaults_to_changelogs_and_is_independent() {
        let excluded = |config: &Config, paths: &[&str]| -> Vec<bool> {
            paths
                .iter()
                .map(|p| config.is_stale_symbol_excluded(&path(p)))
                .collect()
        };
        let defaults = ["CHANGELOG-2024.md", "docs/HISTORY.md", "README.md"];
        assert_eq!(excluded(&Config::default(), &defaults), [true, true, false]);

        let config = parse_config("[stale-symbol]\nexclude = [\"docs/api\"]\n").unwrap();
        assert_eq!(
            excluded(&config, &["docs/api/v1.md", "CHANGELOG.md", "README.md"]),
            [true, false, false]
        );
        assert!(config.is_stale_env_excluded(&path("CHANGELOG.md")));
        assert!(!config.is_stale_env_excluded(&path("docs/api/v1.md")));
    }

    #[test]
    fn unknown_keys_and_bad_values_are_errors() {
        for source in [
            "exlude = []\n",
            "[rules]\nbroken-links = false\n",
            "[rules]\nbroken-link = \"no\"\n",
            "[stale-path]\nexcludes = []\n",
            "[stale-command]\nexclude = \"docs\"\n",
            "[stale-env]\nexclude = \"docs\"\n",
            "[stale-symbol]\nexcludes = []\n",
            "exclude = \"docs\"\n",
            "not toml",
        ] {
            assert!(
                matches!(parse_config(source), Err(ConfigError::Toml(_))),
                "{source}"
            );
        }
        let error = parse_config("[rules]\nbroken-links = false\n").unwrap_err();
        assert!(error.to_string().contains("broken-links"), "{error}");
    }

    #[test]
    fn invalid_and_empty_patterns_are_errors() {
        let error = parse_config("exclude = [\"docs/[a.md\"]\n").unwrap_err();
        assert!(
            matches!(&error, ConfigError::Glob { pattern, .. } if pattern == "docs/[a.md"),
            "{error}"
        );
        for source in ["exclude = [\"\"]\n", "[stale-path]\nexclude = [\"/\"]\n"] {
            assert!(
                matches!(parse_config(source), Err(ConfigError::EmptyPattern)),
                "{source}"
            );
        }
    }

    #[test]
    fn load_config_discovers_reads_and_reports_errors() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        assert!(
            load_config(root, None)
                .unwrap()
                .is_enabled(RuleId::StalePath)
        );

        fs::write(root.join(CONFIG_FILE), "[rules]\nstale-path = false\n").unwrap();
        assert!(
            !load_config(root, None)
                .unwrap()
                .is_enabled(RuleId::StalePath)
        );

        let other = root.join("other.toml");
        fs::write(&other, "[rules]\nbroken-link = false\n").unwrap();
        let config = load_config(root, Some(&other)).unwrap();
        assert!(!config.is_enabled(RuleId::BrokenLink));
        assert!(config.is_enabled(RuleId::StalePath));

        assert!(matches!(
            load_config(root, Some(&root.join("missing.toml"))),
            Err(LoadError::Io { .. })
        ));
        fs::write(root.join(CONFIG_FILE), "bogus = 1\n").unwrap();
        assert!(matches!(
            load_config(root, None),
            Err(LoadError::Config { path, .. }) if path == root.join(CONFIG_FILE)
        ));
    }
}
