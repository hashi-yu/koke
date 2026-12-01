//! Rule dispatch, suppression filtering, and report assembly.

pub mod broken_link;

use crate::config::Config;
use crate::markdown::ParsedDocument;
use crate::snapshot::RepositorySnapshot;
use crate::types::{CheckReport, Diagnostic, HistoryState, ReportWarning, RuleId};

const SHALLOW_HISTORY_MESSAGE: &str = "Git history is shallow, so links to paths renamed or \
    deleted before the clone depth are reported without rename or deletion evidence. Fetch full \
    history (for example `fetch-depth: 0` in actions/checkout) for complete results.";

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
    for &rule in &config.enabled_rules {
        match rule {
            RuleId::BrokenLink => diagnostics.extend(broken_link::check(doc, snapshot)),
            // Implemented in later milestones.
            RuleId::StalePath | RuleId::StaleCommand | RuleId::StaleEnv => {}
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

/// Checks every Markdown document in `snapshot`.
///
/// Diagnostics are sorted by file, byte offset, then rule.
#[must_use]
pub fn analyze_repository(snapshot: &RepositorySnapshot, config: &Config) -> CheckReport {
    // `documents` iterates in path order, so per-document sorting yields a global order.
    let diagnostics = snapshot
        .documents
        .values()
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
        checked_files: snapshot.documents.len(),
        warnings,
        diagnostics,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use super::*;
    use crate::git::{GitPathHistory, PathHistory};
    use crate::markdown::parse_markdown;
    use crate::types::RepoPath;

    pub(crate) fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    /// Builds a snapshot from `(path, contents)` pairs; `.md` files are parsed.
    pub(crate) fn snapshot_with(
        files: &[(&str, &str)],
        history: &[(&str, PathHistory)],
    ) -> RepositorySnapshot {
        let live_files: BTreeSet<RepoPath> = files.iter().map(|(name, _)| path(name)).collect();
        let live_dirs = live_files.iter().flat_map(RepoPath::ancestors).collect();
        let documents: BTreeMap<RepoPath, _> = files
            .iter()
            .filter(|(name, _)| Path::new(name).extension() == Some("md".as_ref()))
            .map(|(name, source)| (path(name), parse_markdown(path(name), source)))
            .collect();
        let git_paths: GitPathHistory = history
            .iter()
            .map(|(name, fate)| (path(name), fate.clone()))
            .collect();
        RepositorySnapshot {
            live_files,
            live_dirs,
            documents,
            history_state: HistoryState::Complete,
            git_paths,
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
        let config = Config {
            enabled_rules: BTreeSet::new(),
        };
        assert_eq!(analyze_document(doc, &snapshot, &config), []);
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
