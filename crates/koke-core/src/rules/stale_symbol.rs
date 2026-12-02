//! `stale-symbol`: code symbols in inline code, such as `` `load_snapshot()` ``,
//! `` `OldStruct::build_report` ``, or `` `UserService.createUser` ``, whose definition Git
//! history shows was removed from a Rust, TypeScript, or JavaScript file.
//!
//! Only a compound name such as `load_snapshot`, `parseConfig`, or `TextEdit` is checked, so
//! single words, all-caps names, file names, and paths never are. A qualified reference counts
//! only for its owner: `OtherClient.fetchData()` is not stale when `ActualClient` loses
//! `fetchData`, and a path such as `tokio::task::spawn_blocking()` names code outside the
//! repository. A symbol is reported only when no live file other than Markdown contains its
//! name, so live, moved, and external symbols that code uses are never stale, and when
//! Tree-sitter finds its definition in a source file before a commit and none after. Removing a
//! comment, a string, or a call site is not a removal. The mention must also sit on a line that
//! Git blame dates before the removal, so a migration note names the old symbol on purpose.
//! Fenced code blocks and Markdown in test data directories such as `fixtures/` are skipped.

use crate::config::Config;
use crate::git::RemovedSymbol;
use crate::markdown::ParsedDocument;
use crate::rules::is_test_fixture;
use crate::snapshot::RepositorySnapshot;
use crate::symbols::{SourceLanguage, SymbolRef, extract_symbol_candidates};
use crate::types::{Diagnostic, Evidence, RepoPath, RuleId, Severity, SourceSpan};

/// Reports symbols that `doc` refers to in inline code and whose definition was removed.
#[must_use]
pub fn check(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    config: &Config,
) -> Vec<Diagnostic> {
    let history = &snapshot.git_symbols;
    if history.is_empty()
        || config.is_stale_symbol_excluded(&doc.path)
        || is_test_fixture(&doc.path)
    {
        return Vec::new();
    }
    doc.inline_codes
        .iter()
        .flat_map(|code| {
            extract_symbol_candidates(&code.text)
                .into_iter()
                .map(|reference| (reference, code.span))
        })
        .filter(|(reference, span)| {
            history.predates_removal(&doc.path, span.start.line..=span.end.line, reference)
        })
        .filter_map(|(reference, span)| {
            let removed = history.get(&reference)?;
            Some(diagnostic(doc, &reference, removed, span))
        })
        .collect()
}

fn diagnostic(
    doc: &ParsedDocument,
    reference: &SymbolRef,
    removed: &RemovedSymbol,
    span: SourceSpan,
) -> Diagnostic {
    let symbol = display_name(reference, &removed.source_file);
    Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::StaleSymbol,
        severity: Severity::Error,
        span,
        message: format!(
            "symbol `{symbol}` was removed from `{}`",
            removed.source_file
        ),
        evidence: Evidence::SymbolRemoved {
            symbol,
            source_file: removed.source_file.clone(),
            commit: removed.commit.clone(),
        },
        fix: None,
    }
}

/// Spells a member the way the language of the file that defined it does:
/// `OldStruct::build_report` in Rust and `UserService.createUser` elsewhere.
fn display_name(reference: &SymbolRef, source_file: &RepoPath) -> String {
    match reference {
        SymbolRef::Bare(name) => name.clone(),
        SymbolRef::Member { owner, name } => {
            let is_rust = SourceLanguage::from_path(source_file) == Some(SourceLanguage::Rust);
            let separator = if is_rust { "::" } else { "." };
            format!("{owner}{separator}{name}")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::parse_config;
    use crate::git::SymbolHistory;
    use crate::rules::analyze_document;
    use crate::rules::tests::{path, snapshot_with};

    fn removed_symbols() -> [(SymbolRef, &'static str); 7] {
        let bare = |name: &str| SymbolRef::Bare(name.to_owned());
        let member = |owner: &str, name: &str| SymbolRef::Member {
            owner: owner.to_owned(),
            name: name.to_owned(),
        };
        [
            (bare("load_snapshot"), "src/lib.rs"),
            (bare("OldStruct"), "src/lib.rs"),
            (member("OldStruct", "build_report"), "src/lib.rs"),
            (member("UserService", "createUser"), "src/user.ts"),
            (member("Client", "fetchData"), "src/client.ts"),
            (bare("Config"), "src/lib.rs"),
            (bare("OLD_API_KEY"), "src/lib.rs"),
        ]
    }

    /// A snapshot where every line of `source` that names a removed symbol predates its removal,
    /// except `post_removal_lines`.
    fn run_doc_with(
        name: &str,
        source: &str,
        config: &Config,
        post_removal_lines: &[usize],
    ) -> Vec<Diagnostic> {
        let mut snapshot = snapshot_with(&[(name, source)], &[]);
        let removed: BTreeMap<SymbolRef, RemovedSymbol> = removed_symbols()
            .into_iter()
            .map(|(reference, source_file)| {
                let commit = format!("c-{}", reference.name());
                let removal = RemovedSymbol {
                    source_file: path(source_file),
                    commit,
                };
                (reference, removal)
            })
            .collect();
        let lines = source
            .lines()
            .enumerate()
            .map(|(index, line)| (index + 1, line))
            .filter(|(number, _)| !post_removal_lines.contains(number))
            .map(|(number, line)| {
                let named = removed_symbols()
                    .into_iter()
                    .map(|(reference, _)| reference)
                    .filter(|reference| line.contains(reference.name()));
                (number, named.collect())
            })
            .collect();
        snapshot.git_symbols = SymbolHistory::new(removed, [(path(name), lines)].into());
        analyze_document(&snapshot.documents[&path(name)], &snapshot, config)
    }

    fn run(source: &str) -> Vec<Diagnostic> {
        run_doc_with("README.md", source, &Config::default(), &[])
    }

    fn found(diagnostics: &[Diagnostic]) -> Vec<(usize, usize, &str)> {
        diagnostics
            .iter()
            .map(|d| {
                let Evidence::SymbolRemoved { symbol, .. } = &d.evidence else {
                    panic!("unexpected evidence {:?}", d.evidence);
                };
                (d.span.start.line, d.span.start.column, symbol.as_str())
            })
            .collect()
    }

    #[test]
    fn reports_plain_called_and_qualified_symbols() {
        let source = "Call `load_snapshot`, `load_snapshot()`, or `crate::load_snapshot`.\n\
                      Build `OldStruct::new()`, then `UserService.createUser` and `Client#fetchData`.\n\
                      Call `OldStruct::build_report()`.\n";
        assert_eq!(
            found(&run(source)),
            [
                (1, 6, "load_snapshot"),
                (1, 23, "load_snapshot"),
                (1, 45, "load_snapshot"),
                (2, 7, "OldStruct"),
                (2, 32, "UserService.createUser"),
                (2, 61, "Client.fetchData"),
                (3, 6, "OldStruct::build_report"),
                (3, 6, "OldStruct"),
            ]
        );
    }

    #[test]
    fn ignores_other_owners_and_external_paths() {
        let source = "`OtherService.createUser`, `OtherClient#fetchData`, `NewStruct::build_report`,\n\
                      `koke_core::load_snapshot`, `tokio::task::load_snapshot()`, `a::b::OldStruct`.\n";
        assert_eq!(found(&run(source)), []);
    }

    #[test]
    fn diagnostic_names_the_source_file_and_commit() {
        let diagnostics = run("`load_snapshot()`\n");
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("{diagnostics:?}");
        };
        assert_eq!(diagnostic.rule, RuleId::StaleSymbol);
        assert_eq!(diagnostic.severity, Severity::Error);
        assert_eq!(diagnostic.fix, None);
        assert_eq!(
            diagnostic.message,
            "symbol `load_snapshot` was removed from `src/lib.rs`"
        );
        assert_eq!(
            diagnostic.evidence,
            Evidence::SymbolRemoved {
                symbol: "load_snapshot".to_owned(),
                source_file: path("src/lib.rs"),
                commit: "c-load_snapshot".to_owned(),
            }
        );
        assert_eq!(
            (diagnostic.span.byte_start, diagnostic.span.byte_end),
            (0, 17)
        );
    }

    #[test]
    fn ignores_file_names_placeholders_words_constants_prose_and_code_blocks() {
        let source = "`load_snapshot.rs`, `load_snapshot.pdf`, `<load_snapshot>`, `$load_snapshot`,\n\
                      `example-key.load_snapshot()`, `1.2.load_snapshot`, `load_snapshot..`,\n\
                      `load_snapshot = 1`, `src/load_snapshot`, `--load_snapshot`,\n\
                      `OldStruct<T>`, `load_snapshots`, `my_load_snapshot`, `Config`, `OLD_API_KEY`.\n\n\
                      load_snapshot in prose.\n\n```rust\nload_snapshot();\n```\n";
        assert_eq!(found(&run(source)), []);
    }

    #[test]
    fn skips_fixtures_and_changelogs() {
        let source = "`load_snapshot`\n";
        let config = Config::default();
        for name in ["tests/fixtures/README.md", "testdata/a.md", "CHANGELOG.md"] {
            assert_eq!(
                found(&run_doc_with(name, source, &config, &[])),
                [],
                "{name}"
            );
        }
        assert_eq!(
            found(&run_doc_with("docs/fixtures.md", source, &config, &[])),
            [(1, 1, "load_snapshot")]
        );
    }

    #[test]
    fn exclude_list_replaces_the_changelog_default() {
        let source = "`load_snapshot`\n";
        let config = parse_config("[stale-symbol]\nexclude = [\"docs/api.md\"]\n").unwrap();
        assert_eq!(
            found(&run_doc_with("docs/api.md", source, &config, &[])),
            []
        );
        assert_eq!(
            found(&run_doc_with("CHANGELOG.md", source, &config, &[])),
            [(1, 1, "load_snapshot")]
        );
        let config = parse_config("[rules]\nstale-symbol = false\n").unwrap();
        assert_eq!(found(&run_doc_with("README.md", source, &config, &[])), []);
    }

    #[test]
    fn suppression_comments_silence_the_next_line() {
        let source = "<!-- koke-ignore-next-line stale-symbol -->\n`load_snapshot`\n\
                      <!-- koke-ignore-next-line stale-env -->\n`OldStruct`\n";
        assert_eq!(found(&run(source)), [(4, 1, "OldStruct")]);
    }

    #[test]
    fn ignores_lines_written_after_the_removal() {
        let source = "`load_snapshot` was replaced by `OldStruct`.\n\n`UserService.createUser`\n";
        let diagnostics = run_doc_with("README.md", source, &Config::default(), &[1]);
        assert_eq!(found(&diagnostics), [(3, 1, "UserService.createUser")]);
    }

    #[test]
    fn empty_history_reports_nothing() {
        let snapshot = snapshot_with(&[("README.md", "`load_snapshot`\n")], &[]);
        let doc = &snapshot.documents[&path("README.md")];
        assert_eq!(check(doc, &snapshot, &Config::default()), []);
    }
}
