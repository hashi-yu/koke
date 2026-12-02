//! Code symbols: the definitions a Rust, TypeScript, or JavaScript source file contains, read
//! with Tree-sitter, and the symbol references a Markdown inline code span makes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use tree_sitter::{Language, Node, Parser};

use crate::types::RepoPath;

/// A source language whose definitions `stale-symbol` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceLanguage {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
}

const SOURCE_EXTENSIONS: [(&str, SourceLanguage); 9] = [
    ("rs", SourceLanguage::Rust),
    ("ts", SourceLanguage::TypeScript),
    ("mts", SourceLanguage::TypeScript),
    ("cts", SourceLanguage::TypeScript),
    ("tsx", SourceLanguage::Tsx),
    ("js", SourceLanguage::JavaScript),
    ("jsx", SourceLanguage::JavaScript),
    ("mjs", SourceLanguage::JavaScript),
    ("cjs", SourceLanguage::JavaScript),
];

/// The lower-case file extensions [`SourceLanguage::from_path`] recognizes, in any case.
pub fn source_extensions() -> impl Iterator<Item = &'static str> {
    SOURCE_EXTENSIONS.iter().map(|(extension, _)| *extension)
}

/// Git pathspecs that match every file [`SourceLanguage::from_path`] recognizes, in any case.
pub fn source_pathspecs() -> impl Iterator<Item = String> {
    source_extensions().map(|extension| format!(":(icase)*.{extension}"))
}

impl SourceLanguage {
    /// Returns the language of `path` by its extension, compared case-insensitively.
    #[must_use]
    pub fn from_path(path: &RepoPath) -> Option<Self> {
        let extension = Path::new(path.file_name()).extension()?.to_str()?;
        SOURCE_EXTENSIONS
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(extension))
            .map(|&(_, lang)| lang)
    }

    fn grammar(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        }
    }

    fn definition_kinds(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "function_item",
                "function_signature_item",
                "struct_item",
                "enum_item",
                "trait_item",
                "type_item",
                "const_item",
                "static_item",
                "mod_item",
                "macro_definition",
            ],
            Self::TypeScript | Self::Tsx | Self::JavaScript => &[
                "function_declaration",
                "generator_function_declaration",
                "function_signature",
                "class_declaration",
                "abstract_class_declaration",
                "method_definition",
                "method_signature",
                "abstract_method_signature",
                "interface_declaration",
                "type_alias_declaration",
                "enum_declaration",
                "internal_module",
                "module",
                "variable_declarator",
            ],
        }
    }
}

/// A symbol that inline code refers to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolRef {
    /// A name on its own, such as `load_snapshot`, or the owner in `OldStruct::new()`.
    Bare(String),
    /// A member of a named owner, such as `ActualClient.fetchData()`, `ActualClient#fetchData`,
    /// or `OldStruct::build_report()`.
    Member { owner: String, name: String },
}

impl SymbolRef {
    /// The identifier that code spells where it uses this symbol.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Bare(name) | Self::Member { name, .. } => name,
        }
    }
}

/// The definitions in one source file: every name, and the members of each impl, trait, mod,
/// class, interface, and namespace by owner name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefinedSymbols {
    names: BTreeSet<String>,
    members: BTreeMap<String, BTreeSet<String>>,
}

impl DefinedSymbols {
    #[must_use]
    pub fn contains(&self, reference: &SymbolRef) -> bool {
        match reference {
            SymbolRef::Bare(name) => self.names.contains(name),
            SymbolRef::Member { owner, name } => self
                .members
                .get(owner)
                .is_some_and(|names| names.contains(name)),
        }
    }
}

/// The functions, methods, types, constants, modules, and macros that `source` defines, plus
/// `const`, `let`, and `var` bindings at the top level of a TypeScript or JavaScript module or
/// exported from it. A definition directly inside a Rust `impl`, `trait`, or `mod`, or a
/// TypeScript or JavaScript class, interface, or namespace, is also a member of it: `impl<T>
/// Trait for path::OldStruct<T>` owns its items as `OldStruct`, and `namespace A.B` as `B`.
/// Locals inside function bodies are left out. Parts that do not parse are skipped, so a
/// definition in them may be missed.
///
/// # Panics
///
/// Panics if a bundled grammar does not match the linked Tree-sitter runtime, which tests rule
/// out.
#[must_use]
pub fn extract_defined_symbols(lang: SourceLanguage, source: &str) -> DefinedSymbols {
    let mut parser = Parser::new();
    parser
        .set_language(&lang.grammar())
        .expect("bundled grammars match the Tree-sitter runtime");
    let mut symbols = DefinedSymbols::default();
    let Some(tree) = parser.parse(source, None) else {
        return symbols;
    };
    let kinds = lang.definition_kinds();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if kinds.contains(&node.kind())
            && let Some(name) = definition_name(node, source)
        {
            if let Some(owner) = owner_name(node, source) {
                let members = symbols.members.entry(owner.to_owned()).or_default();
                members.insert(name.to_owned());
            }
            symbols.names.insert(name.to_owned());
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return symbols;
            }
        }
    }
}

fn definition_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() == "variable_declarator" && !is_top_level_or_exported_binding(node) {
        return None;
    }
    let name = node
        .child_by_field_name("name")?
        .utf8_text(source.as_bytes())
        .ok()?;
    (is_ascii_ident(name) && name != "constructor").then_some(name)
}

/// Whether a `variable_declarator` sits in a declaration directly under the module or an
/// `export`, which includes an `export` inside a namespace.
fn is_top_level_or_exported_binding(declarator: Node<'_>) -> bool {
    declarator
        .parent()
        .filter(|declaration| {
            matches!(
                declaration.kind(),
                "lexical_declaration" | "variable_declaration"
            )
        })
        .and_then(|declaration| declaration.parent())
        .is_some_and(|scope| matches!(scope.kind(), "program" | "export_statement"))
}

/// The owner whose body holds `definition` directly: the definition, then at most a
/// declaration and an `export`, then the body, then the owner.
fn owner_name<'a>(definition: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut body = definition.parent()?;
    if matches!(body.kind(), "lexical_declaration" | "variable_declaration") {
        body = body.parent()?;
    }
    if body.kind() == "export_statement" {
        body = body.parent()?;
    }
    if !matches!(
        body.kind(),
        "declaration_list" | "class_body" | "interface_body" | "object_type" | "statement_block"
    ) {
        return None;
    }
    let owner = body.parent()?;
    let mut name = match owner.kind() {
        "impl_item" => owner.child_by_field_name("type")?,
        "trait_item"
        | "mod_item"
        | "class_declaration"
        | "abstract_class_declaration"
        | "interface_declaration"
        | "internal_module"
        | "module" => owner.child_by_field_name("name")?,
        _ => return None,
    };
    loop {
        name = match name.kind() {
            "generic_type" => name.child_by_field_name("type")?,
            "scoped_type_identifier" => name.child_by_field_name("name")?,
            "nested_identifier" => name.child_by_field_name("property")?,
            "identifier" | "type_identifier" | "property_identifier" => {
                let text = name.utf8_text(source.as_bytes()).ok()?;
                return is_ascii_ident(text).then_some(text);
            }
            _ => return None,
        };
    }
}

/// The symbols that the text of one inline code span refers to, in order and without repeats.
/// The whole text must be one of these forms, optionally followed by `()`:
///
/// - `load_snapshot`: the bare name.
/// - `Owner::name`, `Owner.name`, or `Owner#name`: `name` as a member of `Owner`, and `Owner`
///   itself. Only that owner's member counts, so `OtherClient.fetchData()` does not refer to
///   the `fetchData` that `ActualClient` defines.
/// - `crate::a::name`, `self::name`, or `super::name`: the bare `name`, which the path proves
///   is local. Other paths of three or more segments, such as `tokio::task::spawn_blocking()`,
///   name code elsewhere and refer to nothing.
///
/// Every segment must be an ASCII identifier, and each reference must pass
/// [`is_symbol_candidate`]. Text with anything else, such as whitespace, a `-`, a leading digit,
/// or a repeated `.`, refers to nothing. So does `name.ext` without `()` when `ext` has no `_`
/// and only one letter case, which reads as a file name such as `report_snapshot.pdf`.
#[must_use]
pub fn extract_symbol_candidates(inline_code_text: &str) -> Vec<SymbolRef> {
    const EDGES: [char; 4] = ['.', ':', '#', '-'];
    let text = inline_code_text.trim();
    if text.is_empty()
        || text.contains(char::is_whitespace)
        || text.starts_with(EDGES)
        || text.ends_with(EDGES)
    {
        return Vec::new();
    }
    let (text, called) = text
        .strip_suffix("()")
        .map_or((text, false), |name| (name, true));
    let references = if text.contains("::") {
        path_references(text)
    } else if let Some(at) = text.find(['.', '#']) {
        let (owner, name) = (&text[..at], &text[at + 1..]);
        let is_file_name =
            !called && text[at..].starts_with('.') && looks_like_file_extension(name);
        if is_ascii_ident(owner) && is_ascii_ident(name) && !is_file_name {
            member_references(owner, name)
        } else {
            Vec::new()
        }
    } else if is_symbol_candidate(text) {
        vec![SymbolRef::Bare(text.to_owned())]
    } else {
        Vec::new()
    };
    let mut unique = Vec::new();
    for reference in references {
        if !unique.contains(&reference) {
            unique.push(reference);
        }
    }
    unique
}

fn path_references(text: &str) -> Vec<SymbolRef> {
    let segments: Vec<&str> = text.split("::").collect();
    if !segments.iter().all(|segment| is_ascii_ident(segment)) {
        return Vec::new();
    }
    let is_local_root = |segment: &str| matches!(segment, "crate" | "self" | "super");
    match segments.as_slice() {
        [root, .., name] if is_local_root(root) && is_symbol_candidate(name) => {
            vec![SymbolRef::Bare((*name).to_owned())]
        }
        [owner, name] if !is_local_root(owner) => member_references(owner, name),
        _ => Vec::new(),
    }
}

fn member_references(owner: &str, name: &str) -> Vec<SymbolRef> {
    let member = is_symbol_candidate(name).then(|| SymbolRef::Member {
        owner: owner.to_owned(),
        name: name.to_owned(),
    });
    let owner = is_symbol_candidate(owner).then(|| SymbolRef::Bare(owner.to_owned()));
    member.into_iter().chain(owner).collect()
}

/// Whether `suffix` after a `.` reads as a file extension such as `pdf`, `RS`, or `mp4`.
fn looks_like_file_extension(suffix: &str) -> bool {
    let bytes = suffix.as_bytes();
    let is_mixed_case =
        bytes.iter().any(u8::is_ascii_lowercase) && bytes.iter().any(u8::is_ascii_uppercase);
    !bytes.contains(&b'_') && !is_mixed_case
}

/// Whether `text` is a non-empty run of ASCII letters, digits, and `_` that does not start with
/// a digit.
fn is_ascii_ident(text: &str) -> bool {
    text.bytes().next().is_some_and(|b| !b.is_ascii_digit())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `name` is specific enough to be a code symbol koke checks: an ASCII identifier that
/// starts with a letter, has at least five characters and a lower-case letter, and is compound,
/// with a `_` (`load_snapshot`) or a word boundary in its case (`parseConfig`, `TextEdit`,
/// `HTTPServer`). Single words such as `Config` and all-caps names such as `OLD_API_KEY` mean
/// too many other things.
#[must_use]
pub fn is_symbol_candidate(name: &str) -> bool {
    let bytes = name.as_bytes();
    let is_compound = bytes.contains(&b'_')
        || bytes
            .windows(2)
            .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase())
        || bytes.windows(3).any(|triple| {
            triple[0].is_ascii_uppercase()
                && triple[1].is_ascii_uppercase()
                && triple[2].is_ascii_lowercase()
        });
    bytes.len() >= 5
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && bytes.iter().any(u8::is_ascii_lowercase)
        && is_compound
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defined(lang: SourceLanguage, source: &str) -> Vec<String> {
        extract_defined_symbols(lang, source)
            .names
            .into_iter()
            .collect()
    }

    fn members(lang: SourceLanguage, source: &str) -> Vec<(String, String)> {
        let symbols = extract_defined_symbols(lang, source);
        symbols
            .members
            .into_iter()
            .flat_map(|(owner, names)| names.into_iter().map(move |name| (owner.clone(), name)))
            .collect()
    }

    fn bare(name: &str) -> SymbolRef {
        SymbolRef::Bare(name.to_owned())
    }

    fn member(owner: &str, name: &str) -> SymbolRef {
        SymbolRef::Member {
            owner: owner.to_owned(),
            name: name.to_owned(),
        }
    }

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(owner, name)| ((*owner).to_owned(), (*name).to_owned()))
            .collect()
    }

    #[test]
    fn languages_follow_extensions_case_insensitively() {
        let cases = [
            ("src/lib.rs", Some(SourceLanguage::Rust)),
            ("a.ts", Some(SourceLanguage::TypeScript)),
            ("a.MTS", Some(SourceLanguage::TypeScript)),
            ("a.cts", Some(SourceLanguage::TypeScript)),
            ("ui/App.tsx", Some(SourceLanguage::Tsx)),
            ("a.js", Some(SourceLanguage::JavaScript)),
            ("a.JSX", Some(SourceLanguage::JavaScript)),
            ("a.mjs", Some(SourceLanguage::JavaScript)),
            ("a.cjs", Some(SourceLanguage::JavaScript)),
            ("a.d.ts", Some(SourceLanguage::TypeScript)),
            ("README.md", None),
            ("Makefile", None),
            ("rs", None),
        ];
        for (path, lang) in cases {
            let path = RepoPath::parse(path).unwrap();
            assert_eq!(SourceLanguage::from_path(&path), lang, "{path}");
        }
    }

    #[test]
    fn rust_definitions_include_items_and_associated_functions() {
        let source = r#"
            pub fn load_snapshot() {}
            struct OldStruct;
            enum ParseMode { Fast }
            pub trait RuleCheck { fn check_doc(&self); fn with_default(&self) {} }
            type ResultAlias = u8;
            const MAX_RETRY: u8 = 3;
            static GLOBAL_STATE: u8 = 0;
            mod old_module { pub fn inner_helper() {} }
            macro_rules! make_rule { () => {} }
            impl OldStruct { pub fn build_report(&self) { let local_value = 1; } }
            fn caller() { load_snapshot(); missing_call(); }
            // fn commented_out() {}
            const NOTE: &str = "fn in_string() {}";
        "#;
        assert_eq!(
            defined(SourceLanguage::Rust, source),
            [
                "GLOBAL_STATE",
                "MAX_RETRY",
                "NOTE",
                "OldStruct",
                "ParseMode",
                "ResultAlias",
                "RuleCheck",
                "build_report",
                "caller",
                "check_doc",
                "inner_helper",
                "load_snapshot",
                "make_rule",
                "old_module",
                "with_default",
            ]
        );
    }

    #[test]
    fn typescript_definitions_skip_locals_and_constructors() {
        let source = r"
            export function createUser(): void { const localThing = 1; let other = 2; }
            function* idGenerator() {}
            declare function declaredFn(x: number): void;
            export class UserService {
              constructor() {}
              fetchData() { var nested = 0; }
              #privateMethod() {}
              'quoted'() {}
            }
            abstract class BaseRepo { abstract findAll(): void; }
            export interface UserProps { getName(): string; }
            type UserId = string;
            enum Color { Red }
            namespace Legacy.Inner { export const nsValue = 1; }
            namespace LegacyApi {}
            module OldModule {}
            declare module 'some-package' {}
            export const parseConfig = () => {};
            let topLevel = 1, { destructured } = obj;
            for (const loopVar of items) {}
            const arrow = () => { const insideArrow = 1; };
        ";
        assert_eq!(
            defined(SourceLanguage::TypeScript, source),
            [
                "BaseRepo",
                "Color",
                "LegacyApi",
                "OldModule",
                "UserId",
                "UserProps",
                "UserService",
                "arrow",
                "createUser",
                "declaredFn",
                "fetchData",
                "findAll",
                "getName",
                "idGenerator",
                "nsValue",
                "parseConfig",
                "topLevel",
            ]
        );
    }

    #[test]
    fn tsx_and_javascript_definitions() {
        let tsx = "export function UserCard(props: Props) { const inner = 1; return <div>{props.name}</div>; }\n\
                   export const useUserData = <T,>(x: T) => x;\n";
        assert_eq!(
            defined(SourceLanguage::Tsx, tsx),
            ["UserCard", "useUserData"]
        );
        let js = "export class HttpClient { fetchData() { const local = 1; } static create() {} }\n\
                  function renderPage() { return <Page />; }\n\
                  var legacyFlag = true;\nmodule.exports = { renderPage };\n";
        assert_eq!(
            defined(SourceLanguage::JavaScript, js),
            [
                "HttpClient",
                "create",
                "fetchData",
                "legacyFlag",
                "renderPage"
            ]
        );
    }

    #[test]
    fn unparsable_code_keeps_the_definitions_that_parse() {
        let source = "fn kept_function() {}\nfn broken( {\n";
        assert!(
            extract_defined_symbols(SourceLanguage::Rust, source).contains(&bare("kept_function"))
        );
        assert_eq!(
            defined(SourceLanguage::TypeScript, ""),
            Vec::<String>::new()
        );
    }

    #[test]
    fn rust_members_belong_to_their_impl_trait_or_mod() {
        let source = r"
            pub trait RuleCheck { fn check_doc(&self); fn with_default(&self) {} }
            mod old_module { pub fn inner_helper() {} }
            impl OldStruct { pub fn build_report(&self) { fn nested_helper() {} } }
            impl<T> RuleCheck for path::GenericBox<T> { const LIMIT_VALUE: u8 = 1; type OutputKind = u8; }
            impl RuleCheck for &RefOnly { fn ref_method(&self) {} }
            fn free_fn() {}
        ";
        assert_eq!(
            members(SourceLanguage::Rust, source),
            pairs(&[
                ("GenericBox", "LIMIT_VALUE"),
                ("GenericBox", "OutputKind"),
                ("OldStruct", "build_report"),
                ("RuleCheck", "check_doc"),
                ("RuleCheck", "with_default"),
                ("old_module", "inner_helper"),
            ])
        );
        let symbols = extract_defined_symbols(SourceLanguage::Rust, source);
        assert!(symbols.contains(&member("OldStruct", "build_report")));
        assert!(symbols.contains(&bare("nested_helper")));
        assert!(!symbols.contains(&member("OtherStruct", "build_report")));
        assert!(!symbols.contains(&member("OldStruct", "nested_helper")));
    }

    #[test]
    fn typescript_members_belong_to_their_class_interface_or_namespace() {
        let source = r"
            export class UserService { constructor() {} fetchData() { function inner() {} } }
            abstract class BaseRepo { abstract findAll(): void; save() {} }
            export interface UserProps { getName(): string; }
            namespace Legacy.Inner { export const nsValue = 1; export function nsHelper() {} }
            function topLevel() {}
        ";
        assert_eq!(
            members(SourceLanguage::TypeScript, source),
            pairs(&[
                ("BaseRepo", "findAll"),
                ("BaseRepo", "save"),
                ("Inner", "nsHelper"),
                ("Inner", "nsValue"),
                ("UserProps", "getName"),
                ("UserService", "fetchData"),
            ])
        );
        let js = "export class HttpClient { fetchData() {} static create() {} }\n";
        assert_eq!(
            members(SourceLanguage::JavaScript, js),
            pairs(&[("HttpClient", "create"), ("HttpClient", "fetchData")])
        );
    }

    #[test]
    fn source_pathspecs_match_every_extension_in_any_case() {
        let pathspecs: Vec<String> = source_pathspecs().collect();
        assert_eq!(pathspecs.len(), SOURCE_EXTENSIONS.len());
        for pathspec in &pathspecs {
            let extension = pathspec.strip_prefix(":(icase)*.").unwrap();
            let path = RepoPath::parse(&format!("a.{}", extension.to_ascii_uppercase())).unwrap();
            assert!(SourceLanguage::from_path(&path).is_some(), "{pathspec}");
        }
    }

    #[test]
    fn candidates_follow_plain_member_and_path_forms() {
        let cases: Vec<(&str, Vec<SymbolRef>)> = vec![
            ("load_snapshot", vec![bare("load_snapshot")]),
            ("  load_snapshot()  ", vec![bare("load_snapshot")]),
            ("parseConfig", vec![bare("parseConfig")]),
            ("HTTPServer", vec![bare("HTTPServer")]),
            ("Foo_Bar", vec![bare("Foo_Bar")]),
            ("OldStruct::new()", vec![bare("OldStruct")]),
            ("Config::load_old()", vec![member("Config", "load_old")]),
            (
                "OldStruct::build_report",
                vec![member("OldStruct", "build_report"), bare("OldStruct")],
            ),
            (
                "koke_core::load_snapshot",
                vec![member("koke_core", "load_snapshot"), bare("koke_core")],
            ),
            (
                "old_name::old_name",
                vec![member("old_name", "old_name"), bare("old_name")],
            ),
            ("crate::load_snapshot", vec![bare("load_snapshot")]),
            ("self::load_snapshot()", vec![bare("load_snapshot")]),
            (
                "crate::symbols::extract_symbol_candidates",
                vec![bare("extract_symbol_candidates")],
            ),
            (
                "UserService.createUser",
                vec![member("UserService", "createUser"), bare("UserService")],
            ),
            ("Client#fetchData", vec![member("Client", "fetchData")]),
            ("OldStruct#render", vec![bare("OldStruct")]),
            (
                "OtherClient.fetchData()",
                vec![member("OtherClient", "fetchData"), bare("OtherClient")],
            ),
            ("helper_fn.json()", vec![bare("helper_fn")]),
            ("report_snapshot.pdf()", vec![bare("report_snapshot")]),
        ];
        for (text, expected) in cases {
            assert_eq!(extract_symbol_candidates(text), expected, "{text}");
        }
    }

    #[test]
    fn candidates_skip_external_paths_file_names_and_malformed_text() {
        for text in [
            "tokio::task::spawn_blocking()",
            "std::fs::read_to_string",
            "a::b::load_snapshot",
            "crate::OldStruct::new",
            "example-key.load_snapshot()",
            "1.2.load_snapshot",
            "load_snapshot..",
            "load_snapshot.",
            "load_snapshot::",
            "::load_snapshot",
            "load_snapshot::::old_name",
            "a.b.load_snapshot",
            "load_snapshot.old_name#more_text",
            "OldStruct::load_snapshot.old_name",
            "load_snapshot:old_name",
            "report_snapshot.pdf",
            "my_module.rs",
            "my_module.RS",
            "user_service.TS",
            "package.json",
            "load_config.toml",
            "Config",
            "Server",
            "Options",
            "OLD_API_KEY",
            "HTTP_STATUS",
            "<symbol_name>",
            "{old_name}",
            "$old_name",
            "old_name=1",
            "src/old_name",
            "C:\\old_name",
            "https://example.com/old_name",
            ".old_name",
            "--old-name",
            "-old_name",
            "cargo run_tests",
            "Vec<OldStruct>",
            "old_name, new_name",
            "\"old_name\"",
            "'old_name'",
            "a_b",
            "_private_name",
            "9lives_x",
            "stale-symbol",
            "fooBar!",
            "",
            "   ",
        ] {
            assert_eq!(extract_symbol_candidates(text), [], "{text}");
        }
    }
}
