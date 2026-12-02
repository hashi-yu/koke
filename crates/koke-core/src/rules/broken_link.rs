//! `broken-link`: relative links and images whose target file or heading anchor is missing.

use std::borrow::Cow;
use std::fmt::Write as _;

use percent_encoding::percent_decode_str;

use crate::git::PathHistory;
use crate::markdown::{LinkKind, LinkRef, ParsedDocument};
use crate::snapshot::RepositorySnapshot;
use crate::types::{Diagnostic, Evidence, RepoPath, RuleId, Severity, TextEdit};

/// Reports links in `doc` that point at missing repository paths or missing anchors.
///
/// Skips URLs with a scheme, protocol-relative URLs, template placeholders, empty destinations,
/// and destinations that leave the repository root.
#[must_use]
pub fn check(doc: &ParsedDocument, snapshot: &RepositorySnapshot) -> Vec<Diagnostic> {
    doc.links
        .iter()
        .filter_map(|link| check_link(doc, snapshot, link))
        .collect()
}

fn check_link(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    link: &LinkRef,
) -> Option<Diagnostic> {
    let dest = Destination::parse(&link.raw_dest)?;
    if dest.path.is_empty() {
        return missing_anchor(doc, link, doc, dest.anchor()?);
    }
    let decoded = percent_decode_str(dest.path).decode_utf8().ok()?;
    let base_dir = doc.path.parent();
    let target = RepoPath::join_relative(base_dir.as_ref(), &decoded)?;

    if target == doc.path {
        return missing_anchor(doc, link, doc, dest.anchor()?);
    }
    if snapshot.live_files.contains(&target) {
        let target_doc = snapshot.documents.get(&target)?;
        return missing_anchor(doc, link, target_doc, dest.anchor()?);
    }
    if snapshot.live_dirs.contains(&target) {
        // GitHub renders a directory's README.md below its listing; anchors land there.
        let readme = RepoPath::join_relative(Some(&target), "README.md")?;
        let target_doc = snapshot.documents.get(&readme)?;
        return missing_anchor(doc, link, target_doc, dest.anchor()?);
    }
    // A "file" with children is a symlink to a directory the walker did not follow.
    if target
        .ancestors()
        .any(|ancestor| snapshot.live_files.contains(&ancestor))
    {
        return None;
    }
    Some(missing_target(doc, snapshot, link, &dest, target))
}

/// A link destination split into path, query, and fragment.
struct Destination<'a> {
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

impl<'a> Destination<'a> {
    /// Returns `None` for destinations that cannot name a repository path.
    fn parse(raw: &'a str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with("//") || has_scheme(raw) || is_placeholder(raw) {
            return None;
        }
        let (rest, fragment) = match raw.split_once('#') {
            Some((rest, fragment)) => (rest, Some(fragment)),
            None => (raw, None),
        };
        let (path, query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        Some(Self {
            path,
            query,
            fragment,
        })
    }

    /// The fragment to verify against headings. A query (such as GitHub's `?plain=1`) switches
    /// to a source view where heading anchors do not apply.
    fn anchor(&self) -> Option<&'a str> {
        self.fragment.filter(|_| self.query.is_none())
    }

    /// The text after the path, kept verbatim when a fix rewrites the path.
    fn suffix(&self) -> String {
        let mut suffix = String::new();
        if let Some(query) = self.query {
            suffix.push('?');
            suffix.push_str(query);
        }
        if let Some(fragment) = self.fragment {
            suffix.push('#');
            suffix.push_str(fragment);
        }
        suffix
    }
}

/// Matches an RFC 3986 scheme prefix such as `https:`, `mailto:`, or `vscode:`.
fn has_scheme(raw: &str) -> bool {
    let Some((scheme, _)) = raw.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Template placeholders such as `{name}`, `${VAR}`, `{{ page }}`, `<name>`, or `...`.
pub(super) fn is_placeholder(raw: &str) -> bool {
    raw.contains(['{', '}', '<', '>']) || raw.split('/').any(|segment| segment == "...")
}

fn missing_target(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    link: &LinkRef,
    dest: &Destination<'_>,
    target: RepoPath,
) -> Diagnostic {
    let noun = match link.kind {
        LinkKind::Image => "image",
        LinkKind::Inline | LinkKind::Definition => "link target",
    };
    let (message, evidence, fix) = match snapshot.git_paths.get(&target) {
        Some(PathHistory::Renamed { to, commit }) => {
            let base_dir = doc.path.parent();
            let mut new_path = if dest.path.starts_with('/') {
                format!("/{to}")
            } else {
                to.relative_to(base_dir.as_ref())
            };
            // Without `./`, `https:guide.md` would read as a URL.
            if has_scheme(&new_path) {
                new_path.insert_str(0, "./");
            }
            let replacement = encode_path(&new_path) + &dest.suffix();
            let fix = link
                .dest_span
                .filter(|_| Destination::parse(&replacement).is_some())
                .map(|span| TextEdit { span, replacement });
            (
                format!("{noun} `{target}` was renamed to `{to}`"),
                Evidence::PathRenamed {
                    old_path: target,
                    new_path: to.clone(),
                    commit: commit.clone(),
                },
                fix,
            )
        }
        Some(PathHistory::Deleted { commit }) => (
            format!("{noun} `{target}` was deleted"),
            Evidence::PathDeleted {
                path: target,
                commit: commit.clone(),
            },
            None,
        ),
        None => (
            format!("{noun} `{target}` does not exist"),
            Evidence::LinkTargetMissing {
                target: target.to_string(),
            },
            None,
        ),
    };
    Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::BrokenLink,
        severity: Severity::Error,
        span: link.span,
        message,
        evidence,
        fix,
    }
}

/// Percent-encodes the characters that would end, escape, or entity-decode in a bare Markdown
/// link destination, or make it read as a placeholder.
fn encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(
            c,
            ' ' | '(' | ')' | '<' | '>' | '{' | '}' | '#' | '?' | '%' | '&' | '\\' | '"' | '\''
        ) || c.is_whitespace()
            || c.is_control()
        {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(encoded, "%{byte:02X}");
            }
        } else {
            encoded.push(c);
        }
    }
    encoded
}

fn missing_anchor(
    doc: &ParsedDocument,
    link: &LinkRef,
    target_doc: &ParsedDocument,
    fragment: &str,
) -> Option<Diagnostic> {
    let anchor = percent_decode_str(fragment).decode_utf8_lossy();
    if anchor_exists(target_doc, &anchor) {
        return None;
    }
    let suggestion = nearest_heading(target_doc, &normalize_anchor(&anchor));
    let mut message = format!(
        "heading `#{anchor}` does not exist in `{}`",
        target_doc.path
    );
    if let Some(suggestion) = &suggestion {
        let _ = write!(message, "; did you mean `#{suggestion}`?");
    }
    Some(Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::BrokenLink,
        severity: Severity::Error,
        span: link.span,
        message,
        evidence: Evidence::HeadingMissing {
            target_file: target_doc.path.clone(),
            anchor: anchor.into_owned(),
            suggestion,
        },
        fix: None,
    })
}

/// Lowercases and drops GitHub's `user-content-` id prefix, which links may spell out.
fn normalize_anchor(anchor: &str) -> Cow<'_, str> {
    let anchor = anchor.strip_prefix("user-content-").unwrap_or(anchor);
    if anchor.chars().any(char::is_uppercase) {
        Cow::Owned(anchor.to_lowercase())
    } else {
        Cow::Borrowed(anchor)
    }
}

fn anchor_exists(doc: &ParsedDocument, anchor: &str) -> bool {
    let wanted = normalize_anchor(anchor);
    // Edge hyphens come from stripped emoji or images; GitHub's handling varies, so ignore them.
    let same = |candidate: &str| {
        candidate == wanted || candidate.trim_matches('-') == wanted.trim_matches('-')
    };
    wanted.is_empty()
        || wanted == "top"
        || is_line_anchor(anchor)
        || doc.headings.iter().any(|heading| same(&heading.slug))
        || doc
            .explicit_anchors
            .iter()
            .any(|explicit| same(&normalize_anchor(explicit)))
}

/// GitHub line anchors such as `L10`, `L10-L20`, or `L3C5-L4C2`.
pub(super) fn is_line_anchor(anchor: &str) -> bool {
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = anchor.split('-');
    let parts_ok = parts.by_ref().take(2).all(|part| {
        part.strip_prefix('L').is_some_and(|position| {
            let (line, column) = position.split_once('C').unwrap_or((position, "0"));
            is_digits(line) && is_digits(column)
        })
    });
    parts_ok && parts.next().is_none()
}

/// The closest heading slug by edit distance, if it is close enough to be a likely typo.
fn nearest_heading(doc: &ParsedDocument, wanted: &str) -> Option<String> {
    let wanted_len = wanted.chars().count();
    let limit = (wanted_len / 3).max(2).min(wanted_len.saturating_sub(1));
    doc.headings
        .iter()
        .map(|heading| (edit_distance(wanted, &heading.slug), &heading.slug))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, slug)| slug.clone())
}

fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, left_char) in left.chars().enumerate() {
        let mut current = vec![i + 1];
        for (j, &right_char) in right.iter().enumerate() {
            let substitution = previous[j] + usize::from(left_char != right_char);
            current.push(substitution.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[right.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::tests::{path, snapshot_with};

    const GUIDE: &str = "# Guide\n\n## Installation\n\n## Usage Notes\n\n\
                         ## 日本語の見出し\n\n<a id=\"custom-anchor\"></a>\n";

    fn check_readme(readme: &str, files: &[(&str, &str)]) -> Vec<Diagnostic> {
        check_file("README.md", readme, files, &[])
    }

    fn check_file(
        name: &str,
        source: &str,
        files: &[(&str, &str)],
        history: &[(&str, PathHistory)],
    ) -> Vec<Diagnostic> {
        let mut all = files.to_vec();
        all.push((name, source));
        let snapshot = snapshot_with(&all, history);
        check(&snapshot.documents[&path(name)], &snapshot)
    }

    fn evidence(diagnostics: &[Diagnostic]) -> Vec<&Evidence> {
        diagnostics.iter().map(|d| &d.evidence).collect()
    }

    fn missing(target: &str) -> Evidence {
        Evidence::LinkTargetMissing {
            target: target.to_owned(),
        }
    }

    fn apply(source: &str, edit: &TextEdit) -> String {
        let mut fixed = source.to_owned();
        fixed.replace_range(edit.span.byte_start..edit.span.byte_end, &edit.replacement);
        fixed
    }

    #[test]
    fn existing_files_directories_and_anchors_pass() {
        let readme = "[guide](docs/guide.md) [dir](docs/) [dir2](./docs) [src](src/main.rs#L10)\n\
                      [install](docs/guide.md#installation) [case](docs/guide.md#Usage-Notes)\n\
                      [jp](docs/guide.md#%E6%97%A5%E6%9C%AC%E8%AA%9E%E3%81%AE%E8%A6%8B%E5%87%BA%E3%81%97)\n\
                      [html](docs/guide.md#custom-anchor) [prefixed](docs/guide.md#user-content-usage-notes)\n\
                      [top](docs/guide.md#top) [empty](docs/guide.md#) [self](#readme)\n\
                      [root](/docs/guide.md) [space](my%20notes.md) [query](docs/guide.md?raw=true)\n\
                      ![logo](assets/logo.png)\n\n# README\n";
        let files = [
            ("docs/guide.md", GUIDE),
            ("src/main.rs", "fn main() {}\n"),
            ("my notes.md", "notes\n"),
            ("assets/logo.png", ""),
        ];
        assert_eq!(check_readme(readme, &files), []);
    }

    #[test]
    fn urls_placeholders_and_outside_paths_are_ignored() {
        let readme = "[a](https://example.com/missing.md) [b](mailto:me@example.com)\n\
                      [c](vscode://file/x) [d](//cdn.example.com/x.js) [e](C:/Windows/x.md)\n\
                      [f]({{ site.url }}/x.md) [g](${BASE}/x.md) [h](docs/<name>.md)\n\
                      [i](docs/.../x.md) [j](../outside.md) [k](../../issues/1) [l]()\n\
                      ```md\n[m](fenced-missing.md)\n```\n";
        assert_eq!(check_readme(readme, &[]), []);
    }

    #[test]
    fn missing_targets_are_reported_with_resolved_paths() {
        let doc =
            "[a](missing.md) [b](../other/gone.md?x=1#top) ![c](img/x.png) [d]\n\n[d]: ./ref.md\n";
        let diagnostics = check_file("docs/page.md", doc, &[], &[]);
        assert_eq!(
            evidence(&diagnostics),
            [
                &missing("docs/missing.md"),
                &missing("other/gone.md"),
                &missing("docs/img/x.png"),
                &missing("docs/ref.md"),
            ]
        );
        assert_eq!(
            diagnostics[2].message,
            "image `docs/img/x.png` does not exist"
        );
        assert_eq!(diagnostics[3].span.start.line, 3);
        assert!(diagnostics.iter().all(|d| d.rule == RuleId::BrokenLink));
    }

    #[test]
    fn paths_below_a_symlinked_directory_are_not_reported() {
        let diagnostics = check_readme("[a](linked/inner.md)\n", &[("linked", "")]);
        assert_eq!(diagnostics, []);
    }

    #[test]
    fn renamed_target_gets_evidence_and_a_relative_fix() {
        let source = "See [setup](../old/setup.md#install \"Setup\").\n";
        let history = [(
            "old/setup.md",
            PathHistory::Renamed {
                to: path("guides/getting started.md"),
                commit: "abc123".to_owned(),
            },
        )];
        let files = [("guides/getting started.md", "# Install\n")];
        let diagnostics = check_file("docs/index.md", source, &files, &history);
        assert_eq!(
            evidence(&diagnostics),
            [&Evidence::PathRenamed {
                old_path: path("old/setup.md"),
                new_path: path("guides/getting started.md"),
                commit: "abc123".to_owned(),
            }]
        );
        let fix = diagnostics[0].fix.as_ref().unwrap();
        assert_eq!(
            apply(source, fix),
            "See [setup](../guides/getting%20started.md#install \"Setup\").\n"
        );
    }

    #[test]
    fn renamed_root_relative_target_keeps_leading_slash() {
        let source = "[a](/old.md)\n";
        let history = [(
            "old.md",
            PathHistory::Renamed {
                to: path("new.md"),
                commit: "c1".to_owned(),
            },
        )];
        let diagnostics = check_file("docs/a.md", source, &[("new.md", "")], &history);
        let fix = diagnostics[0].fix.as_ref().unwrap();
        assert_eq!(apply(source, fix), "[a](/new.md)\n");
    }

    #[test]
    fn renamed_target_fix_survives_markdown_escapes_and_entities() {
        for (to, expected) in [
            ("a&amp;b.md", "[a](a%26amp;b.md)\n"),
            ("back\\slash.md", "[a](back%5Cslash.md)\n"),
            ("it's \"q\".md", "[a](it%27s%20%22q%22.md)\n"),
            ("tab\tnbsp\u{a0}.md", "[a](tab%09nbsp%C2%A0.md)\n"),
            ("全角\u{3000}空白.md", "[a](全角%E3%80%80空白.md)\n"),
        ] {
            let history = [(
                "old.md",
                PathHistory::Renamed {
                    to: path(to),
                    commit: "c1".to_owned(),
                },
            )];
            let files = [(to, "")];
            let diagnostics = check_file("README.md", "[a](old.md)\n", &files, &history);
            let fixed = apply("[a](old.md)\n", diagnostics[0].fix.as_ref().unwrap());
            assert_eq!(fixed, expected, "{to:?}");
            assert_eq!(
                check_file("README.md", &fixed, &files, &history),
                [],
                "{to:?}"
            );
        }
    }

    #[test]
    fn renamed_target_fix_stays_a_local_link() {
        for (doc, link, to, expected) in [
            (
                "README.md",
                "old.md",
                "https:guide.md",
                "[a](./https:guide.md)\n",
            ),
            (
                "README.md",
                "old.md",
                "mailto:notes.md",
                "[a](./mailto:notes.md)\n",
            ),
            (
                "docs/a.md",
                "old.md",
                "docs/https:guide.md",
                "[a](./https:guide.md)\n",
            ),
            (
                "docs/a.md",
                "old.md",
                "https:guide.md",
                "[a](../https:guide.md)\n",
            ),
            (
                "docs/a.md",
                "/old.md",
                "https:guide.md",
                "[a](/https:guide.md)\n",
            ),
            ("README.md", "old.md", "a{b}.md", "[a](a%7Bb%7D.md)\n"),
        ] {
            let source = format!("[a]({link})\n");
            let old = RepoPath::join_relative(path(doc).parent().as_ref(), link).unwrap();
            let history = [(
                old.as_str(),
                PathHistory::Renamed {
                    to: path(to),
                    commit: "c1".to_owned(),
                },
            )];
            let diagnostics = check_file(doc, &source, &[(to, "")], &history);
            let fixed = apply(&source, diagnostics[0].fix.as_ref().unwrap());
            assert_eq!(fixed, expected, "{to:?}");
            assert_eq!(
                evidence(&check_file(doc, &fixed, &[], &[])),
                [&missing(to)],
                "{to:?}"
            );
        }
    }

    #[test]
    fn renamed_target_that_would_read_as_a_placeholder_gets_no_fix() {
        let history = [(
            "old.md",
            PathHistory::Renamed {
                to: path("docs/.../x.md"),
                commit: "c1".to_owned(),
            },
        )];
        let diagnostics = check_file("README.md", "[a](old.md)\n", &[], &history);
        assert_eq!(
            evidence(&diagnostics),
            [&Evidence::PathRenamed {
                old_path: path("old.md"),
                new_path: path("docs/.../x.md"),
                commit: "c1".to_owned(),
            }]
        );
        assert_eq!(diagnostics[0].fix, None);
    }

    #[test]
    fn deleted_target_gets_evidence_without_fix() {
        let history = [(
            "gone.md",
            PathHistory::Deleted {
                commit: "def456".to_owned(),
            },
        )];
        let diagnostics = check_file("README.md", "[gone](gone.md)\n", &[], &history);
        assert_eq!(
            evidence(&diagnostics),
            [&Evidence::PathDeleted {
                path: path("gone.md"),
                commit: "def456".to_owned(),
            }]
        );
        assert_eq!(diagnostics[0].fix, None);
    }

    #[test]
    fn missing_anchor_reports_nearest_heading() {
        let readme = "[a](docs/guide.md#instalation) [b](docs/guide.md#nothing-like-it)\n\
                      [c](#readme-intr) [d](docs/#usage)\n\n# README intro\n";
        let files = [("docs/guide.md", GUIDE), ("docs/README.md", "# Overview\n")];
        let diagnostics = check_readme(readme, &files);
        assert_eq!(
            evidence(&diagnostics),
            [
                &Evidence::HeadingMissing {
                    target_file: path("docs/guide.md"),
                    anchor: "instalation".to_owned(),
                    suggestion: Some("installation".to_owned()),
                },
                &Evidence::HeadingMissing {
                    target_file: path("docs/guide.md"),
                    anchor: "nothing-like-it".to_owned(),
                    suggestion: None,
                },
                &Evidence::HeadingMissing {
                    target_file: path("README.md"),
                    anchor: "readme-intr".to_owned(),
                    suggestion: Some("readme-intro".to_owned()),
                },
                &Evidence::HeadingMissing {
                    target_file: path("docs/README.md"),
                    anchor: "usage".to_owned(),
                    suggestion: None,
                },
            ]
        );
        assert_eq!(
            diagnostics[0].message,
            "heading `#instalation` does not exist in `docs/guide.md`; did you mean `#installation`?"
        );
    }

    #[test]
    fn links_to_the_document_itself_use_the_given_document() {
        let snapshot = snapshot_with(&[("docs/a.md", "# Old heading\n")], &[]);
        let source = "# New heading\n\n[x](a.md#new-heading) [y](../docs/a.md#old-heading)\n";
        let edited = crate::markdown::parse_markdown(path("docs/a.md"), source);
        assert_eq!(
            evidence(&check(&edited, &snapshot)),
            [&Evidence::HeadingMissing {
                target_file: path("docs/a.md"),
                anchor: "old-heading".to_owned(),
                suggestion: Some("new-heading".to_owned()),
            }]
        );
    }

    #[test]
    fn anchors_are_not_checked_in_source_views_or_non_markdown_targets() {
        let readme = "[a](docs/guide.md?plain=1#L5) [b](notes.txt#missing) [c](docs#x)\n";
        let files = [("docs/guide.md", GUIDE), ("notes.txt", "")];
        assert_eq!(check_readme(readme, &files), []);
    }

    #[test]
    fn line_anchor_shapes() {
        for anchor in ["L1", "L10-L20", "L3C5-L4C2"] {
            assert!(is_line_anchor(anchor), "{anchor}");
        }
        for anchor in ["L", "Lx", "l10", "L1-L2-L3", "intro"] {
            assert!(!is_line_anchor(anchor), "{anchor}");
        }
    }
}
