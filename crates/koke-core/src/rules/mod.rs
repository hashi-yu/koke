//! Rule dispatch, suppression filtering, and report assembly.

pub mod broken_link;
pub mod stale_command;
pub mod stale_env;
pub mod stale_path;
pub mod stale_symbol;

use crate::config::Config;
use crate::markdown::ParsedDocument;
use crate::snapshot::RepositorySnapshot;
use crate::types::{CheckReport, Diagnostic, HistoryState, RepoPath, ReportWarning, RuleId};

const SHALLOW_HISTORY_MESSAGE: &str = "Git history is shallow, so paths renamed or deleted \
    before the clone depth have no rename or deletion evidence: links to them are reported \
    without it, and file paths in inline code that name them are not reported. Environment \
    variables removed from env templates and code symbols removed from source files before the \
    clone depth are not reported either. Fetch full history (for example `fetch-depth: 0` in \
    actions/checkout) for complete results.";

const FIXTURE_DIRS: [&str; 3] = ["fixtures", "__fixtures__", "testdata"];

pub(crate) fn is_test_fixture(path: &RepoPath) -> bool {
    path.ancestors()
        .any(|dir| FIXTURE_DIRS.contains(&dir.file_name()))
}

/// Runs every enabled rule on `doc` and drops suppressed diagnostics.
///
/// `doc` need not be the snapshot's copy, so an editor can check an unsaved buffer. Diagnostics
/// are sorted by byte offset, then rule.
#[must_use]
pub fn analyze_document(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    config: &Config,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for rule in RuleId::ALL
        .into_iter()
        .filter(|&rule| config.is_enabled(rule))
    {
        match rule {
            RuleId::BrokenLink => diagnostics.extend(broken_link::check(doc, snapshot)),
            RuleId::StalePath => diagnostics.extend(stale_path::check(doc, snapshot, config)),
            RuleId::StaleCommand => {
                diagnostics.extend(stale_command::check(doc, snapshot, config));
            }
            RuleId::StaleEnv => diagnostics.extend(stale_env::check(doc, snapshot, config)),
            RuleId::StaleSymbol => {
                diagnostics.extend(stale_symbol::check(doc, snapshot, config));
            }
        }
    }
    diagnostics.retain(|diagnostic| {
        !doc.suppressions
            .iter()
            .any(|suppression| suppression.covers(diagnostic.span.start.line, diagnostic.rule))
    });
    diagnostics.sort_by_key(|diagnostic| (diagnostic.span.byte_start, diagnostic.rule));
    diagnostics
}

/// Checks every Markdown document in `snapshot` that `config` does not exclude.
///
/// Diagnostics are sorted by file, byte offset, then rule.
#[must_use]
pub fn analyze_repository(snapshot: &RepositorySnapshot, config: &Config) -> CheckReport {
    // `documents` iterates in path order, so per-document sorting yields a global order.
    let checked: Vec<&ParsedDocument> = snapshot
        .documents
        .values()
        .filter(|doc| !config.is_document_excluded(&doc.path))
        .collect();
    let diagnostics = checked
        .iter()
        .flat_map(|doc| analyze_document(doc, snapshot, config))
        .collect();
    let warnings = (snapshot.history_state == HistoryState::Shallow)
        .then(|| ReportWarning::ShallowGitHistory {
            message: SHALLOW_HISTORY_MESSAGE.to_owned(),
        })
        .into_iter()
        .collect();
    CheckReport {
        history_state: snapshot.history_state,
        checked_files: checked.len(),
        warnings,
        diagnostics,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use super::*;
    use crate::config::parse_config;
    use crate::git::{EnvKeyHistory, GitPathHistory, PathHistory, SymbolHistory};
    use crate::manifest::ManifestIndex;
    use crate::markdown::parse_markdown;

    pub(crate) fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    /// Builds a snapshot from `(path, contents)` pairs; `.md` files and manifests are parsed.
    pub(crate) fn snapshot_with(
        files: &[(&str, &str)],
        history: &[(&str, PathHistory)],
    ) -> RepositorySnapshot {
        let live_files: BTreeSet<RepoPath> = files.iter().map(|(name, _)| path(name)).collect();
        let live_dirs = live_files.iter().flat_map(RepoPath::ancestors).collect();
        let document_sources: BTreeMap<RepoPath, String> = files
            .iter()
            .filter(|(name, _)| Path::new(name).extension() == Some("md".as_ref()))
            .map(|(name, source)| (path(name), (*source).to_owned()))
            .collect();
        let documents = document_sources
            .iter()
            .map(|(name, source)| (name.clone(), parse_markdown(name.clone(), source)))
            .collect();
        let sources = files
            .iter()
            .map(|(name, source)| (path(name), (*source).to_owned()))
            .collect();
        let manifests = ManifestIndex::build(&live_files, &sources);
        let git_paths: GitPathHistory = history
            .iter()
            .map(|(name, fate)| (path(name), fate.clone()))
            .collect();
        RepositorySnapshot {
            live_files,
            live_dirs,
            documents,
            document_sources,
            manifests,
            history_state: HistoryState::Complete,
            git_paths,
            git_env_keys: EnvKeyHistory::default(),
            git_symbols: SymbolHistory::default(),
        }
    }

    fn lines(diagnostics: &[Diagnostic]) -> Vec<(&str, usize)> {
        diagnostics
            .iter()
            .map(|d| (d.file.as_str(), d.span.start.line))
            .collect()
    }

    #[test]
    fn suppression_comments_silence_matching_rules_on_the_next_line() {
        let source = "[a](missing-a.md)\n\
                      <!-- koke-ignore-next-line -->\n[b](missing-b.md)\n\
                      <!-- koke-ignore-next-line broken-link -->\n[c](missing-c.md)\n\
                      <!-- koke-ignore-next-line stale-path -->\n[d](missing-d.md)\n";
        let snapshot = snapshot_with(&[("README.md", source)], &[]);
        let doc = &snapshot.documents[&path("README.md")];
        let diagnostics = analyze_document(doc, &snapshot, &Config::default());
        assert_eq!(lines(&diagnostics), [("README.md", 1), ("README.md", 7)]);
    }

    #[test]
    fn suppression_above_a_reference_definition_silences_it() {
        let source =
            "[a] [b]\n\n[a]: missing-a.md\n<!-- koke-ignore-next-line -->\n[b]: missing-b.md\n";
        let snapshot = snapshot_with(&[("README.md", source)], &[]);
        let doc = &snapshot.documents[&path("README.md")];
        let diagnostics = analyze_document(doc, &snapshot, &Config::default());
        assert_eq!(lines(&diagnostics), [("README.md", 3)]);
    }

    #[test]
    fn disabled_rules_do_not_run() {
        let snapshot = snapshot_with(&[("README.md", "[a](missing.md)\n")], &[]);
        let doc = &snapshot.documents[&path("README.md")];
        let config = parse_config("[rules]\nbroken-link = false\n").unwrap();
        assert_eq!(analyze_document(doc, &snapshot, &config), []);
    }

    #[test]
    fn excluded_documents_are_not_checked_but_stay_link_targets() {
        let snapshot = snapshot_with(
            &[
                (
                    "README.md",
                    "[ok](docs/archive/old.md#kept) [bad](docs/archive/old.md#nope)\n",
                ),
                ("docs/archive/old.md", "[x](missing.md)\n\n# Kept\n"),
            ],
            &[],
        );
        let config = parse_config("exclude = [\"docs/archive\"]\n").unwrap();
        let report = analyze_repository(&snapshot, &config);
        assert_eq!(report.checked_files, 1);
        assert_eq!(
            report
                .diagnostics
                .iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>(),
            ["heading `#nope` does not exist in `docs/archive/old.md`"]
        );
    }

    #[test]
    fn repository_report_is_sorted_by_file_then_offset() {
        let snapshot = snapshot_with(
            &[
                ("b.md", "[x](x.md) [y](y.md)\n"),
                ("a.md", "[z](z.md)\n\n[w](w.md)\n"),
                ("ok.md", "[a](a.md)\n"),
            ],
            &[],
        );
        let report = analyze_repository(&snapshot, &Config::default());
        assert_eq!(report.checked_files, 3);
        assert_eq!(report.warnings, []);
        assert_eq!(
            lines(&report.diagnostics),
            [("a.md", 1), ("a.md", 3), ("b.md", 1), ("b.md", 1)]
        );
        assert!(report.diagnostics[2].span.byte_start < report.diagnostics[3].span.byte_start);
    }

    #[test]
    fn shallow_history_adds_a_warning() {
        let mut snapshot = snapshot_with(&[("README.md", "# Title\n")], &[]);
        snapshot.history_state = HistoryState::Shallow;
        let report = analyze_repository(&snapshot, &Config::default());
        assert_eq!(report.history_state, HistoryState::Shallow);
        assert!(matches!(
            report.warnings.as_slice(),
            [ReportWarning::ShallowGitHistory { .. }]
        ));
        assert_eq!(report.diagnostics, []);
    }
}
