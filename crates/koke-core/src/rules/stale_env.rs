//! `stale-env`: environment variables in inline code and fenced code blocks that Git history
//! shows were removed from an env template such as `.env.example`.
//!
//! Only a key that some commit removed from a live template, that no live template still
//! defines, even in a comment, and that no file other than Markdown still names is reported. A
//! key that code still reads, or that moved to a schema or compose file, is not stale. The
//! mention must also sit on a line that Git blame dates before the removal: a line written in
//! or after the removing commit, such as a migration note, names the old key on purpose. Any other upper-case name, such as `PATH` or a
//! constant, is never flagged. `diff` and `patch` blocks, which show removed lines on purpose,
//! and Markdown in test data directories such as `fixtures/` are skipped.

use std::collections::BTreeSet;
use std::ops::Range;

use crate::config::Config;
use crate::git::RemovedEnvKey;
use crate::markdown::{CodeBlock, ParsedDocument};
use crate::rules::is_test_fixture;
use crate::snapshot::RepositorySnapshot;
use crate::types::{Diagnostic, Evidence, RuleId, Severity, SourceSpan};

/// Reports removed environment variables that `doc` still names in code.
#[must_use]
pub fn check(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    config: &Config,
) -> Vec<Diagnostic> {
    let history = &snapshot.git_env_keys;
    if history.is_empty() || config.is_stale_env_excluded(&doc.path) || is_test_fixture(&doc.path) {
        return Vec::new();
    }
    // An inline code span has one span for all of its names, so report each key once.
    let inline = doc.inline_codes.iter().flat_map(|code| {
        let mut seen = BTreeSet::new();
        identifiers(&code.text)
            .filter(move |(_, name)| seen.insert(*name))
            .map(|(_, name)| (name, code.span))
    });
    // A suppression comment cannot sit inside a fence, so one aimed at the opening fence line
    // covers the whole block.
    let blocks = doc
        .code_blocks
        .iter()
        .filter(|block| !is_diff(block))
        .filter(|block| {
            !doc.suppressions
                .iter()
                .any(|s| s.covers(block.span.start.line, RuleId::StaleEnv))
        })
        .flat_map(|block| &block.lines)
        .flat_map(|line| identifiers(&line.text).map(|(range, name)| (name, line.subspan(range))));
    inline
        .chain(blocks)
        .filter(|(name, span)| {
            history.predates_removal(&doc.path, span.start.line..=span.end.line, name)
        })
        .filter_map(|(name, span)| {
            let removed = history.get(name)?;
            Some(diagnostic(doc, name, removed, span))
        })
        .collect()
}

fn is_diff(block: &CodeBlock) -> bool {
    matches!(block.lang.as_deref(), Some("diff" | "patch"))
}

/// Maximal runs of ASCII letters, digits, and `_` in `text`, with their byte ranges. A key
/// matches only a whole run, so `OLD_KEY` is not found in `MY_OLD_KEY` or `OLD_KEY_V2`.
fn identifiers(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let is_word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    let bytes = text.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + bytes[at..].iter().position(is_word)?;
        let end = bytes[start..]
            .iter()
            .position(|byte| !is_word(byte))
            .map_or(bytes.len(), |length| start + length);
        at = end;
        Some((start..end, &text[start..end]))
    })
}

fn diagnostic(
    doc: &ParsedDocument,
    key: &str,
    removed: &RemovedEnvKey,
    span: SourceSpan,
) -> Diagnostic {
    Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::StaleEnv,
        severity: Severity::Error,
        span,
        message: format!(
            "environment variable `{key}` was removed from `{}`",
            removed.env_file
        ),
        evidence: Evidence::EnvKeyRemoved {
            key: key.to_owned(),
            env_file: removed.env_file.clone(),
            commit: removed.commit.clone(),
        },
        fix: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_config;
    use crate::git::EnvKeyHistory;
    use crate::rules::analyze_document;
    use crate::rules::tests::{path, snapshot_with};
    use crate::snapshot::RepositorySnapshot;

    /// A snapshot with `files` where `OLD_API_KEY` and `LEGACY_DB_URL` were removed from
    /// `.env.example`.
    /// Every line of every document that names a removed key predates its removal, except lines
    /// that contain `new:`.
    fn snapshot(files: &[(&str, &str)]) -> RepositorySnapshot {
        let mut snapshot = snapshot_with(files, &[]);
        let keys = ["OLD_API_KEY", "LEGACY_DB_URL"];
        let removed = keys
            .into_iter()
            .map(|key| {
                let removed = RemovedEnvKey {
                    env_file: path(".env.example"),
                    commit: format!("c-{key}"),
                };
                (key.to_owned(), removed)
            })
            .collect();
        let stale_lines = files
            .iter()
            .map(|(name, source)| {
                let lines = source
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| !line.contains("new:"))
                    .map(|(index, line)| {
                        let named = keys.into_iter().filter(|key| line.contains(key));
                        (index + 1, named.map(str::to_owned).collect())
                    })
                    .collect();
                (path(name), lines)
            })
            .collect();
        snapshot.git_env_keys = EnvKeyHistory::new(removed, stale_lines);
        snapshot
    }

    fn run_doc_with(name: &str, source: &str, config: &Config) -> Vec<Diagnostic> {
        let snapshot = snapshot(&[(name, source)]);
        analyze_document(&snapshot.documents[&path(name)], &snapshot, config)
    }

    fn run(source: &str) -> Vec<Diagnostic> {
        run_doc_with("README.md", source, &Config::default())
    }

    /// `(line, column, key)` of each finding.
    fn found(diagnostics: &[Diagnostic]) -> Vec<(usize, usize, &str)> {
        diagnostics
            .iter()
            .map(|d| {
                let Evidence::EnvKeyRemoved { key, .. } = &d.evidence else {
                    panic!("unexpected evidence {:?}", d.evidence);
                };
                (d.span.start.line, d.span.start.column, key.as_str())
            })
            .collect()
    }

    #[test]
    fn reports_removed_keys_in_inline_code() {
        let source = "Set `OLD_API_KEY`, `$OLD_API_KEY`, `${LEGACY_DB_URL}`,\n\
                      `OLD_API_KEY=1 cargo run`, and `process.env.OLD_API_KEY`.\n";
        assert_eq!(
            found(&run(source)),
            [
                (1, 5, "OLD_API_KEY"),
                (1, 20, "OLD_API_KEY"),
                (1, 36, "LEGACY_DB_URL"),
                (2, 1, "OLD_API_KEY"),
                (2, 32, "OLD_API_KEY"),
            ]
        );
    }

    #[test]
    fn diagnostic_names_the_template_and_commit() {
        let diagnostics = run("`OLD_API_KEY`\n");
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("{diagnostics:?}");
        };
        assert_eq!(diagnostic.rule, RuleId::StaleEnv);
        assert_eq!(diagnostic.severity, Severity::Error);
        assert_eq!(diagnostic.fix, None);
        assert_eq!(
            diagnostic.message,
            "environment variable `OLD_API_KEY` was removed from `.env.example`"
        );
        assert_eq!(
            diagnostic.evidence,
            Evidence::EnvKeyRemoved {
                key: "OLD_API_KEY".to_owned(),
                env_file: path(".env.example"),
                commit: "c-OLD_API_KEY".to_owned(),
            }
        );
        assert_eq!(
            (diagnostic.span.byte_start, diagnostic.span.byte_end),
            (0, 13)
        );
    }

    #[test]
    fn reports_each_key_once_per_inline_code_span() {
        let source = "`OLD_API_KEY=$OLD_API_KEY LEGACY_DB_URL=$OLD_API_KEY`\n";
        assert_eq!(
            found(&run(source)),
            [(1, 1, "OLD_API_KEY"), (1, 1, "LEGACY_DB_URL")]
        );
    }

    #[test]
    fn reports_exact_spans_in_code_blocks() {
        let source = "# Setup\n\n```sh\nexport OLD_API_KEY=abc\necho \"$OLD_API_KEY ${LEGACY_DB_URL}\"\n```\n\n\
                      > ```env\n> LEGACY_DB_URL=postgres://\n> ```\n";
        let diagnostics = run(source);
        assert_eq!(
            found(&diagnostics),
            [
                (4, 8, "OLD_API_KEY"),
                (5, 8, "OLD_API_KEY"),
                (5, 22, "LEGACY_DB_URL"),
                (9, 3, "LEGACY_DB_URL"),
            ]
        );
        let span = diagnostics[0].span;
        assert_eq!(&source[span.byte_start..span.byte_end], "OLD_API_KEY");
        assert_eq!(span.end.column, 19);
    }

    #[test]
    fn ignores_names_without_removal_history() {
        let source = "`PATH`, `CI`, `NODE_ENV`, `MY_SECRET_KEY`, `MY_OLD_API_KEY`,\n\
                      `OLD_API_KEY_V2`, `old_api_key`, `xOLD_API_KEY`, and `OLD_API_KEYS`.\n\n\
                      ```rust\nconst MAX_RETRY_COUNT: u32 = 3;\nlet key = env!(\"NEW_API_KEY\");\n```\n\n\
                      OLD_API_KEY outside code is prose.\n";
        assert_eq!(found(&run(source)), []);
    }

    #[test]
    fn skips_diff_and_patch_blocks() {
        let source = "```diff\n-OLD_API_KEY=1\n+NEW_API_KEY=1\n```\n\n\
                      ```Patch\n-LEGACY_DB_URL=x\n```\n";
        assert_eq!(found(&run(source)), []);
    }

    #[test]
    fn skips_fixtures_and_changelogs() {
        let source = "`OLD_API_KEY`\n";
        let config = Config::default();
        for name in [
            "tests/fixtures/README.md",
            "src/__fixtures__/a/README.md",
            "testdata/README.md",
            "CHANGELOG.md",
            "docs/RELEASE_NOTES.md",
        ] {
            assert_eq!(found(&run_doc_with(name, source, &config)), [], "{name}");
        }
        assert_eq!(
            found(&run_doc_with("docs/fixtures.md", source, &config)),
            [(1, 1, "OLD_API_KEY")]
        );
    }

    #[test]
    fn exclude_list_replaces_the_changelog_default() {
        let source = "`OLD_API_KEY`\n";
        let config = parse_config("[stale-env]\nexclude = [\"docs/upgrade.md\"]\n").unwrap();
        assert_eq!(found(&run_doc_with("docs/upgrade.md", source, &config)), []);
        assert_eq!(
            found(&run_doc_with("CHANGELOG.md", source, &config)),
            [(1, 1, "OLD_API_KEY")]
        );
        let config = parse_config("[rules]\nstale-env = false\n").unwrap();
        assert_eq!(found(&run_doc_with("README.md", source, &config)), []);
    }

    #[test]
    fn suppression_comments_silence_inline_code_and_whole_blocks() {
        let source = "<!-- koke-ignore-next-line stale-env -->\nUse `OLD_API_KEY`.\n\n\
                      <!-- koke-ignore-next-line -->\n```sh\nOLD_API_KEY=1\n```\n\n\
                      <!-- koke-ignore-next-line stale-path -->\n```sh\nLEGACY_DB_URL=1\n```\n\n\
                      `LEGACY_DB_URL`\n";
        assert_eq!(
            found(&run(source)),
            [(11, 1, "LEGACY_DB_URL"), (14, 1, "LEGACY_DB_URL")]
        );
    }

    #[test]
    fn ignores_lines_written_after_the_removal() {
        let source = "`OLD_API_KEY` was removed (new: see the guide).\n\n\
                      ```sh\nOLD_API_KEY=1 # new: kept\nLEGACY_DB_URL=1\n```\n\n\
                      `LEGACY_DB_URL\nnew: OLD_API_KEY`\n";
        assert_eq!(
            found(&run(source)),
            [(5, 1, "LEGACY_DB_URL"), (8, 1, "LEGACY_DB_URL")],
            "an inline code span on several lines counts when any of them predates the removal"
        );
    }

    #[test]
    fn empty_history_reports_nothing() {
        let snapshot = snapshot_with(&[("README.md", "`OLD_API_KEY`\n")], &[]);
        let doc = &snapshot.documents[&path("README.md")];
        assert_eq!(check(doc, &snapshot, &Config::default()), []);
    }

    #[test]
    fn identifiers_split_on_non_word_characters() {
        let names: Vec<_> = identifiers("${A_B}=é1_x-Y").collect();
        assert_eq!(names, [(2..5, "A_B"), (9..12, "1_x"), (13..14, "Y")]);
    }
}
