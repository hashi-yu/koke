//! `stale-command`: commands in shell code blocks and inline code that run a `package.json`
//! script, Makefile target, justfile recipe, or Cargo binary that the repository does not define.
//!
//! Precision comes first. A command is checked only when it runs from the repository root, the
//! root manifest of its kind exists, and every manifest of that kind was read completely, and
//! only in the forms below. A name counts as defined when any manifest of its kind in the
//! repository defines it, since root documentation often describes a package or subdirectory.
//! Anything that may point the tool at another directory or file, or that the tool may resolve
//! some other way, is skipped:
//!
//! - `npm run`, `pnpm run`, `yarn run`, and `bun run`: scripts. `yarn run` and `bun run` also run
//!   binaries from `node_modules/.bin`, so dependency names and words of scripts are skipped.
//! - `make`: explicit targets, unless a Makefile uses `include`, `.DEFAULT`, a function call such
//!   as `$(eval ...)`, or a pattern or `$`-expanded rule that could produce a name koke checks.
//! - `just`: recipes and aliases, unless a justfile uses `import` or `mod`.
//! - `cargo run --bin`: binaries of any package.
//!
//! A document is checked only when no manifest of the same kind sits between it and the root, so
//! `packages/web/README.md` next to `packages/web/package.json` is not checked for scripts. A
//! document that shows a manifest of that kind in a code block, such as a tutorial with an
//! example justfile, is not checked for that kind either, and neither is Markdown in test data
//! directories such as `fixtures/`. The repository of a runner itself, such as Bun's, is not
//! checked for that runner.

mod shell;

use std::collections::BTreeSet;
use std::path::Path;

use crate::config::Config;
use crate::manifest::{
    CARGO_TOML, JUSTFILE_NAMES, MAKEFILE_NAMES, PACKAGE_JSON, PackageJsonManifest,
};
use crate::markdown::{CodeBlock, ParsedDocument};
use crate::snapshot::RepositorySnapshot;
use crate::types::{Diagnostic, Evidence, RepoPath, RuleId, Severity, SourceSpan};

use shell::{Word, block_commands, inline_command, is_assignment};

/// Characters that mark a name as a placeholder, variable, glob, or quoted text. A `/` lists
/// alternatives (`npm run dev/build`) or names a path (`just dir/recipe`, `bun run src/x.ts`,
/// `make out/app`), which the runner resolves outside the manifest.
const NON_NAME_CHARS: [char; 18] = [
    '<', '>', '{', '}', '$', '*', '?', '[', ']', '\'', '"', '`', '(', ')', '\\', '=', '%', '/',
];

/// Directories of test data. Markdown there is input to a test, often a sample README of some
/// other project, not documentation of this repository.
const FIXTURE_DIRS: [&str; 3] = ["fixtures", "__fixtures__", "testdata"];

/// Extensions of files that `bun run` executes directly.
const BUN_FILE_EXTENSIONS: [&str; 9] = ["js", "ts", "jsx", "tsx", "mjs", "cjs", "mts", "cts", "sh"];

/// The tool a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runner {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Make,
    Just,
    Cargo,
}

impl Runner {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "npm" => Self::Npm,
            "pnpm" => Self::Pnpm,
            "yarn" => Self::Yarn,
            "bun" => Self::Bun,
            "make" => Self::Make,
            "just" => Self::Just,
            "cargo" => Self::Cargo,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Make => "make",
            Self::Just => "just",
            Self::Cargo => "cargo",
        }
    }

    fn manifest(self) -> ManifestKind {
        match self {
            Self::Npm | Self::Pnpm | Self::Yarn | Self::Bun => ManifestKind::PackageJson,
            Self::Make => ManifestKind::Makefile,
            Self::Just => ManifestKind::Justfile,
            Self::Cargo => ManifestKind::CargoToml,
        }
    }
}

/// The kind of manifest a runner reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestKind {
    PackageJson,
    Makefile,
    Justfile,
    CargoToml,
}

impl ManifestKind {
    const ALL: [Self; 4] = [
        Self::PackageJson,
        Self::Makefile,
        Self::Justfile,
        Self::CargoToml,
    ];

    fn file_names(self) -> &'static [&'static str] {
        match self {
            Self::PackageJson => &[PACKAGE_JSON],
            Self::Makefile => &MAKEFILE_NAMES,
            Self::Justfile => &JUSTFILE_NAMES,
            Self::CargoToml => &[CARGO_TOML],
        }
    }

    /// Whether `block` shows a manifest of this kind. A document that does is teaching with an
    /// example manifest, and its commands run that example, not the repository's.
    fn is_shown_in(self, block: &CodeBlock) -> bool {
        let lang = block.lang.as_deref().unwrap_or_default();
        let contains = |needle: &str| block.lines.iter().any(|line| line.text.contains(needle));
        match self {
            Self::PackageJson => {
                matches!(lang, "json" | "jsonc" | "json5") && contains("\"scripts\"")
            }
            Self::Makefile => matches!(lang, "make" | "makefile" | "mk"),
            Self::Justfile => matches!(lang, "just" | "justfile"),
            Self::CargoToml => lang == "toml" && (contains("[[bin]]") || contains("[package]")),
        }
    }
}

/// A command that names something a manifest must define.
#[derive(Clone, Copy)]
struct Invocation<'a> {
    runner: Runner,
    /// The script, target, recipe, or binary.
    name: &'a str,
    /// From the runner word through the word that holds `name`.
    span: SourceSpan,
}

/// Reports commands in `doc` that name a script, target, recipe, or binary its manifest lacks.
#[must_use]
pub fn check(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    config: &Config,
) -> Vec<Diagnostic> {
    let in_fixtures = doc
        .path
        .ancestors()
        .any(|dir| FIXTURE_DIRS.contains(&dir.file_name()));
    if in_fixtures || config.is_stale_command_excluded(&doc.path) {
        return Vec::new();
    }
    // A suppression comment cannot sit inside a fence, so one aimed at the opening fence line
    // covers the whole block.
    let block_commands = doc
        .code_blocks
        .iter()
        .filter(|block| {
            !doc.suppressions
                .iter()
                .any(|s| s.covers(block.span.start.line, RuleId::StaleCommand))
        })
        .flat_map(block_commands);
    let inline_commands = doc.inline_codes.iter().filter_map(inline_command);
    let commands: Vec<Vec<Word>> = block_commands.chain(inline_commands).collect();
    let shown: Vec<ManifestKind> = ManifestKind::ALL
        .into_iter()
        .filter(|kind| doc.code_blocks.iter().any(|block| kind.is_shown_in(block)))
        .collect();
    commands
        .iter()
        .flat_map(|words| invocations(words))
        .filter(|invocation| !shown.contains(&invocation.runner.manifest()))
        .filter(|invocation| !is_runner_repository(invocation.runner, snapshot))
        .filter_map(|invocation| check_invocation(doc, snapshot, &invocation))
        .collect()
}

/// The names a command asks its runner for, if it is a form koke checks.
fn invocations(words: &[Word]) -> Vec<Invocation<'_>> {
    let Some((command, args)) = words.split_first() else {
        return Vec::new();
    };
    let Some(runner) = Runner::parse(&command.text) else {
        return Vec::new();
    };
    let args: Vec<&Word> = args.iter().take_while(|w| w.text != "--").collect();
    let names = match runner {
        Runner::Npm | Runner::Pnpm | Runner::Yarn | Runner::Bun => {
            package_script(runner, &args).into_iter().collect()
        }
        Runner::Make => make_targets(&args),
        Runner::Just => just_recipe(&args).into_iter().collect(),
        Runner::Cargo => cargo_bin(&args).into_iter().collect(),
    };
    names
        .into_iter()
        .filter_map(|word| {
            let name = word.text.strip_prefix("--bin=").unwrap_or(&word.text);
            is_literal_name(name).then(|| Invocation {
                runner,
                name,
                span: join(command.span, word.span),
            })
        })
        .collect()
}

/// The script in `npm run <script>`, `pnpm run <script>`, `yarn run <script>`, or
/// `bun run <script>`.
fn package_script<'a>(runner: Runner, args: &[&'a Word]) -> Option<&'a Word> {
    // Options that pick another package, accept a missing script, or take a value.
    let (retargeting, boolean): (&[&str], &[&str]) = match runner {
        Runner::Npm => (
            &[
                "-w",
                "--workspace",
                "--workspaces",
                "-ws",
                "--prefix",
                "-C",
                "-g",
                "--global",
                "--if-present",
            ],
            &["-s", "--silent", "-q", "--quiet", "-d", "--verbose"],
        ),
        Runner::Pnpm => (
            &[
                "-F",
                "--filter",
                "-r",
                "--recursive",
                "-C",
                "--dir",
                "-g",
                "--global",
                "--if-present",
            ],
            &[
                "-s",
                "--silent",
                "--parallel",
                "--stream",
                "-w",
                "--workspace-root",
            ],
        ),
        Runner::Yarn => (&["--cwd"], &["-s", "--silent", "--verbose"]),
        Runner::Bun => (
            &["--cwd", "--filter", "-F", "--if-present"],
            &["--bun", "--silent", "--watch", "--hot", "--smol"],
        ),
        Runner::Make | Runner::Just | Runner::Cargo => return None,
    };
    if args.iter().any(|arg| has_option(&arg.text, retargeting)) {
        return None;
    }
    let mut positionals = args.iter().filter(|arg| !arg.text.starts_with('-'));
    let flags_before = |end: &str| {
        args.iter()
            .take_while(|arg| arg.text != end)
            .filter(|arg| arg.text.starts_with('-'))
            .all(|arg| boolean.contains(&arg.text.as_str()) || arg.text.contains('='))
    };
    let subcommand = positionals.next()?;
    let is_run = match runner {
        Runner::Npm => matches!(subcommand.text.as_str(), "run" | "run-script"),
        _ => subcommand.text == "run",
    };
    let script = positionals.next()?;
    (is_run && flags_before(&script.text)).then_some(*script)
}

/// The targets in `make [options] [VAR=value ...] <target>...`.
fn make_targets<'a>(args: &[&'a Word]) -> Vec<&'a Word> {
    let mut targets = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.text.as_str();
        if let Some(long) = text.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or_default();
            match name {
                "directory" | "file" | "makefile" | "help" | "version" | "eval" => {
                    return Vec::new();
                }
                "include-dir" | "old-file" | "new-file" | "what-if" | "assume-old"
                | "assume-new"
                    if !long.contains('=') =>
                {
                    args.next();
                }
                _ => {}
            }
        } else if let Some(cluster) = text.strip_prefix('-') {
            if cluster.contains(['C', 'f', 'h', 'v', 'E']) {
                return Vec::new();
            }
            // `-I dir`, `-o file`, `-W file` take a value; `-j` and `-l` take an optional number.
            match cluster.chars().last() {
                Some('I' | 'o' | 'W') => {
                    args.next();
                }
                Some('j' | 'l')
                    if args
                        .clone()
                        .next()
                        .is_some_and(|next| is_number(&next.text)) =>
                {
                    args.next();
                }
                _ => {}
            }
        } else if !is_assignment(text) {
            targets.push(*arg);
        }
    }
    targets
}

/// The recipe in `just [options] [NAME=value ...] <recipe> [arguments]`. Later words may be the
/// recipe's arguments, so only the first is checked.
fn just_recipe<'a>(args: &[&'a Word]) -> Option<&'a Word> {
    const BOOLEAN: [&str; 21] = [
        "-n",
        "--dry-run",
        "-q",
        "--quiet",
        "-v",
        "-vv",
        "--verbose",
        "--yes",
        "--highlight",
        "--no-highlight",
        "--unstable",
        "--clear-shell-args",
        "--no-dotenv",
        "--no-deps",
        "--one",
        "-u",
        "--unsorted",
        "--explain",
        "--timestamp",
        "--check",
        "--no-aliases",
    ];
    const WITH_VALUE: [&str; 13] = [
        "--color",
        "--command-color",
        "--shell",
        "--shell-arg",
        "--dotenv-filename",
        "-E",
        "--dotenv-path",
        "--chooser",
        "--list-heading",
        "--list-prefix",
        "--timestamp-format",
        "--tempdir",
        "--cygpath",
    ];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.text.as_str();
        if text == "--set" {
            args.next();
            args.next();
        } else if WITH_VALUE.contains(&text) {
            args.next();
        } else if text.starts_with('-') {
            // Every other option either changes the justfile, does not run a recipe, or is
            // unknown, so the next word's role is unclear.
            let known = BOOLEAN.contains(&text)
                || WITH_VALUE
                    .iter()
                    .any(|option| text.starts_with(&format!("{option}=")));
            if !known {
                return None;
            }
        } else if !is_assignment(text) {
            return Some(*arg);
        }
    }
    None
}

/// The binary in `cargo [+toolchain] [options] run ... --bin <name>`.
fn cargo_bin<'a>(args: &[&'a Word]) -> Option<&'a Word> {
    let mut args = args.iter().skip_while(|arg| arg.text.starts_with('+'));
    loop {
        let arg = args.next()?;
        match arg.text.as_str() {
            "run" | "r" => break,
            "--color" | "--config" | "-Z" => {
                args.next();
            }
            "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--frozen"
            | "--offline" => {}
            text if text.starts_with("--") && text.contains('=') => {}
            _ => return None,
        }
    }
    let run_args: Vec<&Word> = args.copied().collect();
    let retargeted = run_args.iter().any(|arg| {
        has_option(&arg.text, &["--manifest-path", "--example", "-C"]) || arg.text == "--examples"
    });
    if retargeted {
        return None;
    }
    let at = run_args
        .iter()
        .position(|arg| arg.text == "--bin" || arg.text.starts_with("--bin="))?;
    if run_args[at].text == "--bin" {
        return run_args
            .get(at + 1)
            .copied()
            .filter(|name| !name.text.starts_with('-'));
    }
    // `--bin=name`: report the whole word.
    Some(run_args[at])
}

/// Whether `word` is one of `options`, written alone, as `--option=value`, or as a short option
/// with its value attached (`-Cdir`).
fn has_option(word: &str, options: &[&str]) -> bool {
    options.iter().any(|option| {
        word == *option
            || (option.starts_with("--") && word.starts_with(&format!("{option}=")))
            || (option.len() == 2 && !option.starts_with("--") && word.starts_with(option))
    })
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// A name that is spelled out, not a placeholder, variable, glob, or quoted string. Upper-case
/// names such as `RECIPE` are placeholders by convention.
fn is_literal_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(NON_NAME_CHARS)
        && !name.contains("...")
        && name.chars().any(|c| c.is_ascii_lowercase())
}

fn check_invocation(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    invocation: &Invocation<'_>,
) -> Option<Diagnostic> {
    let Invocation { runner, name, span } = *invocation;
    if !is_governed_by_root(doc, snapshot, runner) {
        return None;
    }
    let manifests = &snapshot.manifests;
    let (manifest, message) = match runner {
        Runner::Npm | Runner::Pnpm | Runner::Yarn | Runner::Bun => {
            let package = manifests.package_json.as_ref()?;
            if package.scripts.contains(name)
                || package.nested_scripts.contains(name)
                || is_builtin_script(runner, name, snapshot)
                || runs_other_than_scripts(runner, name, package, snapshot)
            {
                return None;
            }
            let message = format!(
                "command `{} run {name}` is not defined in `{}`",
                runner.as_str(),
                package.path
            );
            (&package.path, message)
        }
        Runner::Make => {
            let makefile = manifests.makefile.as_ref().filter(|m| m.is_complete)?;
            if makefile.targets.contains(name)
                || makefile.nested_targets.contains(name)
                || is_file_target(name, &snapshot.live_files)
            {
                return None;
            }
            let message = format!("target `{name}` is not defined in `{}`", makefile.path);
            (&makefile.path, message)
        }
        Runner::Just => {
            let justfile = manifests.justfile.as_ref().filter(|j| j.is_complete)?;
            if justfile.recipes.contains(name) || justfile.nested_recipes.contains(name) {
                return None;
            }
            let message = format!("recipe `{name}` is not defined in `{}`", justfile.path);
            (&justfile.path, message)
        }
        Runner::Cargo => {
            let cargo = manifests.cargo_toml.as_ref().filter(|c| c.is_complete)?;
            if cargo.bins.contains(name) {
                return None;
            }
            let message = format!("binary `{name}` is not defined in `{}`", cargo.path);
            (&cargo.path, message)
        }
    };
    Some(Diagnostic {
        file: doc.path.clone(),
        rule: RuleId::StaleCommand,
        severity: Severity::Error,
        span,
        message,
        evidence: Evidence::CommandMissing {
            manifest: manifest.clone(),
            runner: runner.as_str().to_owned(),
            command: name.to_owned(),
        },
        fix: None,
    })
}

/// Whether the repository builds `runner` itself, as the Bun and just repositories do. Their
/// documentation describes the runner on any project, not this repository's manifest.
fn is_runner_repository(runner: Runner, snapshot: &RepositorySnapshot) -> bool {
    let name = runner.as_str();
    let manifests = &snapshot.manifests;
    manifests
        .package_json
        .as_ref()
        .is_some_and(|package| package.name.as_deref() == Some(name))
        || manifests
            .cargo_toml
            .as_ref()
            .is_some_and(|cargo| cargo.bins.contains(name))
}

/// Whether the root manifest is the one the runner would read for a command in `doc`: no
/// manifest of the same kind sits in the document's directory or a directory between it and
/// the root.
fn is_governed_by_root(
    doc: &ParsedDocument,
    snapshot: &RepositorySnapshot,
    runner: Runner,
) -> bool {
    !doc.path.ancestors().any(|dir| {
        runner.manifest().file_names().iter().any(|name| {
            RepoPath::parse(&format!("{dir}/{name}"))
                .is_some_and(|path| snapshot.live_files.contains(&path))
        })
    })
}

/// `npm run env` prints the environment, and `npm run start` runs `node server.js` when there is
/// no `start` script.
fn is_builtin_script(runner: Runner, name: &str, snapshot: &RepositorySnapshot) -> bool {
    match name {
        "env" => true,
        "start" => {
            runner != Runner::Bun
                && RepoPath::parse("server.js").is_some_and(|p| snapshot.live_files.contains(&p))
        }
        _ => false,
    }
}

/// `yarn run` and `bun run` fall back to binaries in `node_modules/.bin`, and `bun run` to
/// files.
fn runs_other_than_scripts(
    runner: Runner,
    name: &str,
    package: &PackageJsonManifest,
    snapshot: &RepositorySnapshot,
) -> bool {
    match runner {
        Runner::Yarn => package.binaries.contains(name),
        Runner::Bun => {
            package.binaries.contains(name)
                || Path::new(name)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| BUN_FILE_EXTENSIONS.contains(&extension))
                || has_root_file_with_stem(name, &snapshot.live_files)
        }
        Runner::Npm | Runner::Pnpm | Runner::Make | Runner::Just | Runner::Cargo => false,
    }
}

/// A target that may be a file: one with a `.`, an existing root file or directory, or one that
/// a built-in implicit rule can build from a root source file such as `name.c`.
fn is_file_target(name: &str, live_files: &BTreeSet<RepoPath>) -> bool {
    name.contains('.')
        || live_files
            .iter()
            .any(|file| file.as_str() == name || file.as_str().starts_with(&format!("{name}/")))
        || has_root_file_with_stem(name, live_files)
}

fn has_root_file_with_stem(name: &str, live_files: &BTreeSet<RepoPath>) -> bool {
    live_files.iter().any(|file| {
        file.parent().is_none()
            && file
                .as_str()
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// The span from the start of `first` to the end of `last`.
fn join(first: SourceSpan, last: SourceSpan) -> SourceSpan {
    SourceSpan {
        byte_start: first.byte_start,
        byte_end: last.byte_end,
        start: first.start,
        end: last.end,
    }
}

#[cfg(test)]
mod tests;
