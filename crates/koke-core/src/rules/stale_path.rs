//! `stale-path`: file paths in inline code that Git history shows were renamed or deleted.
//!
//! Precision comes first. A code span is reported only when it reads as one path, nothing live
//! matches it, and Git history records the rename or deletion of exactly that path. Paths with
//! no history, such as `path/to/file.ts`, are never reported. Neither are bare file names such
//! as `requirements.txt` or `.env`, nor paths in a hidden directory such as `.cargo/config`:
//! documentation usually means the kind of file every project has, not this repository's copy.
//! Write `./name` or `/name` to make such a token a path.

use crate::config::Config;
use crate::git::PathHistory;
use crate::markdown::{InlineCode, ParsedDocument};
use crate::rules::broken_link::{is_line_anchor, is_placeholder};
use crate::snapshot::RepositorySnapshot;
use crate::types::{Diagnostic, Evidence, RepoPath, RuleId, Severity, TextEdit};

/// Characters that mark a code span as a glob, template, URL, shell expression, or code rather
/// than a literal path.
const NON_PATH_CHARS: [char; 15] = [
    ':', '#', '\\', '*', '?', '[', ']', '{', '}', '<', '>', '$', '~', '=', '|',
];

/// Reports inline code spans in `doc` that name a renamed or deleted path.
#[must_use]
pub fn check(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    config: &Config,
) -> Vec<Diagnostic> {
    if config.is_stale_path_excluded(&doc.path) {
        return Vec::new();
    }
    doc.inline_codes
        .iter()
        .filter_map(|code| check_code(doc, snapshot, code))
        .collect()
}

fn check_code(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    code: &InlineCode,
) -> Option<Diagnostic> {
    let text = code.text.trim();
    let token = PathToken::parse(text)?;
    let doc_dir = doc.path.parent();
    let resolutions = token.resolutions(doc_dir.as_ref());
    if resolutions.iter().any(|(path, _)| is_live(snapshot, path)) {
        return None;
    }
    let (old_path, base, fate) = resolutions.into_iter().find_map(|(path, base)| {
        let fate = snapshot.git_paths.get(&path)?;
        Some((path, base, fate))
    })?;
    if token.anchor == Anchor::Unprefixed && is_ambiguous(snapshot, token.path, fate) {
        return None;
    }

    let (message, evidence, fix) = match fate {
        PathHistory::Renamed { to, commit } => {
            let replacement = token.respell(base, to, doc_dir.as_ref()) + token.line_ref;
            // The content span covers any surrounding spaces, so only an unpadded token is fixed.
            let fix = code
                .content_span
                .filter(|_| text.len() == code.text.len() && fits_in_code_span(&replacement))
                .map(|span| TextEdit { span, replacement });
            (
                format!("path `{old_path}` was renamed to `{to}`"),
                Evidence::PathRenamed {
                    old_path,
                    new_path: to.clone(),
                    commit: commit.clone(),
                },
                fix,
            )
        }
        PathHistory::Deleted { commit } => (
            format!("path `{old_path}` was deleted"),
            Evidence::PathDeleted {
                path: old_path,
                commit: commit.clone(),
            },
            None,
        ),
    };
    Some(Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::StalePath,
        severity: Severity::Error,
        span: code.span,
        message,
        evidence,
        fix,
    })
}

/// A code span that reads as a single file path.
struct PathToken<'a> {
    anchor: Anchor,
    /// The path as written, without its line reference.
    path: &'a str,
    /// A trailing `:42`, `:42:7`, `:10-20`, `#L42`, or `#L10-L20`, kept verbatim in fixes.
    line_ref: &'a str,
}

/// What a token's path is relative to, as its spelling says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    /// `src/lib.rs`: the repository root, else the document's directory. Always has a `/` and
    /// never starts with `.`.
    Unprefixed,
    /// `/src/lib.rs`: the repository root.
    Slash,
    /// `./lib.rs` or `../lib.rs`: the document's directory.
    Dot,
}

/// The directory a token resolved against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base {
    Root,
    DocDir,
}

impl<'a> PathToken<'a> {
    /// Returns `None` unless `text` is one literal path: no whitespace, scheme, glob, template,
    /// or trailing `/`. Without a `/`, `./`, or `../` prefix it needs a `/` and must not start in
    /// a hidden directory.
    fn parse(text: &'a str) -> Option<Self> {
        if text.contains(char::is_whitespace) {
            return None;
        }
        let (path, line_ref) = split_line_ref(text);
        if path.is_empty()
            || path.ends_with('/')
            || path.contains("//")
            || path.contains(NON_PATH_CHARS)
            || is_placeholder(path)
        {
            return None;
        }
        let anchor = if path.starts_with('/') {
            Anchor::Slash
        } else if path.starts_with("./") || path.starts_with("../") {
            Anchor::Dot
        } else if path.contains('/') && !path.starts_with('.') {
            Anchor::Unprefixed
        } else {
            return None;
        };
        Some(Self {
            anchor,
            path,
            line_ref,
        })
    }

    /// Repository paths the token may name, in lookup order.
    fn resolutions(&self, doc_dir: Option<&RepoPath>) -> Vec<(RepoPath, Base)> {
        let root = || RepoPath::join_relative(None, self.path).map(|path| (path, Base::Root));
        let doc = || RepoPath::join_relative(doc_dir, self.path).map(|path| (path, Base::DocDir));
        match self.anchor {
            Anchor::Slash => root().into_iter().collect(),
            Anchor::Dot => doc().into_iter().collect(),
            // A document at the root has no separate directory to fall back to.
            Anchor::Unprefixed => root()
                .into_iter()
                .chain(doc_dir.and_then(|_| doc()))
                .collect(),
        }
    }

    /// Spells `to` the way this token spelled the path it resolved against `base`.
    fn respell(&self, base: Base, to: &RepoPath, doc_dir: Option<&RepoPath>) -> String {
        match (self.anchor, base) {
            (Anchor::Slash, _) => format!("/{to}"),
            (_, Base::Root) => to.to_string(),
            (_, Base::DocDir) => {
                let relative = to.relative_to(doc_dir);
                if self.path.starts_with("./") && !relative.starts_with("../") {
                    format!("./{relative}")
                } else {
                    relative
                }
            }
        }
    }
}

/// A backtick would close the code span, and Markdown may strip a space at either end.
fn fits_in_code_span(replacement: &str) -> bool {
    !replacement.contains('`')
        && !replacement.starts_with(char::is_whitespace)
        && !replacement.ends_with(char::is_whitespace)
}

/// Splits a trailing line reference such as `:42`, `:42:7`, `:10-20`, `#L42`, or `#L10-L20`.
fn split_line_ref(text: &str) -> (&str, &str) {
    if let Some(at) = text.rfind('#')
        && is_line_anchor(&text[at + 1..])
    {
        return text.split_at(at);
    }
    if let Some(at) = text.find(':')
        && is_line_numbers(&text[at + 1..])
    {
        return text.split_at(at);
    }
    (text, "")
}

/// Matches `42`, `42:7`, and `10-20`.
fn is_line_numbers(text: &str) -> bool {
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match text.split_once([':', '-']) {
        Some((first, second)) => is_digits(first) && is_digits(second),
        None => is_digits(text),
    }
}

/// A live file or directory, or a path below a symlink to a directory the walker did not follow.
fn is_live(snapshot: &RepositorySnapshot, path: &RepoPath) -> bool {
    snapshot.live_files.contains(path)
        || snapshot.live_dirs.contains(path)
        || path
            .ancestors()
            .any(|ancestor| snapshot.live_files.contains(&ancestor))
}

/// An unprefixed path such as `src/lib.rs` may name a file in any package. It is ambiguous when a
/// live file other than the rename target ends with it.
fn is_ambiguous(snapshot: &RepositorySnapshot, written: &str, fate: &PathHistory) -> bool {
    let Some(written) = RepoPath::parse(written) else {
        return true;
    };
    let renamed_to = match fate {
        PathHistory::Renamed { to, .. } => Some(to),
        PathHistory::Deleted { .. } => None,
    };
    let tail = format!("/{written}");
    snapshot
        .live_files
        .iter()
        .any(|file| Some(file) != renamed_to && file.as_str().ends_with(&tail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_config;
    use crate::rules::analyze_document;
    use crate::rules::tests::{path, snapshot_with};

    fn renamed(to: &str) -> PathHistory {
        PathHistory::Renamed {
            to: path(to),
            commit: "c1".to_owned(),
        }
    }

    fn deleted() -> PathHistory {
        PathHistory::Deleted {
            commit: "c2".to_owned(),
        }
    }

    fn run(
        name: &str,
        source: &str,
        files: &[&str],
        history: &[(&str, PathHistory)],
        config: &Config,
    ) -> Vec<Diagnostic> {
        let mut all: Vec<(&str, &str)> = files.iter().map(|file| (*file, "")).collect();
        all.push((name, source));
        let snapshot = snapshot_with(&all, history);
        check(&snapshot.documents[&path(name)], &snapshot, config)
    }

    fn check_file(
        name: &str,
        source: &str,
        files: &[&str],
        history: &[(&str, PathHistory)],
    ) -> Vec<Diagnostic> {
        run(name, source, files, history, &Config::default())
    }

    /// Applies every fix and returns the result, so a test reads as before and after.
    fn fixed(source: &str, diagnostics: &[Diagnostic]) -> String {
        let mut fixed = source.to_owned();
        for edit in diagnostics.iter().rev().filter_map(|d| d.fix.as_ref()) {
            fixed.replace_range(edit.span.byte_start..edit.span.byte_end, &edit.replacement);
        }
        fixed
    }

    fn messages(diagnostics: &[Diagnostic]) -> Vec<&str> {
        diagnostics.iter().map(|d| d.message.as_str()).collect()
    }

    #[test]
    fn renamed_path_gets_evidence_and_a_fix() {
        let source = "Edit `src/old.rs` to start.\n";
        let diagnostics = check_file(
            "README.md",
            source,
            &["src/new.rs"],
            &[("src/old.rs", renamed("src/new.rs"))],
        );
        assert_eq!(
            messages(&diagnostics),
            ["path `src/old.rs` was renamed to `src/new.rs`"]
        );
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.rule, RuleId::StalePath);
        assert_eq!(
            diagnostic.evidence,
            Evidence::PathRenamed {
                old_path: path("src/old.rs"),
                new_path: path("src/new.rs"),
                commit: "c1".to_owned(),
            }
        );
        assert_eq!(
            &source[diagnostic.span.byte_start..diagnostic.span.byte_end],
            "`src/old.rs`"
        );
        assert_eq!(fixed(source, &diagnostics), "Edit `src/new.rs` to start.\n");
    }

    #[test]
    fn fixes_keep_the_original_spelling_and_line_reference() {
        let source = "`./old.md` `../lib/a.rs:42` `/lib/a.rs:42:7` `lib/a.rs:10-20` \
                      ``lib/a.rs#L42`` ` lib/a.rs#L10-L20 ` `sub/old.md`\n";
        let history = [
            ("docs/old.md", renamed("docs/guide/new.md")),
            ("lib/a.rs", renamed("src/b.rs")),
            ("docs/sub/old.md", renamed("docs/guide/new.md")),
        ];
        let files = ["docs/guide/new.md", "src/b.rs"];
        let diagnostics = check_file("docs/index.md", source, &files, &history);
        assert_eq!(diagnostics.len(), 7);
        assert_eq!(
            fixed(source, &diagnostics),
            "`./guide/new.md` `../src/b.rs:42` `/src/b.rs:42:7` `src/b.rs:10-20` \
             ``src/b.rs#L42`` ` src/b.rs#L10-L20 ` `guide/new.md`\n"
        );
    }

    #[test]
    fn dot_prefix_is_dropped_when_the_new_path_leaves_the_directory() {
        let source = "`./old.md`\n";
        let history = [("docs/old.md", renamed("guide/new.md"))];
        let diagnostics = check_file("docs/index.md", source, &["guide/new.md"], &history);
        assert_eq!(fixed(source, &diagnostics), "`../guide/new.md`\n");
    }

    #[test]
    fn deleted_path_gets_evidence_without_a_fix() {
        let diagnostics = check_file(
            "README.md",
            "Run `scripts/setup.sh`.\n",
            &[],
            &[("scripts/setup.sh", deleted())],
        );
        assert_eq!(
            messages(&diagnostics),
            ["path `scripts/setup.sh` was deleted"]
        );
        assert_eq!(
            diagnostics[0].evidence,
            Evidence::PathDeleted {
                path: path("scripts/setup.sh"),
                commit: "c2".to_owned(),
            }
        );
        assert_eq!(diagnostics[0].fix, None);
    }

    #[test]
    fn code_with_surrounding_spaces_is_reported_without_a_fix() {
        let diagnostics = check_file(
            "README.md",
            "`  src/old.rs  `\n",
            &["src/new.rs"],
            &[("src/old.rs", renamed("src/new.rs"))],
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].fix, None);
    }

    #[test]
    fn rename_that_would_break_the_code_span_is_reported_without_a_fix() {
        for to in ["src/a`b.rs", "src/new.rs\u{a0}", "\u{3000}src/new.rs"] {
            let diagnostics = check_file(
                "README.md",
                "`src/old.rs`\n",
                &[to],
                &[("src/old.rs", renamed(to))],
            );
            assert_eq!(
                messages(&diagnostics),
                [format!("path `src/old.rs` was renamed to `{to}`")],
                "{to:?}"
            );
            assert_eq!(diagnostics[0].fix, None, "{to:?}");
        }
    }

    #[test]
    fn paths_without_history_are_never_reported() {
        let source = "`path/to/file.ts` `src/missing.rs` `config.yaml` `foo.bar`\n";
        assert_eq!(check_file("README.md", source, &[], &[]), []);
    }

    #[test]
    fn non_path_code_is_ignored_even_when_history_matches() {
        let source = "`cargo test docs/old.md` `https://example.com/docs/old.md` \
                      `file:docs/old.md` `docs/old.md/` `docs/*.md` `docs/<name>.md` \
                      `$ROOT/docs/old.md` `~/docs/old.md` `{docs/old.md}` `docs/.../old.md` \
                      `docs/old.md#usage` `C:\\docs\\old.md` `KEY=docs/old.md` `//docs/old.md` \
                      `build` `docs/old.md:abc` `old.md`\n";
        let history = [
            ("docs/old.md", deleted()),
            ("build", deleted()),
            ("old.md", deleted()),
        ];
        assert_eq!(check_file("README.md", source, &[], &history), []);
    }

    #[test]
    fn live_paths_are_never_reported() {
        let history = [
            ("docs/a.md", deleted()),
            ("api/a.md", deleted()),
            ("linked/inner.rs", deleted()),
        ];
        // `api/a.md` is live relative to the document even though the root path was deleted.
        let source = "`docs/a.md` `api/a.md` `linked/inner.rs`\n";
        let files = ["docs/a.md", "guide/api/a.md", "linked"];
        assert_eq!(check_file("guide/index.md", source, &files, &history), []);
    }

    #[test]
    fn unprefixed_paths_fall_back_to_the_document_directory() {
        let source = "`guides/setup.md`\n";
        let history = [("docs/guides/setup.md", renamed("docs/install.md"))];
        let diagnostics = check_file("docs/index.md", source, &["docs/install.md"], &history);
        assert_eq!(
            messages(&diagnostics),
            ["path `docs/guides/setup.md` was renamed to `docs/install.md`"]
        );
        assert_eq!(fixed(source, &diagnostics), "`install.md`\n");
    }

    #[test]
    fn prefixed_paths_resolve_only_where_they_point() {
        let history = [("old.md", deleted()), ("docs/x.md", deleted())];
        let source = "`./old.md` `/x.md`\n";
        assert_eq!(check_file("docs/index.md", source, &[], &history), []);
    }

    #[test]
    fn bare_names_are_reported_only_when_anchored() {
        let history = [
            ("requirements.txt", deleted()),
            (".env", deleted()),
            ("docs/setup.md", renamed("docs/install.md")),
        ];
        let source =
            "`requirements.txt` `.env` `setup.md` `./requirements.txt` `/.env` `./setup.md`\n";
        let diagnostics = check_file("docs/index.md", source, &["docs/install.md"], &history);
        assert_eq!(
            messages(&diagnostics),
            [
                "path `.env` was deleted",
                "path `docs/setup.md` was renamed to `docs/install.md`",
            ]
        );
        let diagnostics = check_file("README.md", "`./requirements.txt`\n", &[], &history);
        assert_eq!(
            messages(&diagnostics),
            ["path `requirements.txt` was deleted"]
        );
    }

    #[test]
    fn hidden_directories_are_reported_only_when_anchored() {
        let history = [
            (".cargo/config", renamed(".cargo/config.toml")),
            (".github/workflows/ci.yml", deleted()),
        ];
        let source = "`.cargo/config` `.github/workflows/ci.yml` `/.github/workflows/ci.yml`\n";
        let diagnostics = check_file("README.md", source, &[".cargo/config.toml"], &history);
        assert_eq!(
            messages(&diagnostics),
            ["path `.github/workflows/ci.yml` was deleted"]
        );
    }

    #[test]
    fn paths_that_end_another_live_file_are_ambiguous() {
        let history = [
            ("src/main.rs", deleted()),
            ("src/index.ts", renamed("app/src/index.ts")),
            ("lib/config.js", renamed("src/lib/config.js")),
        ];
        let files = [
            "crates/a/src/main.rs",
            "app/src/index.ts",
            "web/src/index.ts",
            "src/lib/config.js",
        ];
        let source = "`src/main.rs` `src/index.ts` `lib/config.js` `/src/main.rs`\n";
        let diagnostics = check_file("README.md", source, &files, &history);
        assert_eq!(
            messages(&diagnostics),
            [
                "path `lib/config.js` was renamed to `src/lib/config.js`",
                "path `src/main.rs` was deleted",
            ]
        );
    }

    #[test]
    fn changelogs_are_excluded_by_default() {
        let history = [("src/old.rs", deleted())];
        let source = "Removed `src/old.rs`.\n";
        for name in ["CHANGELOG.md", "crates/core/changelog.md", "HISTORY.md"] {
            assert_eq!(check_file(name, source, &[], &history), [], "{name}");
        }
        let config = parse_config("[stale-path]\nexclude = []\n").unwrap();
        assert_eq!(run("CHANGELOG.md", source, &[], &history, &config).len(), 1);
        let config = parse_config("[stale-path]\nexclude = [\"docs/adr\"]\n").unwrap();
        assert_eq!(run("docs/adr/1.md", source, &[], &history, &config), []);
    }

    #[test]
    fn suppression_comments_silence_stale_path() {
        let source = "<!-- koke-ignore-next-line stale-path -->\n`src/a.rs`\n\n\
                      <!-- koke-ignore-next-line broken-link -->\n`src/b.rs`\n";
        let snapshot = snapshot_with(
            &[("README.md", source)],
            &[("src/a.rs", deleted()), ("src/b.rs", deleted())],
        );
        let doc = &snapshot.documents[&path("README.md")];
        let diagnostics = analyze_document(doc, &snapshot, &Config::default());
        assert_eq!(messages(&diagnostics), ["path `src/b.rs` was deleted"]);
    }

    #[test]
    fn line_references() {
        for (text, path, line_ref) in [
            ("a.rs:42", "a.rs", ":42"),
            ("a.rs:42:7", "a.rs", ":42:7"),
            ("a.rs:10-20", "a.rs", ":10-20"),
            ("a.rs#L42", "a.rs", "#L42"),
            ("a.rs#L10-L20", "a.rs", "#L10-L20"),
            ("a.rs:x", "a.rs:x", ""),
            ("a.rs:1-2-3", "a.rs:1-2-3", ""),
            ("a.rs#usage", "a.rs#usage", ""),
        ] {
            assert_eq!(split_line_ref(text), (path, line_ref), "{text}");
        }
    }
}
