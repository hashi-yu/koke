//! Manifests that name runnable commands: `package.json` scripts, Makefile targets, justfile
//! recipes, and Cargo binaries.
//!
//! The root manifest of each kind is the one a command run from the repository root reads.
//! Names that other manifests of the same kind define are kept too, because documentation at
//! the root often describes a package or subdirectory.
//!
//! Every parser is pure. A manifest that koke cannot read completely, such as a Makefile that
//! includes another file, is marked incomplete so that rules skip it instead of guessing.

use std::collections::{BTreeMap, BTreeSet};

use globset::GlobBuilder;

use crate::types::RepoPath;

/// File names `make` reads, in the order GNU make tries them.
pub const MAKEFILE_NAMES: [&str; 3] = ["GNUmakefile", "makefile", "Makefile"];

/// File names `just` reads.
pub const JUSTFILE_NAMES: [&str; 3] = ["justfile", "Justfile", ".justfile"];

pub const PACKAGE_JSON: &str = "package.json";

pub const CARGO_TOML: &str = "Cargo.toml";

const PNPM_WORKSPACE: &str = "pnpm-workspace.yaml";

/// The command-defining manifest of each kind at the repository root, with the names that other
/// manifests of the same kind in the repository define.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestIndex {
    /// `None` when there is no root `package.json` or it is not a JSON object with an object
    /// (or absent) `scripts` field.
    pub package_json: Option<PackageJsonManifest>,
    pub makefile: Option<MakefileManifest>,
    pub justfile: Option<JustfileManifest>,
    pub cargo_toml: Option<CargoManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageJsonManifest {
    pub path: RepoPath,
    /// The package's `name`.
    pub name: Option<String>,
    pub scripts: BTreeSet<String>,
    /// Scripts of every other `package.json` in the repository. Documentation at the root of a
    /// monorepo often describes scripts that its packages define.
    pub nested_scripts: BTreeSet<String>,
    /// Names that may be binaries in `node_modules/.bin`, which `yarn run` and `bun run` also
    /// run: each dependency's name, with and without its `@scope/`, and its scope, and every word
    /// of every script, since scripts run binaries by name. Collected from every `package.json`
    /// in the repository.
    pub binaries: BTreeSet<String>,
    /// `workspaces` is set, or `pnpm-workspace.yaml` exists.
    pub has_workspaces: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MakefileManifest {
    pub path: RepoPath,
    /// Explicit targets and `.PHONY` prerequisites.
    pub targets: BTreeSet<String>,
    /// Targets of every other Makefile in the repository. Documentation at the root often
    /// describes targets that a subdirectory's Makefile defines, such as `make html` in `docs/`.
    pub nested_targets: BTreeSet<String>,
    /// `false` when, in any Makefile in the repository, an `include`, a `.DEFAULT` rule, a
    /// function call such as `$(eval ...)`, or a pattern rule or `$`-expanded target that could
    /// produce a name without `.` or `/` may define targets that koke cannot see.
    pub is_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JustfileManifest {
    pub path: RepoPath,
    /// Recipe names and aliases.
    pub recipes: BTreeSet<String>,
    /// Recipes and aliases of every other justfile in the repository.
    pub nested_recipes: BTreeSet<String>,
    /// `false` when an `import` or `mod` in any justfile in the repository may define recipes
    /// that koke cannot see.
    pub is_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoManifest {
    pub path: RepoPath,
    /// Binary targets of every package in the repository, a superset of the workspace's.
    pub bins: BTreeSet<String>,
    /// `false` when the root manifest is invalid or a workspace member cannot be found.
    pub is_complete: bool,
}

impl ManifestIndex {
    /// Files whose contents [`ManifestIndex::build`] reads: every `package.json`, Makefile,
    /// justfile, and `Cargo.toml`.
    pub fn source_files(live_files: &BTreeSet<RepoPath>) -> impl Iterator<Item = &RepoPath> {
        live_files.iter().filter(|path| {
            let name = path.file_name();
            name == PACKAGE_JSON
                || name == CARGO_TOML
                || MAKEFILE_NAMES.contains(&name)
                || JUSTFILE_NAMES.contains(&name)
        })
    }

    /// Indexes the root manifests, adding what other manifests of the same kind in the
    /// repository define. `sources` holds the contents of the files that
    /// [`ManifestIndex::source_files`] names; a missing entry means the file was unreadable.
    #[must_use]
    pub fn build(live_files: &BTreeSet<RepoPath>, sources: &BTreeMap<RepoPath, String>) -> Self {
        let root_file = |names: &[&str]| {
            names
                .iter()
                .filter_map(|name| RepoPath::parse(name))
                .find(|path| live_files.contains(path))
        };
        let source = |path: &RepoPath| sources.get(path).map(String::as_str);
        let has_pnpm_workspace = root_file(&[PNPM_WORKSPACE]).is_some();
        Self {
            package_json: root_file(&[PACKAGE_JSON]).and_then(|path| {
                let root_source = source(&path)?;
                let mut package = parse_package_json(path, root_source, has_pnpm_workspace)?;
                let nested = live_files
                    .iter()
                    .filter(|file| file.parent().is_some() && file.file_name() == PACKAGE_JSON)
                    .filter_map(|file| parse_package_json(file.clone(), source(file)?, false));
                for member in nested {
                    package.nested_scripts.extend(member.scripts);
                    package.binaries.extend(member.binaries);
                }
                Some(package)
            }),
            makefile: root_file(&MAKEFILE_NAMES).map(|path| {
                let mut root = read_makefile(&path, sources);
                for other in files_named(live_files, &MAKEFILE_NAMES).filter(|f| **f != path) {
                    let nested = read_makefile(other, sources);
                    root.nested_targets.extend(nested.targets);
                    root.is_complete &= nested.is_complete;
                }
                root
            }),
            justfile: root_file(&JUSTFILE_NAMES).map(|path| {
                let mut root = read_justfile(&path, sources);
                for other in files_named(live_files, &JUSTFILE_NAMES).filter(|f| **f != path) {
                    let nested = read_justfile(other, sources);
                    root.nested_recipes.extend(nested.recipes);
                    root.is_complete &= nested.is_complete;
                }
                root
            }),
            cargo_toml: root_file(&[CARGO_TOML])
                .map(|path| parse_cargo_manifest(path, live_files, sources)),
        }
    }
}

/// Every live file named one of `names`, at any depth.
fn files_named<'a>(
    live_files: &'a BTreeSet<RepoPath>,
    names: &'a [&str],
) -> impl Iterator<Item = &'a RepoPath> {
    live_files
        .iter()
        .filter(|file| names.contains(&file.file_name()))
}

/// Parses the Makefile at `path`, or marks it incomplete when it was unreadable.
fn read_makefile(path: &RepoPath, sources: &BTreeMap<RepoPath, String>) -> MakefileManifest {
    match sources.get(path) {
        Some(source) => parse_makefile(path.clone(), source),
        None => MakefileManifest {
            path: path.clone(),
            targets: BTreeSet::new(),
            nested_targets: BTreeSet::new(),
            is_complete: false,
        },
    }
}

/// Parses the justfile at `path`, or marks it incomplete when it was unreadable.
fn read_justfile(path: &RepoPath, sources: &BTreeMap<RepoPath, String>) -> JustfileManifest {
    match sources.get(path) {
        Some(source) => parse_justfile(path.clone(), source),
        None => JustfileManifest {
            path: path.clone(),
            recipes: BTreeSet::new(),
            nested_recipes: BTreeSet::new(),
            is_complete: false,
        },
    }
}

/// Parses a `package.json`. Returns `None` when it is not a JSON object or its `scripts` field
/// is not an object, because then koke cannot tell which scripts exist.
#[must_use]
pub fn parse_package_json(
    path: RepoPath,
    source: &str,
    has_pnpm_workspace: bool,
) -> Option<PackageJsonManifest> {
    let serde_json::Value::Object(root) = serde_json::from_str(source).ok()? else {
        return None;
    };
    let empty = serde_json::Map::new();
    let scripts = match root.get("scripts") {
        None => &empty,
        Some(serde_json::Value::Object(scripts)) => scripts,
        Some(_) => return None,
    };
    let mut binaries: BTreeSet<String> = scripts
        .values()
        .filter_map(serde_json::Value::as_str)
        .flat_map(|command| command.split(|c: char| c.is_whitespace() || "&|;()".contains(c)))
        .filter(|word| !word.is_empty() && !word.starts_with('-'))
        .map(str::to_owned)
        .collect();
    for field in [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ] {
        let Some(serde_json::Value::Object(deps)) = root.get(field) else {
            continue;
        };
        for name in deps.keys() {
            binaries.insert(name.clone());
            if let Some((scope, bare)) = name.strip_prefix('@').and_then(|n| n.split_once('/')) {
                binaries.insert(scope.to_owned());
                binaries.insert(bare.to_owned());
            }
        }
    }
    Some(PackageJsonManifest {
        path,
        nested_scripts: BTreeSet::new(),
        name: root
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        scripts: scripts.keys().cloned().collect(),
        binaries,
        has_workspaces: has_pnpm_workspace || root.contains_key("workspaces"),
    })
}

/// Parses a Makefile's explicit targets.
#[must_use]
pub fn parse_makefile(path: RepoPath, source: &str) -> MakefileManifest {
    let mut targets = BTreeSet::new();
    let mut is_complete = true;
    let mut in_define = false;
    for line in logical_lines(source) {
        if line.starts_with('\t') {
            continue;
        }
        let line = strip_make_comment(&line);
        let line = line.trim();
        let mut words = line.split_whitespace();
        let first_word = words.next().unwrap_or_default();
        if in_define {
            in_define = first_word != "endef";
            continue;
        }
        match (first_word, words.next()) {
            ("include" | "-include" | "sinclude", _) => {
                is_complete = false;
                continue;
            }
            ("define", _) | ("override" | "export" | "private", Some("define")) => {
                in_define = true;
                continue;
            }
            // Blank lines and directives that define no rules.
            (
                "" | "ifeq" | "ifneq" | "ifdef" | "ifndef" | "else" | "endif" | "vpath" | "export"
                | "unexport" | "override" | "undefine" | "private",
                _,
            ) => continue,
            _ => {}
        }
        let Some((names, prerequisites)) = split_rule(line) else {
            // A function call such as `$(eval ...)` can define rules; messages cannot.
            let is_message = ["$(error ", "$(warning ", "$(info "]
                .iter()
                .any(|call| line.starts_with(call));
            is_complete &= is_message || !line.starts_with('$');
            continue;
        };
        for name in names.split_whitespace().filter(|name| *name != "&") {
            if name.contains(['$', '%']) {
                // A pattern or expanded name with a literal `.` or `/` only ever names a file,
                // and file names are never checked.
                is_complete &= literal_text(name).contains(['.', '/']);
                continue;
            }
            match name {
                ".PHONY" => targets.extend(
                    prerequisites
                        .split_whitespace()
                        .filter(|name| !name.contains('$'))
                        .map(str::to_owned),
                ),
                ".DEFAULT" => is_complete = false,
                _ if is_special_target(name) => {}
                _ => {
                    targets.insert(name.trim_end_matches('&').to_owned());
                }
            }
        }
    }
    MakefileManifest {
        path,
        targets,
        nested_targets: BTreeSet::new(),
        is_complete,
    }
}

/// Joins lines that end with an unescaped `\` to the next line.
fn logical_lines(source: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for line in source.lines() {
        let trailing = line.len() - line.trim_end_matches('\\').len();
        if trailing % 2 == 1 {
            current.push_str(&line[..line.len() - 1]);
            current.push(' ');
        } else {
            current.push_str(line);
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Removes a `#` comment, keeping `\#`.
fn strip_make_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let end = (0..bytes.len())
        .find(|&at| bytes[at] == b'#' && (at == 0 || bytes[at - 1] != b'\\'))
        .unwrap_or(bytes.len());
    &line[..end]
}

/// Splits a rule line into its targets and prerequisites. Returns `None` for variable
/// assignments (`=`, `:=`, `::=`, `:::=`, `?=`, `+=`, `!=`) and lines without a rule colon.
fn split_rule(line: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (at, c) in line.char_indices() {
        match c {
            '(' | '{' => depth += 1,
            ')' | '}' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => return None,
            ':' if depth == 0 => {
                let rest = &line[at..];
                let colons = rest.len() - rest.trim_start_matches(':').len();
                if rest[colons..].starts_with('=') {
                    return None;
                }
                return Some((&line[..at], &rest[colons..]));
            }
            _ => {}
        }
    }
    None
}

/// `name` without its `$(...)`, `${...}`, and `$x` variable references.
fn literal_text(name: &str) -> String {
    let mut literal = String::new();
    let mut depth = 0usize;
    let mut chars = name.chars();
    while let Some(c) = chars.next() {
        match c {
            '$' if depth == 0 => match chars.next() {
                Some('(' | '{') => depth = 1,
                Some('$') => literal.push('$'),
                _ => {}
            },
            '(' | '{' if depth > 0 => depth += 1,
            ')' | '}' if depth > 0 => depth -= 1,
            _ if depth == 0 => literal.push(c),
            _ => {}
        }
    }
    literal
}

/// `.PHONY`, `.SUFFIXES`, and the other built-in special targets.
fn is_special_target(name: &str) -> bool {
    name.strip_prefix('.').is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
    })
}

/// Parses a justfile's recipe names and aliases.
#[must_use]
pub fn parse_justfile(path: RepoPath, source: &str) -> JustfileManifest {
    let mut recipes = BTreeSet::new();
    let mut is_complete = true;
    for line in source.lines() {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let line = strip_attributes(line.trim_end());
        match line.split_whitespace().next().unwrap_or_default() {
            "import" | "import?" | "mod" | "mod?" => is_complete = false,
            "alias" => {
                if let Some((name, _)) = line["alias".len()..].split_once(":=")
                    && is_just_identifier(name.trim())
                {
                    recipes.insert(name.trim().to_owned());
                }
            }
            _ => recipes.extend(recipe_name(line).map(str::to_owned)),
        }
    }
    JustfileManifest {
        path,
        recipes,
        nested_recipes: BTreeSet::new(),
        is_complete,
    }
}

/// Drops leading `[attribute]` groups, which may share a line with a recipe header.
fn strip_attributes(mut line: &str) -> &str {
    while let Some(rest) = line.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return "";
        };
        line = rest[close + 1..].trim_start();
    }
    line
}

/// The recipe a header line such as `@build target='x': deps` defines, if it is one.
fn recipe_name(line: &str) -> Option<&str> {
    let header = line.strip_prefix('@').unwrap_or(line);
    let end = header
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(header.len());
    let (name, rest) = header.split_at(end);
    let rest = rest.trim_start();
    let is_header = is_just_identifier(name)
        && !matches!(name, "set" | "export" | "unexport")
        && !rest.starts_with(":=")
        && !rest.starts_with('=')
        && rest.contains(':');
    is_header.then_some(name)
}

fn is_just_identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Collects binary targets from the root `Cargo.toml` at `path` and every other `Cargo.toml` in
/// `live_files`, so that bins of workspace members, including path dependencies that join the
/// workspace implicitly, are never missed.
#[must_use]
pub fn parse_cargo_manifest(
    path: RepoPath,
    live_files: &BTreeSet<RepoPath>,
    sources: &BTreeMap<RepoPath, String>,
) -> CargoManifest {
    let parse = |manifest: &RepoPath| {
        sources
            .get(manifest)
            .and_then(|source| source.parse::<toml::Table>().ok())
    };
    let Some(root) = parse(&path) else {
        return CargoManifest {
            path,
            bins: BTreeSet::new(),
            is_complete: false,
        };
    };
    let mut is_complete = workspace_members_resolve(&root, live_files);
    let mut bins = BTreeSet::new();
    for manifest in live_files
        .iter()
        .filter(|file| file.file_name() == CARGO_TOML)
    {
        // An unparsable nested manifest is a fixture or a broken package; a broken workspace
        // member fails Cargo itself.
        let table = if *manifest == path {
            Some(root.clone())
        } else {
            parse(manifest)
        };
        if let Some(table) = table {
            is_complete &=
                collect_package_bins(&table, manifest.parent().as_ref(), live_files, &mut bins);
        }
    }
    CargoManifest {
        path,
        bins,
        is_complete,
    }
}

/// Returns whether every `[workspace] members` entry names at least one package in
/// `live_files`. A member outside the repository or hidden by `.gitignore` could define bins
/// koke cannot see.
fn workspace_members_resolve(root: &toml::Table, live_files: &BTreeSet<RepoPath>) -> bool {
    let Some(workspace) = root.get("workspace") else {
        return true;
    };
    let Some(members) = workspace.get("members") else {
        return true;
    };
    let Some(members) = members.as_array() else {
        return false;
    };
    let manifests: Vec<&str> = live_files
        .iter()
        .filter(|file| file.file_name() == CARGO_TOML)
        .map(RepoPath::as_str)
        .collect();
    members.iter().all(|member| {
        let Some(member) = member.as_str() else {
            return false;
        };
        let pattern = match RepoPath::parse(member) {
            Some(member) => format!("{member}/{CARGO_TOML}"),
            None if matches!(member, "." | "./") => CARGO_TOML.to_owned(),
            None => return false,
        };
        let Ok(glob) = GlobBuilder::new(&pattern).literal_separator(true).build() else {
            return false;
        };
        let matcher = glob.compile_matcher();
        manifests.iter().any(|manifest| matcher.is_match(manifest))
    })
}

/// Adds the binary targets of the package in `table`, if it is one. `dir` is the manifest's
/// directory (`None` for the root). Returns `false` when a binary's name cannot be determined.
fn collect_package_bins(
    table: &toml::Table,
    dir: Option<&RepoPath>,
    live_files: &BTreeSet<RepoPath>,
    bins: &mut BTreeSet<String>,
) -> bool {
    let mut is_complete = true;
    let explicit = table.get("bin").and_then(toml::Value::as_array);
    for bin in explicit.into_iter().flatten() {
        match bin.get("name").and_then(toml::Value::as_str) {
            Some(name) => {
                bins.insert(name.to_owned());
            }
            None => is_complete = false,
        }
    }
    let package = table.get("package").and_then(toml::Value::as_table);
    let autobins = package
        .and_then(|package| package.get("autobins"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    if !autobins {
        return is_complete;
    }
    let in_dir = |relative: &str| match dir {
        Some(dir) => format!("{dir}/{relative}"),
        None => relative.to_owned(),
    };
    let main = in_dir("src/main.rs");
    if live_files.iter().any(|file| file.as_str() == main) {
        match package
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
        {
            Some(name) => {
                bins.insert(name.to_owned());
            }
            None => is_complete = false,
        }
    }
    let bin_dir = in_dir("src/bin/");
    for file in live_files {
        let Some(rest) = file.as_str().strip_prefix(&bin_dir) else {
            continue;
        };
        let name = match rest.split_once('/') {
            Some((name, "main.rs")) => name,
            Some(_) => continue,
            None => match rest.strip_suffix(".rs") {
                Some(name) => name,
                None => continue,
            },
        };
        bins.insert(name.to_owned());
    }
    is_complete
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    fn names(set: &BTreeSet<String>) -> Vec<&str> {
        set.iter().map(String::as_str).collect()
    }

    fn files(paths: &[&str]) -> BTreeSet<RepoPath> {
        paths.iter().map(|p| path(p)).collect()
    }

    fn sources(entries: &[(&str, &str)]) -> BTreeMap<RepoPath, String> {
        entries
            .iter()
            .map(|(name, source)| (path(name), (*source).to_owned()))
            .collect()
    }

    fn package(source: &str) -> Option<PackageJsonManifest> {
        parse_package_json(path(PACKAGE_JSON), source, false)
    }

    #[test]
    fn package_json_scripts_binaries_and_workspaces() {
        let manifest = package(
            r#"{"scripts": {"build": "tsc", "test:unit": "vitest"},
                "dependencies": {"vite": "1"},
                "devDependencies": {"@biomejs/biome": "1", "typescript": "5"},
                "workspaces": ["packages/*"]}"#,
        )
        .unwrap();
        assert_eq!(names(&manifest.scripts), ["build", "test:unit"]);
        assert_eq!(
            names(&manifest.binaries),
            [
                "@biomejs/biome",
                "biome",
                "biomejs",
                "tsc",
                "typescript",
                "vite",
                "vitest"
            ]
        );
        assert!(manifest.has_workspaces);

        let manifest = package(r#"{"name": "x"}"#).unwrap();
        assert!(manifest.scripts.is_empty());
        assert!(!manifest.has_workspaces);
        let pnpm = parse_package_json(path(PACKAGE_JSON), "{}", true).unwrap();
        assert!(pnpm.has_workspaces);
    }

    #[test]
    fn package_json_name() {
        assert_eq!(
            package(r#"{"name": "bun"}"#).unwrap().name.as_deref(),
            Some("bun")
        );
        assert_eq!(package(r#"{"name": 1}"#).unwrap().name, None);
    }

    #[test]
    fn malformed_package_json_is_absent() {
        for source in [
            "",
            "{",
            "[]",
            r#"{"scripts": ["build"]}"#,
            r#"{"scripts": 1}"#,
        ] {
            assert_eq!(package(source), None, "{source}");
        }
    }

    fn makefile(source: &str) -> MakefileManifest {
        parse_makefile(path("Makefile"), source)
    }

    #[test]
    fn makefile_targets_skip_assignments_recipes_and_special_targets() {
        let manifest = makefile(
            "VERSION := 1.0\nCC ?= cc\nFLAGS += -O2\nOUT = a:b\nX ::= 1\nY != date\n\
             .PHONY: all test lint\n.DEFAULT_GOAL := all\n\n\
             all: build test # the default\n\tcargo build\n\techo not: a-target\n\
             build release &: src\n\tcargo build\n\
             install:: ; cp x /usr/local/bin\n\
             check-%-done: ; true\n\
             docs/out.html: docs/in.md\n\
             ifeq ($(OS),Windows_NT)\nwin-only:\nendif\n\
             long-a \\\n  long-b: deps\n\
             debug: CFLAGS += -g\n",
        );
        assert_eq!(
            names(&manifest.targets),
            [
                "all",
                "build",
                "debug",
                "docs/out.html",
                "install",
                "lint",
                "long-a",
                "long-b",
                "release",
                "test",
                "win-only"
            ]
        );
        assert!(!manifest.is_complete, "the % rule makes it incomplete");
    }

    #[test]
    fn makefile_is_complete_without_dynamic_rules() {
        let manifest = makefile(".PHONY: a\na:\n\techo $(VAR)\nb: $(DEPS)\n");
        assert_eq!(names(&manifest.targets), ["a", "b"]);
        assert!(manifest.is_complete);
    }

    #[test]
    fn makefile_dynamic_rules_make_it_incomplete() {
        for source in [
            "include common.mk\na:\n",
            "-include local.mk\n",
            "  sinclude local.mk\n",
            "%: %.c\n",
            "run-%:\n",
            "$(BIN): main.o\n",
            "$(TARGET)-native:\n",
            "$(foreach t,a b,$(eval $(t):))\n",
            "$(eval $(call template,a))\n",
            ".DEFAULT:\n\techo fallback\n",
        ] {
            assert!(!makefile(source).is_complete, "{source}");
        }
    }

    #[test]
    fn makefile_rules_that_only_build_files_keep_it_complete() {
        let manifest = makefile(
            "$(error Not on a git repository)\n$(info building)\n$(warning old make)\n\
             %.o: %.c\nbin/gh$(EXE): script/build$(EXE)\ntest/%.vim: nvim\n\
             $(OUT)/lib.a: lib.o\nvpath %.h include:vendor\nifeq ($(OS),Windows_NT)\n\
             endif\ntest:\n",
        );
        assert_eq!(names(&manifest.targets), ["test"]);
        assert!(manifest.is_complete);
    }

    #[test]
    fn makefile_define_bodies_are_not_rules() {
        let manifest = makefile(
            "define RULE\nfake: dep\nendef\nexport define OTHER\nalso-fake:\nendef\nreal:\n",
        );
        assert_eq!(names(&manifest.targets), ["real"]);
        assert!(manifest.is_complete);
    }

    fn justfile(source: &str) -> JustfileManifest {
        parse_justfile(path("justfile"), source)
    }

    #[test]
    fn justfile_recipes_and_aliases() {
        let manifest = justfile(
            "set shell := [\"bash\", \"-c\"]\nexport RUST_LOG := \"info\"\nversion := \"1\"\n\
             old = \"a:b\"\n\n# comment: not a recipe\nalias t := test\nalias b:=build\n\n\
             default: test\n\n@build target='x:y' *args:\n    cargo build\n    echo nope: here\n\n\
             [private]\n_helper:\n\n[group('ci')] lint: build\n\ntest $RUST_BACKTRACE='1' +flags='':\n",
        );
        assert_eq!(
            names(&manifest.recipes),
            ["_helper", "b", "build", "default", "lint", "t", "test"]
        );
        assert!(manifest.is_complete);
    }

    #[test]
    fn justfile_imports_and_modules_make_it_incomplete() {
        for source in [
            "import 'common.just'\n",
            "import? 'local.just'\n",
            "mod docs\n",
            "mod? extra\n",
        ] {
            assert!(!justfile(source).is_complete, "{source}");
        }
    }

    fn cargo(files_and_sources: &[(&str, &str)]) -> CargoManifest {
        let live = files(
            &files_and_sources
                .iter()
                .map(|(p, _)| *p)
                .collect::<Vec<_>>(),
        );
        parse_cargo_manifest(path(CARGO_TOML), &live, &sources(files_and_sources))
    }

    #[test]
    fn cargo_bins_from_package_targets_and_conventions() {
        let manifest = cargo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"tool\"\n\n[[bin]]\nname = \"tool-admin\"\npath = \"src/admin.rs\"\n",
            ),
            ("src/main.rs", ""),
            ("src/bin/helper.rs", ""),
            ("src/bin/multi/main.rs", ""),
            ("src/bin/multi/util.rs", ""),
            ("src/bin/notes.txt", ""),
        ]);
        assert_eq!(
            names(&manifest.bins),
            ["helper", "multi", "tool", "tool-admin"]
        );
        assert!(manifest.is_complete);
    }

    #[test]
    fn cargo_autobins_false_keeps_only_explicit_bins() {
        let manifest = cargo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"tool\"\nautobins = false\n[[bin]]\nname = \"only\"\n",
            ),
            ("src/main.rs", ""),
            ("src/bin/helper.rs", ""),
        ]);
        assert_eq!(names(&manifest.bins), ["only"]);
    }

    #[test]
    fn cargo_workspace_collects_member_bins() {
        let manifest = cargo(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\".\", \"crates/*\", \"xtask\"]\nexclude = [\"fixtures\"]\n",
            ),
            ("crates/cli/Cargo.toml", "[package]\nname = \"app-cli\"\n"),
            ("crates/cli/src/main.rs", ""),
            ("crates/core/Cargo.toml", "[package]\nname = \"app-core\"\n"),
            ("crates/core/src/lib.rs", ""),
            ("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n"),
            ("xtask/src/main.rs", ""),
            ("fixtures/broken/Cargo.toml", "not toml ["),
        ]);
        assert_eq!(names(&manifest.bins), ["app-cli", "xtask"]);
        assert!(manifest.is_complete);
    }

    #[test]
    fn cargo_unresolvable_members_or_names_make_it_incomplete() {
        let cases: [&[(&str, &str)]; 5] = [
            &[("Cargo.toml", "not toml [")],
            &[("Cargo.toml", "[workspace]\nmembers = [\"generated/*\"]\n")],
            &[("Cargo.toml", "[workspace]\nmembers = [\"../outside\"]\n")],
            &[("Cargo.toml", "[workspace]\nmembers = \"crates/*\"\n")],
            &[("Cargo.toml", "[[bin]]\npath = \"src/x.rs\"\n")],
        ];
        for case in cases {
            assert!(!cargo(case).is_complete, "{case:?}");
        }
        let unnamed = cargo(&[("Cargo.toml", "[workspace]\n"), ("src/main.rs", "")]);
        assert!(!unnamed.is_complete);
    }

    #[test]
    fn index_reads_root_manifests_in_tool_order() {
        let live = files(&[
            "package.json",
            "pnpm-workspace.yaml",
            "Makefile",
            "GNUmakefile",
            "Justfile",
            "Cargo.toml",
            "src/main.rs",
            "sub/package.json",
            "sub/Cargo.toml",
            "sub/src/main.rs",
        ]);
        let sources = sources(&[
            ("package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("Makefile", "ignored:\n"),
            ("GNUmakefile", "gnu:\n"),
            ("Justfile", "lint:\n"),
            ("Cargo.toml", "[package]\nname = \"root\"\n"),
            ("sub/Cargo.toml", "[package]\nname = \"sub\"\n"),
        ]);
        assert_eq!(
            ManifestIndex::source_files(&live)
                .map(RepoPath::as_str)
                .collect::<Vec<_>>(),
            [
                "Cargo.toml",
                "GNUmakefile",
                "Justfile",
                "Makefile",
                "package.json",
                "sub/Cargo.toml",
                "sub/package.json"
            ]
        );
        let index = ManifestIndex::build(&live, &sources);
        let package = index.package_json.unwrap();
        assert_eq!(names(&package.scripts), ["dev"]);
        assert!(package.has_workspaces);
        let makefile = index.makefile.unwrap();
        assert_eq!(makefile.path, path("GNUmakefile"));
        assert_eq!(names(&makefile.targets), ["gnu"]);
        let justfile = index.justfile.unwrap();
        assert_eq!(justfile.path, path("Justfile"));
        assert_eq!(names(&justfile.recipes), ["lint"]);
        assert_eq!(names(&index.cargo_toml.unwrap().bins), ["root", "sub"]);
    }

    #[test]
    fn index_collects_scripts_and_binaries_of_every_package() {
        let live = files(&["package.json", "web/package.json", "bad/package.json"]);
        let sources = sources(&[
            ("package.json", r#"{"scripts": {"dev": "vite"}}"#),
            (
                "web/package.json",
                r#"{"scripts": {"serve": "x"}, "dependencies": {"tsx": "4"}}"#,
            ),
            ("bad/package.json", "{"),
        ]);
        let package = ManifestIndex::build(&live, &sources).package_json.unwrap();
        assert_eq!(names(&package.scripts), ["dev"]);
        assert_eq!(names(&package.nested_scripts), ["serve"]);
        assert_eq!(names(&package.binaries), ["tsx", "vite", "x"]);
    }

    #[test]
    fn index_marks_unreadable_manifests() {
        let live = files(&["package.json", "Makefile", "justfile"]);
        let index = ManifestIndex::build(&live, &BTreeMap::new());
        assert_eq!(index.package_json, None);
        assert!(!index.makefile.unwrap().is_complete);
        assert!(!index.justfile.unwrap().is_complete);
        assert_eq!(index.cargo_toml, None);
        assert_eq!(
            ManifestIndex::build(&BTreeSet::new(), &BTreeMap::new()),
            ManifestIndex::default()
        );
    }
}
