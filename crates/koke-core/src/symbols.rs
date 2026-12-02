//! Code symbols: the definitions a Rust, TypeScript, or JavaScript source file contains, read
//! with Tree-sitter, and the symbol names a Markdown inline code span refers to.

use std::collections::BTreeSet;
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

/// Glob pathspecs for every file extension [`SourceLanguage::from_path`] recognizes.
pub const SOURCE_PATHSPECS: [&str; 9] = [
    "*.rs", "*.ts", "*.tsx", "*.js", "*.jsx", "*.mts", "*.cts", "*.mjs", "*.cjs",
];

impl SourceLanguage {
    /// Returns the language of `path` by its extension, compared case-insensitively.
    #[must_use]
    pub fn from_path(path: &RepoPath) -> Option<Self> {
        let extension = Path::new(path.file_name()).extension()?.to_str()?;
        match extension.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            _ => None,
        }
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

/// Names of the functions, methods, types, constants, modules, and macros that `source`
/// defines, plus `const`, `let`, and `var` bindings at the top level of a TypeScript or
/// JavaScript module. Locals inside function bodies are left out. Parts that do not parse are
/// skipped, so a definition in them may be missed.
///
/// # Panics
///
/// Panics if a bundled grammar does not match the linked Tree-sitter runtime, which tests rule
/// out.
#[must_use]
pub fn extract_defined_symbols(lang: SourceLanguage, source: &str) -> BTreeSet<String> {
    let mut parser = Parser::new();
    parser
        .set_language(&lang.grammar())
        .expect("bundled grammars match the Tree-sitter runtime");
    let mut symbols = BTreeSet::new();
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
            symbols.insert(name.to_owned());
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
    if node.kind() == "variable_declarator" && !is_module_level(node) {
        return None;
    }
    let name = node
        .child_by_field_name("name")?
        .utf8_text(source.as_bytes())
        .ok()?;
    let is_identifier = name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (is_identifier && name != "constructor").then_some(name)
}

/// Whether a `variable_declarator` sits in a declaration directly under the module or an
/// `export`.
fn is_module_level(declarator: Node<'_>) -> bool {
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

/// Extensions that mark `name.ext` in inline code as a file name rather than `Type.member`.
const FILE_EXTENSIONS: [&str; 36] = [
    "rs", "ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs", "md", "markdown", "toml", "json",
    "yaml", "yml", "txt", "sh", "py", "go", "css", "html", "svg", "png", "lock", "env", "sql",
    "xml", "csv", "log", "ini", "cfg", "conf", "map", "wasm", "jpg", "gif",
];

/// Characters that mark inline code as an expression, placeholder, path, or command rather
/// than a symbol reference.
const NON_SYMBOL_CHARS: [char; 23] = [
    '/', '\\', '<', '>', '{', '}', '[', ']', '*', '?', '$', '=', '|', ',', ';', '+', '!', '@', '%',
    '^', '&', '~', '"',
];

/// The symbol names that the text of one inline code span refers to, in order and without
/// repeats: `load_snapshot`, `load_snapshot()`, `Config::load_snapshot`, and
/// `UserService.createUser` all qualify, as does each segment of a qualified path that passes
/// [`is_symbol_candidate`].
///
/// Text with whitespace, a path separator, a leading `.` or `-`, or expression and placeholder
/// characters names no symbol, and neither does a file name such as `my_module.rs`.
#[must_use]
pub fn extract_symbol_candidates(inline_code_text: &str) -> Vec<&str> {
    let text = inline_code_text.trim();
    if text.is_empty()
        || text.contains(char::is_whitespace)
        || text.contains(NON_SYMBOL_CHARS)
        || text.contains('\'')
        || text.starts_with(['.', '-'])
    {
        return Vec::new();
    }
    let (text, called) = text
        .strip_suffix("()")
        .map_or((text, false), |name| (name, true));
    let is_file_name = text.rsplit_once('.').is_some_and(|(_, extension)| {
        FILE_EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    });
    if is_file_name && !called {
        return Vec::new();
    }
    let mut names = Vec::new();
    for segment in text.split("::").flat_map(|part| part.split(['.', '#'])) {
        if is_symbol_candidate(segment) && !names.contains(&segment) {
            names.push(segment);
        }
    }
    names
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
        extract_defined_symbols(lang, source).into_iter().collect()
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
        assert!(extract_defined_symbols(SourceLanguage::Rust, source).contains("kept_function"));
        assert_eq!(
            defined(SourceLanguage::TypeScript, ""),
            Vec::<String>::new()
        );
    }

    #[test]
    fn candidates_come_from_plain_called_and_qualified_names() {
        let cases: [(&str, &[&str]); 14] = [
            ("load_snapshot", &["load_snapshot"]),
            ("  load_snapshot()  ", &["load_snapshot"]),
            ("koke_core::load_snapshot", &["koke_core", "load_snapshot"]),
            ("OldStruct::new", &["OldStruct"]),
            ("Config::load_old()", &["load_old"]),
            ("UserService.createUser", &["UserService", "createUser"]),
            ("Client#fetchData", &["fetchData"]),
            ("parseConfig", &["parseConfig"]),
            ("HTTPServer", &["HTTPServer"]),
            ("TextEdit", &["TextEdit"]),
            ("helper_fn.json()", &["helper_fn"]),
            ("old_name::old_name", &["old_name"]),
            (
                "crate::symbols::extract_symbol_candidates",
                &["extract_symbol_candidates"],
            ),
            ("Foo_Bar", &["Foo_Bar"]),
        ];
        for (text, expected) in cases {
            assert_eq!(extract_symbol_candidates(text), expected, "{text}");
        }
    }

    #[test]
    fn candidates_skip_file_names_words_constants_and_placeholders() {
        for text in [
            "my_module.rs",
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
            assert_eq!(
                extract_symbol_candidates(text),
                Vec::<&str>::new(),
                "{text}"
            );
        }
    }
}
