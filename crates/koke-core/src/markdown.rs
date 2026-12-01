//! Markdown parsing into the facts rules check: headings, link destinations, inline code spans,
//! fenced code blocks, HTML anchors, and suppression comments, each with exact source spans.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::types::{LineCol, RepoPath, RuleId, SourceSpan};

const IGNORE_NEXT_LINE: &str = "koke-ignore-next-line";

const GFM_OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_GFM);

/// Everything rules need to know about one Markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDocument {
    pub path: RepoPath,
    pub headings: Vec<Heading>,
    /// Link destinations in source order.
    pub links: Vec<LinkRef>,
    /// Inline code spans in source order. Fenced and indented code blocks are not included.
    pub inline_codes: Vec<InlineCode>,
    /// Fenced code blocks in source order. Indented code blocks are not included.
    pub code_blocks: Vec<CodeBlock>,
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
    /// Recorded only when some link uses it, because an unused definition never renders.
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

/// An inline code span such as `` `src/lib.rs` ``.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCode {
    /// Contents as rendered: line endings become spaces, and one space is stripped from each
    /// side when both sides have one.
    pub text: String,
    /// The whole span, backticks included.
    pub span: SourceSpan,
    /// The source bytes between the backticks that spell `text` exactly, so an edit can replace
    /// the contents without touching the backticks. `None` when normalization changed the text.
    pub content_span: Option<SourceSpan>,
}

/// A fenced code block such as ```` ```sh ````.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeBlock {
    /// The first word of the info string, lowercased: `sh` for ```` ```Sh title="x" ````.
    pub lang: Option<String>,
    /// Content lines in source order, one per source line, without container prefixes such as
    /// `> ` or the fence's indentation.
    pub lines: Vec<CodeLine>,
    /// From the opening fence through the closing fence.
    pub span: SourceSpan,
}

/// One line of a fenced code block. `text` is exactly the source text at `span`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeLine {
    pub text: String,
    pub span: SourceSpan,
}

impl CodeLine {
    /// The span of `text[range]`.
    #[must_use]
    pub fn subspan(&self, range: Range<usize>) -> SourceSpan {
        let column = |offset: usize| self.span.start.column + self.text[..offset].chars().count();
        let at = |offset| LineCol {
            line: self.span.start.line,
            column: column(offset),
        };
        SourceSpan {
            byte_start: self.span.byte_start + range.start,
            byte_end: self.span.byte_start + range.end,
            start: at(range.start),
            end: at(range.end),
        }
    }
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
    let parser = Parser::new_ext(source, GFM_OPTIONS);
    let definitions = definition_links(&parser, source, &index);
    let mut used_labels = HashSet::new();
    let mut doc = ParsedDocument {
        path,
        headings: Vec::new(),
        links: Vec::new(),
        inline_codes: Vec::new(),
        code_blocks: code_blocks(source, &index),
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
                id,
                ..
            }) => {
                used_labels.extend(reference_label(link_type, &id));
                let text_start = range.start + "[".len();
                open_links.push(OpenLink::new(
                    LinkKind::Inline,
                    link_type,
                    dest_url,
                    text_start,
                ));
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                id,
                ..
            }) => {
                used_labels.extend(reference_label(link_type, &id));
                let text_start = range.start + "![".len();
                open_links.push(OpenLink::new(
                    LinkKind::Image,
                    link_type,
                    dest_url,
                    text_start,
                ));
            }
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
            Event::Text(text) => push_heading_text(heading_text.as_mut(), &open_links, &text),
            Event::Code(text) => {
                push_heading_text(heading_text.as_mut(), &open_links, &text);
                doc.inline_codes
                    .push(inline_code(source, &index, range, text.into_string()));
            }
            Event::Start(Tag::HtmlBlock) => {
                let html = &source[range.clone()];
                // GitHub anchors raw `<h1>`-`<h6>` headings too, in document order.
                let span = index.span(range.clone());
                doc.headings
                    .extend(html_heading_texts(html).into_iter().map(|text| Heading {
                        slug: slugger.slug(&text),
                        text,
                        span,
                    }));
                scan_html(html, range.start, &index, &mut doc);
            }
            Event::InlineHtml(_) => {
                scan_html(&source[range.clone()], range.start, &index, &mut doc);
            }
            _ => {}
        }
    }

    doc.links.extend(
        definitions
            .into_iter()
            .filter(|(label, _)| used_labels.contains(label))
            .map(|(_, link)| link),
    );
    doc.links.sort_by_key(|link| link.span.byte_start);
    doc
}

/// Every fenced code block whose lines can be located exactly.
fn code_blocks(source: &str, index: &LineIndex<'_>) -> Vec<CodeBlock> {
    let mut blocks = Vec::new();
    let mut open: Option<OpenCodeBlock> = None;
    for (event, range) in Parser::new_ext(source, GFM_OPTIONS).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                open = Some(OpenCodeBlock::new(&info, range));
            }
            Event::End(TagEnd::CodeBlock) => {
                blocks.extend(open.take().and_then(|block| block.close(source, index)));
            }
            Event::Text(text) => {
                if let Some(block) = open.as_mut() {
                    block.push_text(source, index, range, &text);
                }
            }
            _ => {}
        }
    }
    blocks
}

/// A fenced code block whose end event has not arrived yet.
struct OpenCodeBlock {
    lang: Option<String>,
    range: Range<usize>,
    /// Content byte range on each source line, keyed by one-based line number.
    lines: BTreeMap<usize, Range<usize>>,
    /// Set when a text event does not match the source, so line spans cannot be exact.
    inexact: bool,
}

impl OpenCodeBlock {
    fn new(info: &str, range: Range<usize>) -> Self {
        let lang = info
            .split(|c: char| c.is_whitespace() || c == ',')
            .find(|word| !word.is_empty())
            .map(str::to_lowercase);
        Self {
            lang,
            range,
            lines: BTreeMap::new(),
            inexact: false,
        }
    }

    /// Records the source lines that a text event at `range` covers. A text event may hold
    /// several lines, and inside a container such as a block quote each line arrives alone.
    fn push_text(&mut self, source: &str, index: &LineIndex<'_>, range: Range<usize>, text: &str) {
        if source.get(range.clone()) != Some(text) {
            self.inexact = true;
            return;
        }
        let mut start = range.start;
        for piece in text.split_inclusive('\n') {
            let content = piece.trim_end_matches('\n').trim_end_matches('\r');
            let end = start + content.len();
            let line = index.line_col(start).line;
            // A CRLF line arrives as `text` then `\n`; the empty piece must not swallow the `\r`.
            self.lines
                .entry(line)
                .and_modify(|existing| {
                    if !content.is_empty() {
                        existing.end = end;
                    }
                })
                .or_insert(start..end);
            start += piece.len();
        }
    }

    /// Returns the finished block, or `None` when its lines could not be located exactly.
    fn close(self, source: &str, index: &LineIndex<'_>) -> Option<CodeBlock> {
        if self.inexact {
            return None;
        }
        let lines = self
            .lines
            .into_values()
            .map(|range| CodeLine {
                text: source[range.clone()].to_owned(),
                span: index.span(range),
            })
            .collect();
        Some(CodeBlock {
            lang: self.lang,
            lines,
            span: index.span(self.range),
        })
    }
}

/// Appends rendered text to the open heading, skipping image alt text, which GitHub drops.
fn push_heading_text(heading: Option<&mut String>, open_links: &[OpenLink], text: &str) {
    if let Some(heading) = heading
        && !open_links.iter().any(OpenLink::is_image)
    {
        heading.push_str(text);
    }
}

/// The normalized label a reference-style link uses, if it is one.
fn reference_label(link_type: LinkType, id: &str) -> Option<String> {
    matches!(
        link_type,
        LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut
    )
    .then(|| normalize_label(id))
}

/// Matches labels the way Markdown does: case-insensitive, internal whitespace collapsed.
fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn scan_html(html: &str, html_start: usize, index: &LineIndex<'_>, doc: &mut ParsedDocument) {
    collect_html_anchors(html, &mut doc.explicit_anchors);
    collect_suppressions(html, html_start, index, &mut doc.suppressions);
}

/// Every reference definition, keyed by normalized label.
fn definition_links(
    parser: &Parser<'_>,
    source: &str,
    index: &LineIndex<'_>,
) -> Vec<(String, LinkRef)> {
    parser
        .reference_definitions()
        .iter()
        .map(|(label, definition)| {
            let range = definition.span.clone();
            let dest_span = source[range.clone()]
                .find("]:")
                .and_then(|offset| {
                    let after_colon = range.start + offset + "]:".len();
                    literal_destination(source, after_colon..range.end, &definition.dest)
                })
                .map(|dest| index.span(dest));
            let link = LinkRef {
                kind: LinkKind::Definition,
                raw_dest: definition.dest.to_string(),
                span: index.span(range),
                dest_span,
            };
            (normalize_label(label), link)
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
    fn new(kind: LinkKind, link_type: LinkType, dest: CowStr<'_>, text_start: usize) -> Self {
        Self {
            kind: (link_type == LinkType::Inline).then_some(kind),
            dest: dest.into_string(),
            text_end: text_start,
        }
    }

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

/// Records the code span at `range`, rendered as `text`.
fn inline_code(
    source: &str,
    index: &LineIndex<'_>,
    range: Range<usize>,
    text: String,
) -> InlineCode {
    InlineCode {
        content_span: code_content(source, range.clone(), &text).map(|content| index.span(content)),
        text,
        span: index.span(range),
    }
}

/// Returns the byte range between the backtick runs of the code span at `range` when the source
/// spells `text` there exactly, after stripping one space from each side.
fn code_content(source: &str, range: Range<usize>, text: &str) -> Option<Range<usize>> {
    let raw = &source[range.clone()];
    let fence = raw.len() - raw.trim_start_matches('`').len();
    let inner = range.start + fence..range.end.checked_sub(fence)?;
    let content = source.get(inner.clone())?;
    if content == text {
        return Some(inner);
    }
    let stripped = content.strip_prefix(' ')?.strip_suffix(' ')?;
    (stripped == text).then_some(inner.start + 1..inner.end - 1)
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

/// Text of each `<h1>`-`<h6>` element in raw HTML, with tags stripped and basic entities decoded.
fn html_heading_texts(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut texts = Vec::new();
    let mut cursor = 0;
    while let Some(found) = lower[cursor..].find("<h") {
        let start = cursor + found;
        cursor = start + "<h".len();
        let bytes = lower.as_bytes();
        let (Some(&level @ b'1'..=b'6'), Some(b'>' | b' ' | b'\t' | b'\n' | b'\r')) =
            (bytes.get(start + 2), bytes.get(start + 3))
        else {
            continue;
        };
        let Some(open_end) = lower[start..].find('>') else {
            break;
        };
        let content_start = start + open_end + 1;
        let close_tag = format!("</h{}", char::from(level));
        let Some(content_len) = lower[content_start..].find(&close_tag) else {
            break;
        };
        texts.push(html_text(&html[content_start..content_start + content_len]));
        cursor = content_start + content_len;
    }
    texts
}

fn html_text(html: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => text.push(c),
            _ => {}
        }
    }
    let entities = [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&nbsp;", " "),
        ("&amp;", "&"),
    ];
    entities
        .iter()
        .fold(text, |text, (entity, plain)| text.replace(entity, plain))
        .trim()
        .to_owned()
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
    fn raw_html_headings_get_slugs_in_document_order() {
        let source = "# Install\n\n<h2 align=\"center\">\n  <img src=\"x.png\"> Install &amp; Run\n</h2>\n\n\
                      <H3 id=\"x\">Install</H3>\n\n<hr>\n<header>Not a heading</header>\n";
        assert_eq!(slugs(source), ["install", "install--run", "install-1"]);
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
    fn records_only_definitions_that_a_link_uses() {
        let source = "[Foo  Bar][] and ![logo][LOGO]\n\n[foo bar]: used.md\n[logo]: logo.png\n\
                      [Note]: Something\n";
        let doc = parse(source);
        assert_eq!(
            dests(&doc),
            [
                (LinkKind::Definition, "used.md"),
                (LinkKind::Definition, "logo.png")
            ]
        );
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

    fn code_texts<'a>(source: &'a str, doc: &ParsedDocument) -> Vec<(&'a str, Option<&'a str>)> {
        doc.inline_codes
            .iter()
            .map(|code| {
                let span = &source[code.span.byte_start..code.span.byte_end];
                let content = code
                    .content_span
                    .map(|span| &source[span.byte_start..span.byte_end]);
                (span, content)
            })
            .collect()
    }

    #[test]
    fn records_inline_code_spans_with_exact_content() {
        let source = "Run `src/lib.rs:42` or ``a`b`` or `` `tick` `` or ` padded `.\n\n\
                      # Heading `docs/x.md`\n\n[`link.md`](link.md)\n";
        let doc = parse(source);
        let texts: Vec<_> = doc.inline_codes.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "src/lib.rs:42",
                "a`b",
                "`tick`",
                "padded",
                "docs/x.md",
                "link.md"
            ]
        );
        assert_eq!(
            code_texts(source, &doc),
            [
                ("`src/lib.rs:42`", Some("src/lib.rs:42")),
                ("``a`b``", Some("a`b")),
                ("`` `tick` ``", Some("`tick`")),
                ("` padded `", Some("padded")),
                ("`docs/x.md`", Some("docs/x.md")),
                ("`link.md`", Some("link.md")),
            ]
        );
        assert_eq!(
            doc.inline_codes[0].span.start,
            LineCol { line: 1, column: 5 }
        );
        assert_eq!(doc.headings[0].text, "Heading docs/x.md");
    }

    #[test]
    fn inline_code_content_span_is_none_when_normalized() {
        let source = "`multi\nline` and\n\n| a |\n|---|\n| `x\\|y` |\n\n`  two  `\n";
        let doc = parse(source);
        let texts: Vec<_> = doc.inline_codes.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["multi line", "x|y", " two "]);
        assert_eq!(
            code_texts(source, &doc),
            [
                ("`multi\nline`", None),
                ("`x\\|y`", None),
                ("`  two  `", Some(" two ")),
            ]
        );
    }

    #[test]
    fn code_blocks_are_not_inline_code() {
        let source = "```\n`fenced.md`\n```\n\n    `indented.md`\n\n<div>`html.md`</div>\n";
        assert_eq!(parse(source).inline_codes, []);
    }

    type BlockLines = (Option<String>, Vec<(usize, usize, String)>);

    /// Each block's language and `(line, column, text)` per line, after checking that every
    /// line's span covers exactly its text on one line.
    fn blocks(source: &str) -> Vec<BlockLines> {
        parse(source)
            .code_blocks
            .into_iter()
            .map(|block| {
                let lines = block
                    .lines
                    .into_iter()
                    .map(|line| {
                        assert_eq!(&source[line.span.byte_start..line.span.byte_end], line.text);
                        assert_eq!(line.span.start.line, line.span.end.line);
                        (line.span.start.line, line.span.start.column, line.text)
                    })
                    .collect();
                (block.lang, lines)
            })
            .collect()
    }

    fn lines(entries: &[(usize, usize, &str)]) -> Vec<(usize, usize, String)> {
        entries
            .iter()
            .map(|&(line, column, text)| (line, column, text.to_owned()))
            .collect()
    }

    #[test]
    fn records_fenced_code_block_lines_with_exact_spans() {
        let source = "Intro\n\n```sh\nnpm run a\n\n  make b\n```\n";
        assert_eq!(
            blocks(source),
            [(
                Some("sh".to_owned()),
                lines(&[(4, 1, "npm run a"), (5, 1, ""), (6, 1, "  make b")])
            )]
        );
        let block = &parse(source).code_blocks[0];
        assert_eq!(block.span.start, LineCol { line: 3, column: 1 });
        assert_eq!(block.span.end.line, 7);
    }

    #[test]
    fn code_block_lines_drop_container_prefixes_and_fence_indentation() {
        let source = "> ```bash\n> npm run a\n>\n> make b\n> ```\n\n\
                      - item\n\n  ```sh\n  just c\n    cargo d\n  ```\n\n\
                      > - ```sh\n>   e\n>   ```\n";
        assert_eq!(
            blocks(source),
            [
                (
                    Some("bash".to_owned()),
                    lines(&[(2, 3, "npm run a"), (3, 2, ""), (4, 3, "make b")])
                ),
                (
                    Some("sh".to_owned()),
                    lines(&[(10, 3, "just c"), (11, 3, "  cargo d")])
                ),
                (Some("sh".to_owned()), lines(&[(15, 5, "e")])),
            ]
        );
    }

    #[test]
    fn code_block_lines_exclude_carriage_returns() {
        let source = "```sh\r\nnpm run a\r\n\r\nmake b\r\n```\r\n";
        let (_, lines) = blocks(source).remove(0);
        let texts: Vec<_> = lines
            .iter()
            .map(|(line, _, text)| (*line, text.as_str()))
            .collect();
        assert_eq!(texts, [(2, "npm run a"), (3, ""), (4, "make b")]);
    }

    #[test]
    fn code_block_language_is_the_first_info_word_lowercased() {
        let source = "```Bash title=\"x\"\na\n```\n\n~~~ console,linenos\nb\n~~~\n\n\
                      ```\nc\n```\n\n```{.sh}\nd\n```\n\n    indented\n\n```sh\nunclosed\n";
        let langs: Vec<_> = blocks(source).into_iter().map(|(lang, _)| lang).collect();
        assert_eq!(
            langs,
            [
                Some("bash".to_owned()),
                Some("console".to_owned()),
                None,
                Some("{.sh}".to_owned()),
                Some("sh".to_owned()),
            ]
        );
    }

    #[test]
    fn code_line_subspan_counts_characters() {
        let source = "> ```sh\n> echo 日本 && make b\n> ```\n";
        let line = &parse(source).code_blocks[0].lines[0];
        let offset = line.text.find("make").unwrap();
        let span = line.subspan(offset..line.text.len());
        assert_eq!(&source[span.byte_start..span.byte_end], "make b");
        assert_eq!(
            span.start,
            LineCol {
                line: 2,
                column: 14
            }
        );
        assert_eq!(
            span.end,
            LineCol {
                line: 2,
                column: 20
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
