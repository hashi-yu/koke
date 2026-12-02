//! Pure conversions from `koke-core` values to LSP values.
//!
//! LSP positions count UTF-16 code units (the protocol's default encoding), while `koke-core`
//! spans are UTF-8 byte offsets, so every range is derived from the byte offsets and the source
//! text they address.

use koke_core::types::{Diagnostic, Severity, SourceSpan};
use tower_lsp::lsp_types::{
    CodeAction, CodeActionKind, Diagnostic as LspDiagnostic, DiagnosticSeverity, NumberOrString,
    Position, Range, TextEdit, Url, WorkspaceEdit,
};

/// Converts a UTF-8 byte offset in `source` to a 0-based LSP position counting UTF-16 code units.
///
/// `\n`, `\r\n`, and a lone `\r` each end a line. An offset past the end clamps to `source.len()`,
/// one inside a character moves back to its start, and one between `\r` and `\n` lands at the
/// end of the line.
#[must_use]
pub fn byte_offset_to_lsp_position(source: &str, byte_offset: usize) -> Position {
    let mut offset = byte_offset.min(source.len());
    while !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let mut line = 0_usize;
    let mut character = 0_usize;
    for (index, ch) in source[..offset].char_indices() {
        match ch {
            '\r' if source[index + 1..].starts_with('\n') => {}
            '\r' | '\n' => {
                line += 1;
                character = 0;
            }
            _ => character += ch.len_utf16(),
        }
    }
    Position::new(saturating_u32(line), saturating_u32(character))
}

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Converts `span`'s byte offsets in `source` to an LSP range.
#[must_use]
pub fn span_to_lsp_range(source: &str, span: SourceSpan) -> Range {
    Range::new(
        byte_offset_to_lsp_position(source, span.byte_start),
        byte_offset_to_lsp_position(source, span.byte_end),
    )
}

/// Converts a diagnostic computed from `source` to an LSP diagnostic.
#[must_use]
pub fn to_lsp_diagnostic(source: &str, diag: &Diagnostic) -> LspDiagnostic {
    LspDiagnostic {
        range: span_to_lsp_range(source, diag.span),
        severity: Some(match diag.severity {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
        }),
        code: Some(NumberOrString::String(diag.rule.as_str().to_owned())),
        source: Some("koke".to_owned()),
        message: diag.message.clone(),
        ..LspDiagnostic::default()
    }
}

/// Returns the preferred Quick Fix that applies `diag`'s fix to the document at `uri`, or `None`
/// when `diag` has no fix.
#[must_use]
pub fn to_quick_fix(uri: &Url, source: &str, diag: &Diagnostic) -> Option<CodeAction> {
    let edit = diag.fix.as_ref()?;
    let text_edit = TextEdit {
        range: span_to_lsp_range(source, edit.span),
        new_text: edit.replacement.clone(),
    };
    Some(CodeAction {
        title: format!("Replace with `{}`", edit.replacement),
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: Some(vec![to_lsp_diagnostic(source, diag)]),
        edit: Some(WorkspaceEdit {
            changes: Some([(uri.clone(), vec![text_edit])].into()),
            ..WorkspaceEdit::default()
        }),
        is_preferred: Some(true),
        ..CodeAction::default()
    })
}

/// Returns whether two ranges share at least one position, endpoints included, so an empty
/// range (a cursor) at either end of `b` overlaps it.
#[must_use]
pub fn ranges_overlap(a: Range, b: Range) -> bool {
    a.start <= b.end && b.start <= a.end
}

#[cfg(test)]
mod tests {
    use koke_core::types::{Evidence, LineCol, RepoPath, RuleId, TextEdit as CoreTextEdit};

    use super::*;

    fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range::new(pos(start.0, start.1), pos(end.0, end.1))
    }

    /// Byte span of the first occurrence of `needle` in `source`. Line/column fields are unused
    /// by the conversions, so they are left at a fixed value.
    fn span_of(source: &str, needle: &str) -> SourceSpan {
        let start = source.find(needle).unwrap();
        let unused = LineCol { line: 1, column: 1 };
        SourceSpan {
            byte_start: start,
            byte_end: start + needle.len(),
            start: unused,
            end: unused,
        }
    }

    fn renamed_link(source: &str, old: &str, new: &str) -> Diagnostic {
        let span = span_of(source, old);
        Diagnostic {
            file: RepoPath::parse("README.md").unwrap(),
            rule: RuleId::BrokenLink,
            severity: Severity::Error,
            span,
            message: format!("link target `{old}` was renamed to `{new}`"),
            evidence: Evidence::PathRenamed {
                old_path: RepoPath::parse(old).unwrap(),
                new_path: RepoPath::parse(new).unwrap(),
                commit: "abc1234".to_owned(),
            },
            fix: Some(CoreTextEdit {
                span,
                replacement: new.to_owned(),
            }),
        }
    }

    #[test]
    fn ascii_offsets_count_columns_and_lines() {
        let source = "abc\ndef\n";
        assert_eq!(byte_offset_to_lsp_position(source, 0), pos(0, 0));
        assert_eq!(byte_offset_to_lsp_position(source, 2), pos(0, 2));
        assert_eq!(byte_offset_to_lsp_position(source, 3), pos(0, 3));
        assert_eq!(byte_offset_to_lsp_position(source, 4), pos(1, 0));
        assert_eq!(byte_offset_to_lsp_position(source, 6), pos(1, 2));
        assert_eq!(byte_offset_to_lsp_position(source, 8), pos(2, 0));
    }

    #[test]
    fn japanese_characters_count_one_utf16_unit_each() {
        let source = "日本語 [a](b.md)";
        let span = span_of(source, "b.md");
        assert_eq!(span.byte_start, 14);
        assert_eq!(span_to_lsp_range(source, span), range((0, 8), (0, 12)));
    }

    #[test]
    fn emoji_counts_two_utf16_units() {
        let source = "😀 x\n😀😀y";
        assert_eq!(byte_offset_to_lsp_position(source, 5), pos(0, 3));
        assert_eq!(byte_offset_to_lsp_position(source, source.len()), pos(1, 5));
    }

    #[test]
    fn crlf_is_one_line_ending_and_carriage_return_is_not_text() {
        let source = "ab\r\ncd\r\n";
        assert_eq!(byte_offset_to_lsp_position(source, 2), pos(0, 2));
        assert_eq!(byte_offset_to_lsp_position(source, 3), pos(0, 2));
        assert_eq!(byte_offset_to_lsp_position(source, 4), pos(1, 0));
        assert_eq!(byte_offset_to_lsp_position(source, 5), pos(1, 1));
        assert_eq!(byte_offset_to_lsp_position(source, 8), pos(2, 0));
    }

    #[test]
    fn lone_carriage_return_ends_a_line() {
        assert_eq!(byte_offset_to_lsp_position("a\rb", 2), pos(1, 0));
    }

    #[test]
    fn out_of_range_and_mid_character_offsets_are_clamped() {
        let source = "a日";
        assert_eq!(byte_offset_to_lsp_position(source, 99), pos(0, 2));
        assert_eq!(byte_offset_to_lsp_position(source, 2), pos(0, 1));
    }

    #[test]
    fn multi_line_spans_convert_both_ends() {
        let source = "intro\r\n[link\r\ntext](a.md)\n";
        let span = span_of(source, "[link\r\ntext]");
        assert_eq!(span_to_lsp_range(source, span), range((1, 0), (2, 5)));
    }

    #[test]
    fn ranges_overlap_includes_cursors_and_boundaries() {
        let target = range((1, 4), (1, 10));
        assert!(ranges_overlap(range((1, 6), (1, 6)), target));
        assert!(ranges_overlap(range((1, 4), (1, 4)), target));
        assert!(ranges_overlap(range((1, 10), (1, 10)), target));
        assert!(ranges_overlap(range((0, 0), (5, 0)), target));
        assert!(ranges_overlap(range((1, 8), (2, 0)), target));
        assert!(!ranges_overlap(range((1, 3), (1, 3)), target));
        assert!(!ranges_overlap(range((1, 11), (1, 11)), target));
        assert!(!ranges_overlap(range((0, 0), (1, 3)), target));
        assert!(!ranges_overlap(range((2, 0), (2, 5)), target));
    }

    #[test]
    fn diagnostics_carry_severity_rule_source_and_message() {
        let source = "😀 [a](old.md)\n";
        let mut diag = renamed_link(source, "old.md", "new.md");
        let lsp = to_lsp_diagnostic(source, &diag);
        assert_eq!(lsp.range, range((0, 7), (0, 13)));
        assert_eq!(lsp.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            lsp.code,
            Some(NumberOrString::String("broken-link".to_owned()))
        );
        assert_eq!(lsp.source.as_deref(), Some("koke"));
        assert_eq!(lsp.message, "link target `old.md` was renamed to `new.md`");

        diag.severity = Severity::Warning;
        assert_eq!(
            to_lsp_diagnostic(source, &diag).severity,
            Some(DiagnosticSeverity::WARNING)
        );
    }

    #[test]
    fn quick_fix_replaces_the_fix_span_in_the_document() {
        let uri = Url::parse("file:///repo/README.md").unwrap();
        let source = "日本語\n[a](old.md)\n";
        let diag = renamed_link(source, "old.md", "new.md");

        let action = to_quick_fix(&uri, source, &diag).unwrap();

        assert_eq!(action.title, "Replace with `new.md`");
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.is_preferred, Some(true));
        assert_eq!(
            action.diagnostics,
            Some(vec![to_lsp_diagnostic(source, &diag)])
        );
        let changes = action.edit.unwrap().changes.unwrap();
        assert_eq!(
            changes[&uri],
            [TextEdit {
                range: range((1, 4), (1, 10)),
                new_text: "new.md".to_owned(),
            }]
        );
        assert_eq!(changes.len(), 1);
    }

    #[test]
    fn diagnostics_without_a_fix_have_no_quick_fix() {
        let uri = Url::parse("file:///repo/README.md").unwrap();
        let source = "[a](old.md)\n";
        let mut diag = renamed_link(source, "old.md", "new.md");
        diag.fix = None;
        assert_eq!(to_quick_fix(&uri, source, &diag), None);
    }
}
