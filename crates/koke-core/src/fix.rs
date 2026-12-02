//! Applies the [`TextEdit`] fixes that diagnostics carry.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::types::{Diagnostic, RepoPath, TextEdit};

/// An edit that cannot be applied to its source.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyEditError {
    #[error("edit {byte_start}..{byte_end} is out of bounds for a {len}-byte file")]
    OutOfBounds {
        byte_start: usize,
        byte_end: usize,
        len: usize,
    },
    #[error("edit {byte_start}..{byte_end} splits a UTF-8 character")]
    NonCharBoundary { byte_start: usize, byte_end: usize },
    #[error("edits {first_start}..{first_end} and {second_start}..{second_end} overlap")]
    Overlapping {
        first_start: usize,
        first_end: usize,
        second_start: usize,
        second_end: usize,
    },
}

/// What `koke check --fix` changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixSummary {
    pub applied_edits: usize,
    /// Sorted by path.
    pub modified_files: Vec<RepoPath>,
}

/// Groups the fixes of `diagnostics` by file, each sorted by span with identical edits merged.
#[must_use]
pub fn collect_fixes(diagnostics: &[Diagnostic]) -> BTreeMap<RepoPath, Vec<TextEdit>> {
    let mut plan: BTreeMap<RepoPath, Vec<TextEdit>> = BTreeMap::new();
    for diagnostic in diagnostics {
        if let Some(fix) = &diagnostic.fix {
            plan.entry(diagnostic.file.clone())
                .or_default()
                .push(fix.clone());
        }
    }
    for edits in plan.values_mut() {
        edits.sort_by(|a, b| {
            (a.span.byte_start, a.span.byte_end, &a.replacement).cmp(&(
                b.span.byte_start,
                b.span.byte_end,
                &b.replacement,
            ))
        });
        edits.dedup();
    }
    plan
}

/// Returns `source` with every edit applied. Edits address byte ranges of the original `source`.
///
/// # Errors
///
/// Returns [`ApplyEditError`] when an edit is out of bounds, splits a UTF-8 character, or
/// overlaps another edit.
pub fn apply_edits(source: &str, edits: &[TextEdit]) -> Result<String, ApplyEditError> {
    let mut sorted: Vec<&TextEdit> = edits.iter().collect();
    for edit in &sorted {
        let (byte_start, byte_end) = (edit.span.byte_start, edit.span.byte_end);
        if byte_start > byte_end || byte_end > source.len() {
            return Err(ApplyEditError::OutOfBounds {
                byte_start,
                byte_end,
                len: source.len(),
            });
        }
        if !source.is_char_boundary(byte_start) || !source.is_char_boundary(byte_end) {
            return Err(ApplyEditError::NonCharBoundary {
                byte_start,
                byte_end,
            });
        }
    }
    sorted.sort_by_key(|edit| (edit.span.byte_start, edit.span.byte_end));
    if let Some([first, second]) = sorted
        .windows(2)
        .map(|pair| [pair[0].span, pair[1].span])
        .find(|[first, second]| first.byte_end > second.byte_start)
    {
        return Err(ApplyEditError::Overlapping {
            first_start: first.byte_start,
            first_end: first.byte_end,
            second_start: second.byte_start,
            second_end: second.byte_end,
        });
    }

    let mut fixed = String::with_capacity(source.len());
    let mut cursor = 0;
    for edit in sorted {
        fixed.push_str(&source[cursor..edit.span.byte_start]);
        fixed.push_str(&edit.replacement);
        cursor = edit.span.byte_end;
    }
    fixed.push_str(&source[cursor..]);
    Ok(fixed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Evidence, LineCol, RuleId, Severity, SourceSpan};

    /// Line and column are irrelevant to applying an edit.
    fn span(byte_start: usize, byte_end: usize) -> SourceSpan {
        let origin = LineCol { line: 1, column: 1 };
        SourceSpan {
            byte_start,
            byte_end,
            start: origin,
            end: origin,
        }
    }

    fn edit(byte_start: usize, byte_end: usize, replacement: &str) -> TextEdit {
        TextEdit {
            span: span(byte_start, byte_end),
            replacement: replacement.to_owned(),
        }
    }

    fn diagnostic(file: &str, fix: Option<TextEdit>) -> Diagnostic {
        Diagnostic {
            file: RepoPath::parse(file).unwrap(),
            rule: RuleId::BrokenLink,
            severity: Severity::Error,
            span: span(0, 0),
            message: String::new(),
            evidence: Evidence::LinkTargetMissing {
                target: String::new(),
            },
            fix,
        }
    }

    #[test]
    fn no_edits_return_source_unchanged() {
        assert_eq!(apply_edits("[a](old.md)\n", &[]).unwrap(), "[a](old.md)\n");
    }

    #[test]
    fn applies_edits_given_in_any_order() {
        let source = "[a](old.md) and `src/old.rs`\n";
        let edits = [edit(17, 27, "src/new.rs"), edit(4, 10, "renamed.md")];
        assert_eq!(
            apply_edits(source, &edits).unwrap(),
            "[a](renamed.md) and `src/new.rs`\n"
        );
    }

    #[test]
    fn applies_adjacent_insertions_and_deletions() {
        let edits = [
            edit(0, 0, "<"),
            edit(0, 1, ""),
            edit(1, 1, ">"),
            edit(3, 3, "!"),
        ];
        assert_eq!(apply_edits("abc", &edits).unwrap(), "<>bc!");
    }

    #[test]
    fn preserves_multi_byte_text_around_edits() {
        let source = "日本語 [リンク](古い.md) ✅\n";
        let start = source.find("古い.md").unwrap();
        let edits = [edit(start, start + "古い.md".len(), "新しい.md")];
        assert_eq!(
            apply_edits(source, &edits).unwrap(),
            "日本語 [リンク](新しい.md) ✅\n"
        );
    }

    #[test]
    fn rejects_out_of_bounds_and_inverted_ranges() {
        assert_eq!(
            apply_edits("abc", &[edit(2, 4, "x")]),
            Err(ApplyEditError::OutOfBounds {
                byte_start: 2,
                byte_end: 4,
                len: 3
            })
        );
        assert_eq!(
            apply_edits("abc", &[edit(2, 1, "x")]),
            Err(ApplyEditError::OutOfBounds {
                byte_start: 2,
                byte_end: 1,
                len: 3
            })
        );
    }

    #[test]
    fn rejects_ranges_that_split_a_character() {
        assert_eq!(
            apply_edits("é", &[edit(1, 2, "e")]),
            Err(ApplyEditError::NonCharBoundary {
                byte_start: 1,
                byte_end: 2
            })
        );
        assert_eq!(
            apply_edits("é", &[edit(0, 1, "e")]),
            Err(ApplyEditError::NonCharBoundary {
                byte_start: 0,
                byte_end: 1
            })
        );
    }

    #[test]
    fn rejects_overlapping_edits() {
        assert_eq!(
            apply_edits("abcdef", &[edit(3, 6, "x"), edit(0, 4, "y")]),
            Err(ApplyEditError::Overlapping {
                first_start: 0,
                first_end: 4,
                second_start: 3,
                second_end: 6
            })
        );
        assert!(matches!(
            apply_edits("abc", &[edit(1, 2, "x"), edit(1, 2, "y")]),
            Err(ApplyEditError::Overlapping { .. })
        ));
    }

    #[test]
    fn collect_fixes_groups_sorts_and_merges_identical_edits() {
        let diagnostics = [
            diagnostic("b.md", Some(edit(9, 12, "late"))),
            diagnostic("a.md", Some(edit(1, 2, "x"))),
            diagnostic("b.md", None),
            diagnostic("b.md", Some(edit(0, 3, "early"))),
            diagnostic("b.md", Some(edit(9, 12, "late"))),
            diagnostic("c.md", None),
        ];
        let plan = collect_fixes(&diagnostics);
        assert_eq!(
            plan.into_iter().collect::<Vec<_>>(),
            [
                (RepoPath::parse("a.md").unwrap(), vec![edit(1, 2, "x")]),
                (
                    RepoPath::parse("b.md").unwrap(),
                    vec![edit(0, 3, "early"), edit(9, 12, "late")]
                ),
            ]
        );
    }
}
