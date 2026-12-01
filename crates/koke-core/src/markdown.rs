//! Markdown parsing into the facts rules check: headings, link destinations, HTML anchors, and
//! suppression comments, each with exact source spans.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::types::{LineCol, RepoPath, RuleId, SourceSpan};

const IGNORE_NEXT_LINE: &str = "koke-ignore-next-line";

/// Everything rules need to know about one Markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDocument {
    pub path: RepoPath,
    pub headings: Vec<Heading>,
    /// Link destinations in source order.
    pub links: Vec<LinkRef>,
    /// `id` and `name` attribute values found in raw HTML.
    pub explicit_anchors: BTreeSet<String>,
    pub suppressions: Vec<Suppression>,
}

/// A heading and the GitHub-compatible anchor slug it renders with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub text: String,
    pub slug: String,
    pub span: SourceSpan,
}

/// The syntax a link destination was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// `[text](dest)`
    Inline,
    /// `![alt](dest)`
    Image,
    /// `[label]: dest`, shared by every `[text][label]`, `[label]`, and `![alt][label]` use.
    Definition,
}

/// A link destination that may point into the repository.
///
/// Autolinks (`<https://...>`, `<me@example.com>`) are not recorded because they never name a
/// repository path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRef {
    pub kind: LinkKind,
    /// Destination after Markdown unescaping, before percent-decoding.
    pub raw_dest: String,
    /// The whole link, image, or definition.
    pub span: SourceSpan,
    /// The destination text, when the source spells it literally as `raw_dest`.
    pub dest_span: Option<SourceSpan>,
}

/// A `<!-- koke-ignore-next-line [rule-id ...] -->` comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suppression {
    /// One-based line the comment applies to: the line after the comment ends.
    pub target_line: usize,
    /// Rules to silence, or `None` to silence every rule.
    pub rules: Option<Vec<RuleId>>,
}

impl Suppression {
    /// Returns whether this comment silences `rule` on `line`.
    #[must_use]
    pub fn covers(&self, line: usize, rule: RuleId) -> bool {
        self.target_line == line
            && self
                .rules
                .as_ref()
                .is_none_or(|rules| rules.contains(&rule))
    }
}

/// Parses `source` as GitHub-flavored Markdown.
#[must_use]
pub fn parse_markdown(path: RepoPath, source: &str) -> ParsedDocument {
    let index = LineIndex::new(source);
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM;
    let parser = Parser::new_ext(source, options);
    let mut doc = ParsedDocument {
        path,
        headings: Vec::new(),
        links: definition_links(&parser, source, &index),
        explicit_anchors: BTreeSet::new(),
        suppressions: Vec::new(),
    };
    let mut slugger = Slugger::default();
    let mut heading_text: Option<String> = None;
    let mut open_links: Vec<OpenLink> = Vec::new();

    for (event, range) in parser.into_offset_iter() {
        // Every event inside a link's text pushes the `](` search past it. A closing event
        // spans the whole link, so `close_link` extends the enclosing link after the pop.
        if !matches!(event, Event::End(TagEnd::Link | TagEnd::Image))
            && let Some(open) = open_links.last_mut()
        {
            open.text_end = open.text_end.max(range.end);
        }
        match event {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => open_links.push(OpenLink {
                kind: (link_type == LinkType::Inline).then_some(LinkKind::Inline),
                dest: dest_url.into_string(),
                text_end: range.start + "[".len(),
            }),
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                ..
            }) => open_links.push(OpenLink {
                kind: (link_type == LinkType::Inline).then_some(LinkKind::Image),
                dest: dest_url.into_string(),
                text_end: range.start + "![".len(),
            }),
            Event::End(TagEnd::Link | TagEnd::Image) => {
                doc.links
                    .extend(close_link(&mut open_links, source, &index, range));
            }
            Event::Start(Tag::Heading { .. }) => heading_text = Some(String::new()),
            Event::End(TagEnd::Heading(_)) => {
                if let Some(text) = heading_text.take() {
                    doc.headings.push(Heading {
                        slug: slugger.slug(&text),
                        text,
                        span: index.span(range),
                    });
                }
            }
            Event::Text(text) | Event::Code(text) => {
                let inside_image = open_links.iter().any(OpenLink::is_image);
                if let (Some(heading), false) = (heading_text.as_mut(), inside_image) {
                    heading.push_str(&text);
                }
            }
            Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_) => {
                let html = &source[range.clone()];
                collect_html_anchors(html, &mut doc.explicit_anchors);
                collect_suppressions(html, range.start, &index, &mut doc.suppressions);
            }
            _ => {}
        }
    }

    doc.links.sort_by_key(|link| link.span.byte_start);
    doc
}

fn definition_links(parser: &Parser<'_>, source: &str, index: &LineIndex<'_>) -> Vec<LinkRef> {
    parser
        .reference_definitions()
        .iter()
        .map(|(_, definition)| {
            let range = definition.span.clone();
            let dest_span = source[range.clone()]
                .find("]:")
                .and_then(|offset| {
                    let after_colon = range.start + offset + "]:".len();
                    literal_destination(source, after_colon..range.end, &definition.dest)
                })
                .map(|dest| index.span(dest));
            LinkRef {
                kind: LinkKind::Definition,
                raw_dest: definition.dest.to_string(),
                span: index.span(range),
                dest_span,
            }
        })
        .collect()
}

/// Pops the link that `range` closes and returns it when it is a recorded kind.
fn close_link(
    open_links: &mut Vec<OpenLink>,
    source: &str,
    index: &LineIndex<'_>,
    range: Range<usize>,
) -> Option<LinkRef> {
    let open = open_links.pop()?;
    if let Some(parent) = open_links.last_mut() {
        parent.text_end = parent.text_end.max(range.end);
    }
    let kind = open.kind?;
    let dest_span = source[open.text_end..range.end]
        .find("](")
        .and_then(|offset| {
            let after_paren = open.text_end + offset + "](".len();
            literal_destination(source, after_paren..range.end, &open.dest)
        })
        .map(|dest| index.span(dest));
    Some(LinkRef {
        kind,
        raw_dest: open.dest,
        span: index.span(range),
        dest_span,
    })
}

/// A link or image whose end event has not arrived yet.
struct OpenLink {
    /// `None` for reference-style and autolink forms, which are not recorded here.
    kind: Option<LinkKind>,
    dest: String,
    /// End of the furthest inner event, so `](` is searched after the link text.
    text_end: usize,
}

impl OpenLink {
    fn is_image(&self) -> bool {
        self.kind == Some(LinkKind::Image)
    }
}

/// Returns the byte range of the destination that starts in `search`, if the source spells it
/// exactly as `dest`. Escaped or entity-encoded destinations get no span.
fn literal_destination(source: &str, search: Range<usize>, dest: &str) -> Option<Range<usize>> {
    let bytes = source.as_bytes();
    let mut start = search.start;
    while start < search.end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    let range = if bytes.get(start) == Some(&b'<') {
        let close = source[start + 1..search.end].find('>')? + start + 1;
        start + 1..close
    } else {
        let mut end = start;
        let mut depth = 0usize;
        while end < search.end {
            match bytes[end] {
                b'(' => depth += 1,
                b')' if depth == 0 => break,
                b')' => depth -= 1,
                byte if byte.is_ascii_whitespace() => break,
                _ => {}
            }
            end += 1;
        }
        start..end
    };
    (source.get(range.clone()) == Some(dest)).then_some(range)
}

/// Records `id="..."` and `name="..."` attribute values. Matching is deliberately loose: a
/// spurious anchor can only hide a diagnostic, never create one.
fn collect_html_anchors(html: &str, anchors: &mut BTreeSet<String>) {
    let lower = html.to_ascii_lowercase();
    for attribute in ["id", "name"] {
        for (position, _) in lower.match_indices(attribute) {
            let preceded_by_space = lower[..position]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
            if !preceded_by_space {
                continue;
            }
            let rest = html[position + attribute.len()..].trim_start();
            let Some(value) = rest.strip_prefix('=').map(str::trim_start) else {
                continue;
            };
            let anchor = match value.chars().next() {
                Some(quote @ ('"' | '\'')) => value[1..].split(quote).next(),
                _ => value
                    .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
                    .next(),
            };
            if let Some(anchor) = anchor.filter(|anchor| !anchor.is_empty()) {
                anchors.insert(anchor.to_owned());
            }
        }
    }
}

fn collect_suppressions(
    html: &str,
    html_start: usize,
    index: &LineIndex,
    suppressions: &mut Vec<Suppression>,
) {
    let mut rest_start = 0;
    while let Some(open) = html[rest_start..].find("<!--") {
        let body_start = rest_start + open + 4;
        let Some(close) = html[body_start..].find("-->") else {
            return;
        };
        let close = body_start + close;
        let comment_end_line = index.line_col(html_start + close).line;
        suppressions.extend(parse_directive(
            &html[body_start..close],
            comment_end_line + 1,
        ));
        rest_start = close + 3;
    }
}

/// Parses a comment body as a suppression directive aimed at `target_line`.
fn parse_directive(body: &str, target_line: usize) -> Option<Suppression> {
    let rest = body.trim().strip_prefix(IGNORE_NEXT_LINE)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let ids: Vec<&str> = rest
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|id| !id.is_empty())
        .collect();
    let rules = (!ids.is_empty()).then(|| ids.into_iter().filter_map(RuleId::parse).collect());
    Some(Suppression { target_line, rules })
}

/// Generates heading anchors the way GitHub does, including `-1`, `-2` suffixes for repeats.
#[derive(Default)]
struct Slugger {
    occurrences: HashMap<String, usize>,
}

impl Slugger {
    fn slug(&mut self, text: &str) -> String {
        let base = github_slug(text);
        let mut slug = base.clone();
        while self.occurrences.contains_key(&slug) {
            let count = self.occurrences.entry(base.clone()).or_default();
            *count += 1;
            slug = format!("{base}-{count}");
        }
        self.occurrences.insert(slug.clone(), 0);
        slug
    }
}

/// Lowercases, keeps letters, numbers, marks, `_`, `-`, and spaces, then turns spaces into `-`.
fn github_slug(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|&c| c.is_alphanumeric() || is_combining_mark(c) || matches!(c, '_' | '-' | ' '))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{3099}'..='\u{309A}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// Byte offsets of line starts, for `O(log n)` offset-to-line lookups.
struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
            .collect();
        Self {
            source,
            line_starts,
        }
    }

    fn line_col(&self, offset: usize) -> LineCol {
        let line = self.line_starts.partition_point(|&start| start <= offset);
        let line_start = self.line_starts[line - 1];
        LineCol {
            line,
            column: self.source[line_start..offset].chars().count() + 1,
        }
    }

    fn span(&self, range: Range<usize>) -> SourceSpan {
        SourceSpan {
            byte_start: range.start,
            byte_end: range.end,
            start: self.line_col(range.start),
            end: self.line_col(range.end),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> ParsedDocument {
        parse_markdown(RepoPath::parse("doc.md").unwrap(), source)
    }

    fn slugs(source: &str) -> Vec<String> {
        parse(source).headings.into_iter().map(|h| h.slug).collect()
    }

    fn dests(doc: &ParsedDocument) -> Vec<(LinkKind, &str)> {
        doc.links
            .iter()
            .map(|link| (link.kind, link.raw_dest.as_str()))
            .collect()
    }

    fn dest_text<'a>(source: &'a str, link: &LinkRef) -> Option<&'a str> {
        link.dest_span
            .map(|span| &source[span.byte_start..span.byte_end])
    }

    #[test]
    fn slugs_follow_github_rules() {
        let source = "# Hello, World!\n## API_v2 Reference\n### a - b\n#### `code` *emph*\n\
                      ## 日本語の見出し（テスト）\n## Café Ünïcode\n## 🎉 Party\n";
        assert_eq!(
            slugs(source),
            [
                "hello-world",
                "api_v2-reference",
                "a---b",
                "code-emph",
                "日本語の見出しテスト",
                "café-ünïcode",
                "-party",
            ]
        );
    }

    #[test]
    fn duplicate_slugs_get_numeric_suffixes() {
        let source = "# Intro\n# Intro\n# Intro-1\n# Intro\n";
        assert_eq!(slugs(source), ["intro", "intro-1", "intro-1-1", "intro-2"]);
    }

    #[test]
    fn heading_text_excludes_image_alt_and_html() {
        let doc = parse("## ![logo](logo.png) Setup <a id=\"setup-anchor\"></a>\n");
        assert_eq!(doc.headings[0].text, " Setup ");
        assert_eq!(doc.headings[0].slug, "-setup-");
        assert!(doc.explicit_anchors.contains("setup-anchor"));
    }

    #[test]
    fn heading_span_points_at_heading_line() {
        let doc = parse("intro\n\n## Usage\n");
        let span = doc.headings[0].span;
        assert_eq!(span.start, LineCol { line: 3, column: 1 });
    }

    #[test]
    fn records_inline_links_images_and_definitions() {
        let source =
            "[a](a.md) ![i](img/logo.png) [r][ref] [s] [r2][ref]\n\n[ref]: ./r.md\n[s]: s.md\n";
        let doc = parse(source);
        assert_eq!(
            dests(&doc),
            [
                (LinkKind::Inline, "a.md"),
                (LinkKind::Image, "img/logo.png"),
                (LinkKind::Definition, "./r.md"),
                (LinkKind::Definition, "s.md"),
            ]
        );
        assert_eq!(dest_text(source, &doc.links[2]), Some("./r.md"));
        assert_eq!(doc.links[2].span.start.line, 3);
    }

    #[test]
    fn skips_autolinks_emails_code_spans_and_code_blocks() {
        let source = "<me@example.com> <https://example.com> `[x](inline.md)`\n\n\
                      ```md\n[y](fenced.md)\n```\n\n    [z](indented.md)\n";
        assert_eq!(parse(source).links, []);
    }

    #[test]
    fn dest_span_covers_exact_destination_text() {
        let source = "See [a.md](a.md \"a.md\") and [x](<b c.md>) and [p](x%20y.md#Top)\n";
        let doc = parse(source);
        let texts: Vec<_> = doc.links.iter().map(|l| dest_text(source, l)).collect();
        assert_eq!(texts, [Some("a.md"), Some("b c.md"), Some("x%20y.md#Top")]);
        assert_eq!(doc.links[0].span.start, LineCol { line: 1, column: 5 });
        let dest = doc.links[0].dest_span.unwrap();
        assert_eq!(
            dest.start,
            LineCol {
                line: 1,
                column: 12
            }
        );
    }

    #[test]
    fn dest_span_handles_nested_image_in_link_and_parentheses() {
        let source = "[![badge](badge.svg)](docs/a_(b).md)\n";
        let doc = parse(source);
        assert_eq!(
            dests(&doc),
            [
                (LinkKind::Inline, "docs/a_(b).md"),
                (LinkKind::Image, "badge.svg")
            ]
        );
        assert_eq!(dest_text(source, &doc.links[0]), Some("docs/a_(b).md"));
        assert_eq!(dest_text(source, &doc.links[1]), Some("badge.svg"));
    }

    #[test]
    fn dest_span_is_none_when_source_is_escaped() {
        let source = "[a](a\\_b.md)\n";
        let doc = parse(source);
        assert_eq!(doc.links[0].raw_dest, "a_b.md");
        assert_eq!(doc.links[0].dest_span, None);
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        let source = "日本語 [x](y.md)\n";
        let doc = parse(source);
        assert_eq!(doc.links[0].span.start, LineCol { line: 1, column: 5 });
        assert_eq!(
            doc.links[0].span.end,
            LineCol {
                line: 1,
                column: 14
            }
        );
    }

    #[test]
    fn collects_explicit_html_anchors() {
        let source = "<div>\n<a id=\"first\"></a>\n<a NAME='second'>x</a>\n</div>\n\n\
                      Text <span id=third>t</span> <b data-id=\"no\">\n";
        let anchors = parse(source).explicit_anchors;
        assert_eq!(
            anchors.into_iter().collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
    }

    #[test]
    fn suppression_targets_line_after_comment() {
        let source = "<!-- koke-ignore-next-line -->\n[a](a.md)\n\n\
                      text <!-- koke-ignore-next-line broken-link, stale-path -->\n[b](b.md)\n\n\
                      > <!-- koke-ignore-next-line\n> stale-env -->\n> [c](c.md)\n";
        let doc = parse(source);
        assert_eq!(
            doc.suppressions,
            [
                Suppression {
                    target_line: 2,
                    rules: None,
                },
                Suppression {
                    target_line: 5,
                    rules: Some(vec![RuleId::BrokenLink, RuleId::StalePath]),
                },
                Suppression {
                    target_line: 9,
                    rules: Some(vec![RuleId::StaleEnv]),
                },
            ]
        );
    }

    #[test]
    fn suppression_ignores_code_blocks_and_lookalike_comments() {
        let source = "```\n<!-- koke-ignore-next-line -->\n```\n\n\
                      <!-- koke-ignore-next-lines -->\n\n<!-- note: koke-ignore-next-line -->\n";
        assert_eq!(parse(source).suppressions, []);
    }

    #[test]
    fn suppression_covers_listed_rules_only() {
        let all = Suppression {
            target_line: 3,
            rules: None,
        };
        let some = Suppression {
            target_line: 3,
            rules: Some(vec![RuleId::StalePath]),
        };
        assert!(all.covers(3, RuleId::BrokenLink));
        assert!(!all.covers(4, RuleId::BrokenLink));
        assert!(some.covers(3, RuleId::StalePath));
        assert!(!some.covers(3, RuleId::BrokenLink));
    }
}
